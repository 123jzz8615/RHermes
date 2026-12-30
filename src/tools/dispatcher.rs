//! RHermes 并行工具调度器
//!
//! 核心职责：按 parallel_safe 标志分组执行工具调用。
//!
//! ## 调度策略
//!
//! ```text
//! 输入: [read(a), read(b), write(c), search(d), write(e)]
//!                                         
//!  并行组1 (JoinSet)    串行队列
//!  ┌──────────────┐    ┌─────────┐
//!  │ read(a)      │    │ write(c)│  ← 等并行完成
//!  │ read(b)      │    └─────────┘
//!  │ search(d)    │         ↓
//!  └──────┬───────┘    ┌─────────┐
//!         ↓             │ write(e)│
//!     (全部完成)        └─────────┘
//!         ↓                  ↓
//!     合并结果 → 返回 Vec<ToolResult>
//! ```

use std::sync::Arc;
use std::time::Instant;

use tokio::sync::Semaphore;

use crate::tools::ToolCall;
use crate::tools::{ToolRegistry, ToolResult};

// ---------------------------------------------------------------------------
// 调度器
// ---------------------------------------------------------------------------

/// 并行工具调度器
#[derive(Clone)]
pub struct ToolDispatcher {
    registry: ToolRegistry,
    /// 最大并行数
    max_concurrency: usize,
    /// 审批分级配置（Approval Gate；默认 legacy = 不启用闸门）
    approval: crate::core::ApprovalConfig,
    /// 命令前缀白名单（[agent].command_allowed_prefixes）：run_command 命中即不询问
    command_whitelist: Vec<String>,
    /// 生命周期钩子（Hooks；默认全空 = 不启用）
    hooks: crate::core::HooksConfig,
}

impl ToolDispatcher {
    /// 创建调度器
    pub fn new(registry: ToolRegistry) -> Self {
        Self {
            registry,
            max_concurrency: 10,
            approval: crate::core::ApprovalConfig::default(),
            command_whitelist: Vec::new(),
            hooks: crate::core::HooksConfig::default(),
        }
    }

    /// 接上生命周期钩子（Hooks）
    ///
    /// 不调用则保持 `HooksConfig::default()`（全空脚本），行为与改造前一致。
    pub fn with_hooks(mut self, hooks: crate::core::HooksConfig) -> Self {
        self.hooks = hooks;
        self
    }

    /// 设置最大并行数
    pub fn with_max_concurrency(mut self, n: usize) -> Self {
        self.max_concurrency = n;
        self
    }

    /// 接上审批分级配置（Approval Gate）
    ///
    /// 不调用则保持 `ApprovalConfig::default()`（legacy），行为与改造前一致。
    pub fn with_approval(
        mut self,
        approval: crate::core::ApprovalConfig,
        command_whitelist: Vec<String>,
    ) -> Self {
        self.approval = approval;
        self.command_whitelist = command_whitelist;
        self
    }

    /// 获取工具注册表引用
    pub fn registry(&self) -> &ToolRegistry {
        &self.registry
    }

    /// 调度一批工具调用
    ///
    /// 保持原始调用顺序：
    /// - 连续的 parallel_safe 调用并行执行（JoinSet）
    /// - 非 parallel_safe 的调用单独执行（等当前并行组完成）
    ///
    /// 示例: [read(a), read(b), write(c), search(d), write(e)]
    ///   → 并行组 [read(a), read(b)]  → write(c)  → 并行组 [search(d)]  → write(e)
    pub async fn dispatch(&self, calls: Vec<ToolCall>) -> Vec<ToolResult> {
        if calls.is_empty() {
            return vec![];
        }

        let mut results = Vec::new();
        let mut parallel_batch: Vec<ToolCall> = Vec::new();

        for call in calls {
            match self.registry.get(&call.name) {
                Some(tool) if tool.parallel_safe() => {
                    parallel_batch.push(call);
                }
                _ => {
                    // 串行或未知工具：先等当前并行组完成
                    if !parallel_batch.is_empty() {
                        let batch = std::mem::take(&mut parallel_batch);
                        let batch_results = self.execute_parallel(batch).await;
                        results.extend(batch_results);
                    }
                    // 然后执行单个串行调用
                    let result = self.execute_single(call).await;
                    results.push(result);
                }
            }
        }

        // 处理最后一组并行调用
        if !parallel_batch.is_empty() {
            let batch_results = self.execute_parallel(parallel_batch).await;
            results.extend(batch_results);
        }

        results
    }

    /// 并行执行一组工具调用
    async fn execute_parallel(&self, calls: Vec<ToolCall>) -> Vec<ToolResult> {
        let semaphore = Arc::new(Semaphore::new(self.max_concurrency));
        let registry = Arc::new(self.registry.clone());
        // `JoinSet::spawn` 不会继承 task-local；先取当前会话作用域，
        // 再显式绑定到每个子任务（D26 P2：并行批次也不能串会话）。
        let scope = crate::core::current_scope();

        let mut join_set = tokio::task::JoinSet::new();
        let approval = self.approval.clone();
        let whitelist = self.command_whitelist.clone();
        let hooks = self.hooks.clone();

        for call in calls {
            let reg = Arc::clone(&registry);
            let sem = Arc::clone(&semaphore);
            let scope = scope.clone();
            let approval = approval.clone();
            let whitelist = whitelist.clone();
            let hooks = hooks.clone();

            join_set.spawn(async move {
                // L1：信号量只在本函数内创建，正常不会关闭；这里仍不用 expect ——
                // 把「关闭」降级成一次错误结果，避免一个内部不变量把整个进程 panic 掉。
                let call_id = call.id.clone();
                let tool_name = call.name.clone();
                let run = async move {
                    match sem.acquire().await {
                        Ok(permit) => {
                            let result =
                                execute_tool_call(&reg, call, &approval, &whitelist, &hooks).await;
                            drop(permit);
                            result
                        }
                        Err(_) => ToolResult::error(
                            call_id,
                            tool_name,
                            "⛔ 工具调度器内部错误：并发信号量已关闭".to_string(),
                        ),
                    }
                };
                match scope {
                    Some(scope) => crate::core::with_session_scope(scope, run).await,
                    None => run.await,
                }
            });
        }

        let mut results = Vec::new();
        while let Some(result) = join_set.join_next().await {
            match result {
                Ok(tool_result) => results.push(tool_result),
                Err(e) => {
                    // task panic
                    results.push(ToolResult::error(
                        "unknown".into(),
                        "unknown".into(),
                        format!("task panic: {e}"),
                    ));
                }
            }
        }

        results
    }

    /// 串行执行单个工具调用
    async fn execute_single(&self, call: ToolCall) -> ToolResult {
        execute_tool_call(
            &self.registry,
            call,
            &self.approval,
            &self.command_whitelist,
            &self.hooks,
        )
        .await
    }
}

// ---------------------------------------------------------------------------
// 内部函数
// ---------------------------------------------------------------------------

async fn execute_tool_call(
    registry: &ToolRegistry,
    call: ToolCall,
    approval: &crate::core::ApprovalConfig,
    command_whitelist: &[String],
    hooks: &crate::core::HooksConfig,
) -> ToolResult {
    let start = Instant::now();
    let name = call.name.clone();
    let call_id = call.id.clone();

    let tool = match registry.get(&name) {
        Some(t) => t,
        None => {
            return ToolResult::error(call_id, name.clone(), format!("未知工具: {name}"));
        }
    };

    // 审批闸门（Approval Gate）：在真正执行前裁决；被拒则以工具错误回给模型
    if let Some(deny_msg) = approval_gate(&call, approval, command_whitelist).await {
        tracing::info!(
            "approval: tool={} tier={:?} decision=deny",
            call.name,
            crate::tools::approval::risk_tier(&call.name)
        );
        return ToolResult::error(call_id, name.clone(), deny_msg);
    }

    let origin = crate::core::current_scope()
        .map(|s| s.origin.clone())
        .unwrap_or_default();
    // M3：参数 JSON 可能是几十 KB（write_file 的 content），Windows 环境块 32KB 上限，
    // 整段塞进环境变量会让钩子进程启动失败（pre 失败 = 拒绝调用）。统一截断+标记。
    let args_json = crate::tools::hooks::env_value(
        &call.arguments.to_string(),
        crate::tools::hooks::ARGS_ENV_MAX_CHARS,
    );

    // pre_tool_use hook：退出码非 0 → 拒绝本次调用（输出摘要回给模型）
    if !hooks.pre_tool_use.trim().is_empty() {
        let envs = vec![
            ("RHERMES_TOOL", name.clone()),
            ("RHERMES_TOOL_ARGS", args_json.clone()),
            ("RHERMES_ORIGIN", origin.clone()),
        ];
        let outcome = crate::tools::hooks::run_hook(&hooks.pre_tool_use, &envs, hooks.timeout_secs).await;
        if !outcome.ok {
            tracing::info!(
                "hook pre_tool_use 拒绝: tool={} detail={}",
                name,
                outcome.detail
            );
            return ToolResult::error(
                call_id,
                name.clone(),
                format!("⛔ pre_tool_use hook 拒绝了本次调用：{}", outcome.detail),
            );
        }
    }

    let result = tool.execute(call.arguments).await;
    let duration_ms = start.elapsed().as_millis() as u64;

    // post_tool_use hook：只观测/记录，不影响工具结果（输出已产生）
    if !hooks.post_tool_use.trim().is_empty() {
        let (ok, output) = match &result {
            Ok(s) => (true, s.clone()),
            Err(e) => (false, format!("{e}")),
        };
        let truncated = crate::tools::hooks::env_value(
            &output,
            crate::tools::hooks::OUTPUT_ENV_MAX_CHARS,
        );
        let envs = vec![
            ("RHERMES_TOOL", name.clone()),
            ("RHERMES_TOOL_ARGS", args_json),
            ("RHERMES_ORIGIN", origin),
            ("RHERMES_TOOL_OK", if ok { "1".into() } else { "0".into() }),
            ("RHERMES_TOOL_OUTPUT", truncated),
        ];
        let outcome = crate::tools::hooks::run_hook(&hooks.post_tool_use, &envs, hooks.timeout_secs).await;
        if !outcome.ok {
            tracing::warn!(
                "hook post_tool_use 失败（忽略）: tool={} detail={}",
                name,
                outcome.detail
            );
        }
    }

    match result {
        Ok(output) => ToolResult::success(call_id, name, output, duration_ms),
        Err(e) => ToolResult::error(call_id, name, format!("{e}")),
    }
}

// ---------------------------------------------------------------------------
// 审批闸门（Approval Gate）
// ---------------------------------------------------------------------------

/// 闸门裁决：`Some(拒绝说明)` 表示拒绝本次调用；`None` 表示放行继续执行。
///
/// 顺序：
/// 1. 无会话作用域（旧测试 / 单例路径）→ 放行（保持旧行为）
/// 2. 只读档 → 放行（不询问）
/// 3. 策略 `legacy` → 放行（旧路径，`check_command_security` 自己管白名单）
/// 4. `[approval].allow_tools` 命中 → 放行
/// 5. `run_command` 命中命令前缀白名单 → 放行（不询问）
/// 6. 按策略决策：`auto` 放行 · `deny` 拒绝 · `ask` 交给 Approver（无审批通道 → 拒绝）
async fn approval_gate(
    call: &ToolCall,
    cfg: &crate::core::ApprovalConfig,
    command_whitelist: &[String],
) -> Option<String> {
    use crate::tools::approval::{ApprovalDecision, Decision, RiskTier, build_request, decide};

    let Some(scope) = crate::core::current_scope() else {
        return None;
    };
    let tier = crate::tools::approval::risk_tier(&call.name);
    if tier == RiskTier::ReadOnly {
        return None;
    }

    let decision = decide(tier, cfg, &scope.origin);
    if decision == Decision::GateInactive {
        return None;
    }

    // 显式放行名单（危险档也适用）
    if cfg.allow_tools.iter().any(|t| t == &call.name) {
        return None;
    }

    // run_command 的命令前缀白名单：命中即不询问
    if call.name == "run_command" {
        if let Some(cmd) = call.arguments.get("command").and_then(|v| v.as_str()) {
            if !command_whitelist.is_empty()
                && crate::tools::builtin::command_allowed_by_whitelist(cmd, command_whitelist)
            {
                return None;
            }
        }
    }

    // run_commands：只有**批内每一条**都命中白名单才放行；
    // 任一条不在白名单 → 整批走审批（以前整批直接跳过白名单检查）
    if call.name == "run_commands"
        && !command_whitelist.is_empty()
        && let Some(list) = call.arguments.get("commands").and_then(|v| v.as_array())
        && !list.is_empty()
    {
        let all_allowed = list.iter().all(|item| {
            let cmd = match item {
                serde_json::Value::String(s) => Some(s.as_str()),
                serde_json::Value::Object(obj) => obj
                    .get("cmd")
                    .or_else(|| obj.get("command"))
                    .and_then(|v| v.as_str()),
                _ => None,
            };
            cmd.is_some_and(|c| {
                crate::tools::builtin::command_allowed_by_whitelist(c, command_whitelist)
            })
        });
        if all_allowed {
            return None;
        }
    }

    match decision {
        Decision::Allow => None,
        Decision::Deny => Some(format!(
            "⛔ 审批策略拒绝了此操作（工具 {}，{}档）。如需执行请在配置 [approval] 中调整策略或加入 allow_tools。",
            call.name,
            tier.label()
        )),
        Decision::Ask => match scope.approver.clone() {
            None => Some(format!(
                "⛔ 工具 {}（{}档）需要人工审批，但当前来源（{}）没有审批通道，已默认拒绝。",
                call.name,
                tier.label(),
                scope.origin
            )),
            Some(approver) => {
                let req = build_request(&call.name, tier, &call.arguments);
                let tool_name = req.tool.clone();
                let decision = approver.approve(req).await;
                tracing::info!(
                    "approval: tool={} tier={:?} origin={} decision={:?}",
                    tool_name,
                    tier,
                    scope.origin,
                    decision
                );
                match decision {
                    ApprovalDecision::AllowOnce | ApprovalDecision::AllowAlways => None,
                    ApprovalDecision::Deny => {
                        Some("用户拒绝了此操作；请换一种方式或先与用户确认意图".to_string())
                    }
                }
            }
        },
        Decision::GateInactive => None,
    }
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::Config;
    use crate::tools::builtin::GLOBAL_WORKSPACE;
    use crate::tools::builtin_registry;
    use serde_json::json;

    /// 确保 GLOBAL_WORKSPACE 已初始化到**本测试所需的 cwd**。
    ///
    /// `GLOBAL_WORKSPACE` 是 `OnceLock`，首个写入者获胜。若先跑到的测试把工作区设成
    /// 别处（历史上 `builtin` 的用例会 set 自己的临时根），本模块的临时目录就会落在
    /// 允许根之外，`read_file` 等工具随即被路径边界拒绝 —— 表现即「单独跑全过、
    /// 混在全量跑必挂」的顺序依赖。
    ///
    /// 这里显式对齐到 cwd。`set_workspace` 是 `set()` 语义（二次调用静默失败），
    /// 故本调用幂等；若已被别的测试抢先设成同一目录则直接返回。
    fn ensure_workspace() {
        let cwd = std::env::current_dir()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| ".".to_string());
        if GLOBAL_WORKSPACE.get().map(|w| w == &cwd).unwrap_or(false) {
            return;
        }
        let _ = crate::tools::set_workspace(cwd);
    }

    /// 返回一个**确定落在允许根内**的临时目录基址。
    ///
    /// 边界校验（`resolve_within_roots`）的允许根就是 `GLOBAL_WORKSPACE` 的当前值，
    /// 所以无论它等于 cwd 还是被其它测试抢先设成了别的目录（如 data_root），
    /// **用它的当前值建临时目录必然合法**。目录不存在时先创建（tempdir_in 要求
    /// 基址已存在）。cwd 仅作全局量缺失时的兜底。
    fn workspace_base() -> std::path::PathBuf {
        ensure_workspace();
        let base = match GLOBAL_WORKSPACE.get() {
            Some(ws) => std::path::PathBuf::from(ws),
            None => std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
        };
        if !base.exists() {
            let _ = std::fs::create_dir_all(&base);
        }
        base
    }

    /// 创建位于 workspace 下的临时目录，避免路径边界检查失败
    fn tempdir_in_workspace() -> tempfile::TempDir {
        tempfile::tempdir_in(workspace_base()).expect("创建临时目录失败")
    }

    fn make_call(name: &str, args: serde_json::Value) -> ToolCall {
        ToolCall {
            id: format!("call_{}", name),
            name: name.into(),
            arguments: args,
        }
    }

    #[tokio::test]
    async fn test_dispatch_empty() {
        let reg = builtin_registry(&Config::default());
        let dispatcher = ToolDispatcher::new(reg);
        let results = dispatcher.dispatch(vec![]).await;
        assert!(results.is_empty());
    }

    #[tokio::test]
    async fn test_dispatch_unknown_tool() {
        let reg = builtin_registry(&Config::default());
        let dispatcher = ToolDispatcher::new(reg);
        let results = dispatcher
            .dispatch(vec![make_call("nonexistent", json!({}))])
            .await;
        assert_eq!(results.len(), 1);
        assert!(!results[0].success);
        assert!(results[0].output.contains("未知工具"));
    }

    #[tokio::test]
    async fn test_dispatch_parallel_read_files() {
        // 创建临时文件用于测试
        let tmp = tempdir_in_workspace();
        let f1 = tmp.path().join("a.txt");
        let f2 = tmp.path().join("b.txt");
        tokio::fs::write(&f1, "hello").await.unwrap();
        tokio::fs::write(&f2, "world").await.unwrap();

        let reg = builtin_registry(&Config::default());
        let dispatcher = ToolDispatcher::new(reg);

        // ⚠️ 必须给**不同的 call_id**：`make_call` 用 `format!("call_{name}")`，
        //    两次 read_file 会撞成同一个 id，就再也无法把结果对回调用。
        //    真实场景里 id 由模型给出、天然唯一，这里要照着真实契约来。
        let calls = vec![
            ToolCall {
                id: "c1".into(),
                name: "read_file".into(),
                arguments: json!({"path": f1.to_str().unwrap()}),
            },
            ToolCall {
                id: "c2".into(),
                name: "read_file".into(),
                arguments: json!({"path": f2.to_str().unwrap()}),
            },
        ];

        let results = dispatcher.dispatch(calls).await;
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|r| r.success));

        // 按 `call_id` 对齐，**不能按下标** —— 并行批次用 `JoinSet::join_next`
        // 收集，完成顺序不保证等于调用顺序（谁先跑完谁先出）。
        // 结果靠 `call_id` 自证身份，这正是调用方的真实契约。
        let output_of = |id: &str| {
            results
                .iter()
                .find(|r| r.call_id == id)
                .unwrap_or_else(|| panic!("结果里缺少 call_id={id}：{:?}", results))
                .output
                .clone()
        };
        assert!(output_of("c1").contains("hello"));
        assert!(output_of("c2").contains("world"));
    }

    #[tokio::test]
    async fn test_dispatch_serial_write_then_read() {
        let tmp = tempdir_in_workspace();
        let file_path = tmp.path().join("test.txt").to_str().unwrap().to_string();

        let reg = builtin_registry(&Config::default());
        let dispatcher = ToolDispatcher::new(reg);

        // write_file (serial) → read_file (parallel)
        let calls = vec![
            make_call(
                "write_file",
                json!({"path": file_path, "content": "平行宇宙"}),
            ),
            make_call("read_file", json!({"path": file_path})),
        ];

        let results = dispatcher.dispatch(calls).await;
        assert_eq!(results.len(), 2);
        assert!(
            results[0].success,
            "write should succeed: {}",
            results[0].output
        );
        assert!(
            results[1].success,
            "read should succeed: {}",
            results[1].output
        );
        assert!(results[1].output.contains("平行宇宙"));
    }

    #[tokio::test]
    async fn test_dispatch_mixed_parallel_and_serial() {
        let tmp = tempdir_in_workspace();
        let f1 = tmp.path().join("a.txt").to_str().unwrap().to_string();
        let f2 = tmp.path().join("b.txt").to_str().unwrap().to_string();
        let f3 = tmp.path().join("c.txt").to_str().unwrap().to_string();

        // 先创建所有文件
        tokio::fs::write(&f1, "alpha").await.unwrap();
        tokio::fs::write(&f2, "beta").await.unwrap();

        let reg = builtin_registry(&Config::default());
        let dispatcher = ToolDispatcher::new(reg);

        let calls = vec![
            make_call("read_file", json!({"path": f1})), // parallel
            make_call("read_file", json!({"path": f2})), // parallel
            make_call("write_file", json!({"path": f3, "content": "gamma"})), // serial
            make_call("read_file", json!({"path": f3})), // parallel (读刚写的文件)
        ];

        let results = dispatcher.dispatch(calls).await;
        assert_eq!(results.len(), 4);
        assert!(results[0].success, "read a: {}", results[0].output);
        assert!(results[1].success, "read b: {}", results[1].output);
        assert!(results[2].success, "write c: {}", results[2].output);
        assert!(results[3].success, "read c: {}", results[3].output);
        assert!(
            results[3].output.contains("gamma"),
            "read c got: {}",
            results[3].output
        );
    }

    #[tokio::test]
    async fn test_dispatch_concurrency_limit() {
        let tmp = tempdir_in_workspace();
        let reg = builtin_registry(&Config::default());
        let dispatcher = ToolDispatcher::new(reg).with_max_concurrency(2);

        // 创建 5 个文件并行读
        let mut calls = Vec::new();
        for i in 0..5 {
            let f = tmp.path().join(format!("{i}.txt"));
            tokio::fs::write(&f, format!("data_{i}")).await.unwrap();
            calls.push(make_call("read_file", json!({"path": f.to_str().unwrap()})));
        }

        let results = dispatcher.dispatch(calls).await;
        assert_eq!(results.len(), 5);
        for r in &results {
            assert!(r.success, "{}", r.output);
        }
    }

    /// D26 P2：并行批次（JoinSet 子任务）必须继承所属会话的 task-local 作用域
    ///
    /// 两个会话的工作区各有一份同名文件，并发 dispatch 同一个 dispatcher，
    /// 结果必须各读各的；若作用域未复制到 spawn 的子任务，两者都会读到
    /// 全局默认工作区（或相互串扰）。
    #[tokio::test]
    async fn test_dispatch_parallel_inherits_session_scope() {
        let base = tempdir_in_workspace();
        let dir_a = tempfile::tempdir_in(base.path()).unwrap();
        let dir_b = tempfile::tempdir_in(base.path()).unwrap();
        tokio::fs::write(dir_a.path().join("same.txt"), "alpha-scope")
            .await
            .unwrap();
        tokio::fs::write(dir_b.path().join("same.txt"), "beta-scope")
            .await
            .unwrap();

        let reg = builtin_registry(&Config::default());
        let dispatcher = ToolDispatcher::new(reg);
        let ctx = Arc::new(std::sync::Mutex::new(crate::core::Context::new("scope")));

        let make_scope = |dir: &std::path::Path| {
            Arc::new(crate::core::SessionScope {
                workspace: dir.to_string_lossy().replace('\\', "/"),
                context: Arc::clone(&ctx),
                origin: "tui".to_string(),
                approver: None,
                approval_gate_active: false,
                memory_scope: crate::agent::TUI_SCOPE.to_string(),
                incognito: false,
            })
        };
        let make_calls = || {
            vec![ToolCall {
                id: "c1".into(),
                name: "read_file".into(),
                arguments: json!({"path": "same.txt"}),
            }]
        };

        let (ra, rb) = tokio::join!(
            crate::core::with_session_scope(
                make_scope(dir_a.path()),
                dispatcher.dispatch(make_calls())
            ),
            crate::core::with_session_scope(
                make_scope(dir_b.path()),
                dispatcher.dispatch(make_calls())
            ),
        );

        assert!(ra[0].success, "会话 A 读取失败: {}", ra[0].output);
        assert!(rb[0].success, "会话 B 读取失败: {}", rb[0].output);
        assert!(
            ra[0].output.contains("alpha-scope"),
            "会话 A 读到了错误工作区: {}",
            ra[0].output
        );
        assert!(
            rb[0].output.contains("beta-scope"),
            "会话 B 读到了错误工作区: {}",
            rb[0].output
        );
    }

    // ---- Approval Gate 测试 ----

    use crate::core::{ApprovalConfig, ApprovalMode};
    use crate::tools::approval::{ApprovalDecision, ApprovalRequest, Approver, RiskTier};
    use async_trait::async_trait;

    struct FixedApprover(ApprovalDecision);
    #[async_trait]
    impl Approver for FixedApprover {
        async fn approve(&self, _req: ApprovalRequest) -> ApprovalDecision {
            self.0
        }
    }

    fn ask_cfg() -> ApprovalConfig {
        let mut cfg = ApprovalConfig::default();
        cfg.mode = ApprovalMode::Ask;
        cfg
    }

    fn scope_with(dir: &std::path::Path, approver: Option<Arc<dyn Approver>>) -> Arc<crate::core::SessionScope> {
        Arc::new(crate::core::SessionScope {
            workspace: dir.to_string_lossy().replace('\\', "/"),
            context: Arc::new(std::sync::Mutex::new(crate::core::Context::new("approval test"))),
            origin: "tui".to_string(),
            approver,
            approval_gate_active: true,
            memory_scope: crate::agent::TUI_SCOPE.to_string(),
            incognito: false,
        })
    }

    #[tokio::test]
    async fn test_gate_deny_blocks_write() {
        let base = tempdir_in_workspace();
        let dir = tempfile::tempdir_in(base.path()).unwrap();
        let reg = builtin_registry(&Config::default());
        let dispatcher = ToolDispatcher::new(reg)
            .with_approval(ask_cfg(), vec![]);
        let scope = scope_with(dir.path(), Some(Arc::new(FixedApprover(ApprovalDecision::Deny))));

        let call = make_call(
            "write_file",
            json!({"path": "gate-deny.txt", "content": "should not be written"}),
        );
        let results = crate::core::with_session_scope(scope, dispatcher.dispatch(vec![call])).await;

        assert_eq!(results.len(), 1);
        assert!(!results[0].success, "被拒的调用不应成功");
        assert!(results[0].output.contains("拒绝"), "拒绝文案应回给模型: {}", results[0].output);
        assert!(
            !dir.path().join("gate-deny.txt").exists(),
            "被拒后文件不应落盘"
        );
    }

    #[tokio::test]
    async fn test_gate_allow_once_executes_write() {
        let base = tempdir_in_workspace();
        let dir = tempfile::tempdir_in(base.path()).unwrap();
        let reg = builtin_registry(&Config::default());
        let dispatcher = ToolDispatcher::new(reg).with_approval(ask_cfg(), vec![]);
        let scope = scope_with(
            dir.path(),
            Some(Arc::new(FixedApprover(ApprovalDecision::AllowOnce))),
        );

        let call = make_call(
            "write_file",
            json!({"path": "gate-allow.txt", "content": "written"}),
        );
        let results = crate::core::with_session_scope(scope, dispatcher.dispatch(vec![call])).await;

        assert!(results[0].success, "允许后应成功: {}", results[0].output);
        assert!(dir.path().join("gate-allow.txt").exists());
    }

    #[tokio::test]
    async fn test_gate_readonly_never_asks() {
        let base = tempdir_in_workspace();
        let dir = tempfile::tempdir_in(base.path()).unwrap();
        tokio::fs::write(dir.path().join("r.txt"), "readonly-ok")
            .await
            .unwrap();
        let reg = builtin_registry(&Config::default());
        let dispatcher = ToolDispatcher::new(reg).with_approval(ask_cfg(), vec![]);
        // 审批器恒拒绝 —— 只读工具若被问到就会失败
        let scope = scope_with(dir.path(), Some(Arc::new(FixedApprover(ApprovalDecision::Deny))));

        let call = make_call("read_file", json!({"path": "r.txt"}));
        let results = crate::core::with_session_scope(scope, dispatcher.dispatch(vec![call])).await;

        assert!(results[0].success, "只读工具不应询问: {}", results[0].output);
        assert!(results[0].output.contains("readonly-ok"));
    }

    #[tokio::test]
    async fn test_gate_ask_without_approver_denies() {
        let base = tempdir_in_workspace();
        let dir = tempfile::tempdir_in(base.path()).unwrap();
        let reg = builtin_registry(&Config::default());
        let dispatcher = ToolDispatcher::new(reg).with_approval(ask_cfg(), vec![]);
        // 无审批通道（如渠道来源）
        let scope = scope_with(dir.path(), None);

        let call = make_call(
            "write_file",
            json!({"path": "gate-nochan.txt", "content": "nope"}),
        );
        let results = crate::core::with_session_scope(scope, dispatcher.dispatch(vec![call])).await;

        assert!(!results[0].success);
        assert!(
            results[0].output.contains("没有审批通道"),
            "应提示无审批通道: {}",
            results[0].output
        );
        assert!(!dir.path().join("gate-nochan.txt").exists());
    }

    #[tokio::test]
    async fn test_gate_legacy_skips_gate() {
        let base = tempdir_in_workspace();
        let dir = tempfile::tempdir_in(base.path()).unwrap();
        let reg = builtin_registry(&Config::default());
        // 默认 ApprovalConfig = legacy：不接受任何审批询问，直接按旧行为
        let dispatcher = ToolDispatcher::new(reg);
        let scope = scope_with(dir.path(), Some(Arc::new(FixedApprover(ApprovalDecision::Deny))));

        let call = make_call(
            "write_file",
            json!({"path": "gate-legacy.txt", "content": "legacy"}),
        );
        let results = crate::core::with_session_scope(scope, dispatcher.dispatch(vec![call])).await;

        assert!(results[0].success, "legacy 下闸门不应生效: {}", results[0].output);
    }

    #[tokio::test]
    async fn test_gate_allow_tools_bypasses_ask() {
        let base = tempdir_in_workspace();
        let dir = tempfile::tempdir_in(base.path()).unwrap();
        let reg = builtin_registry(&Config::default());
        let mut cfg = ask_cfg();
        cfg.allow_tools = vec!["write_file".to_string()];
        let dispatcher = ToolDispatcher::new(reg).with_approval(cfg, vec![]);
        // 审批器恒拒绝 —— allow_tools 命中就不该走到它
        let scope = scope_with(dir.path(), Some(Arc::new(FixedApprover(ApprovalDecision::Deny))));

        let call = make_call(
            "write_file",
            json!({"path": "gate-allowed.txt", "content": "allowed"}),
        );
        let results = crate::core::with_session_scope(scope, dispatcher.dispatch(vec![call])).await;

        assert!(results[0].success, "allow_tools 命中应放行: {}", results[0].output);
        assert!(dir.path().join("gate-allowed.txt").exists());
    }

    #[tokio::test]
    async fn test_gate_deny_mode_rejects_even_with_approver() {
        let base = tempdir_in_workspace();
        let dir = tempfile::tempdir_in(base.path()).unwrap();
        let reg = builtin_registry(&Config::default());
        let mut cfg = ApprovalConfig::default();
        cfg.mode = ApprovalMode::Deny;
        let dispatcher = ToolDispatcher::new(reg).with_approval(cfg, vec![]);
        let scope = scope_with(
            dir.path(),
            Some(Arc::new(FixedApprover(ApprovalDecision::AllowOnce))),
        );

        let call = make_call(
            "write_file",
            json!({"path": "gate-deny-mode.txt", "content": "no"}),
        );
        let results = crate::core::with_session_scope(scope, dispatcher.dispatch(vec![call])).await;

        assert!(!results[0].success, "deny 模式应拒绝");
        assert!(results[0].output.contains("审批策略拒绝"), "{}", results[0].output);
    }

    /// 未知工具名（MCP / Wasm 插件）按 Exec 兜底：ask 模式下会询问
    #[tokio::test]
    async fn test_gate_unknown_tool_ask_denies() {
        let base = tempdir_in_workspace();
        let dir = tempfile::tempdir_in(base.path()).unwrap();
        let reg = builtin_registry(&Config::default());
        let dispatcher = ToolDispatcher::new(reg).with_approval(ask_cfg(), vec![]);
        let scope = scope_with(dir.path(), Some(Arc::new(FixedApprover(ApprovalDecision::Deny))));

        // 不存在的工具名：校验仍返回「未知工具」；先确认 risk_tier 兜底为 Exec
        assert_eq!(crate::tools::approval::risk_tier("mcp__x__y"), RiskTier::Exec);
        let call = make_call("mcp__x__y", json!({}));
        let results = crate::core::with_session_scope(scope, dispatcher.dispatch(vec![call])).await;
        assert!(!results[0].success);
    }

    // ---- Hooks 测试 ----

    /// pre_tool_use 退出码非 0 → 拒绝本次调用，工具不执行
    #[tokio::test]
    async fn test_pre_hook_nonzero_denies_tool() {
        let base = tempdir_in_workspace();
        let dir = tempfile::tempdir_in(base.path()).unwrap();
        let mut hooks = crate::core::HooksConfig::default();
        hooks.pre_tool_use = "exit 1".into();
        let dispatcher =
            ToolDispatcher::new(builtin_registry(&Config::default())).with_hooks(hooks);
        let scope = scope_with(dir.path(), None);

        let call = make_call(
            "write_file",
            json!({"path": "hook-deny.txt", "content": "x"}),
        );
        let results = crate::core::with_session_scope(scope, dispatcher.dispatch(vec![call])).await;
        assert!(!results[0].success, "pre hook 非 0 应拒绝");
        assert!(
            results[0].output.contains("pre_tool_use hook"),
            "拒绝文案应回给模型: {}",
            results[0].output
        );
        assert!(!dir.path().join("hook-deny.txt").exists(), "被拒后不应写盘");
    }

    /// pre_tool_use 退出 0 放行；post_tool_use 在工具执行后运行
    #[tokio::test]
    async fn test_pre_hook_zero_allows_and_post_hook_runs() {
        let base = tempdir_in_workspace();
        let dir = tempfile::tempdir_in(base.path()).unwrap();
        // 相对 cwd 的 marker 文件（cmd 与 sh 都支持 echo > 相对文件名）
        let marker = format!("hook_marker_{}.tmp", std::process::id());
        let marker_path = std::env::current_dir().unwrap().join(&marker);
        let _ = std::fs::remove_file(&marker_path);

        let mut hooks = crate::core::HooksConfig::default();
        hooks.pre_tool_use = "exit 0".into();
        hooks.post_tool_use = format!("echo ran > {marker}");
        let dispatcher =
            ToolDispatcher::new(builtin_registry(&Config::default())).with_hooks(hooks);
        let scope = scope_with(dir.path(), None);

        let call = make_call(
            "write_file",
            json!({"path": "hook-allow.txt", "content": "x"}),
        );
        let results = crate::core::with_session_scope(scope, dispatcher.dispatch(vec![call])).await;
        assert!(results[0].success, "pre hook 放行后应成功: {}", results[0].output);
        assert!(dir.path().join("hook-allow.txt").exists());
        assert!(
            marker_path.exists(),
            "post_tool_use hook 应已执行并写出 marker: {}",
            marker_path.display()
        );
        let _ = std::fs::remove_file(&marker_path);
    }
}

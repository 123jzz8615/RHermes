//! 工具审批闸门（Approval Gate）
//!
//! 把「工具调用是否放行」从硬拦截升级为按风险分级 + 按来源策略的闸门：
//!
//! - 风险分级：[`RiskTier`]（只读 / 写入 / 执行 / 联网），内置工具走显式分级表，
//!   未知工具（`mcp__*`、Wasm 插件工具）保守按 [`RiskTier::Exec`] 处理。
//! - 策略：[`ApprovalMode`]（`legacy` / `ask` / `auto` / `deny`），可按来源
//!   （session key 前缀：`tui` / `telegram` / `wechat` / `wecom` / `qq` / `acp`）覆盖。
//! - 交互：[`Approver`] trait。TUI 来源走 [`TuiApprover`]（弹窗 + oneshot 回包），
//!   其他来源没有交互通道 → 闸门默认拒绝。
//!
//! 闸门位置：`ToolDispatcher` 的 `execute_tool_call`（串行与并行都经过的唯一出口）。
//! 硬性拦截（危险命令模式 / shell 元字符 / 受保护文件）仍在 `check_command_security`
//! 里先行执行，**不可被审批绕过**。

use std::collections::HashSet;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::ApiEvent;

// ---------------------------------------------------------------------------
// 风险分级
// ---------------------------------------------------------------------------

/// 工具风险档（只读 < 写 < 执行 / 联网）
///
/// 联网与执行并列：两者都可能产生外部副作用，只是形态不同。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskTier {
    /// 只读本地：不询问
    ReadOnly,
    /// 写本地文件 / 改自身状态（技能、记忆、知识库）
    Write,
    /// 执行命令 / 跑技能 / 子任务委派
    Exec,
    /// 联网访问
    Network,
}

impl RiskTier {
    /// 展示用中文名（TUI 弹窗 / 错误文案）
    pub fn label(self) -> &'static str {
        match self {
            RiskTier::ReadOnly => "只读",
            RiskTier::Write => "写入",
            RiskTier::Exec => "执行",
            RiskTier::Network => "联网",
        }
    }
}

/// 内置工具的分级表（`None` = 不是已知内置工具，由 [`risk_tier`] 按 Exec 兜底）。
///
/// 新增内置工具时，`risk_tier_covers_all_builtin_tools` 单测会失败提醒补分级。
pub fn builtin_tier(tool: &str) -> Option<RiskTier> {
    match tool {
        // ── 只读本地 ──
        "read_file"
        | "search_content"
        | "glob"
        | "get_current_time"
        | "read_pdf"
        | "read_excel"
        | "read_docx"
        | "read_pptx"
        | "parse_document"
        | "screenshot_document"
        | "check_document_complexity"
        | "skill_list"
        | "skill_search"
        | "kb_graph"
        | "kb_quiz"
        | "kb_list"
        | "kb_stats"
        // 上下文折叠工具：只动内存账本、可 decompress 还原，无外部副作用
        | "compress"
        | "decompress"
        | "search_context"
        | "bcp_status" => Some(RiskTier::ReadOnly),

        // ── 写本地 / 改自身状态 ──
        "write_file"
        | "write_excel"
        | "write_docx"
        | "write_pptx"
        | "memory"
        | "skill_create"
        | "skill_patch"
        | "skill_manage"
        | "kb_create"
        | "kb_append"
        | "kb_learn"
        | "kb_reset" => Some(RiskTier::Write),

        // ── 联网 ──
        "web_search" | "web_fetch" => Some(RiskTier::Network),

        // ── 执行 / 委派 ──
        "run_command" | "run_commands" | "run_skill" | "delegate_task" => Some(RiskTier::Exec),

        _ => None,
    }
}

/// 工具 → 风险档；未知工具（`mcp__*`、Wasm 插件工具）按 [`RiskTier::Exec`] 兜底。
pub fn risk_tier(tool: &str) -> RiskTier {
    builtin_tier(tool).unwrap_or(RiskTier::Exec)
}

// ---------------------------------------------------------------------------
// 决策（纯函数）
// ---------------------------------------------------------------------------

/// 闸门决策
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// 直接放行
    Allow,
    /// 交给 [`Approver`] 询问
    Ask,
    /// 直接拒绝
    Deny,
    /// 闸门未启用（`legacy`）：走旧路径，不改变现有行为
    GateInactive,
}

/// 用户/审批器对一次询问的答复
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalDecision {
    /// 允许这一次
    AllowOnce,
    /// 本会话内该工具始终允许
    AllowAlways,
    /// 拒绝
    Deny,
}

/// 纯函数：按风险档 + 来源策略给出闸门决策。
///
/// - 只读档恒放行（不询问）
/// - 其余档按 `cfg.mode_for(origin)`：`legacy` → 闸门不生效；`auto` → 放行；
///   `deny` → 拒绝；`ask` → 询问
pub fn decide(tier: RiskTier, cfg: &crate::core::ApprovalConfig, origin: &str) -> Decision {
    if tier == RiskTier::ReadOnly {
        return Decision::Allow;
    }
    match cfg.mode_for(origin) {
        crate::core::ApprovalMode::Legacy => Decision::GateInactive,
        crate::core::ApprovalMode::Auto => Decision::Allow,
        crate::core::ApprovalMode::Deny => Decision::Deny,
        crate::core::ApprovalMode::Ask => Decision::Ask,
    }
}

// ---------------------------------------------------------------------------
// 审批请求
// ---------------------------------------------------------------------------

/// 给审批器的一次请求
#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    /// 工具名
    pub tool: String,
    /// 风险档
    pub tier: RiskTier,
    /// 给用户看的一行摘要（命令原文 / 文件路径 / URL；兜底为参数 JSON 截断）
    pub summary: String,
    /// 「本次会话始终允许」的记忆键
    ///
    /// 普通工具 = 工具名；`run_command` = 归一化后的完整命令（空白折叠），
    /// 即「完全相同的那条命令」才放行——按工具名放行等于一次 `a` 放掉所有命令。
    pub key: String,
}

/// 摘要最大字符数（弹窗内按显示宽度再截一次，这里保 240 让命令基本看得全）
pub const SUMMARY_MAX_CHARS: usize = 240;

/// 「始终允许」的按键：普通工具按工具名；run_command 按归一化命令文本；
/// run_commands 按**整批命令（+ cwd）的哈希**——否则一次「总是允许」会放行
/// 之后任意批次。
pub fn approval_key(tool: &str, args: &Value) -> String {
    if tool == "run_command" {
        let cmd = args.get("command").and_then(|v| v.as_str()).unwrap_or("");
        format!("run_command\u{1}{}", normalize_command(cmd))
    } else if tool == "run_commands" {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        normalize_batch(args).hash(&mut hasher);
        format!("run_commands\u{1}{:016x}", hasher.finish())
    } else {
        tool.to_string()
    }
}

/// 批量命令的归一化签名：每条形如 `cmd\u{2}timeout`，末尾附 cwd
fn normalize_batch(args: &Value) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(list) = args.get("commands").and_then(|v| v.as_array()) {
        for item in list {
            match item {
                Value::String(s) => parts.push(normalize_command(s)),
                Value::Object(obj) => {
                    let cmd = obj
                        .get("cmd")
                        .or_else(|| obj.get("command"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let t = obj.get("timeout").and_then(|v| v.as_u64()).unwrap_or(60);
                    parts.push(format!("{}\u{2}{t}", normalize_command(cmd)));
                }
                _ => parts.push("<invalid>".into()),
            }
        }
    }
    let cwd = args.get("cwd").and_then(|v| v.as_str()).unwrap_or("");
    format!("{}\u{3}{}", parts.join("\u{1}"), normalize_command(cwd))
}

/// 命令归一化：去首尾空白并折叠连续空白（同一命令不同排版视为同一条）
fn normalize_command(cmd: &str) -> String {
    cmd.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 从工具参数里提取给用户看的摘要（截 [`SUMMARY_MAX_CHARS`] 字符）
pub fn summarize_args(tool: &str, args: &Value) -> String {
    // run_command / write_file 等优先展示最能说明意图的字段
    // 批量命令：逐条列出（弹窗里能看到每一条），并标注总数/被截条数
    if tool == "run_commands"
        && let Some(list) = args.get("commands").and_then(|v| v.as_array())
    {
        let total = list.len();
        const BATCH_SUMMARY_MAX: usize = 900;
        let mut lines: Vec<String> = Vec::new();
        let mut used = 0usize;
        let mut shown = 0usize;
        for (i, item) in list.iter().enumerate() {
            let cmd = match item {
                Value::String(s) => s.clone(),
                Value::Object(obj) => obj
                    .get("cmd")
                    .or_else(|| obj.get("command"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                _ => "<无效条目>".to_string(),
            };
            let line = format!("{}. {}", i + 1, truncate_chars(cmd.trim(), 160));
            used += line.chars().count() + 1;
            if used > BATCH_SUMMARY_MAX && i > 0 {
                break;
            }
            lines.push(line);
            shown += 1;
        }
        let mut out = format!("共 {total} 条命令:\n{}", lines.join("\n"));
        if shown < total {
            out.push_str(&format!("\n…(仅显示前 {shown} 条，共 {total} 条)"));
        }
        return truncate_chars(&out, BATCH_SUMMARY_MAX);
    }

    let keys: &[&str] = if tool == "run_command" {
        &["command"]
    } else if tool.starts_with("write_") {
        &["path", "file_path", "file", "output_path"]
    } else if tool.starts_with("web_") {
        &["url", "query"]
    } else {
        &["path", "file_path", "url", "query", "topic", "name", "task", "prompt"]
    };
    for key in keys {
        if let Some(s) = args.get(*key).and_then(|v| v.as_str()) {
            return truncate_chars(s, SUMMARY_MAX_CHARS);
        }
    }
    truncate_chars(&args.to_string(), SUMMARY_MAX_CHARS)
}

/// 构造审批请求
pub fn build_request(tool: &str, tier: RiskTier, args: &Value) -> ApprovalRequest {
    ApprovalRequest {
        tool: tool.to_string(),
        tier,
        summary: summarize_args(tool, args),
        key: approval_key(tool, args),
    }
}

/// 按字符截断（避免切坏 UTF-8）
fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max).collect();
        out.push('…');
        out
    }
}

// ---------------------------------------------------------------------------
// Approver trait
// ---------------------------------------------------------------------------

/// 审批器：闸门决定 `Ask` 时由它完成一次询问
#[async_trait]
pub trait Approver: Send + Sync {
    async fn approve(&self, req: ApprovalRequest) -> ApprovalDecision;
}

// ---------------------------------------------------------------------------
// TuiApprover
// ---------------------------------------------------------------------------

/// TUI 审批器：经 `ApiEvent::ApprovalRequest` 弹窗询问，等 `oneshot` 回包。
///
/// - 内部用 `ask_lock` 串行化询问：并行批次同时来多个 `Ask` 时一次只弹一个
/// - `allowed` 记 `AllowAlways` 的工具（会话级、按工具名）
/// - `timeout_secs == 0` 表示不超时；超时 / 回包通道断开一律按拒绝
pub struct TuiApprover {
    event_tx: tokio::sync::mpsc::UnboundedSender<ApiEvent>,
    timeout_secs: u64,
    allowed: Mutex<HashSet<String>>,
    ask_lock: tokio::sync::Mutex<()>,
}

impl TuiApprover {
    pub fn new(
        event_tx: tokio::sync::mpsc::UnboundedSender<ApiEvent>,
        timeout_secs: u64,
    ) -> Self {
        Self {
            event_tx,
            timeout_secs,
            allowed: Mutex::new(HashSet::new()),
            ask_lock: tokio::sync::Mutex::new(()),
        }
    }

    fn is_allowed(&self, key: &str) -> bool {
        self.allowed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(key)
    }

    fn remember_allowed(&self, key: &str) {
        self.allowed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.to_string());
    }
}

#[async_trait]
impl Approver for TuiApprover {
    async fn approve(&self, req: ApprovalRequest) -> ApprovalDecision {
        if self.is_allowed(&req.key) {
            return ApprovalDecision::AllowOnce;
        }
        // 串行化：拿到锁后再查一次（等锁期间别的询问可能已记下 allow_always）
        //
        // L2 说明：`timeout_secs == 0`（配置为不超时）时这里会一直持有 `ask_lock`
        // 等用户按键——这是有意的：TUI 只有一个审批弹窗位，允许并发询问会让
        // pending_approval 互相覆盖。代价是并行批次里的后续 Ask 会排在这个询问后面；
        // 用户按任意键 / Ctrl+C / 关闭界面（回包通道断开）即释放。
        let _guard = self.ask_lock.lock().await;
        if self.is_allowed(&req.key) {
            return ApprovalDecision::AllowOnce;
        }

        let (respond, rx) = tokio::sync::oneshot::channel();
        let key = req.key.clone();
        if self
            .event_tx
            .send(ApiEvent::ApprovalRequest {
                tool: req.tool,
                tier: req.tier,
                summary: req.summary,
                respond,
            })
            .is_err()
        {
            // TUI 事件通道已断（界面已退出等）：按拒绝处理
            return ApprovalDecision::Deny;
        }

        let decision = if self.timeout_secs == 0 {
            match rx.await {
                Ok(d) => d,
                Err(_) => ApprovalDecision::Deny,
            }
        } else {
            match tokio::time::timeout(Duration::from_secs(self.timeout_secs), rx).await {
                Ok(Ok(d)) => d,
                // 超时 / 回包通道被丢弃（用户取消、弹窗被清）→ 拒绝
                _ => ApprovalDecision::Deny,
            }
        };

        if decision == ApprovalDecision::AllowAlways {
            self.remember_allowed(&key);
        }
        decision
    }
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{ApprovalConfig, ApprovalMode, Config};

    fn cfg(mode: ApprovalMode, origins: &[(&str, ApprovalMode)]) -> ApprovalConfig {
        let mut c = ApprovalConfig::default();
        c.mode = mode;
        for (k, v) in origins {
            c.origins.insert((*k).to_string(), *v);
        }
        c
    }

    #[test]
    fn test_readonly_always_allowed() {
        for mode in [
            ApprovalMode::Legacy,
            ApprovalMode::Ask,
            ApprovalMode::Auto,
            ApprovalMode::Deny,
        ] {
            let c = cfg(mode, &[]);
            assert_eq!(
                decide(RiskTier::ReadOnly, &c, "tui"),
                Decision::Allow,
                "只读档在 {mode:?} 下也恒放行"
            );
        }
    }

    #[test]
    fn test_decide_matrix() {
        // 非只读档 × 4 种 mode
        for tier in [RiskTier::Write, RiskTier::Exec, RiskTier::Network] {
            assert_eq!(
                decide(tier, &cfg(ApprovalMode::Legacy, &[]), "tui"),
                Decision::GateInactive
            );
            assert_eq!(
                decide(tier, &cfg(ApprovalMode::Auto, &[]), "tui"),
                Decision::Allow
            );
            assert_eq!(
                decide(tier, &cfg(ApprovalMode::Deny, &[]), "tui"),
                Decision::Deny
            );
            assert_eq!(
                decide(tier, &cfg(ApprovalMode::Ask, &[]), "tui"),
                Decision::Ask
            );
        }
    }

    #[test]
    fn test_mode_for_origin_override() {
        let c = cfg(
            ApprovalMode::Legacy,
            &[("tui", ApprovalMode::Ask), ("wechat", ApprovalMode::Deny)],
        );
        // 指定来源用覆盖值
        assert_eq!(decide(RiskTier::Exec, &c, "tui"), Decision::Ask);
        assert_eq!(decide(RiskTier::Exec, &c, "wechat"), Decision::Deny);
        // 未列出来源回落全局 mode=legacy
        assert_eq!(decide(RiskTier::Exec, &c, "qq"), Decision::GateInactive);
    }

    #[test]
    fn test_builtin_tier_explicit_for_every_builtin_tool() {
        let reg = crate::tools::builtin_registry(&Config::default());
        let names = reg.all_names();
        assert!(!names.is_empty());
        for name in &names {
            assert!(
                builtin_tier(name).is_some(),
                "内置工具 {name} 未在 builtin_tier 分级表中（会落入 Exec 兜底），请补分级"
            );
        }
    }

    #[test]
    fn test_unknown_tool_falls_back_to_exec() {
        assert_eq!(risk_tier("mcp__srv__do_thing"), RiskTier::Exec);
        assert_eq!(risk_tier("some_wasm_plugin_tool"), RiskTier::Exec);
        assert_eq!(risk_tier("run_command"), RiskTier::Exec);
        assert_eq!(risk_tier("read_file"), RiskTier::ReadOnly);
        assert_eq!(risk_tier("write_file"), RiskTier::Write);
        assert_eq!(risk_tier("web_fetch"), RiskTier::Network);
    }

    #[test]
    fn test_summarize_prefers_intent_fields() {
        let v = serde_json::json!({"command": "cargo test --all"});
        assert_eq!(summarize_args("run_command", &v), "cargo test --all");

        let v = serde_json::json!({"path": "src/main.rs", "content": "x".repeat(500)});
        assert_eq!(summarize_args("write_file", &v), "src/main.rs");

        // 超长截断（按字符，不切坏 UTF-8）；上限放宽到 240，长命令基本能看全
        let v = serde_json::json!({"command": "命".repeat(300)});
        let s = summarize_args("run_command", &v);
        assert_eq!(s.chars().count(), SUMMARY_MAX_CHARS + 1);
        assert!(s.ends_with('…'));
        // M2：120 < 长度 ≤ 240 的命令不再被截断（此前用户看不到完整命令）
        let long = "cargo run --release -- --flag-a --flag-b --flag-c";
        assert!(long.chars().count() > 40);
        let v = serde_json::json!({"command": format!("{long} {}", "x".repeat(180))});
        assert!(summarize_args("run_command", &v).chars().count() > 120);

        // 无已知字段 → 参数 JSON 兜底
        let v = serde_json::json!({"foo": "bar"});
        assert!(summarize_args("whatever", &v).contains("bar"));
    }

    #[tokio::test]
    async fn test_tui_approver_allow_once() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ApiEvent>();
        let approver = std::sync::Arc::new(TuiApprover::new(tx, 5));
        let a = approver.clone();
        let task = tokio::spawn(async move {
            a.approve(build_request("run_command", RiskTier::Exec, &serde_json::json!({"command": "ls"})))
                .await
        });
        // 收到审批请求事件并回包 AllowOnce
        let ev = rx.recv().await.expect("应收到审批事件");
        match ev {
            ApiEvent::ApprovalRequest { tool, respond, .. } => {
                assert_eq!(tool, "run_command");
                let _ = respond.send(ApprovalDecision::AllowOnce);
            }
            other => panic!("预期 ApprovalRequest，得到 {other:?}"),
        }
        assert_eq!(task.await.unwrap(), ApprovalDecision::AllowOnce);
    }

    #[tokio::test]
    async fn test_tui_approver_allow_always_remembers() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ApiEvent>();
        let approver = std::sync::Arc::new(TuiApprover::new(tx, 5));
        let req = || build_request("write_file", RiskTier::Write, &serde_json::json!({"path": "a.txt"}));
        let a = approver.clone();
        let t1 = tokio::spawn(async move { a.approve(req()).await });
        let ev = rx.recv().await.expect("应收到审批事件");
        if let ApiEvent::ApprovalRequest { respond, .. } = ev {
            let _ = respond.send(ApprovalDecision::AllowAlways);
        }
        assert_eq!(t1.await.unwrap(), ApprovalDecision::AllowAlways);

        // 第二次同工具：直接放行，不再发事件
        let d2 = approver
            .approve(req())
            .await;
        assert_eq!(d2, ApprovalDecision::AllowOnce);
        assert!(rx.try_recv().is_err(), "allow_always 后不应再发审批事件");
    }

    /// M2：run_command 的 allow_always 只记住「这一条命令」，不放行同一工具的其它命令
    #[tokio::test]
    async fn test_tui_approver_allow_always_run_command_is_per_command() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ApiEvent>();
        let approver = std::sync::Arc::new(TuiApprover::new(tx, 5));
        let req = |cmd: &str| {
            build_request(
                "run_command",
                RiskTier::Exec,
                &serde_json::json!({ "command": cmd }),
            )
        };

        // 第一次：允许（始终）`cargo test`
        let a = approver.clone();
        let t = tokio::spawn(async move { a.approve(req("cargo test")).await });
        if let ApiEvent::ApprovalRequest { respond, .. } = rx.recv().await.expect("应收到事件") {
            let _ = respond.send(ApprovalDecision::AllowAlways);
        }
        assert_eq!(t.await.unwrap(), ApprovalDecision::AllowAlways);

        // 同一条命令（空白排版不同）→ 直接放行，不再弹窗
        assert_eq!(
            approver.approve(req("cargo   test")).await,
            ApprovalDecision::AllowOnce
        );
        assert!(rx.try_recv().is_err(), "同一命令不应再询问");

        // 另一条命令 → 仍需询问（不能被按工具名一放全放）
        let a = approver.clone();
        let t = tokio::spawn(async move { a.approve(req("rm -rf target")).await });
        let ev = rx.recv().await.expect("不同命令应重新弹出审批");
        if let ApiEvent::ApprovalRequest { respond, .. } = ev {
            let _ = respond.send(ApprovalDecision::Deny);
        }
        assert_eq!(t.await.unwrap(), ApprovalDecision::Deny);
    }

    #[tokio::test]
    async fn test_tui_approver_timeout_denies() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ApiEvent>();
        let approver = TuiApprover::new(tx, 1);
        let approver = std::sync::Arc::new(approver);
        let a = approver.clone();
        let t = tokio::spawn(async move {
            a.approve(build_request("run_command", RiskTier::Exec, &serde_json::json!({"command": "ls"})))
                .await
        });
        // 收到事件但不回包 → 超时按拒绝
        let ev = rx.recv().await.expect("应收到审批事件");
        assert!(matches!(ev, ApiEvent::ApprovalRequest { .. }));
        assert_eq!(t.await.unwrap(), ApprovalDecision::Deny);
    }

    #[tokio::test]
    async fn test_tui_approver_closed_channel_denies() {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<ApiEvent>();
        drop(rx);
        let approver = TuiApprover::new(tx, 5);
        let d = approver
            .approve(ApprovalRequest {
                tool: "run_command".into(),
                tier: RiskTier::Exec,
                summary: "ls".into(),
                key: "run_command\u{1}ls".into(),
            })
            .await;
        assert_eq!(d, ApprovalDecision::Deny);
    }
}

#[cfg(test)]
mod s2_tests {
    use super::*;
    use serde_json::json;

    /// 6：批量的审批摘要逐条列出命令，而不是一段 240 字符的 JSON
    #[test]
    fn test_summarize_run_commands_lists_each_command() {
        let args = json!({
            "commands": ["cargo build", "cargo test", "git status"]
        });
        let summary = summarize_args("run_commands", &args);
        assert!(summary.contains("共 3 条命令"), "{summary}");
        assert!(summary.contains("1. cargo build"), "{summary}");
        assert!(summary.contains("2. cargo test"), "{summary}");
        assert!(summary.contains("3. git status"), "{summary}");
    }

    /// 6：批次 key 用整批哈希 —— 不同批次不同 key，空白差异视为同一批
    #[test]
    fn test_run_commands_approval_key_is_batch_hash() {
        let a = json!({"commands": ["ls", "pwd"]});
        let b = json!({"commands": ["ls", "rm -rf /tmp/x"]});
        let a_spaced = json!({"commands": ["ls  ", " pwd"]});
        let ka = approval_key("run_commands", &a);
        let kb = approval_key("run_commands", &b);
        let ka2 = approval_key("run_commands", &a_spaced);
        assert_ne!(ka, kb, "不同批次不应共用一个「总是允许」键");
        assert_eq!(ka, ka2, "空白差异应视为同一批");
        assert!(ka.starts_with("run_commands"), "{ka}");
    }
}

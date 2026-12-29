//! 命令执行工具：run_command / run_commands / get_current_time
//!
//! - `run_command`：一次性 spawn（孤儿管道 250ms 宽限 + 进程树收尾），可选常驻 shell
//! - `run_commands`：批量执行（默认并行 4），输出逐条截断
//! - 极简只读命令（pwd / echo / cat 单文件）走进程内快路径，语义与 shell 对齐

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

use crate::tools::{ParamDef, ParamType, Tool, ToolError, get_optional_string, get_string_arg};

use super::persistent_shell::{ShellFailure, run_persistent};
use super::registry_ext::GLOBAL_CONFIG;
use super::security::{check_command_hard, check_command_security, is_protected_path};
use super::workspace::{current_workspace, resolve_within_workspace};

// ---------------------------------------------------------------------------
// 通用：安全检查 / shell 构造 / 一次性执行
// ---------------------------------------------------------------------------

/// 与 dispatcher 的审批闸门口径一致：闸门生效（非 legacy）时只做硬检查
fn command_security_verdict(command: &str) -> Result<(), String> {
    let gate_active = crate::core::current_scope().is_some_and(|s| s.approval_gate_active);
    if gate_active {
        check_command_hard(command)
    } else {
        check_command_security(command)
    }
}

/// 构造 shell 命令（env / PATH / secrets / 代理 / cwd 全部配好，尚未 spawn）
///
/// `proxy_url` 为 `None` 时不注入代理环境变量（区别于「代理为空字符串」）。
fn build_shell_command(
    command: &str,
    proxy_url: Option<&str>,
    cwd: Option<&str>,
) -> tokio::process::Command {
    // Windows 用 cmd /c，其他用 sh -c
    #[cfg(target_os = "windows")]
    let shell = "cmd";
    #[cfg(not(target_os = "windows"))]
    let shell = "sh";

    #[cfg(target_os = "windows")]
    let flag = "/c";
    #[cfg(not(target_os = "windows"))]
    let flag = "-c";

    let mut cmd = tokio::process::Command::new(shell);
    cmd.arg(flag).arg(command);
    // AI 自装工具目录（home/bin）作为子进程 PATH 前缀；不改父进程/系统 PATH
    let tools_bin = crate::core::PathManager::detect().tools_bin_dir();
    if tools_bin.exists() {
        if let Some(existing) = std::env::var_os("PATH") {
            let mut paths = std::env::split_paths(&existing).collect::<Vec<_>>();
            paths.insert(0, tools_bin);
            cmd.env("PATH", std::env::join_paths(&paths).unwrap_or(existing));
        } else {
            cmd.env("PATH", tools_bin);
        }
    }
    // Secrets 注入：只注入用户经 `rhermes secret set` 显式存下的键
    // （名单见 <exe_dir>/secrets.keys）；provider API key 等其它 .env 键不进
    // 子进程环境，避免 `printenv` 导出全部密钥。值只出现在子进程环境里，
    // 不进对话上下文；.env 本身在受保护文件名单里。
    for (k, v) in crate::core::secrets::load_injectable_secrets(
        &crate::core::secrets::env_file_path(),
        &crate::core::secrets::keys_file_path(),
    ) {
        cmd.env(k, v);
    }
    // 重要：必须断开 stdin，否则子进程会抢走 TUI 的键盘输入
    cmd.stdin(std::process::Stdio::null());

    // 注入代理环境变量（如果配置了 command 代理）
    if let Some(proxy) = proxy_url {
        cmd.env("HTTP_PROXY", proxy);
        cmd.env("HTTPS_PROXY", proxy);
        cmd.env("ALL_PROXY", proxy);
        if let Some(cfg) = GLOBAL_CONFIG.get() {
            if !cfg.proxy.no_proxy.is_empty() {
                cmd.env("NO_PROXY", cfg.proxy.no_proxy.join(","));
            }
        }
    }

    // 工作目录：显式参数优先，否则落到当前会话工作区
    // （不再依赖进程 cwd —— 多会话并发时进程 cwd 是全局竞态）
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    cmd
}

/// 直接子进程退出后，等输出管道自然 EOF 的宽限时间。
///
/// 被执行的命令可能留下「孤儿管道」：后台孙进程继承了 stdout/stderr，直接子进程
/// （cmd.exe / sh）退出后管道仍不 EOF。旧实现用 `Command::output()` 会一直等，
/// 把一次 run_command 拖到超时（几十秒）。这里只等这么短，到期就杀进程树。
const ORPHAN_PIPE_GRACE: Duration = Duration::from_millis(250);

/// 杀掉整棵进程树（直接子进程 + 它留下的后台孙进程）
///
/// - Windows：`taskkill /PID <pid> /T /F`（tree kill，免新依赖）
/// - Unix：run_command 用 `process_group(0)` 让子进程自成进程组，负 pid 即整组 SIGKILL
async fn kill_process_tree(pid: u32) {
    if pid == 0 {
        return;
    }
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = tokio::process::Command::new("taskkill");
        c.args(["/PID", &pid.to_string(), "/T", "/F"]);
        c
    };
    #[cfg(not(target_os = "windows"))]
    let mut cmd = {
        let mut c = tokio::process::Command::new("kill");
        c.args(["-9", &format!("-{pid}")]);
        c
    };
    let _ = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await;
}

/// 后台把 pipe 读到共享缓冲：grace 到期时也能保留已经读到的输出
fn spawn_pipe_reader<R>(mut reader: R, buf: Arc<Mutex<Vec<u8>>>) -> tokio::task::JoinHandle<()>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut chunk = [0u8; 8192];
        loop {
            match reader.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if let Ok(mut guard) = buf.lock() {
                        guard.extend_from_slice(&chunk[..n]);
                    }
                }
            }
        }
    })
}

/// 一次性执行的结果
struct OneShotOutput {
    code: i32,
    ok: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    orphans_killed: bool,
}

/// 一次性 spawn 执行命令（孤儿管道 + 进程树收尾）
async fn run_one_shot(
    command: &str,
    proxy_url: Option<&str>,
    timeout_secs: u64,
    cwd: Option<&str>,
) -> Result<OneShotOutput, ToolError> {
    let mut cmd = build_shell_command(command, proxy_url, cwd);
    // 自己 spawn + 分别读 stdout/stderr：不再让 `Command::output()` 死等管道 EOF。
    // kill_on_drop 兜底（超时/取消时 Child 被 drop 也会发 kill）。
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        // 子进程自成进程组：kill(-pid) 能一次杀掉它和它留下的后台进程
        cmd.process_group(0);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| ToolError::ExecutionFailed(format!("命令执行失败: {e}")))?;
    let pid = child.id().unwrap_or(0);

    let stdout_buf = Arc::new(Mutex::new(Vec::new()));
    let stderr_buf = Arc::new(Mutex::new(Vec::new()));
    let mut out_reader = child
        .stdout
        .take()
        .map(|s| spawn_pipe_reader(s, Arc::clone(&stdout_buf)));
    let mut err_reader = child
        .stderr
        .take()
        .map(|s| spawn_pipe_reader(s, Arc::clone(&stderr_buf)));

    // 等直接子进程退出（总超时口径不变）
    let status = match tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait()).await {
        Ok(Ok(status)) => status,
        Ok(Err(e)) => {
            kill_process_tree(pid).await;
            return Err(ToolError::ExecutionFailed(format!("命令执行失败: {e}")));
        }
        Err(_) => {
            // 超时：杀整棵树（含孙进程），文案保持兼容
            kill_process_tree(pid).await;
            let _ = child.kill().await;
            return Err(ToolError::ExecutionFailed(format!(
                "命令超时（{timeout_secs}s），子进程已终止"
            )));
        }
    };

    // 直接子进程已退出，但管道可能仍被后台孙进程持有（孤儿管道）：
    // 只给 ORPHAN_PIPE_GRACE 让管道自然 EOF；到期就杀树并停止读。
    let mut orphans_killed = false;
    {
        let joined = tokio::time::timeout(ORPHAN_PIPE_GRACE, async {
            if let Some(handle) = out_reader.as_mut() {
                let _ = handle.await;
            }
            if let Some(handle) = err_reader.as_mut() {
                let _ = handle.await;
            }
        })
        .await;
        if joined.is_err() {
            if let Some(handle) = out_reader.take() {
                handle.abort();
            }
            if let Some(handle) = err_reader.take() {
                handle.abort();
            }
            kill_process_tree(pid).await;
            orphans_killed = true;
        }
    }

    let stdout = stdout_buf
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let stderr = stderr_buf
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();

    Ok(OneShotOutput {
        code: status.code().unwrap_or(-1),
        ok: status.success(),
        stdout,
        stderr,
        orphans_killed,
    })
}

/// 把执行结果渲染成模型可读文本（`[stdout]` / `[stderr]` / `[退出码: N]`）
fn render_output(
    stdout: &[u8],
    stderr: &[u8],
    code: i32,
    ok: bool,
    orphans_killed: bool,
) -> String {
    let mut result = String::new();
    let stdout = String::from_utf8_lossy(stdout);
    let stderr = String::from_utf8_lossy(stderr);
    if !stdout.is_empty() {
        result.push_str(&format!("[stdout]\n{stdout}"));
    }
    if !stderr.is_empty() {
        result.push_str(&format!("[stderr]\n{stderr}"));
    }
    if !ok {
        result.push_str(&format!("\n[退出码: {code}]"));
    }
    if orphans_killed {
        result.push_str("\n[残留子进程占用输出管道，已强制结束（输出可能不完整）]");
    }
    if result.is_empty() {
        result = "命令执行完毕（无输出）".into();
    }
    result
}

// ---------------------------------------------------------------------------
// 内置快路径（极简只读命令）
//
// 只有「无 shell 元字符 + 命令在极小白名单 + 参数形态简单」才走进程内实现；
// 其余一律回落真 shell，保证语义不变。受保护文件与工作区边界照旧校验。
// ---------------------------------------------------------------------------

static FAST_PATH_HITS: AtomicU64 = AtomicU64::new(0);

/// 内置快路径命中次数（测试/诊断用）
pub fn builtin_fast_path_hits() -> u64 {
    FAST_PATH_HITS.load(Ordering::Relaxed)
}

/// 命令里是否含 shell 元字符（含则绝不走快路径）
fn has_shell_metachar(command: &str) -> bool {
    command.chars().any(|c| {
        matches!(
            c,
            '|' | '&' | ';' | '<' | '>' | '(' | ')' | '{' | '}' | '$' | '`' | '%' | '*'
                | '?' | '!' | '^' | '"' | '\'' | '#' | '\n' | '\r' | '\t'
        )
    })
}

/// 尝试内置快路径；返回 `None` = 回落真 shell
fn try_builtin_fast_path(command: &str, cwd: Option<&str>) -> Option<Result<String, ToolError>> {
    if has_shell_metachar(command) {
        return None;
    }
    let trimmed = command.trim();
    let mut parts = trimmed.split_whitespace();
    let name = parts.next()?;
    let rest: Vec<&str> = parts.collect();

    let result = match name {
        // pwd：输出 shell 会用的工作目录
        "pwd" if rest.is_empty() => {
            let dir = cwd
                .map(std::path::PathBuf::from)
                .or_else(|| std::env::current_dir().ok())?;
            format!("{}\n", dir.display())
        }
        // echo：仅做空格连接（不解释转义，与最简用法一致）
        "echo" => format!("{}\n", rest.join(" ")),
        // cat：只接受单个文件参数；读不到 / 越界 / 受保护都回落或拒绝
        "cat" if rest.len() == 1 => {
            let raw = rest[0];
            let resolved = match resolve_within_workspace(raw) {
                Ok(p) => p,
                // 越界：回落 shell，让 shell 报它自己的错误（语义不变）
                Err(_) => return None,
            };
            let resolved_str = resolved.to_string_lossy().to_string();
            if is_protected_path(&resolved_str) {
                // 明确拒绝（shell 路径本身也会被读保护检查拦，这里保持同口径）
                return Some(Err(ToolError::ExecutionFailed(
                    "⛔ 安全策略: 不允许读取密钥文件".to_string(),
                )));
            }
            match std::fs::read_to_string(&resolved) {
                Ok(content) => content,
                // 读失败（不存在/目录/非 UTF-8）：回落 shell
                Err(_) => return None,
            }
        }
        _ => return None,
    };

    FAST_PATH_HITS.fetch_add(1, Ordering::Relaxed);
    tracing::debug!("run_command 内置快路径命中: {trimmed}");
    Some(Ok(result))
}

// ---------------------------------------------------------------------------
// run_command — 非并行安全（副作用）
// ---------------------------------------------------------------------------

/// 常驻 shell 的会话 key：会话身份（SessionScope: workspace + memory_scope）+ cwd。
///
/// - 同 key 复用同一个 shell → 会话内 `cd` / 环境变量保留；
/// - cwd 参数或会话身份变化 → 新 key → 新 shell，参数不会被静默丢弃、也不串会话。
fn persistent_shell_key(cwd: Option<&str>) -> String {
    let cwd = cwd.unwrap_or("");
    match crate::core::current_scope() {
        Some(scope) => format!("{}|{}|{}", scope.workspace, scope.memory_scope, cwd),
        None => format!("global||{cwd}"),
    }
}

pub struct RunCommand {
    proxy_url: Option<String>,
    /// 是否使用常驻 shell（`[agent] persistent_shell`）
    persistent: bool,
}

impl RunCommand {
    pub fn new(proxy_url: Option<String>) -> Self {
        Self {
            proxy_url,
            persistent: false,
        }
    }

    /// 开启常驻 shell（由注册表按配置传入）
    pub fn with_persistent(mut self, persistent: bool) -> Self {
        self.persistent = persistent;
        self
    }

    /// 常驻 shell 的构建器：cmd /V:ON /Q /D /K 或 sh
    fn persistent_command_builder(&self, cwd: Option<&str>) -> tokio::process::Command {
        #[cfg(target_os = "windows")]
        let mut cmd = {
            let mut c = tokio::process::Command::new("cmd");
            // /V:ON → 延迟展开 !ERRORLEVEL!；/Q 关命令回显；/D 跳过 AutoRun；/K 常驻
            c.args(["/V:ON", "/Q", "/D", "/K"]);
            // 提示符压成一个空格（空 PROMPT 会回落到默认 $P$G，仍会回显路径）
            c.env("PROMPT", "$S");
            c
        };
        #[cfg(not(target_os = "windows"))]
        let mut cmd = {
            let mut c = tokio::process::Command::new("sh");
            c.env("PS1", "");
            c
        };
        // 复用一次性路径的 PATH / secrets / 代理设置（不含 -c 参数）
        let base = build_shell_command("", self.proxy_url.as_deref(), cwd);
        // tokio Command 不提供通用克隆；逐项搬运环境变量与工作目录
        for (k, v) in base.as_std().get_envs() {
            match v {
                Some(v) => {
                    cmd.env(k, v);
                }
                None => {
                    cmd.env_remove(k);
                }
            }
        }
        if let Some(dir) = base.as_std().get_current_dir() {
            cmd.current_dir(dir);
        }
        cmd
    }
}

#[async_trait]
impl Tool for RunCommand {
    fn name(&self) -> String {
        "run_command".into()
    }
    fn description(&self) -> String {
        "在 shell 中执行命令".into()
    }
    fn parallel_safe(&self) -> bool {
        false
    }
    fn parameters(&self) -> Vec<ParamDef> {
        vec![
            ParamDef::required(
                "command",
                ParamType::String,
                "要执行的命令（Windows 用 cmd，其他用 sh）",
            ),
            ParamDef::optional("timeout", ParamType::Integer, "超时秒数（默认 60）"),
            ParamDef::optional("cwd", ParamType::String, "工作目录（默认当前目录）"),
        ]
    }
    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let command = get_string_arg(&args, "command")?;

        // 安全检查：危险模式 → 命令链/元字符 → 受保护文件 → 白名单。
        // Approval Gate 对当前会话生效时（非 legacy），白名单已由闸门先行裁决
        // （命中→放行、未命中→询问/拒绝），此处只做不可绕过的硬性检查，
        // 避免「用户点了允许却被旧白名单分支二次拦截」。
        if let Err(msg) = command_security_verdict(&command) {
            return Err(ToolError::ExecutionFailed(msg));
        }

        let timeout = args.get("timeout").and_then(|v| v.as_u64()).unwrap_or(60);
        let cwd = get_optional_string(&args, "cwd").or_else(current_workspace);

        // 3b：极简只读命令走进程内实现。
        // 常驻 shell 下禁用（`cd` 会改变 shell 的 cwd，pwd/cat 相对路径必须由 shell 解释）。
        if !self.persistent {
            if let Some(fast) = try_builtin_fast_path(&command, cwd.as_deref()) {
                return fast;
            }
        }

        // 3a：可选常驻 shell（默认关闭）。超时/损坏 → 会话丢弃并重建，本次报超时/错误。
        if self.persistent {
            let builder_cwd = cwd.clone();
            let shell_key = persistent_shell_key(cwd.as_deref());
            match run_persistent(
                || self.persistent_command_builder(builder_cwd.as_deref()),
                &shell_key,
                &command,
                Duration::from_secs(timeout),
            )
            .await
            {
                Ok(out) => {
                    return Ok(render_output(&out.output, &[], out.code, out.code == 0, false));
                }
                Err(ShellFailure::Timeout) => {
                    return Err(ToolError::ExecutionFailed(format!(
                        "命令超时（{timeout}s），子进程已终止"
                    )));
                }
                Err(ShellFailure::Io(e)) => {
                    // 常驻 shell 起不来：回落一次性路径（工具仍可用）
                    tracing::warn!("常驻 shell 不可用，回落一次性执行: {e}");
                }
            }
        }

        let out = run_one_shot(&command, self.proxy_url.as_deref(), timeout, cwd.as_deref()).await?;
        Ok(render_output(
            &out.stdout,
            &out.stderr,
            out.code,
            out.ok,
            out.orphans_killed,
        ))
    }
}

// ---------------------------------------------------------------------------
// run_commands — 批量执行（默认并行 4）
// ---------------------------------------------------------------------------

/// 每条命令输出保留的最大字符数（尾部截断，防止返回文本膨胀）
const BATCH_OUTPUT_TAIL_CHARS: usize = 1800;
/// 批量默认并发度
const BATCH_DEFAULT_CONCURRENCY: usize = 4;

pub struct RunCommands {
    proxy_url: Option<String>,
}

impl RunCommands {
    pub fn new(proxy_url: Option<String>) -> Self {
        Self { proxy_url }
    }
}

/// 尾部截断（按字符，避免切坏 UTF-8）
fn truncate_tail(s: &str, max: usize) -> (String, bool) {
    let total = s.chars().count();
    if total <= max {
        return (s.to_string(), false);
    }
    let tail: String = s.chars().skip(total - max).collect();
    (
        format!("…[已截断，仅保留末尾 {max} 字符；原始 {total} 字符]\n{tail}"),
        true,
    )
}

#[async_trait]
impl Tool for RunCommands {
    fn name(&self) -> String {
        "run_commands".into()
    }
    fn description(&self) -> String {
        "批量执行多条命令（默认并行 4 条，互不保证执行顺序与隔离；写操作请自行确保不冲突）。\
         每条命令独立过安全检查，输出保留末尾约 1800 字符。"
            .into()
    }
    fn parallel_safe(&self) -> bool {
        // 自身已并行；对其它工具按串行调度，避免并发叠加失控
        false
    }
    fn parameters(&self) -> Vec<ParamDef> {
        vec![
            ParamDef::required(
                "commands",
                ParamType::Array,
                "命令列表；元素可为字符串，或 {\"cmd\": \"...\", \"timeout\": 秒} 对象",
            ),
            ParamDef::optional(
                "parallel",
                ParamType::Boolean,
                "是否并行执行（默认 true；false 时按顺序串行）",
            ),
            ParamDef::optional(
                "timeout",
                ParamType::Integer,
                "每条命令的默认超时秒数（默认 60）",
            ),
        ]
    }
    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let list = args
            .get("commands")
            .and_then(|v| v.as_array())
            .ok_or_else(|| ToolError::InvalidParam("commands 必须是字符串数组".into()))?;
        if list.is_empty() {
            return Err(ToolError::InvalidParam("commands 不能为空".into()));
        }

        // 解析成 (命令, 超时)
        let mut jobs: Vec<(String, u64)> = Vec::with_capacity(list.len());
        for (i, item) in list.iter().enumerate() {
            let (command, timeout) = match item {
                Value::String(s) => (s.clone(), 60),
                Value::Object(obj) => {
                    let cmd = obj
                        .get("cmd")
                        .or_else(|| obj.get("command"))
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| {
                            ToolError::InvalidParam(format!(
                                "第 {i} 项缺少 cmd（或 command）字符串"
                            ))
                        })?;
                    let t = obj.get("timeout").and_then(|v| v.as_u64()).unwrap_or(60);
                    (cmd.to_string(), t)
                }
                _ => {
                    return Err(ToolError::InvalidParam(format!(
                        "第 {i} 项既不是字符串也不是对象"
                    )));
                }
            };
            if command.trim().is_empty() {
                return Err(ToolError::InvalidParam(format!("第 {i} 条命令为空")));
            }
            jobs.push((command, timeout));
        }

        // 统一做安全预检：任一条被拒 → 整批拒绝（避免半执行）
        for (i, (command, _)) in jobs.iter().enumerate() {
            if let Err(msg) = command_security_verdict(command) {
                return Err(ToolError::ExecutionFailed(format!(
                    "第 {i} 条命令被安全策略拒绝: {msg}"
                )));
            }
        }

        let parallel = args
            .get("parallel")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let default_timeout = args.get("timeout").and_then(|v| v.as_u64());
        let cwd = current_workspace();
        let start_all = std::time::Instant::now();

        // 单条执行 → (index, exit_code, duration_ms, output, truncated)
        async fn run_job(
            proxy_url: Option<String>,
            index: usize,
            command: String,
            timeout: u64,
            cwd: Option<String>,
        ) -> (usize, i64, u64, String, bool) {
            let started = std::time::Instant::now();
            let result =
                run_one_shot(&command, proxy_url.as_deref(), timeout, cwd.as_deref()).await;
            let duration_ms = started.elapsed().as_millis() as u64;
            match result {
                Ok(out) => {
                    let text = render_output(&out.stdout, &out.stderr, out.code, out.ok, out.orphans_killed);
                    let (truncated_text, truncated) = truncate_tail(&text, BATCH_OUTPUT_TAIL_CHARS);
                    (index, out.code as i64, duration_ms, truncated_text, truncated)
                }
                Err(e) => {
                    // 超时/启动失败：exit_code = -1，错误文本同样截断
                    let (text, truncated) = truncate_tail(&e.to_string(), BATCH_OUTPUT_TAIL_CHARS);
                    (index, -1, duration_ms, text, truncated)
                }
            }
        }

        let mut results: Vec<(usize, i64, u64, String, bool)> = Vec::with_capacity(jobs.len());
        if parallel {
            let semaphore = Arc::new(tokio::sync::Semaphore::new(BATCH_DEFAULT_CONCURRENCY));
            let mut join_set = tokio::task::JoinSet::new();
            for (index, (command, timeout_arg)) in jobs.into_iter().enumerate() {
                let timeout = default_timeout.unwrap_or(timeout_arg);
                let proxy = self.proxy_url.clone();
                let cwd = cwd.clone();
                let sem = Arc::clone(&semaphore);
                join_set.spawn(async move {
                    let _permit = sem.acquire().await.ok();
                    run_job(proxy, index, command, timeout, cwd).await
                });
            }
            while let Some(joined) = join_set.join_next().await {
                match joined {
                    Ok(item) => results.push(item),
                    Err(e) => results.push((usize::MAX, -1, 0, format!("任务 panic: {e}"), false)),
                }
            }
            results.sort_by_key(|r| r.0);
        } else {
            for (index, (command, timeout_arg)) in jobs.into_iter().enumerate() {
                let timeout = default_timeout.unwrap_or(timeout_arg);
                results.push(
                    run_job(self.proxy_url.clone(), index, command, timeout, cwd.clone()).await,
                );
            }
        }

        let total_ms = start_all.elapsed().as_millis() as u64;
        let items: Vec<Value> = results
            .iter()
            .map(|(index, code, duration_ms, output, truncated)| {
                serde_json::json!({
                    "index": index,
                    "exit_code": code,
                    "duration_ms": duration_ms,
                    "truncated": truncated,
                    "output": output,
                })
            })
            .collect();
        let payload = serde_json::json!({
            "parallel": parallel,
            "total_duration_ms": total_ms,
            "results": items,
        });
        serde_json::to_string_pretty(&payload)
            .map_err(|e| ToolError::ExecutionFailed(format!("结果序列化失败: {e}")))
    }
}

// ---------------------------------------------------------------------------
// get_current_time — 并行安全（纯计算）
// ---------------------------------------------------------------------------

/// 获取当前时间
pub struct GetCurrentTime;

#[async_trait]
impl Tool for GetCurrentTime {
    fn name(&self) -> String {
        "get_current_time".into()
    }
    fn description(&self) -> String {
        "获取当前日期和时间".into()
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    fn parameters(&self) -> Vec<ParamDef> {
        vec![]
    }
    async fn execute(&self, _args: Value) -> Result<String, ToolError> {
        let local = chrono::Local::now();
        let offset = local.offset();
        let utc_secs = offset.local_minus_utc();
        let sign = if utc_secs >= 0 { "+" } else { "-" };
        let abs = utc_secs.abs();
        let hours = abs / 3600;
        let minutes = (abs % 3600) / 60;
        let dt = local.format("%Y-%m-%d %H:%M:%S");
        Ok(format!("{dt} (UTC{sign}{hours:02}:{minutes:02})"))
    }
}

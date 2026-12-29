//! 命令执行工具：run_command / get_current_time

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

use crate::tools::{ParamDef, ParamType, Tool, ToolError, get_optional_string, get_string_arg};

use super::registry_ext::GLOBAL_CONFIG;
use super::security::{check_command_hard, check_command_security};
use super::workspace::current_workspace;

// ---------------------------------------------------------------------------
// run_command — 非并行安全（副作用）
// ---------------------------------------------------------------------------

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

pub struct RunCommand {
    proxy_url: Option<String>,
}

impl RunCommand {
    pub fn new(proxy_url: Option<String>) -> Self {
        Self { proxy_url }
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
        let gate_active = crate::core::current_scope().is_some_and(|s| s.approval_gate_active);
        let verdict = if gate_active {
            check_command_hard(&command)
        } else {
            check_command_security(&command)
        };
        if let Err(msg) = verdict {
            return Err(ToolError::ExecutionFailed(msg));
        }

        let timeout = args.get("timeout").and_then(|v| v.as_u64()).unwrap_or(60);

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
        cmd.arg(flag).arg(&command);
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
        if let Some(ref proxy) = self.proxy_url {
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
        let cwd = get_optional_string(&args, "cwd").or_else(current_workspace);
        if let Some(cwd) = cwd {
            cmd.current_dir(&cwd);
        }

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
        let status = match tokio::time::timeout(Duration::from_secs(timeout), child.wait()).await {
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
                    "命令超时（{timeout}s），子进程已终止"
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

        let stdout_bytes = stdout_buf
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let stderr_bytes = stderr_buf
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        let mut result = String::new();

        let stdout = String::from_utf8_lossy(&stdout_bytes);
        let stderr = String::from_utf8_lossy(&stderr_bytes);

        if !stdout.is_empty() {
            result.push_str(&format!("[stdout]\n{stdout}"));
        }
        if !stderr.is_empty() {
            result.push_str(&format!("[stderr]\n{stderr}"));
        }
        if !status.success() {
            result.push_str(&format!(
                "\n[退出码: {}]",
                status.code().unwrap_or(-1)
            ));
        }
        if orphans_killed {
            result.push_str("\n[残留子进程占用输出管道，已强制结束（输出可能不完整）]");
        }

        if result.is_empty() {
            result = "命令执行完毕（无输出）".into();
        }

        Ok(result)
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

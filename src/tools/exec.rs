//! 命令执行工具：run_command / get_current_time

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

        // 超时/取消时 `output()` 的 future 会被丢弃，其内部的 Child 随之 drop：
        // kill_on_drop 保证子进程收到 kill，不留仍持有密钥环境变量的孤儿进程
        // （与 hooks.rs 的进程外 churn 口径一致）。
        cmd.kill_on_drop(true);
        let output = tokio::time::timeout(Duration::from_secs(timeout), cmd.output())
            .await
            .map_err(|_| {
                ToolError::ExecutionFailed(format!("命令超时（{timeout}s），子进程已终止"))
            })?
            .map_err(|e| ToolError::ExecutionFailed(format!("命令执行失败: {e}")))?;

        let mut result = String::new();

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);

        if !stdout.is_empty() {
            result.push_str(&format!("[stdout]\n{stdout}"));
        }
        if !stderr.is_empty() {
            result.push_str(&format!("[stderr]\n{stderr}"));
        }
        if !output.status.success() {
            result.push_str(&format!(
                "\n[退出码: {}]",
                output.status.code().unwrap_or(-1)
            ));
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

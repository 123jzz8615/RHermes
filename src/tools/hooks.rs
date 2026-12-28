//! 生命周期钩子（Hooks）
//!
//! 在工具调用的关键节点执行用户配置的 shell 命令（`[hooks]` in config.toml）：
//!
//! - `pre_tool_use`：工具执行前触发。退出码非 0 → 拒绝本次调用（输出摘要回给模型）
//! - `post_tool_use`：工具执行后触发。只观测/记录，不影响工具结果
//!
//! 传入的环境变量：
//!
//! | 变量 | 含义 |
//! |---|---|
//! | `RHERMES_TOOL` | 工具名 |
//! | `RHERMES_TOOL_ARGS` | 参数 JSON 字符串 |
//! | `RHERMES_ORIGIN` | 来源通道（tui / telegram / …；未知为空） |
//! | `RHERMES_TOOL_OK` | （仅 post）`1` 成功 / `0` 失败 |
//! | `RHERMES_TOOL_OUTPUT` | （仅 post）工具输出前 2000 字符 |
//!
//! 钩子脚本通过系统 shell 执行：Windows 用 `cmd /C`，其他平台用 `sh -c`。
//! 空字符串 = 不启用（默认，零行为变化）。

use std::process::Stdio;
use std::time::Duration;

/// 钩子执行结果
#[derive(Debug, Clone)]
pub struct HookOutcome {
    /// 是否成功（退出码 0）
    pub ok: bool,
    /// 给用户/模型看的摘要（stderr + stdout，截断到 300 字符；失败且无输出时为退出码）
    pub detail: String,
}

/// 失败摘要的最大字符数（回给模型的拒绝文案里使用）
const DETAIL_MAX_CHARS: usize = 300;
/// post 钩子 `RHERMES_TOOL_OUTPUT` 的最大字符数
pub const OUTPUT_ENV_MAX_CHARS: usize = 2000;
/// pre/post 钩子 `RHERMES_TOOL_ARGS` 的最大字符数
///
/// Windows 环境块上限 32KB：`write_file` 的 content 动辄数十 KB，整段塞进环境变量会让
/// CreateProcess 直接失败（pre 失败会被当作「拒绝本次调用」）。限 4000 字符，余量充足。
pub const ARGS_ENV_MAX_CHARS: usize = 4000;

/// 环境变量值截断：超长时保留前缀并标注原始长度（避免静默丢信息）
pub fn env_value(value: &str, max: usize) -> String {
    let total = value.chars().count();
    if total <= max {
        return value.to_string();
    }
    let mut out: String = value.chars().take(max).collect();
    out.push_str(&format!("…[已截断: 原始 {total} 字符]"));
    out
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

/// 执行一条钩子 shell 命令。
///
/// - `timeout_secs == 0` 表示不超时；超时按失败处理（`ok = false`）
/// - 命令启动失败（shell 不存在等）也按失败处理
pub async fn run_hook(script: &str, envs: &[(&str, String)], timeout_secs: u64) -> HookOutcome {
    #[cfg(windows)]
    let mut cmd = {
        let mut c = tokio::process::Command::new("cmd");
        c.arg("/C").arg(script);
        c
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let mut c = tokio::process::Command::new("sh");
        c.arg("-c").arg(script);
        c
    };

    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let fut = cmd.output();
    let output = if timeout_secs == 0 {
        match fut.await {
            Ok(o) => o,
            Err(e) => {
                return HookOutcome {
                    ok: false,
                    detail: format!("hook 启动失败: {e}"),
                };
            }
        }
    } else {
        match tokio::time::timeout(Duration::from_secs(timeout_secs), fut).await {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => {
                return HookOutcome {
                    ok: false,
                    detail: format!("hook 启动失败: {e}"),
                };
            }
            Err(_) => {
                return HookOutcome {
                    ok: false,
                    detail: format!("hook 超时（{timeout_secs}s）"),
                };
            }
        }
    };

    let ok = output.status.success();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let mut detail = String::new();
    if !stderr.is_empty() {
        detail.push_str(&stderr);
    }
    if !stdout.is_empty() {
        if !detail.is_empty() {
            detail.push('\n');
        }
        detail.push_str(&stdout);
    }
    if detail.is_empty() && !ok {
        detail = format!(
            "exit code {}",
            output.status.code().map(|c| c.to_string()).unwrap_or_else(|| "?".into())
        );
    }
    HookOutcome {
        ok,
        detail: truncate_chars(&detail, DETAIL_MAX_CHARS),
    }
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_run_hook_success_echo() {
        let out = run_hook("echo hello-hook", &[], 5).await;
        assert!(out.ok, "echo 应成功: {out:?}");
        assert!(out.detail.contains("hello-hook"), "输出应进 detail: {}", out.detail);
    }

    #[tokio::test]
    async fn test_run_hook_nonzero_exit_fails() {
        let out = run_hook("exit 3", &[], 5).await;
        assert!(!out.ok, "非 0 退出应失败");
        assert!(out.detail.contains("3"), "应带退出码: {}", out.detail);
    }

    #[tokio::test]
    async fn test_run_hook_env_injected() {
        #[cfg(windows)]
        let script = "echo %RHERMES_TOOL%";
        #[cfg(not(windows))]
        let script = "echo $RHERMES_TOOL";
        let envs = vec![("RHERMES_TOOL", "run_command".to_string())];
        let out = run_hook(script, &envs, 5).await;
        assert!(out.ok);
        assert!(out.detail.contains("run_command"), "环境变量应传入: {}", out.detail);
    }

    #[test]
    fn test_truncate_chars() {
        let s = "命".repeat(400);
        let t = truncate_chars(&s, 300);
        assert_eq!(t.chars().count(), 301);
        assert!(t.ends_with('…'));
    }

    /// M3：超长参数/输出进环境变量前必须截断（Windows 环境块 32KB 上限）
    #[test]
    fn test_env_value_truncates_and_marks() {
        let short = "x".repeat(100);
        assert_eq!(env_value(&short, 4000), short, "未超限应原样返回");

        // 50KB 的 JSON（write_file 大 content 的量级）
        let huge = format!("{{\"content\":\"{}\"}}", "a".repeat(50_000));
        let v = env_value(&huge, ARGS_ENV_MAX_CHARS);
        assert!(v.chars().count() < 4100, "截断后应远小于 32KB 环境块上限");
        assert!(v.starts_with("{\"content\":\"aaaa"), "应保留前缀");
        assert!(v.contains("已截断"), "应带截断标记: {}", &v[v.len() - 40..]);

        // 输出变量同理
        let out = "行".repeat(9000);
        let v = env_value(&out, OUTPUT_ENV_MAX_CHARS);
        assert!(v.chars().count() <= OUTPUT_ENV_MAX_CHARS + 20);
        assert!(v.contains("已截断"));
    }

    /// 超长 RHERMES_TOOL_ARGS 仍能成功启动钩子（真跑一次，验证不撞环境块）
    #[tokio::test]
    async fn test_run_hook_with_truncated_huge_args() {
        #[cfg(windows)]
        let script = "echo ok";
        #[cfg(not(windows))]
        let script = "echo ok";
        let args = format!("{{\"content\":\"{}\"}}", "a".repeat(50_000));
        let envs = vec![(
            "RHERMES_TOOL_ARGS",
            env_value(&args, ARGS_ENV_MAX_CHARS),
        )];
        let out = run_hook(script, &envs, 5).await;
        assert!(out.ok, "截断后的环境变量不应让钩子启动失败: {out:?}");
    }
}

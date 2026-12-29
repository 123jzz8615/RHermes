//! 可选常驻 shell（`[agent] persistent_shell = true`）
//!
//! 默认关闭：`run_command` 走一次性的 spawn（孤儿管道 + 进程树收尾）。
//! 开启后进程内保留一个 shell（Windows `cmd.exe /V:ON /Q /D /K`，Unix `sh`），
//! 连续命令共享工作目录/环境变量，省掉每次启动 shell 的开销。
//!
//! 每条命令用唯一 sentinel 收尾取退出码：
//! - Windows：`echo __RHERMES_END__!ERRORLEVEL!`（`/V:ON` 延迟展开，取的是上一条命令的码）
//! - Unix：`echo __RHERMES_END__$?`
//!
//! 语义取舍：
//! - stderr 用 `2>&1` 合并进 stdout（保持输出顺序，简化 sentinel 识别）；
//! - 超时 → 杀整棵 shell 进程树并丢弃会话（下次调用重建）；
//! - shell 意外退出 / 输出解析失败 → 同样丢弃会话，本次返回错误；
//! - **按 key 分会话**：key = 会话身份（SessionScope 的 workspace + memory_scope）
//!   + cwd。同 key 复用同一个 shell（`cd` / 环境变量在会话内保留）；cwd 或会话身份
//!   变了就用新 shell —— 参数不会被静默丢弃，也不会串到别的会话；
//! - 全局一把异步 mutex 串行化（同一时刻只有一个 shell 在跑命令）。

use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Mutex as AsyncMutex;

/// 结束标记前缀
pub const SENTINEL: &str = "__RHERMES_END__";

/// 一次命令的结果
pub struct ShellOutput {
    /// 退出码（解析失败按 -1）
    pub code: i32,
    /// stdout + stderr 合并后的原始字节
    pub output: Vec<u8>,
}

/// 常驻 shell 的失败类型
#[derive(Debug)]
pub enum ShellFailure {
    /// 命令在 timeout 内没有结束（shell 已被杀掉，下次调用重建）
    Timeout,
    /// shell 启动/读写/解析失败（会话已丢弃）
    Io(String),
}

struct ShellSession {
    child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
    stdout: BufReader<tokio::process::ChildStdout>,
}

impl ShellSession {
    fn spawn(mut cmd: tokio::process::Command) -> Result<Self, String> {
        cmd.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        #[cfg(unix)]
        {
            // 自成进程组：超时时能整组杀掉
            cmd.process_group(0);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("常驻 shell 启动失败: {e}"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "常驻 shell 无 stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "常驻 shell 无 stdout".to_string())?;
        Ok(Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
        })
    }

    fn pid(&self) -> u32 {
        self.child.id().unwrap_or(0)
    }

    /// 执行一条命令：写入「命令 + 换行 + sentinel」后读到 sentinel 行为止
    async fn run(&mut self, command: &str, timeout: Duration) -> Result<ShellOutput, ShellFailure> {
        let run = async {
            // 2>&1 合并 stderr（顺序保留）；先补一个空行，避免上一条没换行时
            // sentinel 粘在输出行尾
            #[cfg(target_os = "windows")]
            let script = format!("{command} 2>&1\r\necho.\r\necho {SENTINEL}!ERRORLEVEL!\r\n");
            #[cfg(not(target_os = "windows"))]
            let script = format!("{command} 2>&1\necho\necho {SENTINEL}$?\n");

            self.stdin
                .write_all(script.as_bytes())
                .await
                .map_err(|e| ShellFailure::Io(format!("写入 shell 失败: {e}")))?;
            self.stdin
                .flush()
                .await
                .map_err(|e| ShellFailure::Io(format!("写入 shell 失败: {e}")))?;

            let mut output = Vec::new();
            let mut line = Vec::new();
            loop {
                line.clear();
                let n = self
                    .stdout
                    .read_until(b'\n', &mut line)
                    .await
                    .map_err(|e| ShellFailure::Io(format!("读取 shell 输出失败: {e}")))?;
                if n == 0 {
                    return Err(ShellFailure::Io("常驻 shell 已退出".into()));
                }
                // 去掉行尾 CR/LF 后判断是否 sentinel
                let mut end = line.len();
                while end > 0 && (line[end - 1] == b'\r' || line[end - 1] == b'\n') {
                    end -= 1;
                }
                let trimmed = &line[..end];
                if let Some(pos) = find_sentinel(trimmed) {
                    let code = std::str::from_utf8(&trimmed[pos + SENTINEL.len()..])
                        .ok()
                        .and_then(|s| s.trim().parse::<i32>().ok())
                        .unwrap_or(-1);
                    return Ok(ShellOutput { code, output });
                }
                output.extend_from_slice(&line);
            }
        };

        match tokio::time::timeout(timeout, run).await {
            Ok(Ok(out)) => Ok(out),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(ShellFailure::Timeout),
        }
    }
}

/// 在行内找 sentinel（兼容前面残留内容）
fn find_sentinel(line: &[u8]) -> Option<usize> {
    line.windows(SENTINEL.len())
        .position(|w| w == SENTINEL.as_bytes())
}

/// 常驻 shell 上限：不同会话/cwd 各一个，超过则淘汰最久未用的空闲会话
/// （同一时刻只有一把锁在跑命令，其余都空闲）
const MAX_SESSIONS: usize = 8;

/// 每个 key 一个常驻 shell；key 见模块注释
static SHELLS: LazyLock<AsyncMutex<HashMap<String, ShellSession>>> =
    LazyLock::new(|| AsyncMutex::new(HashMap::new()));

/// 杀掉一个 shell 的整棵进程树
async fn kill_tree(pid: u32) {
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

/// 在常驻 shell 里执行命令（全局串行）。
///
/// `build` 只在（重）建 shell 时调用，调用方在里面配好 cwd / PATH / secrets / 代理等。
/// 超时或会话损坏时会杀掉/丢弃 shell，下一次调用自动重建。
pub async fn run_persistent<F>(
    build: F,
    key: &str,
    command: &str,
    timeout: Duration,
) -> Result<ShellOutput, ShellFailure>
where
    F: Fn() -> tokio::process::Command,
{
    let mut guard = SHELLS.lock().await;
    if !guard.contains_key(key) {
        if guard.len() >= MAX_SESSIONS {
            // HashMap 无序，淘汰任意一个空闲会话即可；drop 触发 kill_on_drop
            if let Some(old) = guard.keys().next().cloned() {
                guard.remove(&old);
            }
        }
        let session = ShellSession::spawn(build()).map_err(ShellFailure::Io)?;
        guard.insert(key.to_string(), session);
    }
    let session = guard.get_mut(key).expect("刚插入");
    let pid = session.pid();
    match session.run(command, timeout).await {
        Ok(out) => Ok(out),
        Err(ShellFailure::Timeout) => {
            // 超时：杀树并丢弃该 key 的会话（drop 触发 kill_on_drop 兜底）
            kill_tree(pid).await;
            guard.remove(key);
            Err(ShellFailure::Timeout)
        }
        Err(e) => {
            // shell 已坏：丢弃该 key，下次重建
            guard.remove(key);
            Err(e)
        }
    }
}

/// 丢弃当前常驻 shell（测试/配置热切换用）
#[allow(dead_code)] // 仅测试/诊断使用（模块私有，生产路径不调用）
pub async fn reset_persistent_shell() {
    let mut guard = SHELLS.lock().await;
    guard.clear();
}

/// 当前常驻 shell 数量（测试/诊断用）
#[allow(dead_code)]
pub async fn persistent_shell_count() -> usize {
    SHELLS.lock().await.len()
}

/// 常驻 shell 是否已就绪（测试/诊断用）
#[allow(dead_code)] // 仅测试/诊断使用
pub async fn persistent_shell_alive() -> bool {
    let mut guard = SHELLS.lock().await;
    guard
        .values_mut()
        .any(|session| matches!(session.child.try_wait(), Ok(None)))
}

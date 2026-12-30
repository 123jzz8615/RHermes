//! 命令安全与受保护路径检查（命令黑名单/白名单、受保护文件判定）

use std::path::Path;
use std::path::PathBuf;

use super::registry_ext::GLOBAL_CONFIG;
use super::workspace::path_within;

// ---------------------------------------------------------------------------
// 安全常量与检查函数
// ---------------------------------------------------------------------------

/// 危险命令模式 — 大小写不敏感匹配
/// 危险命令模式 — 大小写不敏感匹配（增强型黑名单 v2）
const DANGEROUS_PATTERNS: &[&str] = &[
    // ---- 删除与格式化 ----
    "rm -rf",
    "rm -r /",
    "rm -rf /",
    "rm -rf ~",
    "del /s /q c:",
    "del /s /q d:",
    "del /s /q e:",
    "del /s /q f:",
    "del /s /q a:",
    "del /s /q b:",
    "rmdir /s /q",
    "format ",
    "mkfs.",
    "dd if=",
    "shutdown",
    "reboot",
    "halt",
    "poweroff",
    "net user",
    "net localgroup",
    "passwd",
    "chmod -r 777 /",
    "chown -r",
    "attrib +h",
    "icacls /grant",
    "curl | sh",
    "curl | bash",
    "wget | sh",
    "wget | bash",
    "powershell -enc",
    "powershell -encodedcommand",
    "pwsh -enc",
    "taskkill /f",
    "kill -9 1",
    "reg delete",
    "reg add",
    "sc delete",
    "net stop",
    "crontab -r",
    "cipher /w",
    "wbadmin",
    "diskpart",
    "bcdedit",
    "vssadmin",
    "mklink",
    "> /etc/passwd",
    "> /etc/shadow",
    "> /dev/",
];

/// 命令链危险子命令模式 — 在管道/分号/链式操作中检测
const DANGEROUS_CHAIN_PATTERNS: &[&str] = &[
    "rm -rf",
    "rm -r ",
    "del /s /q",
    "rmdir /s /q",
    "shutdown",
    "reboot",
    "halt",
    "poweroff",
    "net user",
    "net localgroup",
    "passwd",
    "chmod 777",
    "chown -r",
    "format ",
    "mkfs.",
    "dd if=",
    "powershell -enc",
    "powershell -encodedcommand",
    "pwsh -enc",
    "reg delete",
    "reg add",
    "taskkill /f",
    "kill -9",
    "cipher /w",
    "diskpart",
    "bcdedit",
    "vssadmin",
];

/// 按命令分隔符切分成子命令
///
/// 覆盖 `&` / `&&` / `||` / `|` / `;` 与换行；每段去掉首尾空白和成对引号。
fn split_subcommands(cmd: &str) -> Vec<String> {
    cmd.split(['\n', '\r', ';', '|', '&'])
        .map(|s| s.trim().trim_matches('"').trim_matches('\'').trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

/// 单个子命令的匹配形式：小写 + 空格归一化
fn normalize_segment(segment: &str) -> String {
    normalize_spaces(&segment.to_lowercase())
}

/// 检查命令是否匹配危险模式
///
/// 先按分隔符切成子命令，再对每段做空格归一化匹配，避免
/// 「前缀看起来无害、后半段是危险命令」的写法漏判。
pub(crate) fn is_dangerous_command(cmd: &str) -> Option<&'static str> {
    for segment in split_subcommands(cmd) {
        let lower = normalize_segment(&segment);
        for pattern in DANGEROUS_PATTERNS {
            if lower.contains(&pattern.to_lowercase()) {
                return Some(pattern);
            }
        }
    }
    None
}

/// 检查子命令是否匹配命令链危险模式（同样切分 + 空格归一化）
fn is_dangerous_command_chain(cmd: &str) -> Option<&'static str> {
    for segment in split_subcommands(cmd) {
        let lower = normalize_segment(&segment);
        for pattern in DANGEROUS_CHAIN_PATTERNS {
            if lower.contains(&pattern.to_lowercase()) {
                return Some(pattern);
            }
        }
    }
    None
}

/// 白名单精确匹配：取首个词的命令名（去掉路径与扩展名）与白名单逐项比较
///
/// 不使用前缀匹配 —— 否则白名单里的 `git` 会连带放行 `gitx` 等无关命令。
pub(crate) fn command_allowed_by_whitelist(command: &str, allowed: &[String]) -> bool {
    let first_word = command.split_whitespace().next().unwrap_or("");
    let name = std::path::Path::new(first_word)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(first_word);
    allowed
        .iter()
        .any(|prefix| name == prefix.as_str() || first_word == prefix.as_str())
}

/// 展开 token 里的 `~` / `$VAR` / `${VAR}` / `%VAR%`（只展开**已存在**的环境变量）
///
/// 返回 `None` = 含无法展开的变量（未知变量 / 空的 `%` 对）——此时沿用旧行为跳过该 token。
/// `~` 只在 token 开头展开（HOME 优先，其次 USERPROFILE）。
pub(crate) fn expand_command_token(token: &str) -> Option<String> {
    let mut out = String::with_capacity(token.len());
    let mut chars = token.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '~' if out.is_empty() => {
                let home = std::env::var("HOME")
                    .or_else(|_| std::env::var("USERPROFILE"))
                    .ok()?;
                out.push_str(&home);
            }
            '%' => {
                let mut name = String::new();
                let mut closed = false;
                for c2 in chars.by_ref() {
                    if c2 == '%' {
                        closed = true;
                        break;
                    }
                    name.push(c2);
                }
                if !closed || name.is_empty() {
                    return None;
                }
                out.push_str(&std::env::var(&name).ok()?);
            }
            '$' => {
                let mut name = String::new();
                if matches!(chars.peek(), Some('{')) {
                    chars.next();
                    let mut closed = false;
                    for c2 in chars.by_ref() {
                        if c2 == '}' {
                            closed = true;
                            break;
                        }
                        name.push(c2);
                    }
                    if !closed {
                        return None;
                    }
                } else {
                    while let Some(&c2) = chars.peek() {
                        if c2.is_ascii_alphanumeric() || c2 == '_' {
                            name.push(c2);
                            chars.next();
                        } else {
                            break;
                        }
                    }
                }
                if name.is_empty() {
                    return None;
                }
                out.push_str(&std::env::var(&name).ok()?);
            }
            other => out.push(other),
        }
    }
    Some(out)
}

/// 检测命令是否引用了实际存在的受保护文件（配置/密钥）
///
/// 过滤与判定：
/// 1. token 必须是**路径形式**（含 `/` 或 `\`）—— `echo .env` 这类纯字面量不算；
/// 2. 含通配符（`*`、`?`、`[`、`]`）或 `=` 的 token 跳过；
/// 3. `~` / `$VAR` / `${VAR}` / `%VAR%` 先展开再判（M8：此前含这些字符的 token
///    直接跳过，导致 `cat $HOME/.env`、`cat %USERPROFILE%\\.env` 绕过检查）；
/// 4. 归一化后必须**确实存在**，才判定为读取密钥文件。
pub(crate) fn command_reads_protected_file(command: &str) -> Option<String> {
    let bases: Vec<std::path::PathBuf> = {
        let mut v = Vec::new();
        if let Ok(dir) = std::env::current_dir() {
            v.push(dir);
        }
        let pm = crate::core::PathManager::detect();
        v.push(pm.exe_dir().to_path_buf());
        v.push(pm.data_root().to_path_buf());
        v
    };

    for token in command.split(|c: char| {
        c.is_whitespace() || matches!(c, '\'' | '"' | '|' | '&' | ';' | '<' | '>' | '(' | ')')
    }) {
        let raw = token.trim();
        if raw.is_empty() || raw.contains(['*', '?', '[', ']', '=']) {
            continue;
        }
        // M8：变量/家目录写法先展开；展开失败（未知变量）沿用旧行为跳过
        let expanded = if raw.contains(['$', '%']) || raw.starts_with('~') {
            match expand_command_token(raw) {
                Some(t) => t,
                None => continue,
            }
        } else {
            raw.to_string()
        };
        let token = expanded.as_str();
        if !token.contains('/') && !token.contains('\\') {
            continue;
        }
        if !is_protected_path(token) {
            continue;
        }
        let path = std::path::Path::new(token);
        if path.is_absolute() {
            if path.is_file() {
                return Some(raw.to_string());
            }
            continue;
        }
        if bases.iter().any(|base| base.join(path).is_file()) {
            return Some(raw.to_string());
        }
    }
    None
}

/// run_command 硬性安全检查（不可被审批绕过）
///
/// 顺序：危险模式 → 命令链/Shell 元字符 → 受保护文件引用。
/// Approval Gate 生效时（`SessionScope::approval_gate_active`），白名单由闸门先行裁决，
/// 这里只剩这一部分；未启用闸门（legacy）时见 [`check_command_security`]。
pub(crate) fn check_command_hard(command: &str) -> Result<(), String> {
    if let Some(pattern) = is_dangerous_command(command) {
        tracing::warn!("⛔ 拦截危险命令: 匹配 '{pattern}' → {command}");
        return Err(format!(
            "⛔ 安全策略: 命令被拦截（匹配危险模式 '{pattern}'）。如确需执行请联系管理员。"
        ));
    }
    if let Some(pattern) = is_shell_meta_dangerous(command) {
        tracing::warn!("⛔ 拦截命令链危险: 匹配 '{}': {command}", pattern);
        return Err(format!(
            "⛔ 安全策略: 命令被拦截（检测到命令链/Shell元字符危险嵌套 '{}'）。如确需执行请联系管理员。",
            pattern
        ));
    }
    if let Some(hit) = command_reads_protected_file(command) {
        tracing::warn!("⛔ 拦截受保护文件访问: {hit} → {command}");
        return Err("⛔ 安全策略: 不允许读取密钥文件".to_string());
    }
    Ok(())
}

/// run_command 统一安全检查（内置工具与 ACP 终端代理共用）
///
/// 顺序：危险模式 → 命令链/Shell 元字符 → 受保护文件引用 → 白名单。
/// 返回 `Err(拦截文案)` 时调用方必须拒绝执行，文案直接回给模型。
pub(crate) fn check_command_security(command: &str) -> Result<(), String> {
    check_command_hard(command)?;
    if let Some(cfg) = GLOBAL_CONFIG.get() {
        if !cfg.agent.command_allowed_prefixes.is_empty()
            && !command_allowed_by_whitelist(command, &cfg.agent.command_allowed_prefixes)
        {
            tracing::warn!(
                "⛔ 命令不在白名单中: {command} (允许: {:?})",
                cfg.agent.command_allowed_prefixes
            );
            if cfg.agent.command_require_confirm {
                return Err(format!(
                    "⛔ 命令「{command}」不在允许列表中，如需执行请联系管理员添加白名单"
                ));
            }
            tracing::warn!("⚠ 命令不在白名单但已放行（command_require_confirm=false）");
        }
    }
    Ok(())
}

/// 空格归一化：连续的空白字符（空格/tab）折叠为单个空格
fn normalize_spaces(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    let mut prev_was_space = false;
    for ch in s.chars() {
        if ch == ' ' || ch == '\t' {
            if !prev_was_space {
                result.push(' ');
                prev_was_space = true;
            }
        } else {
            result.push(ch);
            prev_was_space = false;
        }
    }
    result
}

/// 提取 $(...) 子 Shell 中的命令内容（简单实现，不处理嵌套）
fn extract_subshell_content(cmd: &str) -> Option<String> {
    if let Some(start) = cmd.find("$(") {
        let rest = &cmd[start + 2..];
        if let Some(end) = rest.find(')') {
            return Some(rest[..end].to_string());
        }
    }
    None
}

/// 检测命令链 / Shell 元字符中的危险嵌套
///
/// 防止通过管道、分号、&&、||、命令替换等方式绕过黑名单。
/// 例: `echo hello && rm -rf /` 或 `powershell -enc base64payload`
/// 不会误杀正常命令如 `echo hello && echo world`。
fn is_shell_meta_dangerous(cmd: &str) -> Option<&'static str> {
    let lower = cmd.to_lowercase();

    // 1. 检测命令替换: $(...) —— 提取子命令并递归检查
    if lower.contains("$(") {
        if let Some(content) = extract_subshell_content(cmd) {
            if let Some(pattern) = is_dangerous_command(&content) {
                return Some(pattern);
            }
            if let Some(pattern) = is_dangerous_command_chain(&content) {
                return Some(pattern);
            }
        }
    }

    // 2. 检测反引号命令替换（简单但有效的启发式）
    if lower.contains('`') {
        return Some("反引号命令替换");
    }

    // 3. 检测管道 (|) 后的危险子命令
    if let Some(after_pipe) = lower.split('|').nth(1) {
        let trimmed = after_pipe.trim_start();
        if let Some(pattern) = is_dangerous_command_chain(trimmed) {
            return Some(pattern);
        }
    }

    // 4. 检测分号 (;) 分割后的危险子命令
    for part in lower.split(';') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(pattern) = is_dangerous_command_chain(trimmed) {
            return Some(pattern);
        }
    }

    // 5. 检测 && 后的危险子命令
    for part in lower.split("&&") {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(pattern) = is_dangerous_command_chain(trimmed) {
            return Some(pattern);
        }
    }

    // 6. 检测 || 后的危险子命令
    for part in lower.split("||") {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(pattern) = is_dangerous_command_chain(trimmed) {
            return Some(pattern);
        }
    }

    // 7. 检测 cmd /c、bash -c、sh -c 包装的危险命令
    for wrapper in &["cmd /c ", "cmd /c\t", "bash -c ", "sh -c "] {
        if lower.contains(wrapper) {
            let idx = lower.find(wrapper).unwrap();
            let sub_cmd = &lower[idx + wrapper.len()..];
            let sub_cmd = sub_cmd.trim_start_matches('"').trim_start_matches('\'');
            if let Some(pattern) = is_dangerous_command(sub_cmd) {
                return Some(pattern);
            }
            if let Some(pattern) = is_dangerous_command_chain(sub_cmd) {
                return Some(pattern);
            }
        }
    }

    // 8. 检测 base64 解码管道执行
    if lower.contains("base64") && (lower.contains(" | bash") || lower.contains(" | sh")) {
        return Some("base64管道执行");
    }

    None
}

/// 受保护文件 — Agent 不可覆盖
const PROTECTED_FILES: &[&str] = &[
    "config.toml",
    ".env",
    "config.yaml",
    "config.json",
    "credentials.json",
    "secrets.toml",
    "secrets.env",
    "w.json",
    ".ssh/id_rsa",
    ".ssh/id_ed25519",
    ".ssh/authorized_keys",
    "/etc/passwd",
    "/etc/shadow",
    "/etc/hosts",
];

/// 检查路径是否指向受保护文件
///
/// 匹配规则（先归一化正斜杠 + 小写）：
/// - 以 `/<protected>` 结尾  → 匹配（如 `a/.env` → 匹配 `.env`）
/// - 以 `/<protected>` 结尾  → 匹配（如 `a/etc/passwd` → 匹配 `/etc/passwd`）
/// - 整个路径就是 protected → 匹配（如 `.env`）
///
/// 不使用 `contains()` 避免 `config.toml.bak` 被 `config.toml` 误命中——但备份文件
/// 现在**单独**按「受保护文件名 + .bak/.bak.N」规则匹配（见下方 `strip_backup_suffix`）。
pub(crate) fn is_protected_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/").to_lowercase();
    let matches_protected = |candidate: &str| {
        PROTECTED_FILES.iter().any(|p| {
            let p = p.to_lowercase();
            candidate == p || candidate.ends_with(&format!("/{p}"))
        })
    };
    if matches_protected(&normalized) {
        return true;
    }
    // 备份副本同样受保护：`config.toml.bak` / `.env.bak.1` / `secrets.toml.bak.2026-12-29`
    // 都包含与原件相同的密钥，不能因为多了后缀就被读出来。
    matches_protected(&strip_backup_suffix(&normalized))
}

/// 去掉备份后缀：`.env.bak`、`.env.bak.3`、`.env.bak.2026-12-29` → `.env`
///
/// 只认 `.bak` 本身与 `.bak.<非空>`（安装备份用 `.bak` / `.bak.N`；时间戳后缀也覆盖）。
fn strip_backup_suffix(path: &str) -> String {
    if let Some(base) = path.strip_suffix(".bak") {
        return base.to_string();
    }
    if let Some(idx) = path.rfind(".bak.") {
        // `.bak.` 之后必须还有内容，且不是另一个路径分隔符
        let rest = &path[idx + 5..];
        if !rest.is_empty() && !rest.contains('/') {
            return path[..idx].to_string();
        }
    }
    path.to_string()
}

/// [`is_protected_path`] 的 NTFS 数据流变体：`.env::$DATA` / `.env:backup` 的文件本体都是 `.env`
///
/// 只对最后一段处理：`name:stream` 去掉流后缀后按文件名再判一次。
/// Unix 文件名允许含 `:`，`.env:backup` 这类文件同样视为受保护（它本就是 .env 的副本），
/// 普通文件不受影响。
pub(crate) fn is_protected_path_or_stream(path: &str) -> bool {
    if is_protected_path(path) {
        return true;
    }
    let normalized = path.replace('\\', "/");
    // 没有目录部分时，整条路径就是文件名（如 `.env::$DATA`）
    let (dir, name) = normalized
        .rsplit_once('/')
        .unwrap_or(("", normalized.as_str()));
    name.split_once(':')
        .map(|(base, _)| is_protected_path(&format!("{dir}/{base}")))
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// 原子写入辅助（write_file / Office 写入工具 / 截图共用）
// ---------------------------------------------------------------------------

/// 写入目标本身是已存在的目录时拒绝：写到目录必然失败，而 tmp 路径 `<目标><suffix>`
/// 会先建在目录的父目录（把工作目录根目录当写入目标时即越出允许根；Unix 上工作目录根
/// 路径是符号链接时 rename 会把该链接替换成文件），必须在写 tmp 之前拦下
pub(crate) fn reject_directory_target(path: &str, abs: &str) -> Result<(), String> {
    if Path::new(abs).is_dir() {
        return Err(format!("⛔ 路径 '{path}' 是已存在的目录，不能作为写入目标"));
    }
    Ok(())
}

/// 原子写入：以 `create_new` 写 `<path><tmp_suffix>`，写完再 rename 替换目标
///
/// - `create_new`：tmp 路径上已有文件（含指向别处的链接）时直接报错，
///   既不覆盖它、也不跟随链接去写受保护文件或工作目录外的文件
/// - 写完先关闭句柄再 rename（Windows 上被占用的文件既不能被替换，也删不干净）；
///   写入或 rename 失败会清理 tmp
/// - rename 替换的是目录项本身：目标是指向受保护文件的硬链接或符号链接（含悬空链接）时，
///   不会改动链接指向的文件
pub(crate) async fn atomic_write_with_tmp(
    path: &str,
    tmp_suffix: &str,
    bytes: &[u8],
) -> Result<(), crate::tools::ToolError> {
    use tokio::io::AsyncWriteExt;

    let tmp_path = format!("{path}{tmp_suffix}");
    let mut tmp = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .await
        .map_err(crate::tools::ToolError::Io)?;
    let write_res = tmp.write_all(bytes).await;
    drop(tmp.into_std().await);
    // tmp 没写完整就不留着：半截文件没有用途，还会挡住下一次写入
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(crate::tools::ToolError::Io(e));
    }
    tokio::fs::rename(&tmp_path, path).await.map_err(|e| {
        // rename 失败时尽力清理 tmp 文件
        let _ = std::fs::remove_file(&tmp_path);
        crate::tools::ToolError::Io(e)
    })
}

/// 写入目标经 [`resolve_within_roots`] 解析后的受保护复检（字面检查由调用方先行做过）
///
/// `path` 是模型给的原始写法（用在错误信息里），`abs` 是解析结果：
/// - 解析结果按字面再查一次名单：`.env/.` 这类写法字面上不是受保护路径，归一后正是 `.env`；
///   NTFS 数据流写法（`.env:backup`、`.env::$DATA`）按文件本体判，与读侧口径一致；
/// - 按落盘时系统实际会用的名字再查一次（[`normalized_target_path`]）：Windows 会剥掉每一级
///   路径段的尾点 / 尾空格、展开 8.3 短名（`.env.`、`.ssh.\id_rsa`、`ENV~1`）；
///   即使 `.env` 本身是指向普通文件的符号链接，`.env.` 落盘时替换的仍是 `.env` 这个受保护名字；
/// - 目标已存在时再按真实目标查（含末级符号链接）：工作目录内 `alias -> .env` 这类别名链接
///   与指向受保护目标的链接都会被拒绝；
/// - 目标尚不存在时 canonicalize 失败：从最深一级已存在的祖先 canonicalize 出发，
///   把尚未存在的后缀拼回去再判——父目录层是目录链接 / junction 时 rename 同样落进真实目录；
/// - 别名链接按真实目标一并拒绝，与读侧同一口径：各写入工具统一走 tmp + rename，末级链接只会
///   被替换而不会跟随，但工作目录内 `alias -> .env` 这类指向受保护文件的别名写入目标同样不允许。
///
/// 通过返回 `Ok(())`，否则返回给模型看的错误说明。`write_file` 与 Office 工具共用。
pub(crate) fn check_protected_write_target(path: &str, abs: &str) -> Result<(), String> {
    if is_protected_path_or_stream(abs) {
        return Err(format!(
            "⛔ 安全策略: 路径 '{path}' 是受保护文件（配置/密钥/系统文件），不可通过 Agent 修改。"
        ));
    }
    let landed = normalized_target_path(abs);
    let real_protected = (landed != abs && is_protected_path_or_stream(&landed))
        || match Path::new(&landed).canonicalize() {
            Ok(real) => is_protected_path_or_stream(&real.to_string_lossy()),
            Err(_) => protected_via_ancestors(&landed),
        };
    if real_protected {
        return Err(format!(
            "⛔ 安全策略: 路径 '{path}' 按真实路径解析后指向受保护文件（配置/密钥/系统文件），不可通过 Agent 修改。"
        ));
    }
    Ok(())
}

/// 路径在落盘时会被系统归一成的名字（不跟随末级链接）
///
/// Windows 对**每一级**路径段都会剥掉尾点 / 尾空格、末级的 `:` 之后是 NTFS 数据流名
/// （`ENV~1:backup` 的文件本体是 `ENV~1`），还会把 8.3 短名展开成目录项里的长名
/// （`ENV~1` → `.env`）；Unix 上没有这些归一，原样返回。
pub(crate) fn normalized_target_path(abs: &str) -> String {
    #[cfg(windows)]
    {
        let normalized = abs.replace('\\', "/");
        let mut segments: Vec<String> = normalized.split('/').map(str::to_string).collect();
        if let Some(last) = segments.last_mut() {
            if let Some((base, _)) = last.split_once(':') {
                *last = base.to_string();
            }
        }
        for seg in segments.iter_mut() {
            *seg = seg.trim_end_matches(['.', ' ']).to_string();
        }
        let trimmed = segments.join("/");
        // 目标存在时展开短名；不存在（或调用失败）时返回剥好的路径
        expand_short_names(&trimmed).unwrap_or(trimmed)
    }
    #[cfg(not(windows))]
    {
        abs.to_string()
    }
}

/// `GetLongPathNameW`：把路径中已有的 8.3 短名换成目录项里的长名，不跟随符号链接
///
/// 路径不存在或调用失败时返回 `None`。
#[cfg(windows)]
fn expand_short_names(path: &str) -> Option<String> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLongPathNameW(
            lpsz_short_path: *const u16,
            lpsz_long_path: *mut u16,
            cch_buffer: u32,
        ) -> u32;
    }
    let wide: Vec<u16> = path
        .replace('/', "\\")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut buf = vec![0u16; 512];
    loop {
        let n = unsafe { GetLongPathNameW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
        if n == 0 {
            return None;
        }
        if (n as usize) < buf.len() {
            let long = String::from_utf16_lossy(&buf[..n as usize]);
            return Some(long.replace('\\', "/"));
        }
        if buf.len() >= 32768 {
            return None;
        }
        buf.resize(n as usize + 1, 0);
    }
}

/// 目标尚不存在（canonicalize 失败）时：从最深一级已存在的祖先 canonicalize 出发，
/// 把尚未存在的后缀拼回去再判
///
/// 祖先里的目录链接 / junction 会被解析到真实目录，从而发现 `keys -> .ssh` 这类
/// 别名目录下尚未存在的受保护文件。
fn protected_via_ancestors(abs: &str) -> bool {
    let normalized = abs.replace('\\', "/");
    let segments: Vec<&str> = normalized.split('/').collect();
    for end in (0..segments.len()).rev() {
        let prefix = segments[..=end].join("/");
        if prefix.is_empty() {
            continue;
        }
        if let Ok(real) = Path::new(&prefix).canonicalize() {
            let mut resolved = real.to_string_lossy().replace('\\', "/");
            for seg in &segments[end + 1..] {
                resolved.push('/');
                resolved.push_str(seg);
            }
            return is_protected_path_or_stream(&resolved);
        }
    }
    false
}

/// 路径经链接（符号链接 / Windows junction / NTFS 数据流写法）解析后的**真实目标**是否不可读：
/// 落在工作目录之外，或落在受保护名单上
///
/// `is_protected_path` 与 `resolve_within_roots` 都只看路径字符串；目录遍历遇到的
/// 链接、以及工作目录内指向 `.env` 这类受保护文件的别名链接，要按真实目标再判一次。
/// `canon_roots` 是 [`canonical_roots`]`(false)` 的结果，由调用方算好传入——
/// `spawn_blocking` 线程读不到 task-local 的会话作用域，不能在这里现取。
/// 目标不存在（悬空链接 / 尚不存在的路径）时无可读内容，返回 `false` 交给后续搜索处理。
pub(crate) fn real_target_forbidden(path: &Path, canon_roots: &[PathBuf]) -> bool {
    path.canonicalize()
        .map(|real| {
            // canonicalize 在 Windows 上带 `\\?\` 前缀，必须与同样 canonical 化的根目录比较
            let inside = canon_roots.iter().any(|root| path_within(root, &real));
            // 命名数据流（`.env:backup`）canonicalize 后仍带 `:stream` 后缀，要按文件本体判
            !inside || is_protected_path_or_stream(&real.to_string_lossy())
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod s2_tests {
    use super::*;

    /// 10：备份副本同样按受保护文件处理
    #[test]
    fn test_protected_backup_copies() {
        for p in [
            ".env.bak",
            "a/.env.bak",
            "a/.env.bak.1",
            "config.toml.bak",
            "x/config.toml.bak.3",
            "secrets.toml.bak.2026-12-29",
            ".env.bak.2",
        ] {
            assert!(is_protected_path(p), "备份文件应受保护: {p}");
        }
        // 非受保护文件 / 只是名字里带 bak 的普通文件不受影响
        for p in ["notes.env", "config.toml.md", "mybackup.txt", "a/env.example"] {
            assert!(!is_protected_path(p), "不应误报: {p}");
        }
    }
}

//! Secrets：只写不读的密钥仓库（复用 `.env` 文件）
//!
//! - **存储**：`<exe_dir>/.env`（与 provider API Key 同一个文件；已在 `PROTECTED_FILES`
//!   名单里 —— read_file / write_file / search_content / 受保护文件检查都会拦它）
//! - **只写不读**：`rhermes secret` CLI 只回显变量名，从不打印值；`list` 只列名单内的名字
//! - **注入**：`run_command` 启动子进程时只把「用户经 `rhermes secret set` 显式存下」
//!   的键值对作为环境变量传进去（名单见 `secrets.keys`）；provider API key 等其它
//!   `.env` 键不进子进程环境（值只出现在子进程环境里，不进对话上下文）
//!
//! 支持的 `.env` 行格式：`KEY=VALUE`，忽略空行与 `#` 注释；值可用单/双引号包裹。

use std::path::{Path, PathBuf};

/// 默认 `.env` 路径（`<exe_dir>/.env`，与 `config.toml` 同目录）
pub fn env_file_path() -> PathBuf {
    crate::core::PathManager::detect().exe_dir().join(".env")
}

/// 由配置目录推导 `.env` 路径（`<config_dir>/.env`）
pub fn env_file_path_in(config_dir: &Path) -> PathBuf {
    config_dir.join(".env")
}

/// 解析 `.env` 文本 → `[(KEY, VALUE)]`
///
/// 忽略空行、`#` 注释、无 `=` 的行；去掉值两侧成对的单/双引号。
pub fn parse_env_file(content: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for raw in content.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        if key.is_empty() {
            continue;
        }
        let mut value = v.trim().to_string();
        if value.len() >= 2 {
            let bytes = value.as_bytes();
            let first = bytes[0];
            let last = bytes[bytes.len() - 1];
            if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
                value = value[1..value.len() - 1].to_string();
            }
        }
        out.push((key.to_string(), value));
    }
    out
}

/// 读取 `.env` 文件为键值对；文件不存在 / 读取失败 → 空
pub fn load_secret_env(path: &Path) -> Vec<(String, String)> {
    match std::fs::read_to_string(path) {
        Ok(content) => parse_env_file(&content),
        Err(_) => Vec::new(),
    }
}

/// 合法变量名：首字符为字母或 `_`，其后为字母 / 数字 / `_`
pub fn is_valid_key(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// 写出 `.env` 时用的值格式化：含空白或引号时加双引号
fn format_value(value: &str) -> String {
    if value.is_empty() || value.chars().any(|c| c.is_whitespace() || c == '"' || c == '#') {
        let escaped = value.replace('"', "\\\"");
        format!("\"{escaped}\"")
    } else {
        value.to_string()
    }
}

/// 读取某行（`KEY=...` 形式）的键名（不是赋值行 → None）
fn line_key(line: &str) -> Option<&str> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    line.split_once('=').map(|(k, _)| k.trim())
}

/// 新增或更新一条 `KEY=VALUE`（保留其它行原样，含注释）
///
/// 返回 `Ok(true)` = 新增，`Ok(false)` = 更新了已有条目。
pub fn upsert_secret(path: &Path, key: &str, value: &str) -> Result<bool, String> {
    if !is_valid_key(key) {
        return Err(format!(
            "非法变量名「{key}」（只允许字母/数字/下划线，且不能以数字开头）"
        ));
    }
    // L3：.env 是逐行 `KEY=VALUE` 格式，值里的换行会截断条目、破坏后续行的解析。
    // 直接拒绝（而不是转义）：换行值在子进程环境里也没有通用表示。
    if value.contains('\n') || value.contains('\r') {
        return Err(format!(
            "密钥「{key}」的值不能包含换行（.env 为逐行格式）；多行内容请用 base64 或拆成多个键"
        ));
    }
    let existing = std::fs::read_to_string(path).unwrap_or_default();
    let new_line = format!("{key}={}", format_value(value));

    let mut found = false;
    let mut lines: Vec<String> = existing
        .lines()
        .map(|line| {
            if !found && line_key(line) == Some(key) {
                found = true;
                new_line.clone()
            } else {
                line.to_string()
            }
        })
        .collect();

    if !found {
        lines.push(new_line);
    }

    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let mut content = lines.join("\n");
    content.push('\n');
    std::fs::write(path, content).map_err(|e| format!("写入 {} 失败: {e}", path.display()))?;
    // Unix：尽力收紧权限到 0600
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    // 同步维护 secrets 名单：run_command 只注入名单内的键
    let keys_path = path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("secrets.keys");
    register_key(&keys_path, key);
    Ok(!found)
}

/// 删除一条 `KEY`（按名字匹配）；返回是否删除
pub fn remove_secret(path: &Path, key: &str) -> Result<bool, String> {
    let Ok(existing) = std::fs::read_to_string(path) else {
        return Ok(false);
    };
    let mut removed = false;
    let lines: Vec<String> = existing
        .lines()
        .filter(|line| {
            if line_key(line) == Some(key) {
                removed = true;
                false
            } else {
                true
            }
        })
        .map(|s| s.to_string())
        .collect();
    if removed {
        let mut content = lines.join("\n");
        if !content.is_empty() {
            content.push('\n');
        }
        std::fs::write(path, content).map_err(|e| format!("写入 {} 失败: {e}", path.display()))?;
        // 同步维护 secrets 名单：移除已删除的键
        let keys_path = path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("secrets.keys");
        unregister_key(&keys_path, key);
    }
    Ok(removed)
}

/// 列出全部变量名（只回名字，不回值）
pub fn list_secret_keys(path: &Path) -> Vec<String> {
    load_secret_env(path).into_iter().map(|(k, _)| k).collect()
}

// ---------------------------------------------------------------------------
// Secrets 名单（registry）：只注入用户经 `rhermes secret set` 显式存下的键
// ---------------------------------------------------------------------------

/// 默认名单路径（`<exe_dir>/secrets.keys`，与 `.env` 同目录）
pub fn keys_file_path() -> PathBuf {
    crate::core::PathManager::detect().exe_dir().join("secrets.keys")
}

/// 由配置目录推导名单路径（`<config_dir>/secrets.keys`）
pub fn keys_file_path_in(config_dir: &Path) -> PathBuf {
    config_dir.join("secrets.keys")
}

/// 读取名单 → 变量名集合（文件不存在 / 读取失败 → 空）
pub fn load_keys_registry(path: &Path) -> std::collections::HashSet<String> {
    match std::fs::read_to_string(path) {
        Ok(content) => content
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(|l| l.to_string())
            .collect(),
        Err(_) => std::collections::HashSet::new(),
    }
}

/// 名单写入：去重排序后整体重写，保持文件整洁
fn rewrite_keys_registry(path: &Path, keys: &std::collections::BTreeSet<String>) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let mut content = keys
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    if !content.is_empty() {
        content.push('\n');
    }
    std::fs::write(path, content).map_err(|e| format!("写入 {} 失败: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// 把键名加入名单（成功时调用）
pub fn register_key(keys_path: &Path, key: &str) {
    let mut set: std::collections::BTreeSet<String> =
        load_keys_registry(keys_path).into_iter().collect();
    if set.insert(key.to_string()) {
        let _ = rewrite_keys_registry(keys_path, &set);
    }
}

/// 把键名移出名单（成功时调用）
pub fn unregister_key(keys_path: &Path, key: &str) {
    let mut set: std::collections::BTreeSet<String> =
        load_keys_registry(keys_path).into_iter().collect();
    if set.remove(key) {
        let _ = rewrite_keys_registry(keys_path, &set);
    }
}

/// 加载 `.env` 并过滤为「键名在名单内」的条目（名单为空 → 注入空）
///
/// 用于 `run_command`：只把用户显式存下的 secret 注入子进程环境，
/// provider API key 等其它 `.env` 键不外泄。
pub fn load_injectable_secrets(
    env_path: &Path,
    keys_path: &Path,
) -> Vec<(String, String)> {
    let registry = load_keys_registry(keys_path);
    if registry.is_empty() {
        return Vec::new();
    }
    load_secret_env(env_path)
        .into_iter()
        .filter(|(k, _)| registry.contains(k))
        .collect()
}

/// 列出「名单内且确实存在于 `.env`」的键名（只回名字，不回值）
///
/// 用于 `rhermes secret list`：只展示用户显式存下的 secret，provider API key
/// 等其它 `.env` 键不展示。名单为空 → 返回空。
pub fn list_registered_keys(env_path: &Path, keys_path: &Path) -> Vec<String> {
    load_injectable_secrets(env_path, keys_path)
        .into_iter()
        .map(|(k, _)| k)
        .collect()
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_env_file_forms() {
        let content = "# comment\n\nDEEPSEEK_API_KEY=sk-abc\nGITHUB_TOKEN=\"ghp xyz\"\nSINGLE='a=b'\nNO_EQUALS_LINE\nEMPTY=\n";
        let pairs = parse_env_file(content);
        assert_eq!(
            pairs,
            vec![
                ("DEEPSEEK_API_KEY".to_string(), "sk-abc".to_string()),
                ("GITHUB_TOKEN".to_string(), "ghp xyz".to_string()),
                ("SINGLE".to_string(), "a=b".to_string()),
                ("EMPTY".to_string(), "".to_string()),
            ]
        );
    }

    #[test]
    fn test_valid_key() {
        assert!(is_valid_key("GITHUB_TOKEN"));
        assert!(is_valid_key("_x1"));
        assert!(!is_valid_key("1ABC"));
        assert!(!is_valid_key("A-B"));
        assert!(!is_valid_key(""));
        assert!(!is_valid_key("A B"));
    }

    #[test]
    fn test_upsert_new_and_update_preserves_other_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        std::fs::write(&path, "# header\nDEEPSEEK_API_KEY=sk-1\n").unwrap();

        // 新增
        let is_new = upsert_secret(&path, "GITHUB_TOKEN", "ghp_123").unwrap();
        assert!(is_new, "首次应为新增");
        // 更新既有
        let is_new2 = upsert_secret(&path, "DEEPSEEK_API_KEY", "sk-2").unwrap();
        assert!(!is_new2, "已存在应为更新");

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("# header"), "注释行应保留");
        assert!(content.contains("DEEPSEEK_API_KEY=sk-2"));
        assert!(content.contains("GITHUB_TOKEN=ghp_123"));
        assert_eq!(content.matches("DEEPSEEK_API_KEY").count(), 1, "不应重复写入");

        // 解析回读
        let pairs = load_secret_env(&path);
        assert_eq!(
            pairs,
            vec![
                ("DEEPSEEK_API_KEY".to_string(), "sk-2".to_string()),
                ("GITHUB_TOKEN".to_string(), "ghp_123".to_string()),
            ]
        );
    }

    /// L3：值含换行必须被拒绝（否则 .env 条目被截断，后续行错位）
    #[test]
    fn test_upsert_rejects_multiline_value() {
        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join(".env");
        std::fs::write(&env_path, "KEEP=1\n").unwrap();

        let err = upsert_secret(&env_path, "MULTI", "line1\nline2").unwrap_err();
        assert!(err.contains("换行"), "错误信息应说明换行: {err}");
        let err = upsert_secret(&env_path, "MULTI", "a\r\nb").unwrap_err();
        assert!(err.contains("换行"), "{err}");

        // .env 未被破坏，也没登记到名单
        assert_eq!(std::fs::read_to_string(&env_path).unwrap(), "KEEP=1\n");
        assert!(!load_keys_registry(&dir.path().join("secrets.keys")).contains("MULTI"));
        // 含空格的单行值仍允许（会加引号）
        assert!(upsert_secret(&env_path, "OK", "a b").is_ok());
    }

    #[test]
    fn test_upsert_rejects_invalid_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        assert!(upsert_secret(&path, "BAD-KEY", "x").is_err());
        assert!(!path.exists());
    }

    #[test]
    fn test_remove_secret() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        std::fs::write(&path, "A=1\nB=2\nC=3\n").unwrap();
        assert!(remove_secret(&path, "B").unwrap());
        assert!(!remove_secret(&path, "B").unwrap(), "已删除再删返回 false");
        let keys = list_secret_keys(&path);
        assert_eq!(keys, vec!["A".to_string(), "C".to_string()]);
    }

    #[test]
    fn test_list_only_keys_no_values_in_output() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        std::fs::write(&path, "SECRET_A=very-secret-value\n").unwrap();
        let keys = list_secret_keys(&path);
        assert_eq!(keys, vec!["SECRET_A".to_string()]);
        assert!(!keys.join(",").contains("very-secret-value"));
    }

    #[test]
    fn test_missing_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let keys = list_secret_keys(&dir.path().join("nope.env"));
        assert!(keys.is_empty());
    }

    // ── S1：secrets 名单（registry）—— 只注入用户显式存下的键 ──

    #[test]
    fn test_upsert_registers_key_in_keys_file() {
        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join(".env");
        let keys_path = dir.path().join("secrets.keys");
        std::fs::write(&env_path, "DEEPSEEK_API_KEY=sk-1\n").unwrap();

        // 显式 set 的键应登记进名单
        assert!(upsert_secret(&env_path, "GITHUB_TOKEN", "ghp_123").unwrap());

        let registry = load_keys_registry(&keys_path);
        assert!(registry.contains("GITHUB_TOKEN"), "GITHUB_TOKEN 应在名单内");
        // provider key 不自动进名单（只有显式 set 的才进）
        assert!(
            !registry.contains("DEEPSEEK_API_KEY"),
            "DEEPSEEK_API_KEY 不应在名单内"
        );
    }

    #[test]
    fn test_remove_unregisters_key_from_keys_file() {
        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join(".env");
        let keys_path = dir.path().join("secrets.keys");
        upsert_secret(&env_path, "A", "1").unwrap();
        upsert_secret(&env_path, "B", "2").unwrap();

        assert!(remove_secret(&env_path, "B").unwrap());
        let registry = load_keys_registry(&keys_path);
        assert!(!registry.contains("B"), "删除后 B 应移出名单位");
        assert!(registry.contains("A"), "A 应仍在名单内");
    }

    #[test]
    fn test_load_injectable_only_registry_keys() {
        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join(".env");
        let keys_path = dir.path().join("secrets.keys");
        // .env 同时有 provider key 和用户存下的 secret
        std::fs::write(&env_path, "DEEPSEEK_API_KEY=sk-secret\nGITHUB_TOKEN=ghp_xyz\n").unwrap();
        // 名单只有 GITHUB_TOKEN（模拟用户只 set 了它）
        std::fs::write(&keys_path, "GITHUB_TOKEN\n").unwrap();

        let injected = load_injectable_secrets(&env_path, &keys_path);
        assert_eq!(
            injected,
            vec![("GITHUB_TOKEN".to_string(), "ghp_xyz".to_string())],
            "只应注入名单内的键"
        );
        // provider key 不应出现在注入结果里
        assert!(
            !injected.iter().any(|(k, _)| k == "DEEPSEEK_API_KEY"),
            "DEEPSEEK_API_KEY 不应被注入子进程环境"
        );
    }

    #[test]
    fn test_load_injectable_empty_registry_injects_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join(".env");
        let keys_path = dir.path().join("secrets.keys"); // 不存在
        std::fs::write(&env_path, "DEEPSEEK_API_KEY=sk-secret\nWECOM_BOT_SECRET=channel-x\n").unwrap();

        // 名单不存在 → 视为无 secret，任何 .env 键都不注入
        let injected = load_injectable_secrets(&env_path, &keys_path);
        assert!(injected.is_empty(), "名单缺失时不应注入任何键");
    }

    #[test]
    fn test_list_registered_keys_excludes_provider_keys() {
        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join(".env");
        let keys_path = dir.path().join("secrets.keys");
        std::fs::write(&env_path, "DEEPSEEK_API_KEY=sk-secret\nGITHUB_TOKEN=ghp_xyz\n").unwrap();
        std::fs::write(&keys_path, "GITHUB_TOKEN\n").unwrap();

        let keys = list_registered_keys(&env_path, &keys_path);
        assert_eq!(keys, vec!["GITHUB_TOKEN".to_string()]);
        assert!(!keys.iter().any(|k| k == "DEEPSEEK_API_KEY"));
    }
}

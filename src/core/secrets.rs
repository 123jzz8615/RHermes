//! Secrets：只写不读的密钥仓库（复用 `.env` 文件）
//!
//! - **存储**：`<exe_dir>/.env`（与 provider API Key 同一个文件；已在 `PROTECTED_FILES`
//!   名单里 —— read_file / write_file / search_content / 受保护文件检查都会拦它）
//! - **只写不读**：`rhermes secret` CLI 只回显变量名，从不打印值；`list` 只列名字
//! - **注入**：`run_command` 启动子进程时把 `.env` 里的键值对作为环境变量传进去
//!   （值只出现在子进程环境里，不进入对话上下文）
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
    }
    Ok(removed)
}

/// 列出全部变量名（只回名字，不回值）
pub fn list_secret_keys(path: &Path) -> Vec<String> {
    load_secret_env(path).into_iter().map(|(k, _)| k).collect()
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
}

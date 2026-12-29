//! 安装/初始化类操作的可逆性支撑（--dry-run / 覆盖前备份 / 卸载规划）
//!
//! 设计目标：
//! - **备份**：任何会覆盖用户文件的入口（init / config set / mcp import / mcp setup /
//!   mcp remove）写之前先备份到 `<path>.bak`，占用则 `.bak.1`、`.bak.2` …
//! - **dry-run**：只打印将改哪些文件与动作摘要，绝不落盘（退出码 0）
//! - **卸载**：只删除「本工具生成/管理」的内容——`config.toml` 必须带生成器头部标记；
//!   `.env` 只有在所有键都属于 RHermes 管理集合时才删除；数据目录（记忆/技能/会话）
//!   一律保留

use std::path::{Path, PathBuf};

/// 生成器写出的 config.toml 头部标记（用于判断「这个文件是 rhermes 生成的」）
pub const CONFIG_MARKER: &str = "# RHermes 配置文件";

/// `.env` 中由 RHermes 管理的键（除 provider 的 `*_API_KEY` 外）
const MANAGED_ENV_KEYS: &[&str] = &[
    "TELEGRAM_BOT_TOKEN",
    "WECOM_BOT_SECRET",
    "QQ_BOT_APP_ID",
    "QQ_BOT_APP_SECRET",
    "WECHAT_TOKEN",
    "SERPER_API_KEY",
    "TYPESAFE_API_KEY",
];

/// 备份路径：`<path>.bak`，已存在则 `.bak.1` / `.bak.2` …（最多尝试 100 个）
pub fn next_backup_path(path: &Path) -> PathBuf {
    let base = format!("{}.bak", path.display());
    if !Path::new(&base).exists() {
        return PathBuf::from(base);
    }
    for i in 1..=100 {
        let candidate = format!("{}.bak.{i}", path.display());
        if !Path::new(&candidate).exists() {
            return PathBuf::from(candidate);
        }
    }
    // 极端情况：用进程内时间戳兜底
    PathBuf::from(format!(
        "{}.bak.{}",
        path.display(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    ))
}

/// 覆盖前备份：目标存在才备份；返回备份路径（不存在返回 `None`）
pub fn backup_before_write(path: &Path) -> Result<Option<PathBuf>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let backup = next_backup_path(path);
    std::fs::copy(path, &backup)
        .map_err(|e| format!("备份 {} → {} 失败: {e}", path.display(), backup.display()))?;
    Ok(Some(backup))
}

/// 覆盖前备份并打印提示（供各写入入口共用）
pub fn backup_and_report(path: &Path) -> Result<Option<PathBuf>, String> {
    let backup = backup_before_write(path)?;
    if let Some(ref b) = backup {
        println!("ℹ 已备份原文件 → {}", b.display());
    }
    Ok(backup)
}

/// 卸载计划里的一个动作
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InitAction {
    /// 删除（本工具生成/管理的文件）
    Delete { path: PathBuf, why: String },
    /// 保留（不属于本工具，或含用户自有内容）
    Keep { path: PathBuf, why: String },
}

/// 解析 `.env` 的键名（忽略空行/注释）
fn env_keys(path: &Path) -> Vec<String> {
    let Ok(content) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    content
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| l.split_once('=').map(|(k, _)| k.trim().to_string()))
        .filter(|k| !k.is_empty())
        .collect()
}

/// 某个 `.env` 键是否属于 RHermes 管理（provider key 或已知通道/搜索凭证）
pub fn is_managed_env_key(key: &str) -> bool {
    key.ends_with("_API_KEY") || MANAGED_ENV_KEYS.contains(&key)
}

/// 规划 init 的卸载动作（纯函数，dry-run 与执行共用）
///
/// - `config.toml`：只有文件头是生成器标记时才删；
/// - `.env`：所有键都属于管理集合才删（含用户 `secret set` 的键就保留）；
/// - 数据目录（记忆/技能/会话）不在此列——调用方应明确保留。
pub fn plan_init_uninstall(config_dir: &Path) -> Vec<InitAction> {
    let config_path = config_dir.join("config.toml");
    let env_path = config_dir.join(".env");
    let mut actions = Vec::new();

    if config_path.exists() {
        let ours = std::fs::read_to_string(&config_path)
            .map(|c| c.trim_start().starts_with(CONFIG_MARKER))
            .unwrap_or(false);
        if ours {
            actions.push(InitAction::Delete {
                path: config_path,
                why: "由 rhermes init/config init 生成（含生成器头部）".into(),
            });
        } else {
            actions.push(InitAction::Keep {
                path: config_path,
                why: "缺少生成器头部，可能是用户手写配置".into(),
            });
        }
    }

    if env_path.exists() {
        let keys = env_keys(&env_path);
        let unmanaged: Vec<String> = keys
            .iter()
            .filter(|k| !is_managed_env_key(k))
            .cloned()
            .collect();
        if unmanaged.is_empty() {
            actions.push(InitAction::Delete {
                path: env_path,
                why: "仅含 RHermes 管理的凭证键".into(),
            });
        } else {
            actions.push(InitAction::Keep {
                path: env_path,
                why: format!("含用户自有键: {}", unmanaged.join(", ")),
            });
        }
    }

    actions
}

/// 执行卸载计划；`dry_run = true` 时只打印不落盘。返回实际删除的文件数。
pub fn run_init_uninstall(config_dir: &Path, dry_run: bool) -> Result<usize, String> {
    let actions = plan_init_uninstall(config_dir);
    if actions.is_empty() {
        println!("ℹ 没有检测到 rhermes init 生成的文件（{}）", config_dir.display());
        return Ok(0);
    }
    let mut deleted = 0usize;
    for action in actions {
        match action {
            InitAction::Delete { path, why } => {
                if dry_run {
                    println!("[dry-run] 将删除 {}（{why}）", path.display());
                } else {
                    std::fs::remove_file(&path)
                        .map_err(|e| format!("删除 {} 失败: {e}", path.display()))?;
                    println!("🗑  已删除 {}（{why}）", path.display());
                    deleted += 1;
                }
            }
            InitAction::Keep { path, why } => {
                println!("⏭  保留 {}（{why}）", path.display());
            }
        }
    }
    // 数据目录一律保留
    println!(
        "ℹ 数据目录（记忆 / 技能 / 会话）不在卸载范围，请按需手动清理: {}",
        config_dir.display()
    );
    if dry_run {
        println!("（dry-run：未做任何修改）");
    }
    Ok(deleted)
}

/// init 的 dry-run 计划：列出将写入的文件与备份目标（纯函数）
pub fn plan_init_write(config_path: &Path, data_root: &Path) -> Vec<String> {
    let env_path = config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(".env");
    let mut lines = Vec::new();
    lines.push(format!("将写入配置: {}", config_path.display()));
    if config_path.exists() {
        lines.push(format!("  覆盖前备份 → {}", next_backup_path(config_path).display()));
    }
    lines.push(format!("将写入/合并密钥: {}", env_path.display()));
    if env_path.exists() {
        lines.push(format!("  覆盖前备份 → {}", next_backup_path(&env_path).display()));
    }
    lines.push(format!("将创建/确保数据目录: {}", data_root.display()));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_next_backup_path_sequence() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("config.toml");
        std::fs::write(&target, "v1").unwrap();

        let b1 = next_backup_path(&target);
        assert!(b1.to_string_lossy().ends_with(".bak"));
        std::fs::write(&b1, "b1").unwrap();

        let b2 = next_backup_path(&target);
        assert!(b2.to_string_lossy().ends_with(".bak.1"));
        std::fs::write(&b2, "b2").unwrap();

        let b3 = next_backup_path(&target);
        assert!(b3.to_string_lossy().ends_with(".bak.2"));
    }

    #[test]
    fn test_backup_before_write_creates_and_preserves() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        // 目标不存在 → 不备份
        assert_eq!(backup_before_write(&file).unwrap(), None);

        std::fs::write(&file, "old").unwrap();
        let backup = backup_before_write(&file).unwrap().expect("应生成备份");
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), "old");
        // 覆盖原文件后备份仍是旧内容
        std::fs::write(&file, "new").unwrap();
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), "old");

        // 第二次覆盖 → .bak.1
        let backup2 = backup_before_write(&file).unwrap().expect("应生成第二个备份");
        assert!(backup2.to_string_lossy().ends_with(".bak.1"));
        assert_eq!(std::fs::read_to_string(&backup2).unwrap(), "new");
    }

    #[test]
    fn test_plan_init_uninstall_only_our_files() {
        let dir = tempfile::tempdir().unwrap();
        // 我方生成（带标记）的 config + 仅管理键的 .env
        std::fs::write(
            dir.path().join("config.toml"),
            format!("{CONFIG_MARKER}\n[api]\nmodel = \"x\"\n"),
        )
        .unwrap();
        std::fs::write(
            dir.path().join(".env"),
            "DEEPSEEK_API_KEY=sk-1\nTELEGRAM_BOT_TOKEN=t\n",
        )
        .unwrap();
        let actions = plan_init_uninstall(dir.path());
        assert_eq!(actions.len(), 2);
        assert!(matches!(&actions[0], InitAction::Delete { .. }));
        assert!(matches!(&actions[1], InitAction::Delete { .. }));

        // 用户手写 config + 含自有键的 .env → 都保留
        let dir2 = tempfile::tempdir().unwrap();
        std::fs::write(dir2.path().join("config.toml"), "[api]\nmodel = \"mine\"\n").unwrap();
        std::fs::write(
            dir2.path().join(".env"),
            "DEEPSEEK_API_KEY=sk-1\nGITHUB_TOKEN=ghp_x\n",
        )
        .unwrap();
        let actions = plan_init_uninstall(dir2.path());
        assert!(matches!(&actions[0], InitAction::Keep { why, .. } if why.contains("手写")));
        assert!(matches!(&actions[1], InitAction::Keep { why, .. } if why.contains("GITHUB_TOKEN")));
    }

    #[test]
    fn test_uninstall_dry_run_does_not_delete() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.toml");
        let env = dir.path().join(".env");
        std::fs::write(&cfg, format!("{CONFIG_MARKER}\n")).unwrap();
        std::fs::write(&env, "DEEPSEEK_API_KEY=sk\n").unwrap();

        // dry-run：文件都还在
        let deleted = run_init_uninstall(dir.path(), true).unwrap();
        assert_eq!(deleted, 0);
        assert!(cfg.exists() && env.exists(), "dry-run 不得删除文件");

        // 真执行：删除我方文件（这里再用独立目录，避免污染上面）
        let deleted = run_init_uninstall(dir.path(), false).unwrap();
        assert_eq!(deleted, 2);
        assert!(!cfg.exists() && !env.exists());
    }

    #[test]
    fn test_plan_init_write_lists_backups() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.toml");
        let data = dir.path().join("home");
        let lines = plan_init_write(&cfg, &data);
        assert!(lines.iter().any(|l| l.contains("将写入配置")));
        assert!(!lines.iter().any(|l| l.contains("备份")), "目标不存在时无备份");

        std::fs::write(&cfg, "x").unwrap();
        let lines = plan_init_write(&cfg, &data);
        assert!(lines.iter().any(|l| l.contains(".bak")), "覆盖前应提示备份");
    }
}

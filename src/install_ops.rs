//! 安装/初始化类操作的可逆性支撑（--dry-run / 覆盖前备份 / 卸载规划）
//!
//! 安全准则（2026-12-29 审查后收紧）：
//! - **备份**：任何覆盖**或删除**用户文件之前都先备份到 `<path>.bak`，占用则
//!   `.bak.1`、`.bak.2` …，并在输出里打印备份路径；
//! - **卸载只删我们自己写的**：
//!   - `config.toml` 必须带生成器头部标记才允许删除（且先备份）；
//!   - `.env` **不再整文件删除**：只按行移除「init 实际写入过、且属于当前
//!     config.toml 里 `[providers.*]` 的 `<NAME>_API_KEY`」，用户自己的键（例如
//!     没配 openai provider 时的 `OPENAI_API_KEY`）、注释、其它行原样保留；
//!     只有移除后一个键都不剩时才删文件（删除前同样备份）；
//!   - `*.env` 只有注释/空行（没有任何键）时视为用户文件，保留；
//!   - 数据目录（记忆/技能/会话）一律不删。

use std::path::{Path, PathBuf};

/// 生成器写出的 config.toml 头部标记（用于判断「这个文件是 rhermes 生成的」）
pub const CONFIG_MARKER: &str = "# RHermes 配置文件";

/// `init` 实际会写入 `.env` 的键：`Config::save_api_key` 只遍历 `config.providers`，
/// 对每个 provider 写 `<PROVIDER>_API_KEY`（config.rs:1480）。
///
/// 因此「我方键」= 当前 `config.toml` 里 `[providers.<name>]` 表中出现的 provider
/// 对应的 `<NAME>_API_KEY`。**不做 `*_API_KEY` 后缀通配**：用户给自己其它工具维护的
/// `OPENAI_API_KEY`（config 里没有 `[providers.openai]`）不会被当成我方键。
pub fn managed_env_keys(config_dir: &Path) -> Vec<String> {
    let config_path = config_dir.join("config.toml");
    let Ok(text) = std::fs::read_to_string(&config_path) else {
        return Vec::new();
    };
    let Ok(value) = text.parse::<toml::Value>() else {
        return Vec::new();
    };
    value
        .get("providers")
        .and_then(|p| p.as_table())
        .map(|table| {
            table
                .keys()
                .map(|name| format!("{}_API_KEY", name.to_uppercase()))
                .collect()
        })
        .unwrap_or_default()
}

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

/// 覆盖/删除前备份：目标存在才备份；返回备份路径（不存在返回 `None`）
///
/// 用 `create_new(true)` **抢占式**创建备份文件：即使两个进程同时备份同一路径，
/// 也不会互相覆盖（失败方自动尝试 `.bak.1`、`.bak.2` …），不再「先检查再创建」。
pub fn backup_before_write(path: &Path) -> Result<Option<PathBuf>, String> {
    use std::io::Write;

    if !path.exists() {
        return Ok(None);
    }
    let content = std::fs::read(path).map_err(|e| format!("读取 {} 失败: {e}", path.display()))?;

    for i in 0..=100 {
        let candidate = if i == 0 {
            format!("{}.bak", path.display())
        } else {
            format!("{}.bak.{i}", path.display())
        };
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut file) => {
                file.write_all(&content)
                    .map_err(|e| format!("写入备份 {candidate} 失败: {e}"))?;
                return Ok(Some(PathBuf::from(candidate)));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("创建备份 {candidate} 失败: {e}")),
        }
    }

    // 极端情况：100 个候选都被占 → 用「秒级时间戳 + pid」兜底（仍 create_new）
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let candidate = format!("{}.bak.{stamp}-{}", path.display(), std::process::id());
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&candidate)
        .map_err(|e| format!("创建备份 {candidate} 失败: {e}"))?;
    file.write_all(&content)
        .map_err(|e| format!("写入备份 {candidate} 失败: {e}"))?;
    Ok(Some(PathBuf::from(candidate)))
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
    /// 删除整份 config.toml（删除前备份；仅当带生成器头部）
    DeleteConfig { path: PathBuf, backup: PathBuf },
    /// 从 `.env` 按行移除指定的我方键（删除/改写前备份）
    RemoveEnvKeys {
        path: PathBuf,
        keys: Vec<String>,
        /// 移除后是否只剩注释/空行 → 删文件（备份保留）
        delete_file: bool,
        backup: PathBuf,
    },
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

/// 某个 `.env` 键是否属于「我方键」（由 [`managed_env_keys`] 推导）
pub fn is_managed_env_key(key: &str, managed: &[String]) -> bool {
    managed.iter().any(|k| k == key)
}

/// 规划 init 的卸载动作（纯函数，dry-run 与执行共用）
///
/// - `config.toml`：只有文件头是生成器标记时才删（删除前备份）；
/// - `.env`：只按行删除「我方键」（见 [`managed_env_keys`]）；用户键/注释保留；
///   若文件里没有任何键（只有注释/空行）→ 保留；
/// - 数据目录不在此列（调用方应明确保留）。
pub fn plan_init_uninstall(config_dir: &Path) -> Vec<InitAction> {
    let config_path = config_dir.join("config.toml");
    let env_path = config_dir.join(".env");
    let mut actions = Vec::new();

    if config_path.exists() {
        let ours = std::fs::read_to_string(&config_path)
            .map(|c| c.trim_start().starts_with(CONFIG_MARKER))
            .unwrap_or(false);
        if ours {
            actions.push(InitAction::DeleteConfig {
                backup: next_backup_path(&config_path),
                path: config_path,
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
        let ours = managed_env_keys(config_dir);
        let managed: Vec<String> = keys
            .iter()
            .filter(|k| is_managed_env_key(k, &ours))
            .cloned()
            .collect();
        if managed.is_empty() {
            // 没有我方键（或文件只有注释/空行）→ 整份保留
            let why = if keys.is_empty() {
                "文件不含任何键（仅注释/空行），按用户文件保留".to_string()
            } else {
                format!("不含 init 写入的键（保留用户键: {}）", keys.join(", "))
            };
            actions.push(InitAction::Keep {
                path: env_path,
                why,
            });
        } else {
            let remaining: Vec<&String> = keys
                .iter()
                .filter(|k| !is_managed_env_key(k, &ours))
                .collect();
            actions.push(InitAction::RemoveEnvKeys {
                backup: next_backup_path(&env_path),
                path: env_path,
                keys: managed,
                delete_file: remaining.is_empty(),
            });
        }
    }

    actions
}

/// 从 `.env` 内容里按行移除指定键（保留其它行/注释/顺序）
fn strip_env_keys(content: &str, keys: &[String]) -> String {
    let mut out = String::with_capacity(content.len());
    for line in content.lines() {
        let trimmed = line.trim();
        let is_ours = !trimmed.is_empty()
            && !trimmed.starts_with('#')
            && trimmed
                .split_once('=')
                .map(|(k, _)| keys.iter().any(|want| want == k.trim()))
                .unwrap_or(false);
        if !is_ours {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// 执行卸载计划；`dry_run = true` 时只打印不落盘。返回实际删除/改写的文件数。
pub fn run_init_uninstall(config_dir: &Path, dry_run: bool) -> Result<usize, String> {
    let actions = plan_init_uninstall(config_dir);
    if actions.is_empty() {
        println!(
            "ℹ 没有检测到 rhermes init 生成的文件（{}）",
            config_dir.display()
        );
        return Ok(0);
    }
    let mut changed = 0usize;
    for action in actions {
        match action {
            InitAction::DeleteConfig { path, backup } => {
                if dry_run {
                    println!(
                        "[dry-run] 将先备份到 {}，再删除 {}（生成器头部命中）",
                        backup.display(),
                        path.display()
                    );
                } else {
                    if let Some(b) = backup_before_write(&path)? {
                        println!("ℹ 已备份原文件 → {}", b.display());
                    }
                    std::fs::remove_file(&path)
                        .map_err(|e| format!("删除 {} 失败: {e}", path.display()))?;
                    println!("🗑  已删除 {}（生成器生成）", path.display());
                    changed += 1;
                }
            }
            InitAction::RemoveEnvKeys {
                path,
                keys,
                delete_file,
                backup,
            } => {
                let verb = if delete_file {
                    "移除后无剩余键，将先备份再删除文件"
                } else {
                    "将按行移除并列出的键，其它行保留"
                };
                println!(
                    "🔑 {}: {}（键: {}）→ 备份 {}",
                    path.display(),
                    verb,
                    keys.join(", "),
                    backup.display()
                );
                if dry_run {
                    for k in &keys {
                        println!("    [dry-run] 将移除键: {k}");
                    }
                    continue;
                }
                if let Some(b) = backup_before_write(&path)? {
                    println!("ℹ 已备份原文件 → {}", b.display());
                }
                if delete_file {
                    std::fs::remove_file(&path)
                        .map_err(|e| format!("删除 {} 失败: {e}", path.display()))?;
                    println!("🗑  已删除 {}（移除我方键后无剩余键）", path.display());
                } else {
                    let content = std::fs::read_to_string(&path)
                        .map_err(|e| format!("读取 {} 失败: {e}", path.display()))?;
                    let kept = strip_env_keys(&content, &keys);
                    std::fs::write(&path, &kept)
                        .map_err(|e| format!("写入 {} 失败: {e}", path.display()))?;
                    let remaining = env_keys(&path);
                    println!(
                        "🧹 已移除我方键: {}；保留的键: {}",
                        keys.join(", "),
                        if remaining.is_empty() {
                            "（无，仅注释/空行）".to_string()
                        } else {
                            remaining.join(", ")
                        }
                    );
                }
                changed += 1;
            }
            InitAction::Keep { path, why } => {
                println!("⏭  保留 {}（{why}）", path.display());
            }
        }
    }
    println!(
        "ℹ 数据目录（记忆 / 技能 / 会话）不在卸载范围，请按需手动清理: {}",
        config_dir.display()
    );
    if dry_run {
        println!("（dry-run：未做任何修改）");
    }
    Ok(changed)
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
        lines.push(format!(
            "  覆盖前备份 → {}",
            next_backup_path(config_path).display()
        ));
    }
    lines.push(format!("将写入/合并密钥: {}", env_path.display()));
    if env_path.exists() {
        lines.push(format!(
            "  覆盖前备份 → {}",
            next_backup_path(&env_path).display()
        ));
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
        assert_eq!(backup_before_write(&file).unwrap(), None);

        std::fs::write(&file, "old").unwrap();
        let backup = backup_before_write(&file).unwrap().expect("应生成备份");
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), "old");
        std::fs::write(&file, "new").unwrap();
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), "old");

        let backup2 = backup_before_write(&file).unwrap().expect("应生成第二个备份");
        assert!(backup2.to_string_lossy().ends_with(".bak.1"));
        assert_eq!(std::fs::read_to_string(&backup2).unwrap(), "new");
    }

    /// S1-1：`.env` 只按行删我方固定键，用户键保留；删除前备份
    /// S1-1：`.env` 只按行删「我方键」（config.toml 里 providers 的 <NAME>_API_KEY），
    /// 用户键（如 OPENAI_API_KEY / GITHUB_TOKEN）与注释保留；改写前备份
    #[test]
    fn test_uninstall_removes_only_managed_env_keys_with_backup() {
        let dir = tempfile::tempdir().unwrap();
        // config.toml 里只有 deepseek provider（无生成器头部 → 本身会被保留）
        std::fs::write(
            dir.path().join("config.toml"),
            "[providers.deepseek]
api_key = \"sk-x\"
",
        )
        .unwrap();
        let env = dir.path().join(".env");
        let original = "# 用户注释
DEEPSEEK_API_KEY=sk-deep
OPENAI_API_KEY=user-own-key
GITHUB_TOKEN=ghp_x
";
        std::fs::write(&env, original).unwrap();

        let changed = run_init_uninstall(dir.path(), false).unwrap();
        assert_eq!(changed, 1, "应只处理 .env 一次（config 无生成器头部→保留）");

        let backup = dir.path().join(".env.bak");
        assert!(backup.exists(), "改写前必须备份");
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), original);

        let after = std::fs::read_to_string(&env).unwrap();
        assert!(!after.contains("DEEPSEEK_API_KEY"), "我方键应移除: {after}");
        // 审查 S1-1 的原始例子：没有 [providers.openai] 时 OPENAI_API_KEY 是用户键
        assert!(
            after.contains("OPENAI_API_KEY=user-own-key"),
            "用户键必须保留: {after}"
        );
        assert!(after.contains("GITHUB_TOKEN=ghp_x"), "用户键必须保留: {after}");
        assert!(after.contains("# 用户注释"), "注释应保留");
        assert!(dir.path().join("config.toml").exists(), "手写 config 必须保留");
    }

    /// 没有 config.toml（或其中没有 providers）时，`.env` 里的任何键都不删
    #[test]
    fn test_uninstall_without_config_deletes_no_env_keys() {
        let dir = tempfile::tempdir().unwrap();
        let env = dir.path().join(".env");
        std::fs::write(&env, "DEEPSEEK_API_KEY=sk-deep
OPENAI_API_KEY=o
").unwrap();
        let changed = run_init_uninstall(dir.path(), false).unwrap();
        assert_eq!(changed, 0);
        assert_eq!(
            std::fs::read_to_string(&env).unwrap(),
            "DEEPSEEK_API_KEY=sk-deep
OPENAI_API_KEY=o
",
            "无 config 时无法确认归属 → 一律保留"
        );
        assert!(!dir.path().join(".env.bak").exists(), "未改动就不该备份");
    }

    /// 只有我方键 → 移除后无剩余键 → 删文件，但先备份
    #[test]
    fn test_uninstall_deletes_env_only_when_no_keys_left() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "[providers.deepseek]
api_key = \"sk-x\"
",
        )
        .unwrap();
        let env = dir.path().join(".env");
        let original = "DEEPSEEK_API_KEY=sk
";
        std::fs::write(&env, original).unwrap();
        run_init_uninstall(dir.path(), false).unwrap();
        assert!(!env.exists(), "只有我方键时应删除文件");
        assert_eq!(
            std::fs::read_to_string(dir.path().join(".env.bak")).unwrap(),
            original
        );
    }

    #[test]
    fn test_env_with_comments_only_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let env = dir.path().join(".env");
        std::fs::write(&env, "# 只有注释\n\n").unwrap();
        let actions = plan_init_uninstall(dir.path());
        assert!(matches!(&actions[0], InitAction::Keep { why, .. } if why.contains("仅注释")));

        run_init_uninstall(dir.path(), false).unwrap();
        assert!(env.exists(), "仅注释的 .env 必须保留");
        assert!(!dir.path().join(".env.bak").exists(), "未改动就不该产生备份");
    }

    /// 用户手写 config 保留；生成器 config 删除前备份
    #[test]
    fn test_config_uninstall_backs_up_then_deletes_only_ours() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.toml");
        std::fs::write(&cfg, "[api]\nmodel = \"mine\"\n").unwrap();
        let actions = plan_init_uninstall(dir.path());
        assert!(matches!(&actions[0], InitAction::Keep { .. }));
        run_init_uninstall(dir.path(), false).unwrap();
        assert!(cfg.exists(), "手写 config 必须保留");

        let dir2 = tempfile::tempdir().unwrap();
        let cfg2 = dir2.path().join("config.toml");
        let content = format!("{CONFIG_MARKER}\n[api]\nmodel = \"x\"\n");
        std::fs::write(&cfg2, &content).unwrap();
        run_init_uninstall(dir2.path(), false).unwrap();
        assert!(!cfg2.exists(), "生成器 config 应删除");
        assert_eq!(
            std::fs::read_to_string(dir2.path().join("config.toml.bak")).unwrap(),
            content,
            "删除前必须备份"
        );
    }

    /// dry-run：不备份、不删、不改，输出新语义（按行删键）
    #[test]
    fn test_uninstall_dry_run_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.toml");
        let env = dir.path().join(".env");
        std::fs::write(&cfg, format!("{CONFIG_MARKER}\n")).unwrap();
        std::fs::write(&env, "DEEPSEEK_API_KEY=sk\nOPENAI_API_KEY=other-tool\n").unwrap();
        let before_env = std::fs::read_to_string(&env).unwrap();

        let changed = run_init_uninstall(dir.path(), true).unwrap();
        assert_eq!(changed, 0);
        assert!(cfg.exists() && env.exists());
        assert_eq!(std::fs::read_to_string(&env).unwrap(), before_env);
        assert!(!dir.path().join("config.toml.bak").exists());
        assert!(!dir.path().join(".env.bak").exists());
    }

    /// 25：备份抢占式创建 —— 已存在的 .bak 不会被覆盖
    #[test]
    fn test_backup_is_atomic_and_never_clobbers() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("config.toml");
        std::fs::write(&target, "new-content").unwrap();
        std::fs::write(dir.path().join("config.toml.bak"), "existing-backup").unwrap();

        let backup = backup_before_write(&target).unwrap().expect("应生成备份");
        assert!(backup.to_string_lossy().ends_with(".bak.1"), "{backup:?}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("config.toml.bak")).unwrap(),
            "existing-backup",
            "已有 .bak 不得被覆盖"
        );
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), "new-content");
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

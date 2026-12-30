//! MCP 配置导入 — 解析标准 JSON 格式并写入 config.toml
//!
//! 支持从文件导入或交互粘贴 JSON 内容。
//!
//! 支持的 JSON 格式：
//! ```json
//! {
//!   "mcpServers": {
//!     "server-name": {
//!       "type": "http",
//!       "url": "https://...",
//!       "headers": { "Authorization": "Bearer xxx" },
//!       "command": "npx",
//!       "args": ["..."],
//!       "env": { "KEY": "VALUE" }
//!     }
//!   }
//! }
//! ```

use std::collections::HashMap;
use std::io::Write;
use std::path::Path;

use crate::core::{Config, McpServerConfig};

/// 以「保留原文（含用户手写注释/顺序）」的方式编辑 config.toml
///
/// 用 `toml_edit` 做点式修改：只动 `mcp.enabled` / `mcp.servers.<name>`，
/// 其余文本逐字保留（此前 `Config::save` 会整份重写、抹掉所有注释）。
pub(crate) fn edit_config_preserving(
    config_path: &Path,
    edit: impl FnOnce(&mut toml_edit::DocumentMut) -> Result<(), String>,
) -> Result<(), String> {
    let text = match std::fs::read_to_string(config_path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("读取配置失败: {e}")),
    };
    let mut doc: toml_edit::DocumentMut = if text.trim().is_empty() {
        toml_edit::DocumentMut::new()
    } else {
        text.parse()
            .map_err(|e| format!("解析 config.toml 失败（不覆盖原文件）: {e}"))?
    };
    edit(&mut doc)?;
    std::fs::write(config_path, doc.to_string()).map_err(|e| format!("保存配置失败: {e}"))
}

/// McpServerConfig → toml_edit 值
fn server_item(sc: &McpServerConfig) -> Result<toml_edit::Item, String> {
    let text = toml::to_string(sc).map_err(|e| format!("序列化 MCP Server 失败: {e}"))?;
    let doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e| format!("转换 MCP Server 为 TOML 失败: {e}"))?;
    Ok(toml_edit::Item::Table(doc.as_table().clone()))
}

/// 确保 `mcp` / `mcp.servers` 表存在并返回 servers 表的可变引用
fn mcp_servers_table<'a>(
    doc: &'a mut toml_edit::DocumentMut,
) -> Result<&'a mut toml_edit::Table, String> {
    if !doc.contains_key("mcp") {
        doc["mcp"] = toml_edit::Item::Table(toml_edit::Table::new());
    }
    let mcp = doc["mcp"]
        .as_table_mut()
        .ok_or_else(|| "config.toml 的 [mcp] 不是表".to_string())?;
    if !mcp.contains_key("servers") {
        mcp["servers"] = toml_edit::Item::Table(toml_edit::Table::new());
    }
    mcp["servers"]
        .as_table_mut()
        .ok_or_else(|| "config.toml 的 [mcp.servers] 不是表".to_string())
}

/// 全量替换 servers（setup 用：先清空再写入，保留其它配置与注释）
pub(crate) fn replace_servers_preserving(
    config_path: &Path,
    servers: &[(String, McpServerConfig)],
    enabled: bool,
) -> Result<(), String> {
    edit_config_preserving(config_path, |doc| {
        if !doc.contains_key("mcp") {
            doc["mcp"] = toml_edit::Item::Table(toml_edit::Table::new());
        }
        doc["mcp"]["enabled"] = toml_edit::value(enabled);
        let table = mcp_servers_table(doc)?;
        table.clear();
        for (name, sc) in servers {
            table[name.as_str()] = server_item(sc)?;
        }
        Ok(())
    })
}

/// 写入一批 MCP Server（点式替换，保留其它文本）
pub(crate) fn write_servers_preserving(
    config_path: &Path,
    servers: &[(String, McpServerConfig)],
    enabled: bool,
) -> Result<(), String> {
    edit_config_preserving(config_path, |doc| {
        if !doc.contains_key("mcp") {
            doc["mcp"] = toml_edit::Item::Table(toml_edit::Table::new());
        }
        doc["mcp"]["enabled"] = toml_edit::value(enabled);
        let table = mcp_servers_table(doc)?;
        for (name, sc) in servers {
            table[name.as_str()] = server_item(sc)?;
        }
        Ok(())
    })
}

/// 导入标准 JSON 配置文件
///
/// `dry_run = true`：只打印将要导入/覆盖的 Server 与备份目标，不落盘。
pub fn import_from_file(
    json_path: &str,
    config_path: &Path,
    force: bool,
    dry_run: bool,
) -> Result<(), String> {
    let content = std::fs::read_to_string(json_path).map_err(|e| format!("读取文件失败: {e}"))?;
    parse_and_import(&content, config_path, force, dry_run)
}

/// 交互式粘贴 JSON 配置
///
/// 用系统编辑器（记事本/vim）打开临时文件，用户粘贴 JSON 后保存即可。
pub fn import_interactive(config_path: &Path, force: bool, dry_run: bool) -> Result<(), String> {
    if dry_run {
        println!("ℹ 交互粘贴模式不支持 --dry-run；请改用 `rhermes mcp import <file> --dry-run`");
        return Ok(());
    }
    import_interactive_inner(config_path, force)
}

fn import_interactive_inner(config_path: &Path, force: bool) -> Result<(), String> {
    println!("┌────────────────────────────────────────────┐");
    println!("│     📥 MCP 配置粘贴导入                      │");
    println!("├────────────────────────────────────────────┤");
    println!("│  将打开系统文本编辑器，请粘贴 JSON 配置后    │");
    println!("│  保存并关闭编辑器（File → Save → Exit）。    │");
    println!("│                                            │");
    println!("│  格式示例:                                  │");
    println!("│  {{\"mcpServers\":{{                          │");
    println!("│    \"name\":{{\"url\":\"...\",\"headers\":{{}}}}  │");
    println!("│  }}}}                                       │");
    println!("└────────────────────────────────────────────┘");
    println!();

    // 创建临时文件写入模板
    let tmp_path = std::env::temp_dir().join("rhermes-mcp-import.json");
    let template = "{\n  \"mcpServers\": {\n    \"server-name\": {\n      \"type\": \"http\",\n      \"url\": \"https://...\",\n      \"headers\": {\n        \"Authorization\": \"Bearer xxx\"\n      }\n    }\n  }\n}\n";
    let mut file =
        std::fs::File::create(&tmp_path).map_err(|e| format!("创建临时文件失败: {e}"))?;
    file.write_all(template.as_bytes())
        .map_err(|e| format!("写入模板失败: {e}"))?;
    drop(file);

    // 用系统编辑器打开
    if let Err(e) = open_editor(&tmp_path) {
        return Err(format!("打开编辑器失败: {e}"));
    }

    // 读取编辑后的内容
    let content =
        std::fs::read_to_string(&tmp_path).map_err(|e| format!("读取编辑内容失败: {e}"))?;

    // 清理临时文件
    let _ = std::fs::remove_file(&tmp_path);

    let trimmed = content.trim();
    if trimmed.is_empty() || trimmed == template.trim() {
        return Err("内容未修改或为空".into());
    }

    parse_and_import(trimmed, config_path, force, false)
}

/// 跨平台打开系统编辑器
#[cfg(target_os = "windows")]
fn open_editor(path: &Path) -> Result<(), String> {
    let status = std::process::Command::new("notepad")
        .arg(path)
        .status()
        .map_err(|e| format!("启动记事本失败: {e}"))?;
    if !status.success() {
        return Err("编辑器未正常退出".into());
    }
    Ok(())
}

#[cfg(not(target_os = "windows"))]
fn open_editor(path: &Path) -> Result<(), String> {
    let editor = std::env::var("EDITOR").unwrap_or_else(|_| "vim".into());
    let status = std::process::Command::new(&editor)
        .arg(path)
        .status()
        .map_err(|e| format!("启动编辑器失败: {e}"))?;
    if !status.success() {
        return Err("编辑器未正常退出".into());
    }
    Ok(())
}

/// 解析 JSON 内容并导入到配置
fn parse_and_import(content: &str, config_path: &Path, force: bool, dry_run: bool) -> Result<(), String> {
    let json: serde_json::Value =
        serde_json::from_str(content).map_err(|e| format!("JSON 解析失败: {e}"))?;

    let servers_obj = json
        .get("mcpServers")
        .and_then(|v| v.as_object())
        .ok_or_else(|| "JSON 中缺少 'mcpServers' 字段".to_string())?;

    if servers_obj.is_empty() {
        return Err("mcpServers 为空".into());
    }

    let mut config = Config::load(config_path).unwrap_or_default();
    let mut imported: Vec<String> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    let mut overwritten: Vec<String> = Vec::new();

    for (name, server_json) in servers_obj {
        if config.mcp.servers.contains_key(name) {
            if force {
                // 覆盖模式：先移除再插入
                config.mcp.servers.remove(name);
                match parse_mcp_server(server_json) {
                    Ok(sc) => {
                        config.mcp.servers.insert(name.clone(), sc);
                        overwritten.push(name.clone());
                    }
                    Err(e) => {
                        skipped.push(format!("{name} ({e})"));
                    }
                }
            } else {
                skipped.push(name.clone());
            }
            continue;
        }
        match parse_mcp_server(server_json) {
            Ok(sc) => {
                config.mcp.servers.insert(name.clone(), sc);
                imported.push(name.clone());
            }
            Err(e) => {
                skipped.push(format!("{name} ({e})"));
            }
        }
    }

    if !imported.is_empty() || !overwritten.is_empty() {
        config.mcp.enabled = true;
    }

    if dry_run {
        println!();
        println!("🔍 mcp import --dry-run（不会写入任何文件）");
        for name in &imported {
            println!("  + 将导入 Server: {name}");
        }
        for name in &overwritten {
            println!("  ~ 将覆盖 Server: {name}");
        }
        for name in &skipped {
            println!("  ⏭ 跳过: {name}");
        }
        println!("  将写入配置: {}", config_path.display());
        if config_path.exists() {
            println!(
                "  覆盖前备份 → {}",
                crate::install_ops::next_backup_path(config_path).display()
            );
        }
        println!("  （dry-run：未做任何修改）");
        return Ok(());
    }

    // 覆盖已有配置前先备份（<path>.bak / .bak.N）
    if let Some(backup) = crate::install_ops::backup_before_write(config_path)
        .map_err(|e| format!("备份配置失败: {e}"))?
    {
        println!("ℹ 已备份原配置 → {}", backup.display());
    }
    // 只改 [mcp] 相关键，保留用户手写注释与其它配置（toml_edit 点式编辑）
    let mut to_write: Vec<(String, McpServerConfig)> = Vec::new();
    for name in imported.iter().chain(overwritten.iter()) {
        if let Some(sc) = config.mcp.servers.get(name) {
            to_write.push((name.clone(), sc.clone()));
        }
    }
    write_servers_preserving(config_path, &to_write, config.mcp.enabled)?;

    // 打印结果
    println!();
    println!("┌────────────────────────────────────────────┐");
    println!("│          📥 MCP 导入完成！                   │");
    println!("├────────────────────────────────────────────┤");
    if !imported.is_empty() {
        println!("│  ✅ 成功导入:");
        for name in &imported {
            println!("│     · {name}");
        }
    }
    if !overwritten.is_empty() {
        println!("│  🔄 已覆盖:");
        for name in &overwritten {
            println!("│     · {name}");
        }
    }
    if !skipped.is_empty() {
        println!("│  ⏭️ 跳过:");
        for name in &skipped {
            println!("│     · {name}");
        }
    }
    println!(
        "│  MCP 状态: {}",
        if config.mcp.enabled {
            "✅ 已启用"
        } else {
            "⏹ 已禁用"
        }
    );
    println!("│  已配置 Server: {} 个", config.mcp.servers.len());
    println!("│  🔄 重启程序后生效                          │");
    println!("└────────────────────────────────────────────┘");

    Ok(())
}

/// 解析单个 MCP Server 配置
fn parse_mcp_server(server: &serde_json::Value) -> Result<McpServerConfig, String> {
    let mut sc = McpServerConfig {
        command: None,
        args: Vec::new(),
        env: HashMap::new(),
        url: None,
        message_url: None,
        headers: HashMap::new(),
        server_type: String::new(),
        parallel_safe: false,
        tool_parallel_safe: std::collections::HashMap::new(),
    };

    // 判断类型
    let server_type = server.get("type").and_then(|v| v.as_str()).unwrap_or("");
    sc.server_type = server_type.to_string();

    // URL（HTTP 或 SSE 模式）
    if let Some(url) = server.get("url").and_then(|v| v.as_str()) {
        sc.url = Some(url.to_string());
    }

    // message_url（消息发送地址，Direct 模式使用）
    if let Some(msg_url) = server
        .get("messageUrl")
        .or_else(|| server.get("message_url"))
        .and_then(|v| v.as_str())
    {
        if !msg_url.is_empty() {
            sc.message_url = Some(msg_url.to_string());
        }
    }

    // Headers（HTTP 模式）
    if let Some(headers) = server.get("headers").and_then(|v| v.as_object()) {
        for (k, v) in headers {
            if let Some(val) = v.as_str() {
                sc.headers.insert(k.clone(), val.to_string());
            }
        }
    }

    // Command + Args（stdio 模式）
    if let Some(cmd) = server.get("command").and_then(|v| v.as_str()) {
        sc.command = Some(cmd.to_string());
    }
    if let Some(args) = server.get("args").and_then(|v| v.as_array()) {
        for arg in args {
            if let Some(s) = arg.as_str() {
                sc.args.push(s.to_string());
            }
        }
    }

    // 环境变量
    if let Some(env) = server.get("env").and_then(|v| v.as_object()) {
        for (k, v) in env {
            if let Some(val) = v.as_str() {
                sc.env.insert(k.clone(), val.to_string());
            }
        }
    }

    // 验证：至少需要有 url 或 command
    if sc.url.is_none() && sc.command.is_none() {
        return Err("缺少 url 或 command 字段".to_string());
    }

    Ok(sc)
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_http_server() {
        let json = serde_json::json!({
            "type": "http",
            "url": "https://example.com/mcp",
            "headers": { "Authorization": "Bearer test123" }
        });
        let config = parse_mcp_server(&json).unwrap();
        assert_eq!(config.url.unwrap(), "https://example.com/mcp");
        assert_eq!(
            config.headers.get("Authorization").unwrap(),
            "Bearer test123"
        );
        assert_eq!(config.server_type, "http");
    }

    #[test]
    fn test_parse_stdio_server() {
        let json = serde_json::json!({
            "command": "npx",
            "args": ["-y", "@modelcontextprotocol/server-github"],
            "env": { "GITHUB_TOKEN": "ghp_xxx" }
        });
        let config = parse_mcp_server(&json).unwrap();
        assert_eq!(config.command.unwrap(), "npx");
        assert_eq!(config.args.len(), 2);
        assert_eq!(config.env.get("GITHUB_TOKEN").unwrap(), "ghp_xxx");
    }

    #[test]
    fn test_parse_missing_url_and_command() {
        let json = serde_json::json!({});
        let result = parse_mcp_server(&json);
        assert!(result.is_err());
    }

    #[test]
    fn test_import_empty_servers() {
        let json = serde_json::json!({ "mcpServers": {} });
        assert!(parse_mcp_servers_only(&json).is_err());
    }

    fn parse_mcp_servers_only(json: &serde_json::Value) -> Result<(), String> {
        let servers = json
            .get("mcpServers")
            .and_then(|v| v.as_object())
            .ok_or_else(|| "缺少 mcpServers".to_string())?;
        if servers.is_empty() {
            return Err("为空".into());
        }
        Ok(())
    }

    fn servers_json(path: &std::path::Path) {
        std::fs::write(
            path,
            r#"{"mcpServers":{
                "alpha":{"command":"npx","args":["-y","alpha-server"]},
                "beta":{"command":"npx","args":["-y","beta-server"]}
            }}"#,
        )
        .unwrap();
    }

    /// mcp import --dry-run：不创建/不改动配置文件
    #[test]
    fn test_import_dry_run_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let json = dir.path().join("servers.json");
        servers_json(&json);
        let config_path = dir.path().join("config.toml");

        import_from_file(json.to_str().unwrap(), &config_path, false, true).unwrap();
        assert!(!config_path.exists(), "dry-run 不得创建配置文件");

        std::fs::write(&config_path, "# 用户自己的配置
[api]
model = \"mine\"
").unwrap();
        let before = std::fs::read_to_string(&config_path).unwrap();
        import_from_file(json.to_str().unwrap(), &config_path, false, true).unwrap();
        assert_eq!(
            std::fs::read_to_string(&config_path).unwrap(),
            before,
            "dry-run 不得修改已有配置"
        );
        assert!(!dir.path().join("config.toml.bak").exists());
    }

    /// 真实导入：覆盖前生成备份，且导入内容正确
    #[test]
    fn test_import_backs_up_before_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let json = dir.path().join("servers.json");
        servers_json(&json);
        let config_path = dir.path().join("config.toml");

        Config::default().save(&config_path).unwrap();
        let before = std::fs::read_to_string(&config_path).unwrap();

        import_from_file(json.to_str().unwrap(), &config_path, false, false).unwrap();

        let backup = dir.path().join("config.toml.bak");
        assert!(backup.exists(), "覆盖前应生成 .bak 备份");
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), before);

        let cfg = Config::load(&config_path).unwrap();
        assert!(cfg.mcp.servers.contains_key("alpha"));
        assert!(cfg.mcp.servers.contains_key("beta"));
        assert!(cfg.mcp.enabled);
    }

    /// mcp remove：只移除指定条目，不碰其它 Server；dry-run 不改文件
    #[test]
    fn test_remove_only_target_server() {
        let dir = tempfile::tempdir().unwrap();
        let json = dir.path().join("servers.json");
        servers_json(&json);
        let config_path = dir.path().join("config.toml");
        import_from_file(json.to_str().unwrap(), &config_path, false, false).unwrap();

        remove_mcp_server(&config_path, "alpha", true).unwrap();
        let cfg = Config::load(&config_path).unwrap();
        assert!(cfg.mcp.servers.contains_key("alpha"), "dry-run 不得删除");

        remove_mcp_server(&config_path, "alpha", false).unwrap();
        let cfg = Config::load(&config_path).unwrap();
        assert!(!cfg.mcp.servers.contains_key("alpha"));
        assert!(
            cfg.mcp.servers.contains_key("beta"),
            "不应删除不属于本次移除的其它 Server"
        );
        let has_backup = std::fs::read_dir(dir.path()).unwrap().any(|e| {
            e.ok()
                .map(|e| e.file_name().to_string_lossy().starts_with("config.toml.bak"))
                .unwrap_or(false)
        });
        assert!(has_backup, "删除写回前应备份配置");
    }
}

/// 删除某个 MCP Server（只移除指定条目，不动其它 Server / 其它配置）
///
/// - `dry_run = true`：只打印将删除的条目与备份目标，不落盘
/// - 写入前备份 config.toml
pub fn remove_mcp_server(config_path: &Path, name: &str, dry_run: bool) -> Result<(), String> {
    let config = Config::load(config_path).map_err(|e| format!("配置加载失败: {e}"))?;
    if !config.mcp.servers.contains_key(name) {
        println!("⚠ 未找到 MCP Server「{name}」");
        return Ok(());
    }
    if dry_run {
        println!("🔍 mcp remove --dry-run（不会写入任何文件）");
        println!("  将删除 Server: {name}（其它 Server 与配置保持不变）");
        println!("  将写入配置: {}", config_path.display());
        if config_path.exists() {
            println!(
                "  覆盖前备份 → {}",
                crate::install_ops::next_backup_path(config_path).display()
            );
        }
        println!("  （dry-run：未做任何修改）");
        return Ok(());
    }
    if let Some(backup) = crate::install_ops::backup_before_write(config_path)
        .map_err(|e| format!("备份配置失败: {e}"))?
    {
        println!("ℹ 已备份原配置 → {}", backup.display());
    }
    edit_config_preserving(config_path, |doc| {
        let Some(mcp) = doc.get_mut("mcp").and_then(|m| m.as_table_mut()) else {
            return Ok(());
        };
        let Some(servers) = mcp.get_mut("servers").and_then(|s| s.as_table_mut()) else {
            return Ok(());
        };
        servers.remove(name);
        Ok(())
    })?;
    println!("✅ 已删除 MCP Server「{name}」");
    Ok(())
}

//! RHermes 作为 MCP server（stdio JSON-RPC 2.0）
//!
//! 用法（客户端 mcpServers 配置）：
//! ```json
//! {"mcpServers":{"rhermes":{"command":"rhermes","args":["mcp","serve"]}}}
//! ```
//!
//! 只暴露**只读/低危**工具子集（见 [`EXPOSED_TOOLS`]）：绝不包含 run_command /
//! run_commands / write_file / 插件等写或执行类工具。工具本身的校验照旧生效
//! （如 read_file 的工作区边界与受保护文件检查）。
//!
//! framing：一行一条 JSON-RPC 消息（JSON-RPC over stdio，无 Content-Length 头）。

use std::path::Path;

use serde_json::{Value, json};

use crate::tools::ToolRegistry;

/// 暴露给 MCP 客户端的工具白名单（只读/低危）
pub const EXPOSED_TOOLS: &[&str] = &[
    "read_file",
    "search_content",
    "glob",
    "web_search",
    "web_fetch",
    "get_current_time",
    "skill_list",
    "kb_list",
];

/// MCP server 状态：一份按白名单裁剪的工具注册表
pub struct McpServerState {
    registry: ToolRegistry,
}

impl McpServerState {
    pub fn new(registry: ToolRegistry) -> Self {
        Self { registry }
    }

    /// 从配置构建（内置工具注册表，白名单过滤在 list/call 时生效）
    pub fn from_config(config: &crate::core::Config) -> Self {
        Self::new(crate::tools::builtin_registry(config))
    }
}

/// 构造 JSON-RPC 成功响应
fn ok_response(id: &Value, result: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string()
}

/// 构造 JSON-RPC 错误响应
fn err_response(id: &Value, code: i64, message: &str) -> String {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
        .to_string()
}

/// tools/list：白名单工具 → MCP 工具定义（inputSchema 复用现有 schema）
fn tools_list_result(state: &McpServerState) -> Value {
    let mut tools = Vec::new();
    for name in EXPOSED_TOOLS {
        let Some(tool) = state.registry.get(name) else {
            // 注册表里没有（例如按配置条件注册）就跳过
            continue;
        };
        let schema = crate::api::param_defs_to_json(tool.parameters());
        tools.push(json!({
            "name": tool.name(),
            "description": tool.description(),
            "inputSchema": schema,
        }));
    }
    json!({ "tools": tools })
}

/// tools/call：只允许白名单；参数原样交给工具 execute
async fn tools_call_result(state: &McpServerState, params: &Value) -> Value {
    let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
    if !EXPOSED_TOOLS.contains(&name) {
        return json!({
            "content": [{"type": "text", "text": format!(
                "⛔ 工具 '{name}' 未通过 MCP server 暴露（仅只读工具可用）"
            )}],
            "isError": true,
        });
    }
    let Some(tool) = state.registry.get(name) else {
        return json!({
            "content": [{"type": "text", "text": format!("工具 '{name}' 不存在")}],
            "isError": true,
        });
    };
    let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
    match tool.execute(args).await {
        Ok(text) => json!({
            "content": [{"type": "text", "text": text}],
            "isError": false,
        }),
        Err(e) => json!({
            "content": [{"type": "text", "text": e.to_string()}],
            "isError": true,
        }),
    }
}

/// 处理一条 JSON-RPC 消息；返回要写回的响应（通知类返回 None）
pub async fn handle_message(state: &McpServerState, raw: &str) -> Option<String> {
    let msg: Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(e) => return Some(err_response(&Value::Null, -32700, &format!("Parse error: {e}"))),
    };
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(|v| v.as_str());
    let Some(method) = method else {
        // 没有 method：如果是响应（客户端回包）就忽略；否则按无效请求处理
        return match id {
            Some(id) => Some(err_response(&id, -32600, "Invalid Request: missing method")),
            None => None,
        };
    };
    let params = msg.get("params").cloned().unwrap_or(Value::Null);

    // 通知（无 id）：只允许 initialized 等，不回复
    let Some(id) = id else {
        tracing::debug!("[mcp-server] 收到通知: {method}");
        return None;
    };

    match method {
        "initialize" => {
            let protocol = params
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or("2024-11-05");
            Some(ok_response(
                &id,
                json!({
                    "protocolVersion": protocol,
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "rhermes",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }),
            ))
        }
        "ping" => Some(ok_response(&id, json!({}))),
        "tools/list" => Some(ok_response(&id, tools_list_result(state))),
        "tools/call" => Some(ok_response(&id, tools_call_result(state, &params).await)),
        other => Some(err_response(
            &id,
            -32601,
            &format!("Method not found: {other}"),
        )),
    }
}

/// 处理多行输入（测试用）：逐行解析，按顺序收集响应
pub async fn handle_input(state: &McpServerState, input: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in input.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(resp) = handle_message(state, line).await {
            out.push(resp);
        }
    }
    out
}

/// stdio 主循环：一行一条 JSON-RPC，读一行写一行（立即 flush）
pub async fn serve(config_path: &Path) -> Result<(), String> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let config = crate::core::Config::load(config_path).unwrap_or_default();
    let _ = crate::tools::set_global_config(config.clone());
    crate::tools::set_workspace(config.agent.workspace.clone());

    let state = McpServerState::from_config(&config);
    tracing::info!(
        "[mcp-server] 已启动（stdio），暴露工具: {}",
        EXPOSED_TOOLS.join(", ")
    );

    let mut stdin = BufReader::new(tokio::io::stdin()).lines();
    let mut stdout = tokio::io::stdout();
    while let Some(line) = stdin.next_line().await.map_err(|e| e.to_string())? {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(resp) = handle_message(&state, line).await {
            stdout
                .write_all(resp.as_bytes())
                .await
                .map_err(|e| e.to_string())?;
            stdout.write_all(b"\n").await.map_err(|e| e.to_string())?;
            stdout.flush().await.map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> McpServerState {
        McpServerState::from_config(&crate::core::Config::default())
    }

    #[tokio::test]
    async fn test_initialize_and_ping() {
        let resp = handle_input(
            &state(),
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
        )
        .await;
        // 通知不应产生响应：2 条响应（initialize + ping）
        assert_eq!(resp.len(), 2, "实际: {resp:?}");
        let init: Value = serde_json::from_str(&resp[0]).unwrap();
        assert_eq!(init["jsonrpc"], "2.0");
        assert_eq!(init["id"], 1);
        assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
        assert!(init["result"]["capabilities"]["tools"].is_object());
        assert_eq!(init["result"]["serverInfo"]["name"], "rhermes");

        let ping: Value = serde_json::from_str(&resp[1]).unwrap();
        assert_eq!(ping["id"], 2);
        assert!(ping["result"].is_object());
    }

    #[tokio::test]
    async fn test_tools_list_only_readonly_whitelist() {
        let resp = handle_message(&state(), r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#)
            .await
            .expect("应返回响应");
        let v: Value = serde_json::from_str(&resp).unwrap();
        let tools = v["result"]["tools"].as_array().expect("应有 tools");
        assert!(tools.len() >= 4, "至少暴露 4 个工具: {tools:?}");
        let names: Vec<&str> = tools
            .iter()
            .map(|t| t["name"].as_str().unwrap_or(""))
            .collect();
        for must in ["read_file", "search_content", "web_search", "get_current_time"] {
            assert!(names.contains(&must), "缺少 {must}: {names:?}");
        }
        // 绝不含写/执行类工具
        for forbidden in [
            "run_command",
            "run_commands",
            "write_file",
            "run_plugin",
            "skill_create",
            "memory",
            "delegate_task",
        ] {
            assert!(
                !names.contains(&forbidden),
                "不应暴露 {forbidden}: {names:?}"
            );
        }
        // inputSchema 是对象 schema
        let read = tools
            .iter()
            .find(|t| t["name"] == "read_file")
            .expect("应有 read_file");
        assert_eq!(read["inputSchema"]["type"], "object");
        assert!(read["inputSchema"]["properties"]["path"].is_object());
    }

    #[tokio::test]
    async fn test_tools_call_allowed_and_rejected() {
        // 白名单工具：get_current_time 不依赖网络/工作区
        let resp = handle_message(
            &state(),
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"get_current_time","arguments":{}}}"#,
        )
        .await
        .unwrap();
        let v: Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(v["result"]["isError"], false, "实际: {v}");
        assert!(v["result"]["content"][0]["text"].as_str().unwrap().contains("UTC"));

        // 非白名单工具：拒绝且 isError=true
        let resp = handle_message(
            &state(),
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"run_command","arguments":{"command":"echo hi"}}}"#,
        )
        .await
        .unwrap();
        let v: Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(v["result"]["isError"], true);
        assert!(
            v["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("未通过 MCP server 暴露")
        );
    }

    #[tokio::test]
    async fn test_unknown_method_and_parse_error() {
        let resp = handle_message(&state(), r#"{"jsonrpc":"2.0","id":6,"method":"bogus"}"#)
            .await
            .unwrap();
        let v: Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(v["error"]["code"], -32601);
        assert!(v["error"]["message"].as_str().unwrap().contains("bogus"));

        // 坏 JSON → -32700
        let resp = handle_message(&state(), "{not json").await.unwrap();
        let v: Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(v["error"]["code"], -32700);
    }

    /// framing：一行一条消息，空行忽略，顺序保持
    #[tokio::test]
    async fn test_line_delimited_framing() {
        let input = "\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n";
        let resp = handle_input(&state(), input).await;
        assert_eq!(resp.len(), 2);
        let a: Value = serde_json::from_str(&resp[0]).unwrap();
        let b: Value = serde_json::from_str(&resp[1]).unwrap();
        assert_eq!(a["id"], 1);
        assert_eq!(b["id"], 2);
    }
}

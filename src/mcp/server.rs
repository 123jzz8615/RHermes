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
//! 协议层错误（未知方法 / 非法参数 / 非法请求）走 JSON-RPC error；只有工具
//! **执行期**失败才用 `isError: true` 的 CallToolResult。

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

/// 服务端声明支持的 MCP 协议版本（按新→旧排列；不在列表里就回最新一个）
pub const SUPPORTED_PROTOCOLS: &[&str] = &["2024-11-05"];

/// 单条 tool 结果文本上限（防止一个大文件/网页把 stdio 冲爆）
pub const MAX_TOOL_TEXT_CHARS: usize = 20_000;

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

/// 校验 tools/call 参数（协议级）：返回 (tool, arguments) 或 Invalid params 说明
fn validate_tools_call(params: &Value) -> Result<(String, Value), String> {
    let name = params
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "tools/call 缺少 name 字符串".to_string())?;
    if name.is_empty() {
        return Err("tools/call 的 name 不能为空".into());
    }
    if !EXPOSED_TOOLS.contains(&name) {
        return Err(format!(
            "工具 '{name}' 未通过 MCP server 暴露（仅只读工具可用）"
        ));
    }
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    if !arguments.is_object() {
        return Err("tools/call 的 arguments 必须是对象".into());
    }
    Ok((name.to_string(), arguments))
}

/// 工具结果文本截断到 [`MAX_TOOL_TEXT_CHARS`]（返回 (文本, 是否截断)）
fn cap_tool_text(text: String) -> (String, bool) {
    if text.chars().count() <= MAX_TOOL_TEXT_CHARS {
        return (text, false);
    }
    let head: String = text.chars().take(MAX_TOOL_TEXT_CHARS).collect();
    (
        format!("{head}
…[结果超过 {MAX_TOOL_TEXT_CHARS} 字符，已截断]"),
        true,
    )
}

/// 执行 train 工具（执行期错误 → isError: true）
async fn tools_call_result(state: &McpServerState, name: &str, args: Value) -> Value {
    let Some(tool) = state.registry.get(name) else {
        // 白名单里但注册表没有：按执行期错误处理（配置/依赖问题）
        return json!({
            "content": [{"type": "text", "text": format!("工具 '{name}' 不存在")}],
            "isError": true,
        });
    };
    let text = match tool.execute(args).await {
        Ok(text) => text,
        Err(e) => {
            return json!({
                "content": [{"type": "text", "text": e.to_string()}],
                "isError": true,
            })
        }
    };
    let (text, truncated) = cap_tool_text(text);
    json!({
        "content": [{"type": "text", "text": text}],
        "isError": false,
        "truncated": truncated,
    })
}

/// 处理单条（非批量）JSON-RPC 消息
async fn handle_single(state: &McpServerState, msg: Value) -> Option<String> {
    // B22：校验 "jsonrpc":"2.0"（缺省或错误版本按 Invalid Request 处理）
    if msg.get("jsonrpc").and_then(|v| v.as_str()) != Some("2.0") {
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        return Some(err_response(&id, -32600, "Invalid Request: jsonrpc 必须为 \"2.0\""));
    }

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
            // 服务端声明自己的支持列表：客户端版本受支持就沿用，否则回最新支持版本
            let client_version = params.get("protocolVersion").and_then(|v| v.as_str());
            let chosen = client_version
                .filter(|v| SUPPORTED_PROTOCOLS.contains(v))
                .unwrap_or(SUPPORTED_PROTOCOLS[0]);
            Some(ok_response(
                &id,
                json!({
                    "protocolVersion": chosen,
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
        "tools/call" => match validate_tools_call(&params) {
            Ok((name, args)) => {
                let result = tools_call_result(state, &name, args).await;
                Some(ok_response(&id, result))
            }
            // 参数级错误：JSON-RPC Invalid params（不是 CallToolResult.isError）
            Err(message) => Some(err_response(&id, -32602, &message)),
        },
        other => Some(err_response(
            &id,
            -32601,
            &format!("Method not found: {other}"),
        )),
    }
}

/// 处理一条 JSON-RPC 消息（含批量数组）；通知返回 None
pub async fn handle_message(state: &McpServerState, raw: &str) -> Option<String> {
    let msg: Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(e) => return Some(err_response(&Value::Null, -32700, &format!("Parse error: {e}"))),
    };
    // B21：批量数组逐条处理（JSON-RPC 2.0 batch），不能静默不回
    if let Value::Array(items) = msg {
        if items.is_empty() {
            return Some(err_response(&Value::Null, -32600, "Invalid Request: 空批量"));
        }
        let mut responses: Vec<Value> = Vec::new();
        for item in items {
            if let Some(resp) = handle_single(state, item).await {
                match serde_json::from_str::<Value>(&resp) {
                    Ok(v) => responses.push(v),
                    Err(_) => responses.push(json!({
                        "jsonrpc": "2.0",
                        "id": Value::Null,
                        "error": {"code": -32603, "message": "内部错误：响应序列化失败"}
                    })),
                }
            }
        }
        return Some(Value::Array(responses).to_string());
    }
    handle_single(state, msg).await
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

/// stdio 主循环：一行一条 JSON-RPC；工具执行放独立 task，按完成顺序回写
pub async fn serve(config_path: &Path) -> Result<(), String> {
    use std::sync::Arc;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::sync::Mutex as AsyncMutex;

    // B24：配置错误不能静默用默认 workspace（那会把整棵树暴露出去）
    let config = crate::core::Config::load(config_path).map_err(|e| {
        let msg = format!("MCP server 启动失败：读取配置 {} 出错: {e}", config_path.display());
        eprintln!("[RHermes] {msg}");
        msg
    })?;
    let _ = crate::tools::set_global_config(config.clone());
    crate::tools::set_workspace(config.agent.workspace.clone());

    let state = Arc::new(McpServerState::from_config(&config));
    tracing::info!(
        "[mcp-server] 已启动（stdio），暴露工具: {}",
        EXPOSED_TOOLS.join(", ")
    );

    let stdout = Arc::new(AsyncMutex::new(tokio::io::stdout()));
    let mut stdin = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = stdin.next_line().await.map_err(|e| e.to_string())? {
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }
        // 每条消息独立 task：慢工具（web_fetch 等）不阻塞后续请求
        let state = Arc::clone(&state);
        let stdout = Arc::clone(&stdout);
        tokio::spawn(async move {
            if let Some(resp) = handle_message(&state, &line).await {
                let mut out = stdout.lock().await;
                if out.write_all(resp.as_bytes()).await.is_ok()
                    && out.write_all(b"\n").await.is_ok()
                {
                    let _ = out.flush().await;
                }
            }
        });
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

    /// 20：客户端版本不在支持列表 → 回服务端最新支持版本，而不是原样回显
    #[tokio::test]
    async fn test_initialize_negotiates_protocol_version() {
        let resp = handle_message(
            &state(),
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}"#,
        )
        .await
        .unwrap();
        let v: Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(v["result"]["protocolVersion"], SUPPORTED_PROTOCOLS[0]);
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

        // 非白名单工具：协议级 Invalid params（-32602），不是 isError 结果
        let resp = handle_message(
            &state(),
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"run_command","arguments":{"command":"echo hi"}}}"#,
        )
        .await
        .unwrap();
        let v: Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(v["error"]["code"], -32602, "实际: {v}");
        assert!(
            v["error"]["message"]
                .as_str()
                .unwrap()
                .contains("未通过 MCP server 暴露")
        );

        // 缺 name / arguments 不是对象 → 同为 -32602
        for bad in [
            r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{}}"#,
            r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"read_file","arguments":[]}}"#,
        ] {
            let resp = handle_message(&state(), bad).await.unwrap();
            let v: Value = serde_json::from_str(&resp).unwrap();
            assert_eq!(v["error"]["code"], -32602, "实际: {v}");
        }
    }

    /// 22：缺省/错误 jsonrpc 版本 → -32600
    #[tokio::test]
    async fn test_invalid_jsonrpc_version() {
        let resp = handle_message(&state(), r#"{"id":1,"method":"ping"}"#)
            .await
            .unwrap();
        let v: Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(v["error"]["code"], -32600, "{v}");
    }

    /// 21：批量数组逐条处理，返回响应数组
    #[tokio::test]
    async fn test_batch_array_requests() {
        let resp = handle_message(
            &state(),
            r#"[{"jsonrpc":"2.0","id":1,"method":"ping"},{"jsonrpc":"2.0","method":"notifications/initialized"},{"jsonrpc":"2.0","id":2,"method":"tools/list"}]"#,
        )
        .await
        .expect("批量应有响应");
        let v: Value = serde_json::from_str(&resp).unwrap();
        let arr = v.as_array().expect("应返回数组");
        assert_eq!(arr.len(), 2, "通知无响应: {v}");
        assert_eq!(arr[0]["id"], 1);
        assert_eq!(arr[1]["id"], 2);

        // 空批量 → -32600
        let resp = handle_message(&state(), "[]").await.unwrap();
        let v: Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(v["error"]["code"], -32600);
    }

    /// 23：工具结果文本有上限
    #[test]
    fn test_tool_text_is_capped() {
        let short = "hello".to_string();
        let (text, truncated) = cap_tool_text(short.clone());
        assert_eq!(text, short);
        assert!(!truncated);

        let long = "x".repeat(MAX_TOOL_TEXT_CHARS + 100);
        let (text, truncated) = cap_tool_text(long);
        assert!(truncated);
        assert!(text.chars().count() > MAX_TOOL_TEXT_CHARS);
        assert!(text.ends_with("已截断]"), "{}", &text[text.len() - 30..]);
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

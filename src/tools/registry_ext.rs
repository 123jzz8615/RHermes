//! 全局状态访问器与工具注册表（builtin_registry / full_registry / all_tool_defs 等）

use std::sync::Arc;
use std::sync::OnceLock;

use crate::mcp::McpAdapterManager;

use super::delegate::DelegateTask;
use super::exec::{GetCurrentTime, RunCommand, RunCommands};
use super::fs::{Glob, ReadFile, ReadPdf, SearchContent, WriteFile};
use super::memory::Memory;
use super::skill_tools::{RunSkill, SkillCreate, SkillList, SkillManage, SkillPatch, SkillSearch};
use super::web::{WebFetch, WebSearch};

// ---------------------------------------------------------------------------
// 全局 MCP 管理器（用于优雅关闭）
// ---------------------------------------------------------------------------

/// MCP 连接管理器全局实例，确保在进程退出前关闭所有 MCP 连接
static GLOBAL_MCP_MANAGER: OnceLock<McpAdapterManager> = OnceLock::new();

/// 获取全局配置
pub fn get_global_config() -> Option<crate::core::Config> {
    GLOBAL_CONFIG.get().cloned()
}

// ---------------------------------------------------------------------------
// 注册所有内置工具
// ---------------------------------------------------------------------------

/// 全局配置（子 Agent 工具使用）
pub(crate) static GLOBAL_CONFIG: OnceLock<crate::core::Config> = OnceLock::new();

/// 设置全局配置（在 main.rs 中调用）
pub fn set_global_config(config: crate::core::Config) {
    let _ = GLOBAL_CONFIG.set(config);
}

/// 全局 Transport（Provider Pool）
pub(crate) static GLOBAL_TRANSPORT: OnceLock<Arc<dyn crate::provider::Transport>> = OnceLock::new();

/// 设置全局 Transport
pub fn set_global_transport(transport: Arc<dyn crate::provider::Transport>) -> bool {
    GLOBAL_TRANSPORT.set(transport).is_ok()
}

/// 获取全局 Transport
pub fn get_global_transport() -> Option<Arc<dyn crate::provider::Transport>> {
    GLOBAL_TRANSPORT.get().cloned()
}

use crate::api::ToolDef;
use crate::tools::ToolRegistry;

/// 创建包含所有内置工具的注册表
pub fn builtin_registry(config: &crate::core::Config) -> ToolRegistry {
    // web_fetch：按代理规则创建主客户端，同时准备显式直连客户端用于回退
    let fetch_proxy = if config.proxy.need_proxy("web_fetch") {
        config.proxy.url.clone()
    } else {
        None
    };
    let fetch_client = crate::core::http_client::create_fetch_client(
        &config.proxy,
        "web_fetch",
        std::time::Duration::from_secs(30),
    );
    let direct_fetch_client =
        crate::core::http_client::create_fetch_direct_client(std::time::Duration::from_secs(30));
    let command_proxy = if config.proxy.need_proxy("command") {
        config.proxy.url.clone()
    } else {
        None
    };

    ToolRegistry::new()
        .register(ReadFile)
        .register(SearchContent)
        .register(Glob)
        .register(WriteFile)
        .register(RunCommand::new(command_proxy.clone()).with_persistent(config.agent.persistent_shell))
        .register(RunCommands::new(command_proxy))
        .register(GetCurrentTime)
        .register(RunSkill)
        .register(SkillList)
        .register(SkillSearch)
        .register(SkillCreate)
        .register(SkillPatch)
        .register(WebSearch)
        .register(WebFetch::new(
            fetch_client,
            direct_fetch_client,
            fetch_proxy,
        ))
        .register(DelegateTask)
        .register(ReadPdf)
        .register(SkillManage)
        .register(Memory)
        .register(crate::tools::office::ReadExcel)
        .register(crate::tools::office::WriteExcel)
        .register(crate::tools::office::ReadDocx)
        .register(crate::tools::office::WriteDocx)
        .register(crate::tools::office::ReadPptx)
        .register(crate::tools::office::WritePptx)
        .register(crate::tools::liteparse::ParseDocument)
        .register(crate::tools::liteparse::ScreenshotDocument)
        .register(crate::tools::liteparse::CheckDocumentComplexity)
        .register(crate::tools::KbCreate)
        .register(crate::tools::KbAppend)
        .register(crate::tools::KbGraph::new(config.knowledge.review_floor))
        .register(crate::tools::KbLearn::new(config.knowledge.review_floor))
        .register(crate::tools::KbQuiz)
        .register(crate::tools::KbStatsTool::new(
            config.knowledge.review_floor,
        ))
        .register(crate::tools::KbList)
        .register(crate::tools::KbReset)
        // BCP 上下文折叠工具组（D23 P1：经全局 Context 句柄操作，均串行执行）
        .register(crate::tools::bcp_tools::BcpCompress)
        .register(crate::tools::bcp_tools::BcpDecompress)
        .register(crate::tools::bcp_tools::BcpSearchContext)
        .register(crate::tools::bcp_tools::BcpStatus)
}

// ---------------------------------------------------------------------------
// MCP 融合注册
// ---------------------------------------------------------------------------

/// 全局注册表实例（包含内置工具 + MCP 远程工具）
/// 在 full_registry() 完成后初始化，供 all_tool_defs() 使用
static GLOBAL_REGISTRY: OnceLock<ToolRegistry> = OnceLock::new();

/// 获取所有工具定义（内置 + MCP）
///
/// 从 GLOBAL_REGISTRY 动态生成 ToolDef，确保与注册表一致。
/// 未初始化时回退到内置注册表（含全部内置工具），而不是过时的
/// `default_tools()` 17 项快照 —— 后者会让依赖工具清单的调用方
/// （如 `select_tools`、系统提示词）漏掉 Office/PDF/kb_*/BCP 工具。
pub fn all_tool_defs() -> Vec<ToolDef> {
    if let Some(registry) = GLOBAL_REGISTRY.get() {
        crate::api::tools_from_registry(registry)
    } else {
        let registry = builtin_registry(&crate::core::Config::default());
        crate::api::tools_from_registry(&registry)
    }
}

/// 生成系统提示词中的紧凑工具清单（与注册表同步）
///
/// 只列工具名、每行 6 个，完整参数说明由每次请求的 `tools` 参数下发。
/// 三处硬编码过「共 17 个」的 system prompt 统一改用本函数，避免再次漂移。
pub fn tool_list_prompt() -> String {
    let defs = all_tool_defs();
    let mut out = format!("## 可用工具（共 {} 个）\n", defs.len());
    for chunk in defs.chunks(6) {
        out.push_str("- ");
        out.push_str(
            &chunk
                .iter()
                .map(|d| d.function.name.as_str())
                .collect::<Vec<_>>()
                .join(", "),
        );
        out.push('\n');
    }
    out
}

/// MCP 连接报告，包含成功/失败的 Server 列表
#[derive(Default)]
pub struct McpConnectReport {
    pub connected_servers: Vec<String>,
    pub failed_servers: Vec<(String, String)>,
    pub total_tools: usize,
}

/// 创建包含内置工具 + MCP 远程工具的完整注册表
///
/// 返回 (registry, report)，report 包含各 MCP Server 的连接结果。
pub async fn full_registry(
    mcp_config: &crate::core::McpConfig,
) -> (ToolRegistry, McpConnectReport) {
    let config = GLOBAL_CONFIG.get().cloned().unwrap_or_default();
    let mut registry = builtin_registry(&config);
    let mut report = McpConnectReport {
        connected_servers: Vec::new(),
        failed_servers: Vec::new(),
        total_tools: 0,
    };

    if !mcp_config.enabled || mcp_config.servers.is_empty() {
        let _ = GLOBAL_REGISTRY.set(registry.clone());
        return (registry, report);
    }

    let mut manager = crate::mcp::McpAdapterManager::new();
    let mut mcp_tool_count: usize = 0;

    // 手动逐一连接每个 Server，收集成功/失败结果
    for (name, config) in &mcp_config.servers {
        match crate::mcp::McpAdapter::connect(name.clone(), config).await {
            Ok(adapter) => {
                let tool_count = adapter.tools().len(); // Vec 快照
                mcp_tool_count += tool_count;
                report
                    .connected_servers
                    .push(format!("{} ({} 工具)", name, tool_count));

                let parallel_safe = adapter.parallel_safe();
                let tool_parallel_config = adapter.tool_parallel_safe().clone();

                let adapter_arc = Arc::new(adapter);

                for tool_info in adapter_arc.tools() {
                    // Vec 快照迭代
                    let remote_tool = crate::mcp::McpRemoteTool::new(
                        name,
                        &tool_info.original_name,
                        tool_info.description.clone(),
                        tool_info.input_schema.clone(),
                        Arc::clone(&adapter_arc),
                        parallel_safe,
                        &tool_parallel_config,
                    );
                    registry = registry.register(remote_tool);
                }

                // ── MCP resources 包装为工具（resources/list 成功才注册两个）──
                let resource_source: Arc<dyn crate::mcp::McpResourceSource> =
                    adapter_arc.clone();
                crate::mcp::register_resource_tools(&registry, name, resource_source).await;

                // ── 工具列表热刷新：适配器 watch → ToolRegistry upsert/remove ──
                // 注册表克隆共享内部工具表，热同步结果对 GLOBAL_REGISTRY /
                // ACP base_registry（及以其为 fallback 的会话注册表）即时可见。
                let registry_for_watch = registry.clone();
                let adapter_for_watch = Arc::clone(&adapter_arc);
                let watch_server = name.clone();
                let per_tool_for_watch = tool_parallel_config.clone();
                let mut watch_rx = adapter_arc.subscribe_tools();
                tokio::spawn(async move {
                    // 初始快照已在上面注册，仅处理后续 list_changed 刷新
                    while watch_rx.changed().await.is_ok() {
                        let snapshot = watch_rx.borrow_and_update().clone();
                        crate::mcp::sync_server_tools(
                            &registry_for_watch,
                            &watch_server,
                            &adapter_for_watch,
                            &snapshot,
                            parallel_safe,
                            &per_tool_for_watch,
                        );
                    }
                });

                manager.adapters_mut().push(adapter_arc);
            }
            Err(e) => {
                report.failed_servers.push((name.clone(), e.to_string()));
                tracing::warn!("MCP [{}] 连接失败: {}", name, e);
            }
        }
    }

    report.total_tools = mcp_tool_count;
    let server_count = manager.adapters().len();

    // 保存 manager 到全局静态，以便进程退出时优雅关闭
    if let Err(_) = GLOBAL_MCP_MANAGER.set(manager) {
        tracing::warn!("GLOBAL_MCP_MANAGER 已存在（理论上不会发生）");
    }

    tracing::info!(
        "MCP 已就绪 · {} 个 Server · {} 个远程工具",
        server_count,
        mcp_tool_count,
    );

    // 启动后台健康检查任务（每 5 分钟检查一次，首次 30 秒后开始）
    if server_count > 0 {
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(300));
            loop {
                interval.tick().await;
                if let Some(manager) = GLOBAL_MCP_MANAGER.get() {
                    for adapter in manager.adapters() {
                        if let Err(e) = adapter.health_check().await {
                            tracing::warn!("MCP [{}] 健康检查失败: {}", adapter.server_name(), e);
                            if let Err(re) = adapter.reconnect().await {
                                tracing::error!("MCP [{}] 重连失败: {}", adapter.server_name(), re);
                            }
                        }
                    }
                }
            }
        });
    }

    // ── WASM 插件注册（Tool 直挂，向后兼容）──
    // plugins_dir 相对路径锚定到 exe 目录，保证可移动部署
    let plugins_dir = crate::core::PathManager::detect()
        .resolve_runtime_path(&config.wasm.plugins_dir);
    if config.wasm.enabled {
        let plugins_dir_str = plugins_dir.to_string_lossy().to_string();
        let wasm_tools =
            crate::tools::wasm_plugin::load_plugins(&plugins_dir_str, &config.wasm);
        if !wasm_tools.is_empty() {
            registry = registry.register_all(wasm_tools);
        }
    }

    // ── PluginRouter 初始化（P28：registry.toml 显式声明优先；无配置时扫描 plugins/）──
    {
        let sandbox = crate::plugin::WasmSandboxConfig {
            max_memory: config.wasm.max_memory,
            timeout_ms: config.wasm.timeout_ms,
        };
        let n = crate::plugin::init_plugin_router(&plugins_dir, &sandbox).await;
        if n > 0 {
            tracing::info!("PluginRouter: {n} 个插件（run_plugin 工具可用）");
            registry = registry.register(crate::tools::builtin::RunPlugin);
        }
    }

    // 保存最终注册表到全局，供 all_tool_defs() 动态生成 ToolDef
    let _ = GLOBAL_REGISTRY.set(registry.clone());
    (registry, report)
}

/// 关闭所有 MCP 连接（释放子进程、关闭 SSE 等）
///
/// 应在进程退出前调用，确保 MCP Server 被优雅关闭。
pub async fn shutdown_mcp() {
    if let Some(manager) = GLOBAL_MCP_MANAGER.get() {
        manager.shutdown_all().await;
        tracing::info!("MCP 连接已关闭");
    }
}

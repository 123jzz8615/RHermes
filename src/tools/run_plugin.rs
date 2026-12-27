//! 插件调用工具：run_plugin

use serde_json::Value;

use crate::tools::{ParamDef, ParamType, Tool, ToolError};

// ---------------------------------------------------------------------------
// run_plugin 工具 — Agent 经 PluginRouter 调用插件（P28）
// ---------------------------------------------------------------------------

/// 调用已加载插件（Wasm 沙盒 / Markdown 技能）
pub struct RunPlugin;

#[async_trait::async_trait]
impl Tool for RunPlugin {
    fn name(&self) -> String {
        "run_plugin".to_string()
    }

    fn description(&self) -> String {
        "调用已加载的插件。name=__list__ 列出全部插件；SkillMd 插件返回其文档内容供阅读；Wasm 插件执行计算。".to_string()
    }

    fn parallel_safe(&self) -> bool {
        true // Router 内部 RwLock；Wasm 副作用由沙盒权限控制
    }

    fn parameters(&self) -> Vec<ParamDef> {
        vec![
            ParamDef::new("name", ParamType::String, "插件名称（或 __list__）", true),
            ParamDef::new(
                "input",
                ParamType::String,
                "输入参数（JSON 字符串，可选）",
                false,
            ),
        ]
    }

    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let name = args
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if name.is_empty() {
            return Err(ToolError::MissingParam("name".into()));
        }

        let router = crate::plugin::global_router();

        if name == "__list__" {
            let descs = router.list_descriptors().await;
            if descs.is_empty() {
                return Ok(
                    "无已加载插件。将 .wasm/.md 放入 plugins/ 目录或配置 plugins/registry.toml。"
                        .to_string(),
                );
            }
            let lines: Vec<String> = descs
                .iter()
                .map(|d| {
                    format!(
                        "- {} [{}]{}: {}",
                        d.name,
                        d.source,
                        d.version
                            .as_deref()
                            .map(|v| format!(" v{v}"))
                            .unwrap_or_default(),
                        d.description
                    )
                })
                .collect();
            return Ok(format!("可用插件:\n{}", lines.join("\n")));
        }

        let input: Value = match args.get("input") {
            Some(v) if v.is_string() => serde_json::from_str(v.as_str().unwrap_or("{}"))
                .unwrap_or_else(|_| serde_json::json!({"raw": v})),
            Some(v) => v.clone(),
            None => serde_json::json!({}),
        };

        match router.call(&name, &input).await {
            Ok(out) if out.success => Ok(out.output),
            Ok(out) => Err(ToolError::ExecutionFailed(
                out.error.unwrap_or_else(|| "插件返回失败".into()),
            )),
            Err(e) => Err(ToolError::ExecutionFailed(e.to_string())),
        }
    }
}

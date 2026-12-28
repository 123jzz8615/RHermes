//! 子任务委派工具：delegate_task

use async_trait::async_trait;
use serde_json::Value;

use crate::tools::{ParamDef, ParamType, Tool, ToolError, get_optional_string, get_string_arg};

use super::registry_ext::{GLOBAL_CONFIG, GLOBAL_TRANSPORT};

// ---------------------------------------------------------------------------
// delegate_task — 非并行安全（网络请求）
// ---------------------------------------------------------------------------

/// 将子任务委托给独立的子 Agent 执行
///
/// 子 Agent 会创建一个独立的 API 调用，专注于完成给定任务并返回结果。
/// 适合需要深度分析或并行调研的场景。
pub struct DelegateTask;

#[async_trait]
impl Tool for DelegateTask {
    fn name(&self) -> String {
        "delegate_task".into()
    }
    fn description(&self) -> String {
        "将子任务委托给独立的子 Agent 执行，返回分析结果".into()
    }
    fn parallel_safe(&self) -> bool {
        false
    }
    fn parameters(&self) -> Vec<ParamDef> {
        vec![
            ParamDef::required("task", ParamType::String, "要子 Agent 完成的任务描述"),
            ParamDef::optional("context", ParamType::String, "额外的上下文信息"),
        ]
    }
    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let task = get_string_arg(&args, "task")?;
        let context = get_optional_string(&args, "context").unwrap_or_default();

        let config = GLOBAL_CONFIG
            .get()
            .ok_or_else(|| ToolError::ExecutionFailed("子 Agent 配置未初始化".into()))?;
        let transport = GLOBAL_TRANSPORT
            .get()
            .ok_or_else(|| ToolError::ExecutionFailed("子 Agent Transport 未初始化".into()))?;

        let result = crate::agent::run_sub_agent(&task, &context, config, transport.clone()).await;

        if result.success {
            Ok(format!(
                "【子 Agent 结果】\n{}\n【耗时: {}ms】",
                result.output, result.duration_ms
            ))
        } else {
            Ok(format!("【子 Agent 失败】\n{}", result.output))
        }
    }
}

//! 技能工具组：run_skill / skill_list / skill_search / skill_create / skill_patch / skill_manage

use std::sync::Arc;
use std::sync::OnceLock;

use async_trait::async_trait;
use serde_json::Value;

use crate::tools::{ParamDef, ParamType, Tool, ToolError, get_optional_string, get_string_arg};

// ---------------------------------------------------------------------------
// run_skill — 非并行安全（子 Agent 调用）
// ---------------------------------------------------------------------------

/// 执行已安装的技能
pub struct RunSkill;

#[async_trait]
impl Tool for RunSkill {
    fn name(&self) -> String {
        "run_skill".into()
    }
    fn description(&self) -> String {
        "执行一个已安装的技能并返回结果".into()
    }
    fn parallel_safe(&self) -> bool {
        false
    }
    fn parameters(&self) -> Vec<ParamDef> {
        vec![
            ParamDef::required("name", ParamType::String, "技能名称"),
            ParamDef::required("arguments", ParamType::String, "传给技能的任务描述"),
        ]
    }
    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let name = get_string_arg(&args, "name")?;
        let arguments = get_string_arg(&args, "arguments")?;

        let engine_arc = GLOBAL_SKILL_ENGINE
            .get()
            .ok_or_else(|| ToolError::ExecutionFailed("技能引擎未初始化".into()))?;

        // 查找技能（锁作用域，在 await 前释放）
        let skill = {
            let engine = engine_arc
                .lock()
                .map_err(|e| ToolError::ExecutionFailed(format!("技能引擎锁定失败: {e}")))?;
            engine
                .get(&name)
                .cloned()
                .ok_or_else(|| ToolError::ExecutionFailed(format!("技能「{name}」不存在")))?
        };

        let result = skill.run(&arguments).await;

        // 记录使用情况
        if let Ok(mut engine) = engine_arc.lock() {
            let _ = engine.record_usage(&name, result.success, result.duration_ms as u64);
        }

        if result.success {
            Ok(format!(
                "【技能「{name}」结果】\n{}\n【耗时: {}ms】",
                result.output, result.duration_ms
            ))
        } else {
            Ok(format!("【技能「{name}」执行失败】\n{}", result.output))
        }
    }
}

// ---------------------------------------------------------------------------
// skill_list — 并行安全（纯查询）
// ---------------------------------------------------------------------------
pub struct SkillList;

#[async_trait]
impl Tool for SkillList {
    fn name(&self) -> String {
        "skill_list".into()
    }
    fn description(&self) -> String {
        "列出所有已安装的技能名称和描述".into()
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    fn parameters(&self) -> Vec<ParamDef> {
        vec![]
    }
    async fn execute(&self, _args: Value) -> Result<String, ToolError> {
        let engine_arc = GLOBAL_SKILL_ENGINE
            .get()
            .ok_or_else(|| ToolError::ExecutionFailed("技能引擎未初始化".into()))?;
        let engine = engine_arc
            .lock()
            .map_err(|e| ToolError::ExecutionFailed(format!("锁定失败: {e}")))?;
        let skills = engine.list();
        if skills.is_empty() {
            Ok("暂无已安装的技能。可以通过 skill_create 创建新技能。".into())
        } else {
            let mut out = format!("可用技能 ({}):", skills.len());
            for s in &skills {
                out.push_str(&format!(
                    "\n- {}: {} (使用 {} 次, 成功率 {:.0}%)",
                    s.name,
                    s.description,
                    s.use_count,
                    s.success_rate() * 100.0
                ));
            }
            Ok(out)
        }
    }
}

// ---------------------------------------------------------------------------
// skill_search — 并行安全（纯查询）
// ---------------------------------------------------------------------------
pub struct SkillSearch;

#[async_trait]
impl Tool for SkillSearch {
    fn name(&self) -> String {
        "skill_search".into()
    }
    fn description(&self) -> String {
        "按关键词搜索已安装的技能".into()
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    fn parameters(&self) -> Vec<ParamDef> {
        vec![ParamDef::required("query", ParamType::String, "搜索关键词")]
    }
    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let query = get_string_arg(&args, "query")?;
        let engine_arc = GLOBAL_SKILL_ENGINE
            .get()
            .ok_or_else(|| ToolError::ExecutionFailed("技能引擎未初始化".into()))?;
        let engine = engine_arc
            .lock()
            .map_err(|e| ToolError::ExecutionFailed(format!("锁定失败: {e}")))?;
        let results = engine.search(&query);
        if results.is_empty() {
            Ok(format!("未找到与「{query}」相关的技能"))
        } else {
            let mut out = format!("找到 {} 个相关技能:", results.len());
            for s in &results {
                out.push_str(&format!(
                    "\n- {}: {} ({:.0}%)",
                    s.name,
                    s.description,
                    s.success_rate() * 100.0
                ));
            }
            Ok(out)
        }
    }
}

// ---------------------------------------------------------------------------
// skill_create — 非并行安全（写磁盘）
// ---------------------------------------------------------------------------
pub struct SkillCreate;

#[async_trait]
impl Tool for SkillCreate {
    fn name(&self) -> String {
        "skill_create".into()
    }
    fn description(&self) -> String {
        "创建新的可复用技能，让 AI 不断积累最佳实践".into()
    }
    fn parallel_safe(&self) -> bool {
        false
    }
    fn parameters(&self) -> Vec<ParamDef> {
        vec![
            ParamDef::required("name", ParamType::String, "技能名称（小写英文+短横线）"),
            ParamDef::required("description", ParamType::String, "一句话描述该技能的用途"),
            ParamDef::required(
                "body",
                ParamType::String,
                "技能正文 Markdown，描述执行步骤和注意事项",
            ),
            ParamDef::optional(
                "category",
                ParamType::String,
                "技能分类目录（如 analysis/utils/debug），不填则放根目录",
            ),
            ParamDef::optional(
                "allowed_tools",
                ParamType::String,
                "允许的工具列表，逗号分隔",
            ),
            ParamDef::optional(
                "scripts",
                ParamType::Object,
                "技能资源文件 {\"文件名\": \"内容\"}，写入与技能同名的资源目录",
            ),
        ]
    }
    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let name = get_string_arg(&args, "name")?;
        let description = get_string_arg(&args, "description")?;
        let body = get_string_arg(&args, "body")?;
        let category = get_optional_string(&args, "category");
        let category_str = category.as_deref();
        let allowed_tools = get_optional_string(&args, "allowed_tools").unwrap_or_default();
        let engine_arc = GLOBAL_SKILL_ENGINE
            .get()
            .ok_or_else(|| ToolError::ExecutionFailed("技能引擎未初始化".into()))?;
        let tools_str = if allowed_tools.is_empty() {
            String::new()
        } else {
            format!(
                "\nallowed_tools:\n  - {}",
                allowed_tools
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .collect::<Vec<_>>()
                    .join("\n  - ")
            )
        };
        let skill_body = format!(
            "---\nname: {name}\ndescription: {description}\nrun_as: subagent{tools_str}\n---\n\n# {name}\n\n{body}"
        );
        // 解析可选 scripts 对象：文件名 → 内容
        let scripts = args.get("scripts").and_then(|v| v.as_object()).cloned();
        {
            let mut engine = engine_arc
                .lock()
                .map_err(|e| ToolError::ExecutionFailed(format!("锁定失败: {e}")))?;
            engine
                .create_with_category(
                    &name,
                    category_str,
                    &description,
                    &skill_body,
                    crate::agent::RunAs::Subagent,
                )
                .map_err(|e| ToolError::ExecutionFailed(format!("创建失败: {e}")))?;
        }
        if let Some(files) = scripts {
            let skill_md = match category_str {
                Some(cat) => engine_arc
                    .lock()
                    .map_err(|e| ToolError::ExecutionFailed(format!("锁定失败: {e}")))?
                    .skills_dir()
                    .join(cat)
                    .join(format!("{name}.md")),
                None => engine_arc
                    .lock()
                    .map_err(|e| ToolError::ExecutionFailed(format!("锁定失败: {e}")))?
                    .skills_dir()
                    .join(format!("{name}.md")),
            };
            let resource_dir = skill_md
                .parent()
                .map(|p| p.join(&name))
                .unwrap_or_else(|| std::path::PathBuf::from(&name));
            std::fs::create_dir_all(&resource_dir)
                .map_err(|e| ToolError::ExecutionFailed(format!("创建资源目录失败: {e}")))?;
            for (filename, content) in &files {
                let content = content.as_str().ok_or_else(|| {
                    ToolError::ExecutionFailed(format!("scripts.{filename} 内容必须是字符串"))
                })?;
                let target = resource_dir.join(filename);
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| ToolError::ExecutionFailed(format!("创建子目录失败: {e}")))?;
                }
                std::fs::write(&target, content).map_err(|e| {
                    ToolError::ExecutionFailed(format!("写入 {filename} 失败: {e}"))
                })?;
            }
        }
        Ok(format!(
            "✅ 技能「{name}」已创建！\n描述: {description}\n\n现在可以使用 run_skill(name=\"{name}\") 来调用此技能。"
        ))
    }
}

// ---------------------------------------------------------------------------
// skill_patch — 非并行安全（写磁盘）
// ---------------------------------------------------------------------------

/// 更新已有技能的内容（打补丁进化）
pub struct SkillPatch;

#[async_trait]
impl Tool for SkillPatch {
    fn name(&self) -> String {
        "skill_patch".into()
    }
    fn description(&self) -> String {
        "更新已有技能的内容（打补丁进化），保留使用统计".into()
    }
    fn parallel_safe(&self) -> bool {
        false
    }
    fn parameters(&self) -> Vec<ParamDef> {
        vec![
            ParamDef::required("name", ParamType::String, "要更新的技能名称"),
            ParamDef::optional("description", ParamType::String, "新的描述，留空不覆盖"),
            ParamDef::optional(
                "body",
                ParamType::String,
                "新的技能正文 Markdown，留空不覆盖",
            ),
            ParamDef::optional(
                "allowed_tools",
                ParamType::String,
                "新的工具列表，逗号分隔，留空不覆盖",
            ),
        ]
    }
    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let name = get_string_arg(&args, "name")?;
        let new_description = get_optional_string(&args, "description");
        let new_body = get_optional_string(&args, "body");
        let allowed_tools_str = get_optional_string(&args, "allowed_tools");

        let new_allowed_tools: Option<Vec<String>> = allowed_tools_str.map(|s| {
            s.split(',')
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .collect()
        });

        let engine_arc = GLOBAL_SKILL_ENGINE
            .get()
            .ok_or_else(|| ToolError::ExecutionFailed("技能引擎未初始化".into()))?;

        {
            let mut engine = engine_arc
                .lock()
                .map_err(|e| ToolError::ExecutionFailed(format!("锁定失败: {e}")))?;

            engine
                .update_skill(
                    &name,
                    new_description.as_deref(),
                    new_body.as_deref(),
                    new_allowed_tools.as_deref(),
                    None,
                )
                .map_err(|e| ToolError::ExecutionFailed(format!("更新技能失败: {e}")))?;
        }

        Ok(format!(
            "✅ 技能「{name}」已更新！使用记录（次数/成功率）已保留。"
        ))
    }
}

// ---------------------------------------------------------------------------
// skill_manage — 非并行安全（写磁盘）
// ---------------------------------------------------------------------------

/// 合并 skill_create + skill_patch：名称存在则更新，不存在则创建
pub struct SkillManage;

#[async_trait]
impl Tool for SkillManage {
    fn name(&self) -> String {
        "skill_manage".into()
    }
    fn description(&self) -> String {
        "创建或更新技能，名称存在则 patch，不存在则 create".into()
    }
    fn parallel_safe(&self) -> bool {
        false
    }
    fn parameters(&self) -> Vec<ParamDef> {
        vec![
            ParamDef::required("name", ParamType::String, "技能名称（小写英文+短横线）"),
            ParamDef::required("description", ParamType::String, "一句话描述该技能的用途"),
            ParamDef::required("body", ParamType::String, "技能正文 Markdown"),
            ParamDef::optional("category", ParamType::String, "技能分类目录"),
        ]
    }
    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let name = get_string_arg(&args, "name")?;
        let description = get_string_arg(&args, "description")?;
        let body = get_string_arg(&args, "body")?;
        let category = get_optional_string(&args, "category");
        let engine_arc = GLOBAL_SKILL_ENGINE
            .get()
            .ok_or_else(|| ToolError::ExecutionFailed("技能引擎未初始化".into()))?;

        let mut engine = engine_arc
            .lock()
            .map_err(|e| ToolError::ExecutionFailed(format!("锁定失败: {e}")))?;

        // 检查技能是否存在
        if engine.get(&name).is_some() {
            // 存在 → patch
            engine
                .update_skill(&name, Some(&description), Some(&body), None, None)
                .map_err(|e| ToolError::ExecutionFailed(format!("更新技能失败: {e}")))?;
            Ok(format!("✅ 技能「{name}」已更新（自动提炼）"))
        } else {
            // 不存在 → create
            let category_str = category.as_deref();
            let skill_body = format!(
                "---\nname: {name}\ndescription: {description}\nrun_as: subagent\n---\n\n# {name}\n\n{body}"
            );
            engine
                .create_with_category(
                    &name,
                    category_str,
                    &description,
                    &skill_body,
                    crate::agent::RunAs::Subagent,
                )
                .map_err(|e| ToolError::ExecutionFailed(format!("创建技能失败: {e}")))?;
            Ok(format!("✅ 技能「{name}」已创建（自动提炼）"))
        }
    }
}

/// 全局技能引擎（供所有 skill_* 工具使用）
static GLOBAL_SKILL_ENGINE: OnceLock<Arc<std::sync::Mutex<crate::agent::SkillEngine>>> =
    OnceLock::new();

/// 设置全局技能引擎
pub fn set_global_skill_engine(engine: Arc<std::sync::Mutex<crate::agent::SkillEngine>>) -> bool {
    GLOBAL_SKILL_ENGINE.set(engine).is_ok()
}

/// 获取全局技能引擎引用
pub fn get_global_skill_engine() -> Option<Arc<std::sync::Mutex<crate::agent::SkillEngine>>> {
    GLOBAL_SKILL_ENGINE.get().cloned()
}

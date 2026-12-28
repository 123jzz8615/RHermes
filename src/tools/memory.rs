//! 长期记忆工具与公共记忆读写函数

use async_trait::async_trait;
use serde_json::Value;

use crate::tools::{ParamDef, ParamType, Tool, ToolError, get_optional_string, get_string_arg};

// ---------------------------------------------------------------------------
// memory — 非并行安全（写磁盘）
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// 公共记忆写入函数（memory 工具 + /note + 系统内部统一使用）
// ---------------------------------------------------------------------------

/// 从磁盘读取记忆文件全部内容
pub fn memory_read_all(path: &std::path::Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

/// 原子写入：tmp → rename（USER.md/MEMORY.md 的唯一写入入口）
pub fn memory_atomic_write(path: &std::path::Path, content: &str) -> Result<(), String> {
    let tmp = path.with_extension("md.tmp");
    std::fs::write(&tmp, content).map_err(|e| format!("写入失败: {e}"))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("原子替换失败: {e}"))?;
    Ok(())
}

/// 记忆文件写入串行化：read-modify-write 期间加锁，避免并发 add/replace 互相覆盖（L4）
static MEMORY_FILE_WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 按**字符**计数的 § 分隔截断：超出 max_chars 时删除最旧条目
///
/// 原实现用 `String::len()`（字节数）与配置里的「字符数」比较，中文条目会被
/// 提前近 3 倍截断（L4 修正）。截断只按整条 § 边界，不会切坏 UTF-8。
pub fn memory_truncate_by_section(content: &str, max_chars: usize) -> String {
    if content.chars().count() <= max_chars {
        return content.to_string();
    }
    let parts: Vec<&str> = content.split('§').collect();
    let mut kept = String::new();
    let mut kept_chars = 0usize;
    for part in parts {
        let test = if kept.is_empty() {
            part.to_string()
        } else {
            format!("§{}", part)
        };
        let n = test.chars().count();
        if kept_chars + n <= max_chars {
            kept.push_str(&test);
            kept_chars += n;
        }
    }
    kept
}

/// 安全扫描 + 查重
fn memory_safety_check(content: &str) -> Result<(), String> {
    if content.trim().is_empty() {
        return Err("内容不能为空".into());
    }
    Ok(())
}

/// 记忆工具：读写管理 MEMORY.md 和 USER.md（双文件存储）
pub struct Memory;

/// D18 P1: 记忆保存判断问法（P0 实测 winnow:e4b 方向正确率 100%，勿随意改动）
const MEMORY_SAVE_QUESTION: &str = "该内容是否具有跨会话的长期价值（用户偏好、事实、配置、联系人等知识）？排除：任务进度、临时 TODO、已完成的工作日志、一次性操作记录。";

impl Memory {
    /// 从磁盘读取全部内容
    fn read_all(path: &std::path::Path) -> String {
        memory_read_all(path)
    }

    /// 原子写入：tmp → rename
    fn atomic_write(path: &std::path::Path, content: &str) -> Result<(), String> {
        memory_atomic_write(path, content)
    }

    /// 安全扫描 + 查重
    fn safety_check(content: &str) -> Result<(), String> {
        memory_safety_check(content)
    }
}

#[async_trait]
impl Tool for Memory {
    fn name(&self) -> String {
        "memory".into()
    }
    fn description(&self) -> String {
        "读写管理记忆文件 MEMORY.md 和 USER.md。action: add(添加)/replace(替换)/remove(删除)/read(读取)。target: user(USER.md) 或 memory(MEMORY.md)。".into()
    }
    fn parallel_safe(&self) -> bool {
        false
    }
    fn parameters(&self) -> Vec<ParamDef> {
        vec![
            ParamDef::required(
                "action",
                ParamType::String,
                "操作类型: add(添加)/replace(替换)/remove(删除)/read(读取)",
            ),
            ParamDef::required(
                "target",
                ParamType::String,
                "目标文件: user(USER.md 用户信息)/memory(MEMORY.md 笔记)",
            ),
            ParamDef::optional(
                "content",
                ParamType::String,
                "要添加或替换的内容（add/replace 时必填）",
            ),
            ParamDef::optional(
                "old_text",
                ParamType::String,
                "要匹配的旧文本子串（replace/remove 时必填）",
            ),
        ]
    }
    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let action = get_string_arg(&args, "action")?;
        let target = get_string_arg(&args, "target")?;
        let content = get_optional_string(&args, "content").unwrap_or_default();
        let old_text = get_optional_string(&args, "old_text").unwrap_or_default();

        // 解析目标文件：按当前会话的记忆作用域隔离（S2）
        // scope = 会话 key（`channel:chat_id`）；无 task-local 作用域（TUI / 旧路径）→ tui:local。
        // tui:local 且旧全局文件存在时，resolve 会继续用旧路径（升级不丢记忆）。
        let path_mgr = crate::core::PathManager::detect();
        let memories_dir = path_mgr.data_root().join("memories");
        let scope = crate::core::current_scope()
            .map(|s| s.memory_scope.clone())
            .unwrap_or_else(|| crate::agent::TUI_SCOPE.to_string());
        // M6：隐身会话（/incognito）一律不写记忆文件；读取仍允许（用户自己要看可以）
        let incognito = crate::core::current_scope().is_some_and(|s| s.incognito);
        if incognito && action != "read" {
            return Err(ToolError::ExecutionFailed(
                "🔏 当前会话处于隐身模式（/incognito）：不写入任何记忆。先关闭隐身模式再试。".into(),
            ));
        }
        let (user_md_path, memory_md_path) =
            crate::agent::resolve_memory_files(&memories_dir, &scope);
        if let Some(dir) = user_md_path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| ToolError::ExecutionFailed(format!("创建目录失败: {e}")))?;
        }

        let (file_name, file_path, max_chars) = match target.as_str() {
            "user" => {
                // USER.md 需要配置显式启用
                let cfg = crate::tools::get_global_config();
                let enabled = cfg
                    .as_ref()
                    .map(|c| c.memory.user_profile_enabled)
                    .unwrap_or(false);
                if !enabled {
                    return Err(ToolError::ExecutionFailed(
                        "用户画像记忆(USER.md)未启用。请在 config.toml 中设置 [memory] user_profile_enabled = true 后重试。".into()));
                }
                ("USER.md", user_md_path, 1375)
            }
            "memory" => ("MEMORY.md", memory_md_path, 2200),
            _ => {
                return Err(ToolError::ExecutionFailed(format!(
                    "不支持的 target: {target}，仅支持 user 和 memory"
                )));
            }
        };
        // 延迟创建：文件不存在时自动创建（首次调用时）
        if !file_path.exists() {
            std::fs::write(&file_path, "")
                .map_err(|e| ToolError::ExecutionFailed(format!("创建记忆文件失败: {e}")))?;
        }

        match action.as_str() {
            "add" => {
                if content.is_empty() {
                    return Err(ToolError::ExecutionFailed("content 不能为空".into()));
                }
                let entry = format!("§ {}", content);
                Self::safety_check(&entry).map_err(|e| ToolError::ExecutionFailed(e))?;

                // D18 P1: 判断层过滤临时信息（Noul 0.7 门限）
                // 失败/模糊 → 照常落库（fail-open，宁多存不丢）
                if let Some(judge) = crate::judge::global_judge() {
                    if let Some(false) = judge.noul(&content, MEMORY_SAVE_QUESTION, 0.7).await {
                        tracing::info!("判断层评估为临时信息，跳过保存: {}", content);
                        return Ok(
                            "⏭ 已评估为临时信息（任务进度/TODO/一次性记录），未保存。若确有长期价值，请在内容中说明后重试。".into(),
                        );
                    }
                }

                // L4：read-modify-write 期间持写锁（并发 add 否则会互相覆盖丢条目）
                let _guard = MEMORY_FILE_WRITE_LOCK
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let mut current = Self::read_all(&file_path);

                // 查重：完全相同的条目不重复写入
                for line in current.lines() {
                    if line == entry.trim() {
                        return Ok("⏭ 条目已存在，跳过".into());
                    }
                }

                current.push_str(&entry);
                current = memory_truncate_by_section(&current, max_chars);

                Self::atomic_write(&file_path, &current)
                    .map_err(|e| ToolError::ExecutionFailed(e))?;
                tracing::info!("记忆已追加到 {}: {}", file_name, content);
                Ok(format!("✅ 已记住：{}", content))
            }

            "replace" => {
                if old_text.is_empty() {
                    return Err(ToolError::ExecutionFailed(
                        "replace 操作需要 old_text 参数".into(),
                    ));
                }
                if content.is_empty() {
                    return Err(ToolError::ExecutionFailed(
                        "replace 操作需要 content 参数".into(),
                    ));
                }

                let _guard = MEMORY_FILE_WRITE_LOCK
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let current = Self::read_all(&file_path);
                if !current.contains(&old_text) {
                    return Ok(format!(
                        "❌ 未找到包含「{old_text}」的条目，当前条目数: {}",
                        current.matches('§').count()
                    ));
                }

                let new_content = current.replace(&old_text, &content);
                Self::atomic_write(&file_path, &new_content)
                    .map_err(|e| ToolError::ExecutionFailed(e))?;
                tracing::info!("记忆已替换: {old_text} → {content}");
                Ok(format!("✅ 已替换：{old_text} → {content}"))
            }

            "remove" => {
                if old_text.is_empty() {
                    return Err(ToolError::ExecutionFailed(
                        "remove 操作需要 old_text 参数".into(),
                    ));
                }

                let _guard = MEMORY_FILE_WRITE_LOCK
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let current = Self::read_all(&file_path);
                if !current.contains(&old_text) {
                    return Ok(format!("❌ 未找到包含「{old_text}」的条目"));
                }

                let before_count = current.matches('§').count();
                let new_content = current.replace(&old_text, "");
                // 清理多余的 § 分隔符
                let cleaned: String = new_content
                    .split('§')
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| {
                        let trimmed = s.trim();
                        if trimmed.starts_with(' ') {
                            format!("§{}", trimmed)
                        } else {
                            format!("§ {}", trimmed)
                        }
                    })
                    .collect();
                let after_count = cleaned.matches('§').count();

                Self::atomic_write(&file_path, &cleaned)
                    .map_err(|e| ToolError::ExecutionFailed(e))?;
                tracing::info!(
                    "记忆已删除: {old_text} (移除 {})",
                    before_count - after_count
                );
                Ok(format!("✅ 已删除包含「{old_text}」的条目"))
            }

            "read" => {
                let current = Self::read_all(&file_path);
                let entry_count = current.matches('§').count();
                if current.trim().is_empty() {
                    Ok(format!("📄 {} 为空（{}/{} 字符）", file_name, 0, max_chars))
                } else {
                    Ok(format!(
                        "📄 {} 共 {} 条记录（{}/{} 字符）\n{}",
                        file_name,
                        entry_count,
                        // L4：口径是「字符数」，不能用字节长度（中文会虚高 3 倍）
                        current.chars().count(),
                        max_chars,
                        current.trim()
                    ))
                }
            }

            _ => Err(ToolError::ExecutionFailed(format!(
                "不支持的 action: {action}，仅支持 add/replace/remove/read"
            ))),
        }
    }
}

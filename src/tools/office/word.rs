//! Word 读写工具
//!
//! - read_docx: 使用 docx-rs 读取 .docx 纯文本
//! - write_docx: 使用 docx-rs 生成 .docx（支持简单 Markdown 语法）

use async_trait::async_trait;
use serde_json::Value;

use crate::tools::builtin::{atomic_write_with_tmp, reject_directory_target};
use crate::tools::office::{check_workspace, ensure_parent_dir};
use crate::tools::{ParamDef, ParamType, Tool, ToolError};

// ---- read_docx ----

/// 读取 Word 文档，提取纯文本内容
pub struct ReadDocx;

#[async_trait]
impl Tool for ReadDocx {
    fn name(&self) -> String {
        "read_docx".into()
    }
    fn description(&self) -> String {
        "读取 Word(.docx) 文件，返回纯文本内容".into()
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    fn parameters(&self) -> Vec<ParamDef> {
        vec![
            ParamDef::required("path", ParamType::String, "Word 文件路径(.docx)"),
            ParamDef::optional(
                "max_chars",
                ParamType::Integer,
                "最多返回字符数（默认 50000）",
            ),
        ]
    }
    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let path = crate::tools::get_string_arg(&args, "path")?;
        let max_chars = args
            .get("max_chars")
            .and_then(|v| v.as_u64())
            .unwrap_or(50000) as usize;

        let abs = check_workspace(&path).map_err(ToolError::ExecutionFailed)?;

        let result = tokio::task::spawn_blocking(move || -> Result<String, String> {
            // read_docx 接受 &[u8]
            let buf = std::fs::read(&abs).map_err(|e| format!("读取文件失败: {e}"))?;
            let docx = docx_rs::read_docx(&buf)
                .map_err(|e| format!("解析 docx 失败: {e}"))?;

            // 遍历文档段落，提取文本
            let mut text = String::new();
            let paragraphs = &docx.document.children;
            let mut para_count = 0usize;

            for child in paragraphs {
                use docx_rs::DocumentChild;
                match child {
                    DocumentChild::Paragraph(p) => {
                        para_count += 1;
                        extract_text_from_paragraph(p, &mut text);
                        text.push('\n');
                    }
                    DocumentChild::Table(t) => {
                        para_count += 1;
                        extract_table_text(t, &mut text, 0);
                    }
                    _ => {}
                }
            }

            let total_chars = text.chars().count();
            let show_chars = total_chars.min(max_chars);
            let preview: String = text.chars().take(show_chars).collect();
            let truncated = if total_chars > show_chars {
                format!("（截断，共 {total_chars} 字符）")
            } else {
                String::new()
            };

            Ok(format!(
                "📄 Word ({para_count} 段落, 显示 {show_chars}/{total_chars} 字符){truncated}:\n{preview}"
            ))
        })
        .await
        .map_err(|e| ToolError::ExecutionFailed(format!("docx 线程崩溃: {e}")))?
        .map_err(ToolError::ExecutionFailed)?;

        Ok(result)
    }
}

/// 递归提取表格文本；嵌套表格按层级缩进，避免内容被丢弃
fn extract_table_text(table: &docx_rs::Table, text: &mut String, depth: usize) {
    use docx_rs::{TableCellContent, TableChild, TableRowChild};

    text.push_str("[表格]\n");
    for tchild in &table.rows {
        let TableChild::TableRow(row) = tchild;
        for tcell in &row.cells {
            let TableRowChild::TableCell(cell) = tcell;
            for content in &cell.children {
                match content {
                    TableCellContent::Paragraph(p) => {
                        for _ in 0..depth {
                            text.push_str("  ");
                        }
                        extract_text_from_paragraph(p, text);
                        text.push('\t');
                    }
                    TableCellContent::Table(nested) => {
                        for _ in 0..depth {
                            text.push_str("  ");
                        }
                        extract_table_text(nested, text, depth + 1);
                    }
                    _ => {}
                }
            }
        }
        text.push('\n');
    }
}

/// 从段落中提取文本（遍历 Run → RunChild::Text）
fn extract_text_from_paragraph(para: &docx_rs::Paragraph, text: &mut String) {
    for child in &para.children {
        use docx_rs::ParagraphChild;
        match child {
            ParagraphChild::Run(run) => {
                for rc in &run.children {
                    use docx_rs::RunChild;
                    if let RunChild::Text(t) = rc {
                        text.push_str(&t.text);
                    }
                }
            }
            ParagraphChild::Hyperlink(h) => {
                for child in &h.children {
                    use docx_rs::ParagraphChild;
                    if let ParagraphChild::Run(run) = child {
                        for rc in &run.children {
                            use docx_rs::RunChild;
                            if let RunChild::Text(t) = rc {
                                text.push_str(&t.text);
                            }
                        }
                    }
                }
            }
            ParagraphChild::Insert(ins) => {
                for ic in &ins.children {
                    use docx_rs::InsertChild;
                    if let InsertChild::Run(run) = ic {
                        for rc in &run.children {
                            use docx_rs::RunChild;
                            if let RunChild::Text(t) = rc {
                                text.push_str(&t.text);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

// ---- write_docx ----

/// 将文本（支持简单 Markdown）写入 Word 文档
pub struct WriteDocx;

#[async_trait]
impl Tool for WriteDocx {
    fn name(&self) -> String {
        "write_docx".into()
    }
    fn description(&self) -> String {
        "将内容写入 Word(.docx) 文件，支持简单 Markdown 语法（#/##/### 标题、**加粗**、有序/无序列表、表格、[TOC] 目录）".into()
    }
    fn parallel_safe(&self) -> bool {
        false
    }
    fn parameters(&self) -> Vec<ParamDef> {
        vec![
            ParamDef::required("path", ParamType::String, "输出文件路径(.docx)"),
            ParamDef::required(
                "content",
                ParamType::String,
                "文档内容（支持 Markdown 语法）",
            ),
        ]
    }
    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let path = crate::tools::get_string_arg(&args, "path")?;
        let content = crate::tools::get_string_arg(&args, "content")?;

        let abs = check_workspace(&path).map_err(ToolError::ExecutionFailed)?;
        reject_directory_target(&path, &abs).map_err(ToolError::ExecutionFailed)?;

        // 边界校验之后再建目录，避免新建目录放宽工作目录限制
        ensure_parent_dir(&abs).await?;

        // 先在内存里生成完整 docx，再经 tmp + rename 原子替换：目标是受保护文件的硬链接
        // 或符号链接（含悬空链接）时，rename 只替换目录项，不会改动链接指向的文件
        type DocxBytes = (Vec<u8>, usize, usize);
        let result = tokio::task::spawn_blocking(move || -> Result<DocxBytes, String> {
            use docx_rs::{Docx, Paragraph, TableOfContents};

            let mut docx = Docx::new();
            // 预置标题样式与项目符号/编号定义，否则 pStyle 指向不存在的样式
            docx = register_styles(docx);
            docx = register_numbering(docx);

            let mut para_count = 0usize;
            let mut table_count = 0usize;
            let lines: Vec<&str> = content.lines().collect();
            let mut i = 0usize;

            while i < lines.len() {
                let trimmed = lines[i].trim();

                // [TOC] 插入目录域（Word 打开后按 F9 更新页码）
                if trimmed == "[TOC]" {
                    docx = docx
                        .add_table_of_contents(TableOfContents::new().heading_styles_range(1, 3));
                    i += 1;
                    continue;
                }

                // GFM 表格：表头 + |---| 分隔行 + 连续管道行
                if is_table_header(&lines, i) {
                    let columns = split_table_row(trimmed).len();
                    let mut rows = vec![build_table_row(trimmed, true)];
                    i += 2; // 跳过表头与分隔行
                    while i < lines.len() {
                        let row = lines[i].trim();
                        if !row.starts_with('|') || split_table_row(row).len() != columns {
                            break;
                        }
                        rows.push(build_table_row(row, false));
                        i += 1;
                    }
                    docx = docx.add_table(docx_rs::Table::new(rows));
                    table_count += 1;
                    continue;
                }

                // 跳过空行（添加空段落保持间距）
                if trimmed.is_empty() {
                    docx = docx.add_paragraph(Paragraph::new());
                    para_count += 1;
                    i += 1;
                    continue;
                }

                let (style, text) = parse_markdown_line(trimmed);
                docx = docx.add_paragraph(build_paragraph(&style, &text));
                para_count += 1;
                i += 1;
            }

            let mut buf = std::io::Cursor::new(Vec::new());
            docx.build()
                .pack(&mut buf)
                .map_err(|e| format!("生成 docx 失败: {e}"))?;

            Ok((buf.into_inner(), para_count, table_count))
        })
        .await
        .map_err(|e| ToolError::ExecutionFailed(format!("docx 写入线程崩溃: {e}")))?
        .map_err(ToolError::ExecutionFailed)?;

        atomic_write_with_tmp(&abs, ".write_docx.tmp", &result.0).await?;

        Ok(format!(
            "✅ 已生成 {path} ({} 段落, {} 表格)",
            result.1, result.2
        ))
    }
}

/// 注册文档自带样式（默认 styles.xml 只有 Normal）
fn register_styles(docx: docx_rs::Docx) -> docx_rs::Docx {
    use docx_rs::{Style, StyleType};

    docx.add_style(
        Style::new("Heading1", StyleType::Paragraph)
            .name("heading 1")
            .based_on("Normal")
            .bold()
            .size(32)
            .outline_lvl(0),
    )
    .add_style(
        Style::new("Heading2", StyleType::Paragraph)
            .name("heading 2")
            .based_on("Normal")
            .bold()
            .size(28)
            .outline_lvl(1),
    )
    .add_style(
        Style::new("Heading3", StyleType::Paragraph)
            .name("heading 3")
            .based_on("Normal")
            .bold()
            .size(24)
            .outline_lvl(2),
    )
}

/// 注册列表编号：1 = 无序项目符号，2 = 十进制编号
fn register_numbering(docx: docx_rs::Docx) -> docx_rs::Docx {
    use docx_rs::{AbstractNumbering, Level, LevelJc, LevelText, NumberFormat, Numbering, Start};

    let bullet = Level::new(
        0,
        Start::new(1),
        NumberFormat::new("bullet"),
        LevelText::new("•"),
        LevelJc::new("left"),
    )
    .indent(Some(360), None, None, None);
    let decimal = Level::new(
        0,
        Start::new(1),
        NumberFormat::new("decimal"),
        LevelText::new("%1."),
        LevelJc::new("left"),
    )
    .indent(Some(360), None, None, None);

    docx.add_abstract_numbering(AbstractNumbering::new(1).add_level(bullet))
        .add_numbering(Numbering::new(1, 1))
        .add_abstract_numbering(AbstractNumbering::new(2).add_level(decimal))
        .add_numbering(Numbering::new(2, 2))
}

/// Markdown 行的样式
enum MdStyle {
    Heading1,
    Heading2,
    Heading3,
    BulletItem,
    NumberedItem,
    Normal,
}

/// 解析一行 Markdown，返回 (样式, 纯文本)
fn parse_markdown_line(line: &str) -> (MdStyle, String) {
    if line.starts_with("### ") {
        (MdStyle::Heading3, line[4..].to_string())
    } else if line.starts_with("## ") {
        (MdStyle::Heading2, line[3..].to_string())
    } else if line.starts_with("# ") {
        (MdStyle::Heading1, line[2..].to_string())
    } else if line.starts_with("- ") || line.starts_with("* ") {
        (MdStyle::BulletItem, line[2..].to_string())
    } else if let Some(text) = strip_numbered_prefix(line) {
        (MdStyle::NumberedItem, text)
    } else {
        (MdStyle::Normal, line.to_string())
    }
}

/// 识别 `1. 内容` / `12. 内容`，返回去掉序号后的正文
fn strip_numbered_prefix(line: &str) -> Option<String> {
    let idx = line.find(". ")?;
    let (number, rest) = line.split_at(idx);
    if !number.is_empty() && number.chars().all(|c| c.is_ascii_digit()) {
        Some(rest[2..].to_string())
    } else {
        None
    }
}

/// 判断第 idx 行是否为 GFM 表格表头（下一行是列数一致的分隔行）
fn is_table_header(lines: &[&str], idx: usize) -> bool {
    let header = lines[idx].trim();
    if !header.starts_with('|') {
        return false;
    }
    let Some(separator) = lines.get(idx + 1).map(|line| line.trim()) else {
        return false;
    };
    if !separator.starts_with('|') {
        return false;
    }
    let columns = split_table_row(header).len();
    let cells = split_table_row(separator);
    columns > 0 && cells.len() == columns && cells.iter().all(|c| is_separator_cell(c))
}

/// 分隔单元格：允许 `---` / `:---` / `---:` / `:---:`
fn is_separator_cell(cell: &str) -> bool {
    let cell = cell.trim();
    let core = cell.strip_prefix(':').unwrap_or(cell);
    let core = core.strip_suffix(':').unwrap_or(core);
    core.len() >= 3 && core.chars().all(|c| c == '-')
}

/// 拆分 `| a | b |`（允许省略首尾竖线）
fn split_table_row(line: &str) -> Vec<String> {
    let line = line.trim();
    let line = line.strip_prefix('|').unwrap_or(line);
    let line = line.strip_suffix('|').unwrap_or(line);
    line.split('|')
        .map(|cell| cell.trim().to_string())
        .collect()
}

/// 构建表格行；表头单元格加粗
fn build_table_row(line: &str, header: bool) -> docx_rs::TableRow {
    use docx_rs::{Paragraph, Run, TableCell, TableRow};

    let cells = split_table_row(line)
        .into_iter()
        .map(|text| {
            let mut para = Paragraph::new();
            for (segment, bold) in parse_bold_segments(&text) {
                let mut run = Run::new().add_text(segment);
                if bold || header {
                    run = run.bold();
                }
                para = para.add_run(run);
            }
            TableCell::new().add_paragraph(para)
        })
        .collect();

    TableRow::new(cells)
}

/// 根据样式构建 docx 段落（解析 **加粗**）
fn build_paragraph(style: &MdStyle, text: &str) -> docx_rs::Paragraph {
    use docx_rs::{IndentLevel, NumberingId, Paragraph};

    let mut para = Paragraph::new();

    // 设置标题样式；列表挂接编号定义
    match style {
        MdStyle::Heading1 => para = para.style("Heading1"),
        MdStyle::Heading2 => para = para.style("Heading2"),
        MdStyle::Heading3 => para = para.style("Heading3"),
        MdStyle::BulletItem => para = para.numbering(NumberingId::new(1), IndentLevel::new(0)),
        MdStyle::NumberedItem => para = para.numbering(NumberingId::new(2), IndentLevel::new(0)),
        MdStyle::Normal => {}
    }

    // 解析 **加粗** 段落
    let parts = parse_bold_segments(text);
    for (segment, is_bold) in parts {
        let mut run = docx_rs::Run::new().add_text(segment);
        if is_bold {
            run = run.bold();
        }
        para = para.add_run(run);
    }

    para
}

/// 解析文本中的 **加粗** 标记，返回 (文本, 是否加粗) 的列表
fn parse_bold_segments(text: &str) -> Vec<(String, bool)> {
    let mut result = Vec::new();
    let mut remaining = text;

    while let Some(start) = remaining.find("**") {
        // 前面的普通文本
        if start > 0 {
            result.push((remaining[..start].to_string(), false));
        }
        remaining = &remaining[start + 2..];

        if let Some(end) = remaining.find("**") {
            // 加粗文本
            result.push((remaining[..end].to_string(), true));
            remaining = &remaining[end + 2..];
        } else {
            // 没有匹配的 **，当作普通文本
            result.push((format!("**{remaining}"), false));
            return result;
        }
    }

    if !remaining.is_empty() {
        result.push((remaining.to_string(), false));
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_bold() {
        let segments = parse_bold_segments("Hello **world** end");
        assert_eq!(segments.len(), 3);
        assert_eq!(segments[0], ("Hello ".into(), false));
        assert_eq!(segments[1], ("world".into(), true));
        assert_eq!(segments[2], (" end".into(), false));
    }

    #[test]
    fn test_parse_bold_no_match() {
        let segments = parse_bold_segments("普通文本");
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0], ("普通文本".into(), false));
    }

    #[test]
    fn test_write_read_docx_roundtrip() {
        // 临时目录必须落在允许根内，否则被 check_workspace(resolve_within_roots(false)) 拒绝。
        // 注意：`include_data_root=false` 时允许根**只有** GLOBAL_WORKSPACE，所以这里
        // 必须显式初始化它 —— 详见 `crate::tools::office::test_workspace_dir`。
        let dir = super::super::test_workspace_dir().expect("创建临时目录失败");
        let path_str = dir
            .path()
            .join("test_docx.docx")
            .to_string_lossy()
            .to_string();

        // 写
        let tool = WriteDocx;
        let args = serde_json::json!({
            "path": &path_str,
            "content": "# 标题\n\n这是**加粗**文本。\n\n## 二级标题\n\n- 项目1\n- 项目2"
        });
        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(tool.execute(args));
        assert!(result.is_ok(), "写入失败: {:?}", result);

        // 读
        let read_tool = ReadDocx;
        let args = serde_json::json!({ "path": &path_str });
        let result = rt.block_on(read_tool.execute(args));
        assert!(result.is_ok(), "读取失败: {:?}", result);
        let content = result.unwrap();
        assert!(content.contains("加粗"), "内容缺少加粗: {content}");
        assert!(content.contains("项目1"), "内容缺少项目1: {content}");

        // TempDir Drop 时自动清理
    }

    #[test]
    fn test_write_docx_creates_missing_parent_dirs() {
        let dir = super::super::test_workspace_dir().expect("创建临时目录失败");
        let path_str = dir
            .path()
            .join("new_a")
            .join("new_b")
            .join("deep.docx")
            .to_string_lossy()
            .to_string();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(WriteDocx.execute(serde_json::json!({
            "path": &path_str,
            "content": "第一段"
        })));
        assert!(result.is_ok(), "多层目录下写入失败: {result:?}");
        assert!(
            std::path::Path::new(&path_str).exists(),
            "文件未生成: {path_str}"
        );
    }

    #[test]
    fn test_write_docx_rejects_out_of_workspace_without_creating_dirs() {
        let dir = super::super::test_workspace_dir().expect("创建临时目录失败");
        let outside_dir = dir
            .path()
            .join("..")
            .join("..")
            .join("rhermes_escape_probe");
        let path_str = outside_dir.join("x.docx").to_string_lossy().to_string();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let err = rt
            .block_on(WriteDocx.execute(serde_json::json!({
                "path": &path_str,
                "content": "内容"
            })))
            .expect_err("必须拒绝越界写入");
        assert!(
            err.to_string().contains("超出允许的工作目录范围"),
            "错误信息应说明越界，实际: {err}"
        );
        assert!(!outside_dir.exists(), "越界路径不应被创建目录");
    }

    /// tmp 路径上已有文件：不覆盖也不跟随，直接报错，目标文件与已有 tmp 都保持原样
    #[test]
    fn test_write_docx_refuses_existing_tmp_file() {
        let dir = super::super::test_workspace_dir().expect("创建临时目录失败");
        let target = dir.path().join("note.docx");
        std::fs::write(&target, "OLD").unwrap();
        let tmp = dir.path().join("note.docx.write_docx.tmp");
        std::fs::write(&tmp, "KEEP").unwrap();
        let path_str = target.to_string_lossy().to_string();
        let rt = tokio::runtime::Runtime::new().unwrap();

        let err = rt
            .block_on(WriteDocx.execute(serde_json::json!({
                "path": &path_str,
                "content": "# 标题"
            })))
            .expect_err("tmp 路径已被占用时必须报错");
        assert!(
            matches!(err, ToolError::Io(ref e) if e.kind() == std::io::ErrorKind::AlreadyExists),
            "应为 AlreadyExists，实际: {err:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "OLD",
            "目标文件不应被改动"
        );
        assert_eq!(
            std::fs::read_to_string(&tmp).unwrap(),
            "KEEP",
            "tmp 路径上已有的文件不应被覆盖"
        );
    }

    /// tmp 路径上是指向工作目录外的符号链接：写入不跟随链接，外部文件内容不变
    #[cfg(any(unix, windows))]
    #[test]
    fn test_write_docx_tmp_symlink_not_followed() {
        let dir = super::super::test_workspace_dir().expect("创建临时目录失败");
        let outside = tempfile::tempdir().expect("创建临时目录失败");
        let secret = outside.path().join("secret.txt");
        std::fs::write(&secret, "KEEP_OUTSIDE").unwrap();
        let tmp = dir.path().join("note.docx.write_docx.tmp");

        // 无权限创建符号链接时（如 Windows 未开启开发者模式）跳过本用例
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&secret, &tmp).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&secret, &tmp).is_ok();
        if !linked {
            eprintln!("跳过：当前环境无法创建符号链接");
            return;
        }

        let path_str = dir.path().join("note.docx").to_string_lossy().to_string();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let err = rt
            .block_on(WriteDocx.execute(serde_json::json!({
                "path": &path_str,
                "content": "# 标题"
            })))
            .expect_err("tmp 路径被符号链接占用时必须报错");
        assert!(
            matches!(err, ToolError::Io(ref e) if e.kind() == std::io::ErrorKind::AlreadyExists),
            "应为 AlreadyExists，实际: {err:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&secret).unwrap(),
            "KEEP_OUTSIDE",
            "不应经 tmp 符号链接改动工作目录外的文件"
        );
    }

    /// 目标是指向受保护文件的硬链接：tmp + rename 只替换目录项，`.env` 内容不变
    #[test]
    fn test_write_docx_hardlink_target_does_not_overwrite_protected_file() {
        let dir = super::super::test_workspace_dir().expect("创建临时目录失败");
        let env = dir.path().join(".env");
        std::fs::write(&env, "KEEP=1").unwrap();
        let alias = dir.path().join("alias.docx");
        if std::fs::hard_link(&env, &alias).is_err() {
            eprintln!("跳过：当前环境无法创建硬链接");
            return;
        }
        let path_str = alias.to_string_lossy().to_string();
        let rt = tokio::runtime::Runtime::new().unwrap();

        rt.block_on(WriteDocx.execute(serde_json::json!({
            "path": &path_str,
            "content": "# pwned"
        })))
        .expect("写入失败");
        assert_eq!(
            std::fs::read_to_string(&env).unwrap(),
            "KEEP=1",
            "受保护文件不应被经硬链接目标的写入改动"
        );
        assert!(
            std::fs::read(&alias).unwrap().starts_with(b"PK"),
            "目标应被替换为新生成的 docx"
        );
    }

    /// 目标位置是悬空符号链接（指向工作目录外尚不存在的文件，或指向尚不存在的 `.env`）：
    /// tmp + rename 替换链接本身，不会经链接在外部 / 受保护位置建出文件
    #[cfg(unix)]
    #[test]
    fn test_write_docx_dangling_symlink_target_not_followed() {
        let dir = super::super::test_workspace_dir().expect("创建临时目录失败");
        let outside = tempfile::tempdir().expect("创建临时目录失败");
        let outside_target = outside.path().join("outside.docx");
        let out_link = dir.path().join("out.docx");
        let env_link = dir.path().join("alias.docx");
        if std::os::unix::fs::symlink(&outside_target, &out_link).is_err()
            || std::os::unix::fs::symlink(".env", &env_link).is_err()
        {
            eprintln!("跳过：当前环境无法创建符号链接");
            return;
        }
        let rt = tokio::runtime::Runtime::new().unwrap();

        rt.block_on(WriteDocx.execute(serde_json::json!({
            "path": out_link.to_string_lossy(),
            "content": "# 标题"
        })))
        .expect("写入失败");
        assert!(
            !outside_target.exists(),
            "不应经悬空链接在工作目录外建出文件"
        );
        assert!(
            std::fs::symlink_metadata(&out_link)
                .unwrap()
                .file_type()
                .is_file(),
            "悬空链接应被替换成普通文件"
        );

        rt.block_on(WriteDocx.execute(serde_json::json!({
            "path": env_link.to_string_lossy(),
            "content": "# 标题"
        })))
        .expect("写入失败");
        assert!(
            !dir.path().join(".env").exists(),
            "不应经悬空链接建出受保护文件 .env"
        );
    }

    /// 目标是已存在的目录：在写 tmp 之前拒绝（目录原样保留、不残留 tmp）
    #[test]
    fn test_write_docx_rejects_directory_target() {
        let dir = super::super::test_workspace_dir().expect("创建临时目录失败");
        let target = dir.path().join("folder.docx");
        std::fs::create_dir(&target).unwrap();
        let path_str = target.to_string_lossy().to_string();
        let rt = tokio::runtime::Runtime::new().unwrap();

        let err = rt
            .block_on(WriteDocx.execute(serde_json::json!({
                "path": &path_str,
                "content": "# 标题"
            })))
            .expect_err("目标是目录时必须拒绝");
        assert!(
            err.to_string().contains("目录"),
            "错误信息应说明目标是目录，实际: {err}"
        );
        assert!(target.is_dir(), "已存在的目录不应被改动");
        assert!(
            !dir.path().join("folder.docx.write_docx.tmp").exists(),
            "被拒绝时不应留下 tmp 文件"
        );
    }

    /// 4.3-G：GFM 表格转为真实 Word 表格
    #[test]
    fn test_write_docx_markdown_table() {
        let dir = super::super::test_workspace_dir().expect("创建临时目录失败");
        let path_str = dir.path().join("table.docx").to_string_lossy().to_string();

        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(WriteDocx.execute(serde_json::json!({
            "path": &path_str,
            "content": "# 报表

| 姓名 | 年龄 |
| --- | ---: |
| 张三 | 28 |
| 李四 | 35 |"
        })))
        .expect("写入失败");

        let content = rt
            .block_on(ReadDocx.execute(serde_json::json!({ "path": &path_str })))
            .expect("读取失败");
        assert!(content.contains("[表格]"), "缺少表格标记: {content}");
        assert!(content.contains("姓名"), "表头缺失: {content}");
        assert!(content.contains("张三"), "表体缺失: {content}");
    }

    /// 4.3-H/J：标题样式、列表编号与 TOC 域都写入包内
    #[test]
    fn test_write_docx_styles_numbering_and_toc() {
        use std::io::Read;

        let dir = super::super::test_workspace_dir().expect("创建临时目录失败");
        let path_str = dir.path().join("styled.docx").to_string_lossy().to_string();

        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(WriteDocx.execute(serde_json::json!({
            "path": &path_str,
            "content": "[TOC]
# 标题
- 项目
1. 步骤"
        })))
        .expect("写入失败");

        let file = std::fs::File::open(&path_str).expect("打开 docx 失败");
        let mut archive = zip::ZipArchive::new(file).expect("解析 zip 失败");

        let mut styles = String::new();
        archive
            .by_name("word/styles.xml")
            .expect("缺少 styles.xml")
            .read_to_string(&mut styles)
            .unwrap();
        assert!(styles.contains("Heading1"), "缺少 Heading1 样式定义");

        assert!(
            archive.by_name("word/numbering.xml").is_ok(),
            "缺少 numbering.xml"
        );

        let mut document = String::new();
        archive
            .by_name("word/document.xml")
            .expect("缺少 document.xml")
            .read_to_string(&mut document)
            .unwrap();
        // TOC 应写成域代码，而不是把 `[TOC]` 字面量当普通段落输出
        assert!(document.contains("instrText"), "缺少 TOC 域: {document}");
        assert!(
            !document.contains("[TOC]"),
            "TOC 标记被当成普通文本: {document}"
        );
        assert!(document.contains("numId"), "列表未挂接编号");
    }

    #[test]
    fn test_table_syntax_helpers() {
        let lines = ["| 姓名 | 年龄 |", "| --- | ---: |", "| 张三 | 28 |"];
        assert!(is_table_header(&lines, 0));
        assert!(is_separator_cell(":---:"));
        assert!(!is_separator_cell("---a"));
        assert_eq!(split_table_row("| a | b |"), vec!["a", "b"]);
        assert_eq!(strip_numbered_prefix("12. 步骤").as_deref(), Some("步骤"));
        assert_eq!(strip_numbered_prefix("a. 不是列表"), None);
    }

    /// 4.3-J：嵌套表格内容不能被跳过
    #[test]
    fn test_read_docx_nested_table() {
        use docx_rs::{Docx, Paragraph, Run, Table, TableCell, TableRow};

        let dir = super::super::test_workspace_dir().expect("创建临时目录失败");
        let path_str = dir.path().join("nested.docx").to_string_lossy().to_string();

        let inner =
            Table::new(vec![TableRow::new(vec![TableCell::new().add_paragraph(
                Paragraph::new().add_run(Run::new().add_text("内层单元格")),
            )])]);
        let outer = Table::new(vec![TableRow::new(vec![TableCell::new().add_table(inner)])]);
        let file = std::fs::File::create(&path_str).expect("创建文件失败");
        Docx::new()
            .add_table(outer)
            .build()
            .pack(file)
            .expect("生成 docx 失败");

        let rt = tokio::runtime::Runtime::new().unwrap();
        let content = rt
            .block_on(ReadDocx.execute(serde_json::json!({ "path": &path_str })))
            .expect("读取失败");
        assert!(
            content.contains("内层单元格"),
            "嵌套表格内容丢失: {content}"
        );
    }
}

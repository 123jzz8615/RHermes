//! Excel 读写工具
//!
//! - read_excel: 使用 calamine 读取 .xlsx / .xls 文件
//! - write_excel: 使用 rust_xlsxwriter 写入 .xlsx 文件

use async_trait::async_trait;
use serde_json::Value;

use crate::tools::builtin::{atomic_write_with_tmp, reject_directory_target};
use crate::tools::office::{check_workspace, ensure_parent_dir};
use crate::tools::{ParamDef, ParamType, Tool, ToolError};

// ---- read_excel ----

/// 读取 Excel 文件（.xlsx / .xls），返回表格数据
pub struct ReadExcel;

#[async_trait]
impl Tool for ReadExcel {
    fn name(&self) -> String {
        "read_excel".into()
    }
    fn description(&self) -> String {
        "读取 Excel 文件(.xlsx/.xls)，返回表格数据。可指定工作表名称".into()
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    fn parameters(&self) -> Vec<ParamDef> {
        vec![
            ParamDef::required("path", ParamType::String, "Excel 文件路径(.xlsx/.xls)"),
            ParamDef::optional("sheet", ParamType::String, "工作表名称（不指定则读第一个）"),
            ParamDef::optional("max_rows", ParamType::Integer, "最多返回的行数（默认 500）"),
        ]
    }
    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let path = crate::tools::get_string_arg(&args, "path")?;
        let sheet = crate::tools::get_optional_string(&args, "sheet");
        let max_rows = args.get("max_rows").and_then(|v| v.as_u64()).unwrap_or(500) as usize;

        let abs = check_workspace(&path).map_err(ToolError::ExecutionFailed)?;

        // spawn_blocking: calamine 是同步 API
        let result = tokio::task::spawn_blocking(move || -> Result<String, String> {
            use calamine::{Reader, open_workbook_auto};

            // 按扩展名自动分派：.xlsx 走 ZIP/XML，.xls 走 BIFF
            let mut workbook =
                open_workbook_auto(&abs).map_err(|e| format!("打开 Excel 失败: {e}"))?;

            // 确定要读取的 sheet
            let sheet_names = workbook.sheet_names();
            if sheet_names.is_empty() {
                return Err("Excel 文件中没有工作表".into());
            }

            let target_sheet = if let Some(s) = &sheet {
                if sheet_names.iter().any(|n| n == s) {
                    s.clone()
                } else {
                    return Err(format!(
                        "工作表 '{}' 不存在，可用: {}",
                        s,
                        sheet_names.join(", ")
                    ));
                }
            } else {
                sheet_names[0].clone()
            };

            let range = workbook
                .worksheet_range(&target_sheet)
                .map_err(|e| format!("读取工作表失败: {e}"))?;

            let height = range.height();
            let width = range.width();
            if height == 0 || width == 0 {
                return Ok(format!("📊 Sheet \"{target_sheet}\" 为空"));
            }

            // 转为 CSV
            let limited_rows = height.min(max_rows);
            let mut csv = String::with_capacity(limited_rows * width * 8);
            for (_row_idx, row) in range.rows().take(limited_rows).enumerate() {
                for (col_idx, cell) in row.iter().enumerate() {
                    if col_idx > 0 {
                        csv.push(',');
                    }
                    // 转义 CSV 中的逗号和引号
                    let cell_str = format_cell(cell);
                    if cell_str.contains(',') || cell_str.contains('"') || cell_str.contains('\n') {
                        csv.push('"');
                        csv.push_str(&cell_str.replace('"', "\"\""));
                        csv.push('"');
                    } else {
                        csv.push_str(&cell_str);
                    }
                }
                csv.push('\n');
            }

            let truncated = if height > limited_rows {
                format!("\n（截断，共 {height} 行，显示前 {limited_rows} 行）")
            } else {
                String::new()
            };

            Ok(format!(
                "📊 Sheet \"{target_sheet}\" ({height} 行 × {width} 列){truncated}:\n{csv}"
            ))
        })
        .await
        .map_err(|e| ToolError::ExecutionFailed(format!("Excel 线程崩溃: {e}")))?
        .map_err(ToolError::ExecutionFailed)?;

        Ok(result)
    }
}

/// 将 calamine Data 格式化为字符串
fn format_cell(data: &calamine::Data) -> String {
    use calamine::DataType;
    if data.is_empty() {
        String::new()
    } else if let Some(s) = data.get_string() {
        s.to_string()
    } else if let Some(i) = data.get_int() {
        i.to_string()
    } else if let Some(f) = data.get_float() {
        // 整数浮点不显示小数点
        if f.fract() == 0.0 && f.abs() < 1e15 {
            format!("{}", f as i64)
        } else {
            format!("{f}")
        }
    } else if let Some(b) = data.get_bool() {
        b.to_string()
    } else {
        data.as_string().unwrap_or_default()
    }
}

// ---- write_excel ----

/// 将 JSON 二维数组写入 Excel 文件
pub struct WriteExcel;

#[async_trait]
impl Tool for WriteExcel {
    fn name(&self) -> String {
        "write_excel".into()
    }
    fn description(&self) -> String {
        "将 JSON 二维数组写入 Excel(.xlsx) 文件。单表用 data，多表用 sheets；单元格可用 {\"formula\":\"=SUM(B2:B3)\",\"result\":30} 写入公式".into()
    }
    fn parallel_safe(&self) -> bool {
        false
    }
    fn parameters(&self) -> Vec<ParamDef> {
        vec![
            ParamDef::required("path", ParamType::String, "输出文件路径(.xlsx)"),
            ParamDef::optional(
                "data",
                ParamType::Array,
                "单个工作表的二维数组，如 [[\"姓名\",\"年龄\"],[\"张三\",28]]（与 sheets 二选一）",
            ),
            ParamDef::optional("sheet", ParamType::String, "工作表名称（默认 Sheet1）"),
            ParamDef::optional(
                "sheets",
                ParamType::Array,
                "多工作表：[{\"name\":\"S1\",\"data\":[[...]]}, ...]（与 data 二选一）",
            ),
        ]
    }
    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let path = crate::tools::get_string_arg(&args, "path")?;
        let sheet_name =
            crate::tools::get_optional_string(&args, "sheet").unwrap_or_else(|| "Sheet1".into());
        let data = args.get("data");
        let sheets = args.get("sheets");

        // data / sheets 二选一，保持旧调用的单表语义
        let sheet_specs: Vec<(String, Vec<Value>)> = match (data, sheets) {
            (Some(_), Some(_)) => {
                return Err(ToolError::InvalidParam(
                    "data 与 sheets 只能提供一个".into(),
                ));
            }
            (None, None) => {
                return Err(ToolError::MissingParam("data".into()));
            }
            (Some(data), None) => {
                let rows = data
                    .as_array()
                    .ok_or_else(|| ToolError::InvalidParam("data 必须是数组".into()))?
                    .clone();
                vec![(sheet_name, rows)]
            }
            (None, Some(sheets)) => {
                let sheets = sheets
                    .as_array()
                    .ok_or_else(|| ToolError::InvalidParam("sheets 必须是数组".into()))?;
                if sheets.is_empty() {
                    return Err(ToolError::InvalidParam("sheets 不能为空".into()));
                }
                let mut specs = Vec::with_capacity(sheets.len());
                for (i, sheet) in sheets.iter().enumerate() {
                    let name = sheet
                        .get("name")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("Sheet{}", i + 1));
                    let rows = sheet
                        .get("data")
                        .ok_or_else(|| ToolError::MissingParam(format!("sheets[{i}].data")))?
                        .as_array()
                        .ok_or_else(|| {
                            ToolError::InvalidParam(format!("sheets[{i}].data 必须是数组"))
                        })?
                        .clone();
                    specs.push((name, rows));
                }
                specs
            }
        };

        let abs = check_workspace(&path).map_err(ToolError::ExecutionFailed)?;
        reject_directory_target(&path, &abs).map_err(ToolError::ExecutionFailed)?;

        // 边界校验之后再建目录，避免新建目录放宽工作目录限制
        ensure_parent_dir(&abs).await?;

        // 先在内存里生成完整 xlsx，再经 tmp + rename 原子替换：目标是受保护文件的硬链接
        // 或符号链接（含悬空链接）时，rename 只替换目录项，不会改动链接指向的文件
        type ExcelBytes = (Vec<u8>, Vec<String>);
        let result = tokio::task::spawn_blocking(move || -> Result<ExcelBytes, String> {
            use rust_xlsxwriter::{Format, Workbook};

            let mut wb = Workbook::new();
            let header_format = Format::new().set_bold();
            let body_format = Format::new();
            let mut summary = Vec::with_capacity(sheet_specs.len());

            for (name, rows) in &sheet_specs {
                let ws = wb
                    .add_worksheet()
                    .set_name(name)
                    .map_err(|e| format!("设置工作表名失败: {e}"))?;

                let mut col_count = 0usize;
                for (row_idx, row) in rows.iter().enumerate() {
                    let row_arr = row.as_array().ok_or_else(|| {
                        format!("{name} 第 {row_idx} 行不是数组（每行必须是数组）")
                    })?;
                    if row_arr.len() > col_count {
                        col_count = row_arr.len();
                    }
                    // 第一行用表头格式（加粗）
                    let format = if row_idx == 0 {
                        &header_format
                    } else {
                        &body_format
                    };
                    for (col_idx, cell) in row_arr.iter().enumerate() {
                        write_cell(ws, row_idx as u32, col_idx as u16, cell, format)?;
                    }
                }

                // 自适应列宽（简单估算）
                for col in 0..col_count as u16 {
                    let _ = ws.set_column_width(col, 15);
                }
                summary.push(format!("{name} {}×{}", rows.len(), col_count));
            }

            let bytes = wb
                .save_to_buffer()
                .map_err(|e| format!("保存 Excel 失败: {e}"))?;
            Ok((bytes, summary))
        })
        .await
        .map_err(|e| ToolError::ExecutionFailed(format!("Excel 写入线程崩溃: {e}")))?
        .map_err(ToolError::ExecutionFailed)?;

        atomic_write_with_tmp(&abs, ".write_excel.tmp", &result.0).await?;

        Ok(format!("✅ 已生成 {path} ({})", result.1.join(", ")))
    }
}

/// 写入单个单元格；对象形式的 `{"formula": "...", "result": ...}` 写公式
fn write_cell(
    ws: &mut rust_xlsxwriter::Worksheet,
    row: u32,
    col: u16,
    cell: &Value,
    format: &rust_xlsxwriter::Format,
) -> Result<(), String> {
    use rust_xlsxwriter::Formula;

    match cell {
        Value::String(s) => {
            ws.write_string_with_format(row, col, s, format)
                .map_err(|e| format!("写入失败: {e}"))?;
        }
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                ws.write_number_with_format(row, col, i as f64, format)
                    .map_err(|e| format!("写入失败: {e}"))?;
            } else if let Some(f) = n.as_f64() {
                ws.write_number_with_format(row, col, f, format)
                    .map_err(|e| format!("写入失败: {e}"))?;
            }
        }
        Value::Bool(b) => {
            ws.write_string_with_format(row, col, b.to_string(), format)
                .map_err(|e| format!("写入失败: {e}"))?;
        }
        Value::Object(obj) if obj.get("formula").and_then(|v| v.as_str()).is_some() => {
            let formula_text = obj["formula"].as_str().unwrap_or_default();
            let mut formula = Formula::new(formula_text);
            if let Some(result) = obj.get("result") {
                // 缓存结果：不重算的阅读器（如部分预览器）也能显示值
                let cached = match result {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                formula = formula.set_result(cached);
            }
            ws.write_formula_with_format(row, col, formula, format)
                .map_err(|e| format!("写入公式失败: {e}"))?;
        }
        Value::Null => {}
        _ => {
            // 复杂类型序列化为 JSON 字符串
            ws.write_string_with_format(row, col, cell.to_string(), format)
                .map_err(|e| format!("写入失败: {e}"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_read_write_excel_roundtrip() {
        // 临时目录必须落在允许根内，否则被 check_workspace(resolve_within_roots(false)) 拒绝。
        // 注意：`include_data_root=false` 时允许根**只有** GLOBAL_WORKSPACE，所以这里
        // 必须显式初始化它 —— 详见 `crate::tools::office::test_workspace_dir`。
        let dir = super::super::test_workspace_dir().expect("创建临时目录失败");
        let path_str = dir
            .path()
            .join("test_excel.xlsx")
            .to_string_lossy()
            .to_string();

        // 先写
        let write_tool = WriteExcel;
        let data = serde_json::json!([
            ["姓名", "年龄", "城市"],
            ["张三", 28, "北京"],
            ["李四", 35, "上海"],
        ]);
        let args = serde_json::json!({
            "path": &path_str,
            "data": data,
            "sheet": "员工"
        });
        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(write_tool.execute(args));
        assert!(result.is_ok(), "写入失败: {:?}", result);

        // 再读
        let read_tool = ReadExcel;
        let args = serde_json::json!({ "path": &path_str, "sheet": "员工" });
        let result = rt.block_on(read_tool.execute(args));
        assert!(result.is_ok(), "读取失败: {:?}", result);
        let content = result.unwrap();
        assert!(content.contains("张三"), "内容缺少张三: {content}");
        assert!(content.contains("员工"), "Sheet 名错误: {content}");

        // TempDir Drop 时自动清理
    }

    /// 4.3-C：旧版 BIFF .xls 通过 open_workbook_auto 正常读取
    #[test]
    fn test_read_excel_legacy_xls() {
        let dir = super::super::test_workspace_dir().expect("创建临时目录失败");
        let path_str = dir.path().join("legacy.xls").to_string_lossy().to_string();
        std::fs::write(&path_str, include_bytes!("testdata/legacy.xls")).expect("写测试文件失败");

        let rt = tokio::runtime::Runtime::new().unwrap();
        let content = rt
            .block_on(ReadExcel.execute(serde_json::json!({ "path": &path_str, "sheet": "员工" })))
            .expect("读取 .xls 失败");
        assert!(content.contains("张三"), "内容缺少张三: {content}");
        assert!(content.contains("员工"), "Sheet 名错误: {content}");
    }

    #[test]
    fn test_write_excel_creates_missing_parent_dirs() {
        let dir = super::super::test_workspace_dir().expect("创建临时目录失败");
        let path_str = dir
            .path()
            .join("new_a")
            .join("new_b")
            .join("deep.xlsx")
            .to_string_lossy()
            .to_string();

        let args = serde_json::json!({
            "path": &path_str,
            "data": [["姓名"], ["张三"]],
        });
        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(WriteExcel.execute(args));
        assert!(result.is_ok(), "多层目录下写入失败: {result:?}");
        assert!(
            std::path::Path::new(&path_str).exists(),
            "文件未生成: {path_str}"
        );
    }

    #[test]
    fn test_write_excel_rejects_out_of_workspace_without_creating_dirs() {
        let dir = super::super::test_workspace_dir().expect("创建临时目录失败");
        // `..` 逃逸到允许根之外：必须在校验阶段被拒绝，且不留下任何目录
        let outside_dir = dir
            .path()
            .join("..")
            .join("..")
            .join("rhermes_escape_probe");
        let path_str = outside_dir.join("x.xlsx").to_string_lossy().to_string();

        let args = serde_json::json!({
            "path": &path_str,
            "data": [["姓名"]],
        });
        let rt = tokio::runtime::Runtime::new().unwrap();
        let err = rt
            .block_on(WriteExcel.execute(args))
            .expect_err("必须拒绝越界写入");
        assert!(
            err.to_string().contains("超出允许的工作目录范围"),
            "错误信息应说明越界，实际: {err}"
        );
        assert!(!outside_dir.exists(), "越界路径不应被创建目录");
    }

    /// tmp 路径上已有文件：不覆盖也不跟随，直接报错，目标文件与已有 tmp 都保持原样
    #[test]
    fn test_write_excel_refuses_existing_tmp_file() {
        let dir = super::super::test_workspace_dir().expect("创建临时目录失败");
        let target = dir.path().join("book.xlsx");
        std::fs::write(&target, "OLD").unwrap();
        let tmp = dir.path().join("book.xlsx.write_excel.tmp");
        std::fs::write(&tmp, "KEEP").unwrap();
        let path_str = target.to_string_lossy().to_string();
        let rt = tokio::runtime::Runtime::new().unwrap();

        let err = rt
            .block_on(WriteExcel.execute(serde_json::json!({
                "path": &path_str,
                "data": [["甲"], ["乙"]]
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
    fn test_write_excel_tmp_symlink_not_followed() {
        let dir = super::super::test_workspace_dir().expect("创建临时目录失败");
        let outside = tempfile::tempdir().expect("创建临时目录失败");
        let secret = outside.path().join("secret.txt");
        std::fs::write(&secret, "KEEP_OUTSIDE").unwrap();
        let tmp = dir.path().join("book.xlsx.write_excel.tmp");

        // 无权限创建符号链接时（如 Windows 未开启开发者模式）跳过本用例
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&secret, &tmp).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&secret, &tmp).is_ok();
        if !linked {
            eprintln!("跳过：当前环境无法创建符号链接");
            return;
        }

        let path_str = dir.path().join("book.xlsx").to_string_lossy().to_string();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let err = rt
            .block_on(WriteExcel.execute(serde_json::json!({
                "path": &path_str,
                "data": [["甲"], ["乙"]]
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
    fn test_write_excel_hardlink_target_does_not_overwrite_protected_file() {
        let dir = super::super::test_workspace_dir().expect("创建临时目录失败");
        let env = dir.path().join(".env");
        std::fs::write(&env, "KEEP=1").unwrap();
        let alias = dir.path().join("alias.xlsx");
        if std::fs::hard_link(&env, &alias).is_err() {
            eprintln!("跳过：当前环境无法创建硬链接");
            return;
        }
        let path_str = alias.to_string_lossy().to_string();
        let rt = tokio::runtime::Runtime::new().unwrap();

        rt.block_on(WriteExcel.execute(serde_json::json!({
            "path": &path_str,
            "data": [["pwned"]]
        })))
        .expect("写入失败");
        assert_eq!(
            std::fs::read_to_string(&env).unwrap(),
            "KEEP=1",
            "受保护文件不应被经硬链接目标的写入改动"
        );
        assert!(
            std::fs::read(&alias).unwrap().starts_with(b"PK"),
            "目标应被替换为新生成的 xlsx"
        );
    }

    /// 目标位置是悬空符号链接（指向工作目录外尚不存在的文件，或指向尚不存在的 `.env`）：
    /// tmp + rename 替换链接本身，不会经链接在外部 / 受保护位置建出文件
    #[cfg(unix)]
    #[test]
    fn test_write_excel_dangling_symlink_target_not_followed() {
        let dir = super::super::test_workspace_dir().expect("创建临时目录失败");
        let outside = tempfile::tempdir().expect("创建临时目录失败");
        let outside_target = outside.path().join("outside.xlsx");
        let out_link = dir.path().join("out.xlsx");
        let env_link = dir.path().join("alias.xlsx");
        if std::os::unix::fs::symlink(&outside_target, &out_link).is_err()
            || std::os::unix::fs::symlink(".env", &env_link).is_err()
        {
            eprintln!("跳过：当前环境无法创建符号链接");
            return;
        }
        let rt = tokio::runtime::Runtime::new().unwrap();

        rt.block_on(WriteExcel.execute(serde_json::json!({
            "path": out_link.to_string_lossy(),
            "data": [["甲"]]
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

        rt.block_on(WriteExcel.execute(serde_json::json!({
            "path": env_link.to_string_lossy(),
            "data": [["甲"]]
        })))
        .expect("写入失败");
        assert!(
            !dir.path().join(".env").exists(),
            "不应经悬空链接建出受保护文件 .env"
        );
    }

    /// 目标是已存在的目录：在写 tmp 之前拒绝（目录原样保留、不残留 tmp）
    #[test]
    fn test_write_excel_rejects_directory_target() {
        let dir = super::super::test_workspace_dir().expect("创建临时目录失败");
        let target = dir.path().join("folder.xlsx");
        std::fs::create_dir(&target).unwrap();
        let path_str = target.to_string_lossy().to_string();
        let rt = tokio::runtime::Runtime::new().unwrap();

        let err = rt
            .block_on(WriteExcel.execute(serde_json::json!({
                "path": &path_str,
                "data": [["甲"]]
            })))
            .expect_err("目标是目录时必须拒绝");
        assert!(
            err.to_string().contains("目录"),
            "错误信息应说明目标是目录，实际: {err}"
        );
        assert!(target.is_dir(), "已存在的目录不应被改动");
        assert!(
            !dir.path().join("folder.xlsx.write_excel.tmp").exists(),
            "被拒绝时不应留下 tmp 文件"
        );
    }

    /// 4.3-I：多工作表 + 公式单元格
    #[test]
    fn test_write_excel_multi_sheet_and_formula() {
        let dir = super::super::test_workspace_dir().expect("创建临时目录失败");
        let path_str = dir.path().join("multi.xlsx").to_string_lossy().to_string();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt
            .block_on(WriteExcel.execute(serde_json::json!({
                "path": &path_str,
                "sheets": [
                    {
                        "name": "汇总",
                        "data": [
                            ["项目", "金额"],
                            ["A", 10],
                            ["B", 20],
                            ["合计", {"formula": "=SUM(B2:B3)", "result": 30}]
                        ]
                    },
                    {
                        "name": "明细",
                        "data": [["编号"], [1], [2]]
                    }
                ]
            })))
            .expect("写入失败");
        assert!(result.contains("汇总"), "返回缺少汇总表: {result}");
        assert!(result.contains("明细"), "返回缺少明细表: {result}");

        // 第二个工作表真实存在
        let file = std::fs::File::open(&path_str).expect("打开 xlsx 失败");
        let mut archive = zip::ZipArchive::new(file).expect("解析 zip 失败");
        assert!(
            archive.by_name("xl/worksheets/sheet2.xml").is_ok(),
            "缺少第二个工作表"
        );

        let content = rt
            .block_on(ReadExcel.execute(serde_json::json!({
                "path": &path_str,
                "sheet": "汇总"
            })))
            .expect("读取失败");
        assert!(content.contains("合计"), "公式行缺失: {content}");

        // 公式单元格真的写成了公式 + 缓存结果（不是把对象当文本写出去）
        use std::io::Read as _;
        let file = std::fs::File::open(&path_str).expect("打开 xlsx 失败");
        let mut archive = zip::ZipArchive::new(file).expect("解析 zip 失败");
        let mut sheet1 = String::new();
        archive
            .by_name("xl/worksheets/sheet1.xml")
            .expect("缺少第一个工作表")
            .read_to_string(&mut sheet1)
            .unwrap();
        assert!(sheet1.contains("<f>SUM(B2:B3)</f>"), "公式未写入: {sheet1}");
        assert!(sheet1.contains("<v>30</v>"), "公式缓存结果未写入: {sheet1}");
    }

    #[test]
    fn test_write_excel_rejects_data_and_sheets_together() {
        let dir = super::super::test_workspace_dir().expect("创建临时目录失败");
        let path_str = dir.path().join("bad.xlsx").to_string_lossy().to_string();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let err = rt
            .block_on(WriteExcel.execute(serde_json::json!({
                "path": &path_str,
                "data": [["A"]],
                "sheets": [{"name": "S1", "data": [["B"]]}]
            })))
            .expect_err("data 与 sheets 同时提供应报错");
        assert!(err.to_string().contains("只能提供一个"), "错误信息: {err}");
    }
}

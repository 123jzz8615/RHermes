//! Office 文档处理工具
//!
//! 支持 Excel(.xlsx/.xls)、Word(.docx)、PowerPoint(.pptx) 的读取和写入。
//! - Excel: calamine (读) + rust_xlsxwriter (写)
//! - Word: docx-rs (读写)
//! - PPTX: zip + quick-xml (读) + 手写 OOXML (写)

mod excel;
mod pptx;
mod word;

pub use excel::{ReadExcel, WriteExcel};
pub use pptx::{ReadPptx, WritePptx};
pub use word::{ReadDocx, WriteDocx};

/// 写入与读取目标的路径校验：工作目录边界 + 受保护文件（write_docx / write_excel / write_pptx
/// 及三个读取工具共用）
///
/// 复用 builtin.rs 中的 GLOBAL_WORKSPACE 沙箱策略，并与 `write_file` 同一口径——
/// 配置/密钥文件不可被 Office 写入工具覆盖。
/// 返回 Ok(绝对路径) 或 Err(错误消息)。
fn check_workspace(path: &str) -> Result<String, String> {
    let protected_err = |p: &str| {
        format!("⛔ 安全策略: 路径 '{p}' 是受保护文件（配置/密钥/系统文件），不可通过 Agent 修改。")
    };

    // 安全检查: 配置文件保护（与 write_file 一致）
    if crate::tools::builtin::is_protected_path(path) {
        return Err(protected_err(path));
    }

    // 统一走 builtin::resolve_within_roots：
    // lexical normalize 消解 `..` + 已存在祖先 canonicalize（防 junction/短名/符号链接逃逸）
    // 传 false 保持原语义：只允许工作目录，不放行 data_root(home/)
    let abs = crate::tools::builtin::resolve_within_roots(path, false)?
        .to_string_lossy()
        .to_string();

    // 解析结果再查一次受保护名单：`.env/.` 这类写法字面上不是受保护路径，归一后正是 `.env`
    if crate::tools::builtin::is_protected_path(&abs) {
        return Err(protected_err(path));
    }

    // 目标已存在时再看符号链接的真实目标：工作目录内的别名链接可以指向 .env，
    // 而建文件时会跟随链接截断真实文件（write_file 走 tmp + rename，只会替换链接本身）
    if let Ok(real) = std::path::Path::new(&abs).canonicalize() {
        if crate::tools::builtin::is_protected_path(&real.to_string_lossy()) {
            return Err(format!(
                "⛔ 安全策略: 路径 '{path}' 经链接解析后指向受保护文件（配置/密钥/系统文件），不可通过 Agent 修改。"
            ));
        }
    }
    Ok(abs)
}

/// 确保目标文件的父目录存在（与 `write_file` 的行为一致）
///
/// 必须在 `check_workspace` **之后**调用：先做边界校验，建目录不会放宽工作目录限制。
async fn ensure_parent_dir(path: &str) -> Result<(), crate::tools::ToolError> {
    let parent = match std::path::Path::new(path).parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => return Ok(()),
    };
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(crate::tools::ToolError::Io)
}

// ---- 测试辅助：确定落在允许根内的临时目录 ----

#[cfg(test)]
use workspace_test_util::test_workspace_dir;

#[cfg(test)]
mod workspace_test_util {
    use crate::tools::builtin::GLOBAL_WORKSPACE;

    /// 返回一个**确定落在允许根内**的临时目录（`include_data_root=false` 语义）。
    ///
    /// `check_workspace` 走 `resolve_within_roots(path, false)`，其允许根**只有**
    /// `GLOBAL_WORKSPACE`。早期测试直接在 cwd 下建临时目录、且从不初始化该全局量，
    /// 一旦其它模块（如 dispatcher / builtin 的用例）抢先把它设成别处，本模块的
    /// roundtrip 测试就被边界校验拒绝 —— 表现即「单独跑全过、混在全量跑必挂」。
    ///
    /// 处理：未初始化时显式 `set_workspace(cwd)`（幂等）；然后**一律以全局量当前值
    /// 为基址**（它就是边界校验的准绳，用它建临时目录必然合法），目录不存在则创建。
    /// cwd 仅作全局量缺失时的兜底。
    pub(super) fn test_workspace_dir() -> std::io::Result<tempfile::TempDir> {
        let cwd = std::env::current_dir()?;
        if GLOBAL_WORKSPACE.get().is_none() {
            let _ = crate::tools::set_workspace(cwd.to_string_lossy().to_string());
        }
        let base = match GLOBAL_WORKSPACE.get() {
            Some(ws) => std::path::PathBuf::from(ws),
            None => cwd,
        };
        if !base.exists() {
            std::fs::create_dir_all(&base)?;
        }
        tempfile::tempdir_in(base)
    }
}

#[cfg(test)]
mod tests {
    use super::{check_workspace, test_workspace_dir};

    /// 与 write_file 同一口径：三个 Office 写入工具都不能覆盖受保护文件
    #[test]
    fn test_check_workspace_rejects_protected_file() {
        let dir = test_workspace_dir().expect("创建临时目录失败");
        let env = dir.path().join(".env");
        std::fs::write(&env, "KEEP=1").unwrap();

        let err = check_workspace(&env.to_string_lossy()).expect_err("必须拒绝写入受保护文件");
        assert!(
            err.contains("受保护文件"),
            "错误信息应说明受保护，实际: {err}"
        );
    }

    /// `.env/.` 这类写法字面上不是受保护路径，归一后正是 `.env`：目标不存在时也要拒绝
    #[test]
    fn test_check_workspace_rejects_normalized_protected_path() {
        let dir = test_workspace_dir().expect("创建临时目录失败");
        let target = dir.path().join(".env").join(".");
        assert!(
            !dir.path().join(".env").exists(),
            "前置条件：受保护文件尚不存在，只能靠路径解析后的复检拦住"
        );

        let err = check_workspace(&target.to_string_lossy()).expect_err("必须拒绝");
        assert!(
            err.contains("受保护文件"),
            "错误信息应说明受保护，实际: {err}"
        );
    }

    /// 工作目录内的别名链接指向受保护文件：目标已存在，按真实目标拒绝
    #[cfg(any(unix, windows))]
    #[test]
    fn test_check_workspace_rejects_protected_file_via_symlink() {
        let dir = test_workspace_dir().expect("创建临时目录失败");
        let env = dir.path().join(".env");
        std::fs::write(&env, "KEEP=1").unwrap();
        let alias = dir.path().join("alias.pptx");

        // 无权限创建符号链接时（如 Windows 未开启开发者模式）跳过本用例
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&env, &alias).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&env, &alias).is_ok();
        if !linked {
            eprintln!("跳过：当前环境无法创建符号链接");
            return;
        }

        let err = check_workspace(&alias.to_string_lossy())
            .expect_err("必须拒绝经别名链接写入受保护文件");
        assert!(
            err.contains("受保护文件"),
            "错误信息应说明受保护，实际: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(&env).unwrap(),
            "KEEP=1",
            "受保护文件内容不应被改动"
        );
    }

    /// 工作目录内的普通目标照常放行
    #[test]
    fn test_check_workspace_allows_normal_file() {
        let dir = test_workspace_dir().expect("创建临时目录失败");
        let target = dir.path().join("out.pptx");

        let abs = check_workspace(&target.to_string_lossy()).expect("普通文件应放行");
        assert!(abs.ends_with("out.pptx"), "应返回目标路径: {abs}");
    }
}

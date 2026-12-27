//! RHermes 内置工具实现（re-export shim）
//!
//! 历史上全部内置工具实现在本文件中；按功能域机械拆分为 11 个子模块
//! （声明在 `crate::tools` 下）后，这里只保留对外 re-export。
//! `crate::tools::*`（经 mod.rs 的 `pub use builtin::*`）与
//! `crate::tools::builtin::*` 的对外路径均保持不变，src/tools/ 之外的
//! 代码无需任何改动。
//!
//! 每个工具都实现了 `Tool` trait，并声明 `parallel_safe` 标志。

// ---------------------------------------------------------------------------
// 对外 re-export：保持拆分前的名字空间完全不变
// ---------------------------------------------------------------------------

pub use super::delegate::*;
pub use super::exec::*;
pub use super::fs::*;
pub use super::kb::*;
pub use super::memory::*;
pub use super::registry_ext::*;
pub use super::run_plugin::*;
// security 模块内全部为 pub(crate)/私有项（命令安全与受保护路径检查），
// 与拆分前一致只在 crate 内可见，因此按 pub(crate) 重导出。
pub(crate) use super::security::*;
pub use super::skill_tools::*;
pub use super::web::*;
pub use super::workspace::*;

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
#[path = "builtin_tests.rs"]
mod tests;

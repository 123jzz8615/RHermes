//! std 同步锁的毒化（poisoned lock）恢复工具
//!
//! 背景：长驻进程（Gateway / 微信 / 企微 / Telegram 渠道）里，若某线程在
//! 持锁期间 panic，std 锁会进入「毒化」状态；此后其他线程对锁 guard 直接
//! `unwrap` 会连锁 panic，导致整个进程死亡、所有渠道失联。
//!
//! 本模块提供 `unwrap_or_else(|e| e.into_inner())` 的统一封装：放弃毒化
//! 标记、取回锁内的数据继续运行。这是为长驻 Gateway 做的取舍 ——
//! **进程存活优先于数据一致性**：毒化只代表「曾有 panic 发生在临界区内」，
//! 数据可能处于中间态，各调用点按自身语义容忍（缓冲区少一段文本 / 缓存
//! 过期重建，远好于整个进程死亡）。
//!
//! 仅适用于 `std::sync` 锁。`tokio::sync` 锁没有毒化概念（`await` 期间
//! panic 不会毒化锁），不在本工具覆盖范围内。
//!
//! 使用方式（替换对 `Mutex` / `RwLock` guard 的直接 `unwrap`）：
//!
//! ```text
//! use crate::core::lock::lock_recover;
//! let mut buf = lock_recover(&self.buffer);
//! ```

/// 获取 `std::sync::Mutex` 锁，毒化时恢复而非 panic
///
/// 等价于 `m.lock().unwrap_or_else(|e| e.into_inner())`。
///
/// 语义：若上一任持锁线程在临界区内 panic，锁会被毒化；本函数选择
/// 取回 guard 继续执行（数据可能处于中间态），而不是连锁 panic。
/// 对长驻 Gateway / 渠道进程而言，「带中间态数据继续跑」优于
/// 「整个进程死掉导致渠道失联」。临界区内 panic 本身通常已被上层
/// `catch_unwind` / tokio task 边界隔离，毒化多数情况下只是残留标记。
pub fn lock_recover<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// 获取 `std::sync::RwLock` 读锁，毒化时恢复而非 panic
///
/// 等价于 `rw.read().unwrap_or_else(|e| e.into_inner())`。
///
/// 语义同 [`lock_recover`]：读侧通常只做快照 / 查询，毒化后继续读
/// 最坏拿到中间态数据，仍优于进程死亡。
pub fn read_recover<T>(rw: &std::sync::RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    rw.read().unwrap_or_else(|e| e.into_inner())
}

/// 获取 `std::sync::RwLock` 写锁，毒化时恢复而非 panic
///
/// 等价于 `rw.write().unwrap_or_else(|e| e.into_inner())`。
///
/// 语义同 [`lock_recover`]：写侧恢复后可能基于中间态数据继续写，
/// 调用方需自行容忍（如缓冲区 / 缓存类数据可整体覆盖重建）。
pub fn write_recover<T>(rw: &std::sync::RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    rw.write().unwrap_or_else(|e| e.into_inner())
}

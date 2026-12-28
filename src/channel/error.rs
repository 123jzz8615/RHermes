//! Channel 统一错误类型 — Channel trait 边界的类型化错误
//!
//! 各通道实现内部错误（含内部字符串错误）在本边界统一包装为
//! [`ChannelError`]。文案透传：包装不追加前缀，Display 与原字符串
//! 逐字节一致，上层日志（`{e}` 插值）与既有测试断言文本保持不变。

use crate::channel::qq::api::QqError;
use crate::channel::telegram::TgError;

/// Channel trait 收发边界错误
#[derive(Debug, thiserror::Error)]
pub enum ChannelError {
    /// 通用发送失败（透传通道实现原有错误文案）
    #[error("{0}")]
    Send(String),
    /// Telegram API 错误（透传 [`TgError`] 文案）
    #[error(transparent)]
    Telegram(#[from] TgError),
    /// QQ API 错误（透传 [`QqError`] 文案）
    #[error(transparent)]
    Qq(#[from] QqError),
}

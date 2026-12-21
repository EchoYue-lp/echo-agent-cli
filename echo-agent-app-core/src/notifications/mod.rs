//! 定时通知的互斥冻结目标与统一投递证据。
//!
//! 这两个模块只在 `channels` 特性下编译；它们不改变旧 `WeixinDeliveryTarget`
//! 的持久化字节与旧消息 ID，只提供内部视图和五渠道回执转换。

pub(crate) mod delivery;
pub(crate) mod destination;

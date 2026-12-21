//! Five-channel frozen destination view over the legacy wire struct.
//!
//! `WeixinDeliveryTarget` remains the only persisted/wire representation and
//! the only input of the legacy notification ID. This module adds a typed,
//! mutually exclusive view that is validated at the freeze/send boundary; it
//! must never be used to re-serialize an old record for identity.

use echo_agent::channels::weixin::{WeixinContextRef, encode_target};
use echo_agent::channels::{ChatType, wecom};

use crate::channel_runtime::ManagedChannel;
use crate::scheduler::notifications::{ChannelNotificationSource, SourceChannel, SourceRoute};
use crate::tasks::task_runtime::StoreError;
use crate::tasks::task_runtime::weixin_delivery::{
    WecomRoute, WeixinDeliveryTarget, notification_id,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DestinationOwner {
    pub(crate) workspace_id: String,
    pub(crate) definition_id: String,
}

/// 带渠道标签的账号代次。渠道、账号与凭据代次不可拆分，也不可与另一个渠道混用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AccountGeneration {
    Weixin {
        account_id: String,
        credential_generation: String,
    },
    Wecom {
        account_id: String,
        credential_generation: String,
    },
    DingTalk {
        account_id: String,
        credential_generation: String,
    },
    Feishu {
        account_id: String,
        credential_generation: String,
    },
    Qqbot {
        account_id: String,
        credential_generation: String,
    },
}

impl AccountGeneration {
    pub(crate) fn channel(&self) -> ManagedChannel {
        match self {
            Self::Weixin { .. } => ManagedChannel::Weixin,
            Self::Wecom { .. } => ManagedChannel::Wecom,
            Self::DingTalk { .. } => ManagedChannel::Dingtalk,
            Self::Feishu { .. } => ManagedChannel::Feishu,
            Self::Qqbot { .. } => ManagedChannel::Qqbot,
        }
    }

    pub(crate) fn account_id(&self) -> &str {
        match self {
            Self::Weixin { account_id, .. }
            | Self::Wecom { account_id, .. }
            | Self::DingTalk { account_id, .. }
            | Self::Feishu { account_id, .. }
            | Self::Qqbot { account_id, .. } => account_id,
        }
    }

    pub(crate) fn credential_generation(&self) -> &str {
        match self {
            Self::Weixin {
                credential_generation,
                ..
            }
            | Self::Wecom {
                credential_generation,
                ..
            }
            | Self::DingTalk {
                credential_generation,
                ..
            }
            | Self::Feishu {
                credential_generation,
                ..
            }
            | Self::Qqbot {
                credential_generation,
                ..
            } => credential_generation,
        }
    }
}

/// 五选一的通知目标；群类型在变体内，不再与另一个可同时 Some 的 Option 并存。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Destination {
    WeixinSelf {
        peer: String,
        original_context_ref: String,
    },
    Wecom {
        peer: String,
        chat_type: ChatType,
        background_run: Option<String>,
    },
    /// Direct = 员工 staff id；Group = conversationId。
    DingTalk {
        address: String,
        chat_type: ChatType,
    },
    /// Direct = open_id；Group = chat_id。
    Feishu {
        address: String,
        chat_type: ChatType,
    },
    QqOriginal {
        peer: String,
        chat_type: ChatType,
    },
}

impl Destination {
    pub(crate) fn peer(&self) -> &str {
        match self {
            Self::WeixinSelf { peer, .. } | Self::Wecom { peer, .. } => peer,
            Self::DingTalk { address, .. } | Self::Feishu { address, .. } => address,
            Self::QqOriginal { peer, .. } => peer,
        }
    }

    pub(crate) fn chat_type(&self) -> ChatType {
        match self {
            Self::WeixinSelf { .. } => ChatType::Direct,
            Self::Wecom { chat_type, .. }
            | Self::DingTalk { chat_type, .. }
            | Self::Feishu { chat_type, .. }
            | Self::QqOriginal { chat_type, .. } => *chat_type,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DestinationError {
    EmptyField(&'static str),
    AmbiguousTarget,
    UnexpectedContext,
    InvalidContext,
    ConversationMismatch,
    InvalidAddress,
    InvalidBackgroundRun,
}

impl std::fmt::Display for DestinationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyField(field) => write!(f, "frozen destination field is empty: {field}"),
            Self::AmbiguousTarget => {
                f.write_str("frozen destination has both source and wecom routes")
            }
            Self::UnexpectedContext => {
                f.write_str("frozen destination carries a context reference outside weixin")
            }
            Self::InvalidContext => f.write_str("frozen weixin context reference is invalid"),
            Self::ConversationMismatch => {
                f.write_str("frozen destination conversation does not match its address")
            }
            Self::InvalidAddress => f.write_str("frozen destination address is invalid"),
            Self::InvalidBackgroundRun => {
                f.write_str("frozen wecom background run does not match the definition")
            }
        }
    }
}

impl std::error::Error for DestinationError {}

/// 从旧 `WeixinDeliveryTarget` 严格重建的只读视图；不是存储格式。
///
/// `channel_conversation` 保留原字符串（已校验与现算规范值相等），使
/// `to_legacy()` 能逐字段还原输入并保住旧消息 ID。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FrozenDestination {
    pub(crate) owner: DestinationOwner,
    pub(crate) account: AccountGeneration,
    pub(crate) destination: Destination,
    channel_conversation: String,
}

impl FrozenDestination {
    pub(crate) fn from_legacy(target: &WeixinDeliveryTarget) -> Result<Self, DestinationError> {
        for (field, value) in [
            ("account_id", target.account_id.as_str()),
            (
                "credential_generation",
                target.credential_generation.as_str(),
            ),
            ("peer_id", target.peer_id.as_str()),
            ("workspace_id", target.workspace_id.as_str()),
            ("definition_id", target.definition_id.as_str()),
            ("channel_conversation", target.channel_conversation.as_str()),
        ] {
            if value.trim().is_empty() {
                return Err(DestinationError::EmptyField(field));
            }
        }
        let owner = DestinationOwner {
            workspace_id: target.workspace_id.clone(),
            definition_id: target.definition_id.clone(),
        };
        let account_id = target.account_id.clone();
        let credential_generation = target.credential_generation.clone();
        let peer = target.peer_id.clone();
        match (&target.source_im, &target.wecom) {
            (Some(_), Some(_)) => Err(DestinationError::AmbiguousTarget),
            (Some(route), None) => {
                if !target.context_ref.is_empty() {
                    return Err(DestinationError::UnexpectedContext);
                }
                let source = ChannelNotificationSource {
                    channel: route.channel.id().to_string(),
                    account_id: account_id.clone(),
                    credential_generation: credential_generation.clone(),
                    peer_id: peer.clone(),
                    group: route.group,
                    workspace_id: owner.workspace_id.clone(),
                };
                let validated = source
                    .route()
                    .map_err(|_| DestinationError::InvalidAddress)?;
                if validated.channel != route.channel || validated.group != route.group {
                    return Err(DestinationError::InvalidAddress);
                }
                if route.conversation(&account_id, &peer) != target.channel_conversation {
                    return Err(DestinationError::ConversationMismatch);
                }
                let chat_type = if route.group {
                    ChatType::Group
                } else {
                    ChatType::Direct
                };
                let (account, destination) = match route.channel {
                    SourceChannel::Dingtalk => (
                        AccountGeneration::DingTalk {
                            account_id,
                            credential_generation,
                        },
                        Destination::DingTalk {
                            address: peer,
                            chat_type,
                        },
                    ),
                    SourceChannel::Feishu => (
                        AccountGeneration::Feishu {
                            account_id,
                            credential_generation,
                        },
                        Destination::Feishu {
                            address: peer,
                            chat_type,
                        },
                    ),
                    SourceChannel::Qqbot => (
                        AccountGeneration::Qqbot {
                            account_id,
                            credential_generation,
                        },
                        Destination::QqOriginal { peer, chat_type },
                    ),
                };
                Ok(Self {
                    owner,
                    account,
                    destination,
                    channel_conversation: target.channel_conversation.clone(),
                })
            }
            (None, Some(route)) => {
                if !target.context_ref.is_empty() {
                    return Err(DestinationError::UnexpectedContext);
                }
                let chat_type = if route.group {
                    ChatType::Group
                } else {
                    ChatType::Direct
                };
                if wecom::target(&account_id, chat_type, &peer) != target.channel_conversation {
                    return Err(DestinationError::ConversationMismatch);
                }
                if let Some(background) = route.background_run.as_deref()
                    && background != target.definition_id.as_str()
                {
                    return Err(DestinationError::InvalidBackgroundRun);
                }
                Ok(Self {
                    owner,
                    account: AccountGeneration::Wecom {
                        account_id,
                        credential_generation,
                    },
                    destination: Destination::Wecom {
                        peer,
                        chat_type,
                        background_run: route.background_run.clone(),
                    },
                    channel_conversation: target.channel_conversation.clone(),
                })
            }
            (None, None) => {
                let context: WeixinContextRef = serde_json::from_str(&target.context_ref)
                    .map_err(|_| DestinationError::InvalidContext)?;
                if context.account_id != account_id
                    || context.generation != credential_generation
                    || context.peer != peer
                    || context.reference.trim().is_empty()
                {
                    return Err(DestinationError::InvalidContext);
                }
                if encode_target(&account_id, &peer)
                    .map_err(|_| DestinationError::InvalidAddress)?
                    != target.channel_conversation
                {
                    return Err(DestinationError::ConversationMismatch);
                }
                Ok(Self {
                    owner,
                    account: AccountGeneration::Weixin {
                        account_id,
                        credential_generation,
                    },
                    destination: Destination::WeixinSelf {
                        peer,
                        original_context_ref: target.context_ref.clone(),
                    },
                    channel_conversation: target.channel_conversation.clone(),
                })
            }
        }
    }

    /// 逐字段还原旧结构；只在 `from_legacy` 已通过后使用。
    pub(crate) fn to_legacy(&self) -> WeixinDeliveryTarget {
        let account_id = self.account.account_id().to_string();
        let credential_generation = self.account.credential_generation().to_string();
        let group = self.chat_type() == ChatType::Group;
        let (source_im, wecom, peer_id, context_ref) = match &self.destination {
            Destination::WeixinSelf {
                peer,
                original_context_ref,
            } => (None, None, peer.clone(), original_context_ref.clone()),
            Destination::Wecom {
                peer,
                background_run,
                ..
            } => (
                None,
                Some(WecomRoute {
                    group,
                    background_run: background_run.clone(),
                }),
                peer.clone(),
                String::new(),
            ),
            Destination::DingTalk { address, .. } => (
                Some(SourceRoute {
                    channel: SourceChannel::Dingtalk,
                    group,
                }),
                None,
                address.clone(),
                String::new(),
            ),
            Destination::Feishu { address, .. } => (
                Some(SourceRoute {
                    channel: SourceChannel::Feishu,
                    group,
                }),
                None,
                address.clone(),
                String::new(),
            ),
            Destination::QqOriginal { peer, .. } => (
                Some(SourceRoute {
                    channel: SourceChannel::Qqbot,
                    group,
                }),
                None,
                peer.clone(),
                String::new(),
            ),
        };
        WeixinDeliveryTarget {
            source_im,
            wecom,
            account_id,
            credential_generation,
            peer_id,
            context_ref,
            workspace_id: self.owner.workspace_id.clone(),
            channel_conversation: self.channel_conversation.clone(),
            definition_id: self.owner.definition_id.clone(),
        }
    }

    pub(crate) fn channel(&self) -> ManagedChannel {
        self.account.channel()
    }

    pub(crate) fn chat_type(&self) -> ChatType {
        self.destination.chat_type()
    }

    pub(crate) fn peer(&self) -> &str {
        self.destination.peer()
    }

    pub(crate) fn legacy_conversation(&self) -> &str {
        &self.channel_conversation
    }

    /// 仅三个原会话渠道有值；微信本人/企微由专用配置持有，不能伪造成 source。
    pub(crate) fn source(&self) -> Option<ChannelNotificationSource> {
        let channel = match &self.destination {
            Destination::DingTalk { .. } => SourceChannel::Dingtalk,
            Destination::Feishu { .. } => SourceChannel::Feishu,
            Destination::QqOriginal { .. } => SourceChannel::Qqbot,
            Destination::WeixinSelf { .. } | Destination::Wecom { .. } => return None,
        };
        Some(ChannelNotificationSource {
            channel: channel.id().to_string(),
            account_id: self.account.account_id().to_string(),
            credential_generation: self.account.credential_generation().to_string(),
            peer_id: self.peer().to_string(),
            group: self.chat_type() == ChatType::Group,
            workspace_id: self.owner.workspace_id.clone(),
        })
    }

    /// 兼容入口：经旧 tuple 字节算法得到旧消息 ID，绝不序列化新类型。
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn notification_id(&self, run_id: &str) -> Result<String, StoreError> {
        notification_id(run_id, &self.to_legacy())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    const GOLDENS: [(&str, &str, usize, &str); 6] = [
        (
            "weixin-self",
            r#"{"account_id":"app","credential_generation":"v1","peer_id":"u","context_ref":"{\"account_id\":\"app\",\"generation\":\"v1\",\"peer\":\"u\",\"reference\":\"ref-1\"}","workspace_id":"A","channel_conversation":"weixin:v1:WyJhcHAiLCJ1Il0","definition_id":"def-a"}"#,
            283,
            "weixin-cron-fc2c6cd8286306011f9fe818a8f5c5d9ca49502b6022ae81d7c3fd2a5dc1be96",
        ),
        (
            "wecom-direct",
            r#"{"wecom":{"group":false,"background_run":null},"account_id":"app","credential_generation":"v1","peer_id":"u","context_ref":"","workspace_id":"A","channel_conversation":"[\"wecom\",\"app\",\"direct\",\"u\"]","definition_id":"def-a"}"#,
            255,
            "wecom-51981b52bc70114d295f4d5f3b3be224c18be796bb38c873cacb77ac218c200c",
        ),
        (
            "wecom-group-bg",
            r#"{"wecom":{"group":true,"background_run":"run-1"},"account_id":"app","credential_generation":"v1","peer_id":"g","context_ref":"","workspace_id":"A","channel_conversation":"[\"wecom\",\"app\",\"group\",\"g\"]","definition_id":"run-1"}"#,
            256,
            "wecom-6f87e9d9f164f452867ae816ebea26995897ea02d1ba7adc6177e4d866fe15d2",
        ),
        (
            "dingtalk",
            r#"{"source_im":{"channel":"dingtalk","group":false},"account_id":"app","credential_generation":"v1","peer_id":"u","context_ref":"","workspace_id":"A","channel_conversation":"dingtalk:false:3:app:u","definition_id":"def-a"}"#,
            244,
            "dingtalk-d891ed2e87d9dac4ca963f024b62a6e503d273d9a35b2baff6165a2ff01ae18d",
        ),
        (
            "feishu",
            r#"{"source_im":{"channel":"feishu","group":true},"account_id":"app","credential_generation":"v1","peer_id":"g","context_ref":"","workspace_id":"A","channel_conversation":"feishu:true:3:app:g","definition_id":"def-a"}"#,
            238,
            "feishu-eb55e9cabe7cc1ecc8ea244e198ec4483a80e0c767f229a4222fc7350cf7c906",
        ),
        (
            "qqbot",
            r#"{"source_im":{"channel":"qqbot","group":true},"account_id":"app","credential_generation":"v1","peer_id":"g","context_ref":"","workspace_id":"A","channel_conversation":"qqbot:true:3:app:g","definition_id":"def-a"}"#,
            236,
            "qqbot-3ddf8826be62413b86d4c346b97c9bfcbf4c2644fa83af2a81756bc332bba1ec",
        ),
    ];

    fn legacy_target(json: &str) -> Result<WeixinDeliveryTarget, Box<dyn std::error::Error>> {
        Ok(serde_json::from_str(json)?)
    }

    fn golden_payload(target_json: &str) -> String {
        format!("[1,\"run-1\",{target_json},\"completed\"]")
    }

    #[test]
    fn legacy_weixin_serialization_goldens_cover_all_five_channels()
    -> Result<(), Box<dyn std::error::Error>> {
        for (name, json, len, id) in GOLDENS {
            let target = legacy_target(json)?;
            assert_eq!(
                serde_json::to_string(&target)?,
                json,
                "{name}: target encode"
            );
            assert_eq!(
                serde_json::to_vec(&target)?,
                json.as_bytes(),
                "{name}: target bytes"
            );
            let bytes = serde_json::to_vec(&(1_u8, "run-1", &target, "completed"))?;
            let text = String::from_utf8(bytes.clone())?;
            assert_eq!(text, golden_payload(json), "{name}: tuple encode");
            assert_eq!(text.len(), len, "{name}: tuple length");
            let digest = format!("{:x}", Sha256::digest(&bytes));
            let expected_digest = id
                .rsplit_once('-')
                .map(|(_, digest)| digest)
                .ok_or_else(|| "golden id has no digest".to_string())?;
            assert_eq!(digest, expected_digest, "{name}: tuple sha256");
            assert_eq!(
                notification_id("run-1", &target)?,
                id,
                "{name}: legacy notification id"
            );
            // 旧解析器仍然接受旧 tuple JSON。
            let decoded: (u8, String, WeixinDeliveryTarget, String) = serde_json::from_str(&text)?;
            assert_eq!(decoded.0, 1_u8, "{name}: tuple version");
            assert_eq!(decoded.1, "run-1", "{name}: tuple run id");
            assert_eq!(decoded.2, target, "{name}: tuple target decodes");
            assert_eq!(decoded.3, "completed", "{name}: tuple label");
        }
        Ok(())
    }

    #[test]
    fn frozen_destination_round_trips_without_changing_ids()
    -> Result<(), Box<dyn std::error::Error>> {
        for (name, json, _, id) in GOLDENS {
            let target = legacy_target(json)?;
            let frozen = FrozenDestination::from_legacy(&target).map_err(|e| e.to_string())?;
            assert_eq!(frozen.to_legacy(), target, "{name}: to_legacy");
            assert_eq!(
                serde_json::to_vec(&frozen.to_legacy())?,
                json.as_bytes(),
                "{name}: legacy bytes"
            );
            assert_eq!(
                frozen.notification_id("run-1").map_err(|e| e.to_string())?,
                id,
                "{name}: notification id"
            );
            assert_eq!(frozen.account.account_id(), "app");
            assert_eq!(frozen.account.credential_generation(), "v1");
            let (channel, chat_type, peer) = match name {
                "weixin-self" => ("weixin", ChatType::Direct, "u"),
                "wecom-direct" => ("wecom", ChatType::Direct, "u"),
                "wecom-group-bg" => ("wecom", ChatType::Group, "g"),
                "dingtalk" => ("dingtalk", ChatType::Direct, "u"),
                "feishu" => ("feishu", ChatType::Group, "g"),
                "qqbot" => ("qqbot", ChatType::Group, "g"),
                _ => return Err("unknown golden".to_string().into()),
            };
            assert_eq!(frozen.channel().id(), channel, "{name}: channel");
            assert_eq!(frozen.chat_type(), chat_type, "{name}: chat type");
            assert_eq!(frozen.peer(), peer, "{name}: peer");
        }
        Ok(())
    }

    #[test]
    fn frozen_destination_rejects_ambiguous_or_ownerless_legacy_targets()
    -> Result<(), Box<dyn std::error::Error>> {
        let base = legacy_target(GOLDENS[3].1)?;
        let mut both = base.clone();
        both.wecom = Some(WecomRoute {
            group: false,
            background_run: None,
        });
        assert_eq!(
            FrozenDestination::from_legacy(&both),
            Err(DestinationError::AmbiguousTarget)
        );

        let mut context = base.clone();
        context.context_ref = "unexpected".into();
        assert_eq!(
            FrozenDestination::from_legacy(&context),
            Err(DestinationError::UnexpectedContext)
        );

        let mut conversation = base.clone();
        conversation.channel_conversation = "dingtalk:false:3:app:other".into();
        assert_eq!(
            FrozenDestination::from_legacy(&conversation),
            Err(DestinationError::ConversationMismatch)
        );

        let mut ownerless = base.clone();
        ownerless.definition_id.clear();
        assert_eq!(
            FrozenDestination::from_legacy(&ownerless),
            Err(DestinationError::EmptyField("definition_id"))
        );

        let mut bad_peer = legacy_target(GOLDENS[4].1)?;
        bad_peer.peer_id = "bad/peer".into();
        assert_eq!(
            FrozenDestination::from_legacy(&bad_peer),
            Err(DestinationError::InvalidAddress)
        );

        let weixin = legacy_target(GOLDENS[0].1)?;
        let mut bad_context = weixin.clone();
        bad_context.context_ref = "not-json".into();
        assert_eq!(
            FrozenDestination::from_legacy(&bad_context),
            Err(DestinationError::InvalidContext)
        );
        let mut wrong_context = weixin.clone();
        let mut parsed: WeixinContextRef = serde_json::from_str(&weixin.context_ref)?;
        parsed.peer = "other".into();
        wrong_context.context_ref = serde_json::to_string(&parsed)?;
        assert_eq!(
            FrozenDestination::from_legacy(&wrong_context),
            Err(DestinationError::InvalidContext)
        );
        let mut wrong_weixin_conversation = weixin.clone();
        wrong_weixin_conversation.channel_conversation = encode_target("app", "other")?;
        assert_eq!(
            FrozenDestination::from_legacy(&wrong_weixin_conversation),
            Err(DestinationError::ConversationMismatch)
        );

        let wecom = legacy_target(GOLDENS[2].1)?;
        let mut bad_background = wecom.clone();
        bad_background.definition_id = "another-definition".into();
        assert_eq!(
            FrozenDestination::from_legacy(&bad_background),
            Err(DestinationError::InvalidBackgroundRun)
        );
        let mut wecom_context = wecom.clone();
        wecom_context.context_ref = "unexpected".into();
        assert_eq!(
            FrozenDestination::from_legacy(&wecom_context),
            Err(DestinationError::UnexpectedContext)
        );

        // 旧解码边界仍然拒绝未知字段；新类型从不参与持久化。
        let mut value: serde_json::Value = serde_json::from_str(GOLDENS[0].1)?;
        value
            .as_object_mut()
            .ok_or_else(|| "golden target is not an object".to_string())?
            .insert("unexpected".into(), serde_json::json!(true));
        assert!(serde_json::from_value::<WeixinDeliveryTarget>(value).is_err());
        Ok(())
    }
}

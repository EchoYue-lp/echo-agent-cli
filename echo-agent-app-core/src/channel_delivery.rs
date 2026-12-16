//! 同一 ChatEventLog 内的 IM 投递事实；不拥有任务执行或重试决策。
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case", deny_unknown_fields)]
pub enum ChannelDeliveryFact {
    ProjectionStarted {
        delivery_id: String,
        source_after: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_identity: Option<crate::conversation_input::ConversationInputIdentity>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_epoch: Option<String>,
    },
    ProjectionSettled {
        delivery_id: String,
    },
    Prepared {
        delivery_id: String,
        text: String,
        destination: String,
        is_hitl: bool,
    },
    Started {
        delivery_id: String,
    },
    Accepted {
        delivery_id: String,
    },
    Rejected {
        delivery_id: String,
    },
    Unknown {
        delivery_id: String,
    },
    DeferredBeforeSend {
        delivery_id: String,
    },
    SuppressedBeforeSend {
        delivery_id: String,
    },
    Suppressed {
        delivery_id: String,
    },
}

impl ChannelDeliveryFact {
    pub fn id(&self) -> &str {
        match self {
            Self::ProjectionStarted { delivery_id, .. }
            | Self::ProjectionSettled { delivery_id } => delivery_id,
            Self::Prepared { delivery_id, .. }
            | Self::Started { delivery_id }
            | Self::Accepted { delivery_id }
            | Self::Rejected { delivery_id }
            | Self::Unknown { delivery_id }
            | Self::DeferredBeforeSend { delivery_id }
            | Self::SuppressedBeforeSend { delivery_id }
            | Self::Suppressed { delivery_id } => delivery_id,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChannelDeliveryPhase {
    Projecting,
    Projected,
    Prepared,
    Started,
    Accepted,
    Rejected,
    Unknown,
    Suppressed,
}

#[derive(Debug, Clone)]
pub(crate) struct ChannelDeliveryState {
    pub sequence: u64,
    #[cfg(any(feature = "channels", test))]
    pub root: String,
    pub phase: ChannelDeliveryPhase,
    #[cfg(any(feature = "channels", test))]
    pub is_hitl: bool,
    #[cfg(any(feature = "channels", test))]
    pub namespace: Option<ChannelDeliveryNamespace>,
}

#[cfg(any(feature = "channels", test))]
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum ChannelDeliveryNamespace {
    Bound {
        channel: String,
        account: String,
        credential_generation: String,
        peer: String,
        workspace_generation: String,
    },
    Session(String),
}
#[cfg(any(feature = "channels", test))]
impl ChannelDeliveryNamespace {
    pub fn binding(binding: &crate::conversation_input::ChannelInputBinding) -> Self {
        Self::Bound {
            channel: binding.channel_id.clone(),
            account: binding.account_id.clone(),
            credential_generation: binding.credential_generation.clone(),
            peer: binding.peer_id.clone(),
            workspace_generation: binding.workspace_generation.clone(),
        }
    }
}

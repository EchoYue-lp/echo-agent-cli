//! 五渠道统一投递证据与账本结算映射。
//!
//! `OutboundSendOutcome` 仍是唯一四态枚举；本模块只把各渠道原有回执转换成
//! 可公开的 `SendEvidence`，并由 `settle_weixin_completion` 消费。
//! 平台码、平台消息 ID 与阶段仅在原回执确有证据时填写。

#[cfg(test)]
use echo_agent::channels::integration::channels::dingtalk::NotificationReceipt;
use echo_agent::channels::wecom::SendResult;
use echo_agent::channels::weixin::WeixinSendOutcome;
use echo_agent::channels::{OutboundReceipt, OutboundSendOutcome, SendPhase};
use echo_agent::delivery::{DeliveryClaim, DeliveryOutcome};

#[cfg(test)]
use crate::scheduler::notifications::SourceChannel;
use crate::tasks::task_runtime::weixin_delivery::{WeixinCompletionPayload, WeixinDeliveryTarget};

const GENERIC_REJECTED: &str = "原渠道拒绝此次通知";
#[cfg(test)]
const DINGTALK_REJECTED: &str = "钉钉拒绝通知，请检查机器人权限和接收会话";
const GENERIC_UNKNOWN: &str = "未取得原渠道的成功回执，请核实消息，勿自动重发";
const WECOM_UNKNOWN: &str = "企业微信回执未确认，禁止重复发送";
const LOCAL_NOT_SENT: &str = "(local not sent) original sender confirmed no network admission";

/// 证据到达的最远边界。当前只从现有回执能证明的三段取值；不编造 Queued/Submitted。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptPhase {
    BeforeNetwork,
    Queued,
    Submitted,
    Response,
    Unconfirmed,
}

/// 一次原始发送返回的可公开证据（不含账本身份）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendEvidence {
    pub(crate) phase: AttemptPhase,
    pub(crate) outcome: OutboundSendOutcome,
    pub(crate) platform_code: Option<String>,
    pub(crate) platform_message_id: Option<String>,
    pub(crate) reason: Option<String>,
}

impl SendEvidence {
    fn accepted(platform_message_id: Option<String>) -> Self {
        Self {
            phase: AttemptPhase::Response,
            outcome: OutboundSendOutcome::Accepted,
            platform_code: None,
            platform_message_id,
            reason: None,
        }
    }

    fn rejected(platform_code: Option<String>, reason: Option<String>) -> Self {
        Self {
            phase: AttemptPhase::Response,
            outcome: OutboundSendOutcome::Rejected,
            platform_code,
            platform_message_id: None,
            reason,
        }
    }

    fn before_network(reason: Option<String>) -> Self {
        Self {
            phase: AttemptPhase::BeforeNetwork,
            outcome: OutboundSendOutcome::NotSent,
            platform_code: None,
            platform_message_id: None,
            reason,
        }
    }

    fn unknown(reason: Option<String>) -> Self {
        Self {
            phase: AttemptPhase::Unconfirmed,
            outcome: OutboundSendOutcome::Unknown,
            platform_code: None,
            platform_message_id: None,
            reason,
        }
    }

    /// 微信专用发送器的四态回执。
    pub(crate) fn from_weixin(outcome: WeixinSendOutcome) -> Self {
        match outcome {
            WeixinSendOutcome::Accepted { message_id, .. } => {
                Self::accepted(message_id.filter(|id| !id.trim().is_empty()))
            }
            WeixinSendOutcome::Rejected { code } => Self::rejected(
                Some(code.to_string()),
                Some(format!("Weixin rejected send: {code}")),
            ),
            WeixinSendOutcome::NotSent { reason, .. } => Self::before_network(reason),
            WeixinSendOutcome::Unknown { reason, .. } => Self::unknown(Some(reason)),
        }
    }

    /// 企业微信专用发送器的四态回执；`Rejected(code)` 保留数值码，绝不拿 req_id 当消息 ID。
    pub(crate) fn from_wecom(result: SendResult) -> Self {
        match result {
            SendResult::Accepted => Self::accepted(None),
            SendResult::Rejected(code) => Self::rejected(
                Some(code.to_string()),
                Some(format!("WeCom rejected send: {code}")),
            ),
            SendResult::NotSent => Self::before_network(Some("企业微信未接纳投递".to_string())),
            SendResult::Unknown => Self::unknown(Some(WECOM_UNKNOWN.to_string())),
        }
    }

    /// 钉钉主动通知的三态回执；当前没有平台码（05a 落地后可带 code）。
    #[cfg(test)]
    pub(crate) fn from_dingtalk(receipt: NotificationReceipt) -> Self {
        match receipt {
            NotificationReceipt::Accepted => Self::accepted(None),
            NotificationReceipt::Rejected => {
                Self::rejected(None, Some(DINGTALK_REJECTED.to_string()))
            }
            NotificationReceipt::Unknown => Self::unknown(None),
        }
    }

    /// 飞书/QQ 的通用发送队列观察结果。没有 observer 结果就只能是 Unknown；
    /// QQ 的 `Accepted` 仅由 HTTP 2xx 得到，没有业务 ACK，继续降级为 Unknown。
    #[cfg(test)]
    pub(crate) fn from_source_observed(
        channel: SourceChannel,
        observed: Option<OutboundSendOutcome>,
    ) -> Self {
        let observed = match (channel, observed) {
            (SourceChannel::Qqbot, Some(OutboundSendOutcome::Accepted)) => {
                OutboundSendOutcome::Unknown
            }
            (_, observed) => observed.unwrap_or(OutboundSendOutcome::Unknown),
        };
        match observed {
            OutboundSendOutcome::Accepted => Self::accepted(None),
            OutboundSendOutcome::Rejected => {
                let reason = if channel == SourceChannel::Dingtalk {
                    DINGTALK_REJECTED
                } else {
                    GENERIC_REJECTED
                };
                Self::rejected(None, Some(reason.to_string()))
            }
            OutboundSendOutcome::NotSent => Self::before_network(None),
            OutboundSendOutcome::Unknown => Self::unknown(None),
        }
    }

    /// 直接消费框架原发送器的证据，平台字段仅由原回执提供。
    pub(crate) fn from_recorded(receipt: OutboundReceipt) -> Self {
        let phase = match receipt.phase {
            SendPhase::Local | SendPhase::BeforeNetwork => AttemptPhase::BeforeNetwork,
            SendPhase::Queued => AttemptPhase::Queued,
            SendPhase::Submitted => AttemptPhase::Submitted,
            SendPhase::Response => AttemptPhase::Response,
            _ => AttemptPhase::Unconfirmed,
        };
        let reason = match receipt.outcome {
            OutboundSendOutcome::Accepted => None,
            OutboundSendOutcome::Rejected => Some(match &receipt.platform_code {
                Some(code) => format!("原平台拒绝通知，平台码 {code}"),
                None => GENERIC_REJECTED.to_owned(),
            }),
            OutboundSendOutcome::NotSent => Some(LOCAL_NOT_SENT.to_owned()),
            OutboundSendOutcome::Unknown => Some(GENERIC_UNKNOWN.to_owned()),
        };
        Self {
            phase,
            outcome: receipt.outcome,
            platform_code: receipt.platform_code,
            platform_message_id: receipt.platform_message_id,
            reason,
        }
    }

    /// 账本终态：`Completed` 只代表平台接受；`NotSent`/`Rejected` 都是 Failed 但证据不同。
    pub(crate) fn settlement(&self) -> SettlementPlan {
        match self.outcome {
            OutboundSendOutcome::Accepted => SettlementPlan {
                outcome: DeliveryOutcome::Completed,
                reason: None,
                reply_message_id: self
                    .platform_message_id
                    .clone()
                    .filter(|id| !id.trim().is_empty()),
            },
            OutboundSendOutcome::Rejected => SettlementPlan {
                outcome: DeliveryOutcome::Failed,
                reason: Some(
                    self.reason
                        .clone()
                        .unwrap_or_else(|| GENERIC_REJECTED.to_string()),
                ),
                reply_message_id: None,
            },
            OutboundSendOutcome::NotSent => SettlementPlan {
                outcome: DeliveryOutcome::Failed,
                reason: Some(LOCAL_NOT_SENT.to_string()),
                reply_message_id: None,
            },
            OutboundSendOutcome::Unknown => SettlementPlan {
                outcome: DeliveryOutcome::OutcomeUnknown,
                reason: Some(
                    self.reason
                        .clone()
                        .unwrap_or_else(|| GENERIC_UNKNOWN.to_string()),
                ),
                reply_message_id: None,
            },
        }
    }
}

/// 传给 `DeliverySettlement::terminal` 的三元事实；与账本身份无关。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SettlementPlan {
    pub(crate) outcome: DeliveryOutcome,
    pub(crate) reason: Option<String>,
    pub(crate) reply_message_id: Option<String>,
}

/// 绑定原 claim 的可公开回执。attempt 身份只来自原 claim，不由平台或观察者产生。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptReceipt {
    pub(crate) attempt_id: String,
    pub(crate) attempt: u32,
    pub(crate) evidence: SendEvidence,
}

impl AttemptReceipt {
    pub(crate) fn for_claim(
        claim: &DeliveryClaim<WeixinDeliveryTarget, WeixinCompletionPayload>,
        evidence: SendEvidence,
    ) -> Self {
        Self {
            attempt_id: claim.attempt_id.clone(),
            attempt: claim.attempt,
            evidence,
        }
    }

    pub(crate) fn matches_claim(
        &self,
        claim: &DeliveryClaim<WeixinDeliveryTarget, WeixinCompletionPayload>,
    ) -> bool {
        self.attempt_id == claim.attempt_id && self.attempt == claim.attempt
    }
}

/// 一次发送调用的结果：`Busy` 仍表示仅可 Deferred；`Receipt` 是统一证据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttemptResult {
    Busy,
    Receipt(AttemptReceipt),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn five_channel_evidence_maps_to_one_outcome_shape() {
        let weixin_accepted = SendEvidence::from_weixin(WeixinSendOutcome::Accepted {
            client_id: "message-1".into(),
            message_id: Some("wx-m".into()),
        });
        assert_eq!(weixin_accepted.phase, AttemptPhase::Response);
        assert_eq!(weixin_accepted.outcome, OutboundSendOutcome::Accepted);
        assert_eq!(weixin_accepted.platform_message_id.as_deref(), Some("wx-m"));

        let weixin_blank_id = SendEvidence::from_weixin(WeixinSendOutcome::Accepted {
            client_id: "message-1".into(),
            message_id: Some("  ".into()),
        });
        assert_eq!(weixin_blank_id.platform_message_id, None);

        let weixin_rejected = SendEvidence::from_weixin(WeixinSendOutcome::Rejected { code: 42 });
        assert_eq!(weixin_rejected.outcome, OutboundSendOutcome::Rejected);
        assert_eq!(weixin_rejected.platform_code.as_deref(), Some("42"));

        let weixin_not_sent = SendEvidence::from_weixin(WeixinSendOutcome::NotSent {
            client_id: "message-1".into(),
            reason: Some("local".into()),
        });
        assert_eq!(weixin_not_sent.outcome, OutboundSendOutcome::NotSent);
        assert_eq!(weixin_not_sent.phase, AttemptPhase::BeforeNetwork);

        let weixin_unknown = SendEvidence::from_weixin(WeixinSendOutcome::Unknown {
            client_id: "message-1".into(),
            reason: "lost".into(),
        });
        assert_eq!(weixin_unknown.outcome, OutboundSendOutcome::Unknown);
        assert_eq!(weixin_unknown.phase, AttemptPhase::Unconfirmed);
        assert_eq!(weixin_unknown.reason.as_deref(), Some("lost"));

        let wecom_accepted = SendEvidence::from_wecom(SendResult::Accepted);
        assert_eq!(wecom_accepted.outcome, OutboundSendOutcome::Accepted);
        assert_eq!(wecom_accepted.platform_message_id, None);

        let wecom_rejected = SendEvidence::from_wecom(SendResult::Rejected(42));
        assert_eq!(wecom_rejected.outcome, OutboundSendOutcome::Rejected);
        assert_eq!(wecom_rejected.platform_code.as_deref(), Some("42"));
        assert_eq!(
            SendEvidence::from_wecom(SendResult::NotSent).phase,
            AttemptPhase::BeforeNetwork
        );
        assert_eq!(
            SendEvidence::from_wecom(SendResult::Unknown).phase,
            AttemptPhase::Unconfirmed
        );

        let dingtalk_accepted = SendEvidence::from_dingtalk(NotificationReceipt::Accepted);
        assert_eq!(dingtalk_accepted.outcome, OutboundSendOutcome::Accepted);
        assert_eq!(dingtalk_accepted.platform_message_id, None);
        let dingtalk_rejected = SendEvidence::from_dingtalk(NotificationReceipt::Rejected);
        assert_eq!(dingtalk_rejected.outcome, OutboundSendOutcome::Rejected);
        assert_eq!(dingtalk_rejected.platform_code, None);
        assert_eq!(
            SendEvidence::from_dingtalk(NotificationReceipt::Unknown).outcome,
            OutboundSendOutcome::Unknown
        );
    }

    #[test]
    fn qq_acceptance_and_missing_observation_are_unknown() {
        assert_eq!(
            SendEvidence::from_source_observed(
                SourceChannel::Qqbot,
                Some(OutboundSendOutcome::Accepted)
            )
            .outcome,
            OutboundSendOutcome::Unknown
        );
        assert_eq!(
            SendEvidence::from_source_observed(
                SourceChannel::Feishu,
                Some(OutboundSendOutcome::Accepted)
            )
            .outcome,
            OutboundSendOutcome::Accepted
        );
        assert_eq!(
            SendEvidence::from_source_observed(SourceChannel::Feishu, None).outcome,
            OutboundSendOutcome::Unknown
        );

        let rejected = SendEvidence::from_source_observed(
            SourceChannel::Feishu,
            Some(OutboundSendOutcome::Rejected),
        );
        assert_eq!(rejected.outcome, OutboundSendOutcome::Rejected);
        assert_eq!(rejected.reason.as_deref(), Some("原渠道拒绝此次通知"));

        let not_sent = SendEvidence::from_source_observed(
            SourceChannel::Feishu,
            Some(OutboundSendOutcome::NotSent),
        );
        assert_eq!(not_sent.outcome, OutboundSendOutcome::NotSent);
        assert_eq!(not_sent.phase, AttemptPhase::BeforeNetwork);
    }

    #[test]
    fn settlement_separates_not_sent_rejected_accepted_unknown() {
        let accepted = SendEvidence::from_weixin(WeixinSendOutcome::Accepted {
            client_id: "message-1".into(),
            message_id: Some("wx-m".into()),
        });
        let plan = accepted.settlement();
        assert_eq!(plan.outcome, DeliveryOutcome::Completed);
        assert_eq!(plan.reply_message_id.as_deref(), Some("wx-m"));
        assert_eq!(plan.reason, None);

        let rejected = SendEvidence::from_wecom(SendResult::Rejected(42));
        let plan = rejected.settlement();
        assert_eq!(plan.outcome, DeliveryOutcome::Failed);
        assert_eq!(plan.reason.as_deref(), Some("WeCom rejected send: 42"));
        assert_eq!(plan.reply_message_id, None);

        let not_sent = SendEvidence::from_weixin(WeixinSendOutcome::NotSent {
            client_id: "message-1".into(),
            reason: Some("local".into()),
        });
        let plan = not_sent.settlement();
        assert_eq!(plan.outcome, DeliveryOutcome::Failed);
        assert_eq!(
            plan.reason.as_deref(),
            Some("(local not sent) original sender confirmed no network admission")
        );

        let unknown = SendEvidence::from_source_observed(
            SourceChannel::Qqbot,
            Some(OutboundSendOutcome::Accepted),
        );
        let plan = unknown.settlement();
        assert_eq!(plan.outcome, DeliveryOutcome::OutcomeUnknown);
        assert!(plan.reason.is_some());
    }
    #[test]
    fn recorded_platform_fields_survive_the_product_mapping() {
        let accepted =
            SendEvidence::from_recorded(OutboundReceipt::accepted(Some("actual-id".into())));
        assert_eq!(
            accepted.settlement().reply_message_id.as_deref(),
            Some("actual-id")
        );
        let rejected = SendEvidence::from_recorded(OutboundReceipt::rejected(Some("403".into())));
        assert_eq!(rejected.platform_code.as_deref(), Some("403"));
        assert!(
            rejected
                .settlement()
                .reason
                .is_some_and(|reason| reason.contains("403"))
        );
        let unknown = SendEvidence::from_recorded(OutboundReceipt::unconfirmed(
            echo_agent::channels::SafeReason::MissingReceipt,
        ));
        assert_eq!(
            unknown.settlement().outcome,
            DeliveryOutcome::OutcomeUnknown
        );
    }
}

//! R1：一次实际调用的冻结合同（C01 scope + C04 身份 + C02/输入授权 +
//! TaskMode 摘要 + C12 取消句柄）。值传递；不持久化、不服务定位、不保活。
//!
//! 三处真实调用入口（`drive_chat_inner`、`drive_owned_agent_turn`、
//! `AppDelegationScope::admit`）在接纳时一次构造，注入 `ChatToolExecutionScope`
//! 后只做比较：身份/授权上界在 `validate` 复核，TaskMode 摘要在 `before_effect`
//! 与同一事务读出的 `RunStateSnapshot.domain_binding` 比对。这里不新增状态源，
//! 也不替代 04b 的 `record_call` 唯一写入口。

use std::collections::HashSet;
use std::sync::Arc;

use echo_agent::agent::{CancellationToken, EventIdentity};
use echo_agent::tools::{ExternalRunContext, NestedDelegationPolicy, ToolAccess, ToolContext};

use crate::chat_resources::ChatResources;
use crate::domain_plugin::DomainBinding;

/// C01 原作用域：只用于接纳后复核「仍是同一个 owner」，不重新 open 库。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FrozenInvocationScope {
    pub(crate) workspace_id: String,
    pub(crate) database_id: Option<String>,
    pub(crate) product_data_generation: Option<String>,
}

/// C04 调用身份快照；与 `ChatToolExecutionScope.identity` 同源（同一
/// `EventIdentity`），并额外记录 child 的稳定 session 与 resume 标记。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FrozenInvocationIdentity {
    pub(crate) conversation_id: Option<String>,
    pub(crate) run_id: Option<String>,
    pub(crate) turn_id: String,
    pub(crate) message_id: Option<String>,
    pub(crate) execution_id: Option<String>,
    pub(crate) session_id: Option<String>,
    pub(crate) session_resume: bool,
}

/// TaskMode 的只读摘要。`binding_sha256` 覆盖 DomainRuleSnapshot（含 mode 与声明）；
/// 不新增第二套 digest，不写新持久字段。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FrozenTaskMode {
    pub(crate) binding_sha256: String,
}

/// 接纳时实际生效的授权上界（C02 的目录/可见性在调用期的取值）。
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct FrozenAuthority {
    /// `None` = 未声明只读上界（正常调用）；`Some(ReadOnly)` = 只读调用，
    /// 之后的 `ToolContext.tool_access` 不得宽于 ReadOnly。
    pub(crate) tool_access: Option<ToolAccess>,
    /// `None` = 原「无额外限制」（legacy / 非 domain 路径）。
    pub(crate) allowed_tools: Option<Arc<HashSet<String>>>,
    pub(crate) delegation_policy: Option<NestedDelegationPolicy>,
}

#[derive(Clone)]
pub(crate) struct FrozenInvocation {
    pub(crate) scope: FrozenInvocationScope,
    pub(crate) identity: FrozenInvocationIdentity,
    pub(crate) authority: FrozenAuthority,
    pub(crate) mode: Option<FrozenTaskMode>,
    pub(crate) cancel: CancellationToken,
}

impl FrozenInvocation {
    /// 同步前台 (`chat_driver.rs::drive_chat_inner`) 与后台 primary
    /// (`executor/events.rs::drive_owned_agent_turn`) 共用。
    ///
    /// `allowed_tools` 取 `DomainBinding::effective_allowed_tools(&[])` 的硬上界；
    /// `domain_binding` 只作为 TaskMode 摘要来源；`cancel` 是本调用的 token。
    pub(crate) fn capture_primary(
        resources: &ChatResources,
        identity: &EventIdentity,
        domain_binding: Option<&DomainBinding>,
        allowed_tools: Option<&HashSet<String>>,
        delegation_policy: NestedDelegationPolicy,
        cancel: &CancellationToken,
    ) -> Result<Self, String> {
        let database = resources
            .store
            .as_ref()
            .and_then(|store| store.sqlite_database());
        if let Some(binding) = domain_binding {
            let expected = binding.effective_allowed_tools(&[])?;
            if expected.as_ref() != allowed_tools {
                return Err(
                    "domain task mode allowed-tools disagree with the frozen invocation".into(),
                );
            }
        }
        Ok(Self {
            scope: FrozenInvocationScope {
                workspace_id: resources.execution_scope.workspace_id().to_owned(),
                database_id: database
                    .as_ref()
                    .map(|owner| owner.database_id().to_owned()),
                product_data_generation: database
                    .as_ref()
                    .map(|owner| owner.product_data_generation().to_owned()),
            },
            identity: FrozenInvocationIdentity {
                conversation_id: identity
                    .conversation_id
                    .as_ref()
                    .map(|value| value.as_str().to_owned()),
                run_id: identity
                    .run_id
                    .as_ref()
                    .map(|value| value.as_str().to_owned()),
                turn_id: identity.turn_id.as_str().to_owned(),
                message_id: identity
                    .message_id
                    .as_ref()
                    .map(|value| value.as_str().to_owned()),
                execution_id: identity
                    .execution_id
                    .as_ref()
                    .map(|value| value.as_str().to_owned()),
                session_id: None,
                session_resume: false,
            },
            authority: FrozenAuthority {
                tool_access: None,
                allowed_tools: allowed_tools.cloned().map(Arc::new),
                delegation_policy: Some(delegation_policy),
            },
            mode: domain_binding.map(|binding| FrozenTaskMode {
                binding_sha256: binding.binding_sha256.clone(),
            }),
            cancel: cancel.clone(),
        })
    }

    /// 子调用：沿用父合同的 scope（同库代次）、TaskMode 摘要与授权上界；身份换成
    /// child。只读上界不升级：父只读或目标角色 `ReadOnly` 时 child 只读。
    pub(crate) fn capture_child(
        parent: &FrozenInvocation,
        child: &ExternalRunContext,
        definition: &echo_agent::subagent::SubagentDefinition,
    ) -> Result<Self, String> {
        use echo_agent::subagent::SubagentAccessMode;

        let session_id = child
            .agent_session_id
            .clone()
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| "frozen child invocation has no original session".to_string())?;
        let turn_id = child
            .turn_id
            .clone()
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| "frozen child invocation has no original turn".to_string())?;
        let run_id = child
            .run_id
            .clone()
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| "frozen child invocation has no original Run".to_string())?;
        let execution_id = child
            .execution_id
            .clone()
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| "frozen child invocation has no original execution".to_string())?;
        let tool_access = match (parent.authority.tool_access, definition.access_mode) {
            (Some(ToolAccess::ReadOnly), _) | (_, SubagentAccessMode::ReadOnly) => {
                Some(ToolAccess::ReadOnly)
            }
            (current, _) => current,
        };
        let cancel = child
            .cancel
            .as_ref()
            .map(|token| token.as_ref().clone())
            .unwrap_or_else(|| parent.cancel.clone());
        Ok(Self {
            scope: parent.scope.clone(),
            identity: FrozenInvocationIdentity {
                conversation_id: child.conversation_id.clone(),
                run_id: Some(run_id),
                turn_id,
                message_id: child.message_id.clone(),
                execution_id: Some(execution_id),
                session_id: Some(session_id),
                session_resume: child.agent_session_resume,
            },
            authority: FrozenAuthority {
                tool_access,
                allowed_tools: parent.authority.allowed_tools.clone(),
                delegation_policy: child
                    .delegation_policy
                    .or(parent.authority.delegation_policy),
            },
            mode: parent.mode.clone(),
            cancel,
        })
    }

    /// 与 `ToolContext` 逐项比对身份、授权上界与 delegation policy。
    /// 不读库、不重选角色；`ChatToolExecutionScope::validate` 的既有身份检查继续
    /// 保留，本函数只补接纳时冻结的授权/模式。
    pub(crate) fn verify_tool_context(&self, context: &ToolContext) -> Result<(), String> {
        if context.conversation_id != self.identity.conversation_id
            || context.turn_id.as_deref() != Some(self.identity.turn_id.as_str())
            || context.message_id != self.identity.message_id
            || context.execution_id != self.identity.execution_id
            || context.run_id != self.identity.run_id
            || context.agent_session_id != self.identity.session_id
            || context.agent_session_resume != self.identity.session_resume
        {
            return Err(
                "frozen invocation identity differs from the actual tool invocation".into(),
            );
        }
        // 只读上界只能收窄不能放宽：冻结为 ReadOnly 时实际上下文必须仍是 ReadOnly。
        if self.authority.tool_access == Some(ToolAccess::ReadOnly)
            && context.tool_access != Some(ToolAccess::ReadOnly)
        {
            return Err("frozen read-only invocation received a broader tool access".into());
        }
        // 实际可见/可用工具必须是接纳时 allowed_tools 的子集（C02 目录已按 mode 过滤）。
        if let Some(allowed) = self.authority.allowed_tools.as_deref()
            && let Some(visibility) = context.tool_visibility.as_ref()
        {
            let available = visibility.available_names();
            if available.iter().any(|name| !allowed.contains(name)) {
                return Err(
                    "tool context exposes tools outside the frozen invocation authority".into(),
                );
            }
        }
        if let Some(policy) = self.authority.delegation_policy
            && context.delegation_policy != Some(policy)
        {
            return Err(
                "tool context delegation policy differs from the frozen invocation authority"
                    .into(),
            );
        }
        Ok(())
    }

    /// 与同一事务读到的 `RunStateSnapshot.domain_binding` 比对 TaskMode 摘要与
    /// allowed_tools。`None` 表示旧的无模式路径，必须保持 None（不能中途“出现”模式）。
    pub(crate) fn verify_mode_binding(
        &self,
        current: Option<&DomainBinding>,
    ) -> Result<(), String> {
        match (self.mode.as_ref(), current) {
            (None, None) => Ok(()),
            (Some(mode), Some(binding)) => {
                if binding.binding_sha256 != mode.binding_sha256 {
                    return Err(
                        "domain task mode binding changed after invocation admission".into(),
                    );
                }
                let expected = binding.effective_allowed_tools(&[]).map_err(|error| {
                    format!("domain task mode no longer resolves its allowed tools: {error}")
                })?;
                if expected.as_ref() != self.authority.allowed_tools.as_deref() {
                    return Err(
                        "domain task mode allowed-tools changed after invocation admission".into(),
                    );
                }
                Ok(())
            }
            (Some(_), None) => {
                Err("domain task mode binding disappeared after invocation admission".into())
            }
            (None, Some(_)) => {
                Err("domain task mode binding appeared after invocation admission".into())
            }
        }
    }

    /// 本调用持有的取消句柄（与 `res.cancel` / child cancel 同源）。
    #[cfg(test)]
    pub(crate) fn cancel_token(&self) -> &CancellationToken {
        &self.cancel
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_agent::tools::ToolVisibilityState;
    use std::collections::HashSet;

    fn names(values: &[&str]) -> HashSet<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    fn primary_contract() -> FrozenInvocation {
        FrozenInvocation {
            scope: FrozenInvocationScope {
                workspace_id: "scope-a".into(),
                database_id: Some("database".into()),
                product_data_generation: Some("generation".into()),
            },
            identity: FrozenInvocationIdentity {
                conversation_id: Some("conversation".into()),
                run_id: Some("run".into()),
                turn_id: "turn".into(),
                message_id: Some("message".into()),
                execution_id: Some("execution".into()),
                session_id: None,
                session_resume: false,
            },
            authority: FrozenAuthority {
                tool_access: None,
                allowed_tools: Some(Arc::new(names(&["read_file", "tool_search"]))),
                delegation_policy: Some(NestedDelegationPolicy {
                    can_spawn_subagents: true,
                    delegate_depth: 0,
                    max_delegate_depth: 2,
                }),
            },
            mode: None,
            cancel: CancellationToken::new(),
        }
    }

    fn primary_context(contract: &FrozenInvocation) -> ToolContext {
        ToolContext {
            conversation_id: contract.identity.conversation_id.clone(),
            run_id: contract.identity.run_id.clone(),
            turn_id: Some(contract.identity.turn_id.clone()),
            message_id: contract.identity.message_id.clone(),
            execution_id: contract.identity.execution_id.clone(),
            tool_access: Some(ToolAccess::Mutating),
            delegation_policy: contract.authority.delegation_policy,
            tool_visibility: Some(Arc::new(ToolVisibilityState::new(
                names(&["read_file", "tool_search"]),
                names(&["read_file"]),
            ))),
            ..Default::default()
        }
    }

    #[test]
    fn frozen_primary_contract_binds_mode_authority_and_rejects_widened_tool_context() {
        let contract = primary_contract();
        let context = primary_context(&contract);
        assert!(!contract.cancel_token().is_cancelled());
        assert!(contract.verify_tool_context(&context).is_ok());

        // 超出接纳时 allowed_tools 的可用集在 effect 前拒绝。
        let mut widened_visibility = context.clone();
        widened_visibility.tool_visibility = Some(Arc::new(ToolVisibilityState::new(
            names(&["read_file", "tool_search", "shell"]),
            names(&["read_file"]),
        )));
        assert!(contract.verify_tool_context(&widened_visibility).is_err());

        // 冻结为只读时不能收到更宽的 tool_access。
        let mut readonly = contract.clone();
        readonly.authority.tool_access = Some(ToolAccess::ReadOnly);
        let mut widened_access = context.clone();
        widened_access.tool_access = Some(ToolAccess::Mutating);
        assert!(readonly.verify_tool_context(&widened_access).is_err());
        widened_access.tool_access = Some(ToolAccess::ReadOnly);
        assert!(readonly.verify_tool_context(&widened_access).is_ok());

        // 调用身份变化同样拒绝。
        let mut foreign = context.clone();
        foreign.execution_id = Some("foreign-execution".into());
        assert!(contract.verify_tool_context(&foreign).is_err());

        // delegation policy 变化拒绝。
        let mut policy_changed = context.clone();
        policy_changed.delegation_policy = Some(NestedDelegationPolicy {
            can_spawn_subagents: false,
            delegate_depth: 0,
            max_delegate_depth: 2,
        });
        assert!(contract.verify_tool_context(&policy_changed).is_err());

        // 空 allowed_tools 的 legacy 合同不附加可见性断言。
        let mut legacy = contract.clone();
        legacy.authority.allowed_tools = None;
        let mut legacy_context = context.clone();
        legacy_context.tool_visibility = None;
        assert!(legacy.verify_tool_context(&legacy_context).is_ok());
    }

    #[test]
    fn frozen_child_contract_inherits_parent_bound_and_rejects_foreign_identity() {
        use echo_agent::subagent::{SubagentAccessMode, SubagentDefinition};

        let parent = primary_contract();
        let policy = parent.authority.delegation_policy.expect("parent policy");
        let child = ExternalRunContext {
            agent_session_id: Some("child-session".into()),
            conversation_id: Some("child-conversation".into()),
            run_id: Some("run".into()),
            turn_id: Some("child-turn".into()),
            message_id: Some("child-execution".into()),
            execution_id: Some("child-execution".into()),
            parent_conversation_id: Some("conversation".into()),
            parent_turn_id: Some("turn".into()),
            parent_message_id: Some("message".into()),
            cancel: Some(Arc::new(CancellationToken::new())),
            delegation_policy: Some(policy),
            ..Default::default()
        };
        let mut definition = SubagentDefinition::new("explorer", "read-only explorer");
        definition.access_mode = SubagentAccessMode::ReadOnly;
        let child_contract =
            FrozenInvocation::capture_child(&parent, &child, &definition).expect("child contract");
        let child_identity = &child_contract.identity;
        assert_eq!(child_identity.session_id.as_deref(), Some("child-session"));
        assert_eq!(
            child_identity.execution_id.as_deref(),
            Some("child-execution")
        );
        assert_eq!(child_identity.turn_id, "child-turn");
        assert_eq!(
            child_contract.authority.tool_access,
            Some(ToolAccess::ReadOnly)
        );
        assert_eq!(
            child_contract.authority.allowed_tools.as_deref(),
            parent.authority.allowed_tools.as_deref()
        );
        assert_eq!(child_contract.scope, parent.scope);
        assert_eq!(child_contract.mode, parent.mode);

        let child_context = ToolContext {
            conversation_id: Some("child-conversation".into()),
            run_id: Some("run".into()),
            turn_id: Some("child-turn".into()),
            message_id: Some("child-execution".into()),
            execution_id: Some("child-execution".into()),
            agent_session_id: Some("child-session".into()),
            agent_session_resume: false,
            tool_access: Some(ToolAccess::ReadOnly),
            delegation_policy: Some(policy),
            tool_visibility: Some(Arc::new(ToolVisibilityState::new(
                names(&["read_file"]),
                names(&["read_file"]),
            ))),
            ..Default::default()
        };
        assert!(child_contract.verify_tool_context(&child_context).is_ok());

        let mut foreign_session = child_context.clone();
        foreign_session.agent_session_id = Some("foreign-session".into());
        assert!(
            child_contract
                .verify_tool_context(&foreign_session)
                .is_err()
        );

        let mut widened_access = child_context.clone();
        widened_access.tool_access = Some(ToolAccess::Mutating);
        assert!(child_contract.verify_tool_context(&widened_access).is_err());

        let mut widened_visibility = child_context;
        widened_visibility.tool_visibility = Some(Arc::new(ToolVisibilityState::new(
            names(&["read_file", "shell"]),
            names(&["read_file"]),
        )));
        assert!(
            child_contract
                .verify_tool_context(&widened_visibility)
                .is_err()
        );
    }

    #[test]
    fn frozen_mode_binding_rejects_changed_domain_binding_before_effect() -> Result<(), String> {
        let binding = crate::domain_plugin::test_binding(false)?;
        let mut contract = primary_contract();
        contract.authority.allowed_tools = None; // fixture has empty allowed_tools
        contract.mode = Some(FrozenTaskMode {
            binding_sha256: binding.binding_sha256.clone(),
        });
        contract.verify_mode_binding(Some(&binding))?;
        assert!(contract.verify_mode_binding(None).is_err());

        let mut changed = contract.clone();
        changed.mode = Some(FrozenTaskMode {
            binding_sha256: "another-binding".into(),
        });
        assert!(changed.verify_mode_binding(Some(&binding)).is_err());

        // 无 mode 的 legacy 合同只接受 None，不能中途“出现”一个绑定。
        let legacy = primary_contract();
        legacy.verify_mode_binding(None)?;
        assert!(legacy.verify_mode_binding(Some(&binding)).is_err());

        // allowed_tools 与绑定重算结果不一致也要拒绝。
        let mut disagree = contract;
        disagree.authority.allowed_tools = Some(Arc::new(names(&["read_file"])));
        assert!(disagree.verify_mode_binding(Some(&binding)).is_err());
        Ok(())
    }
}

//! 06d：Agent 控制面工具（十项）的启动能力安装与工作区绑定。
//!
//! 主体从 `state/app_state.rs` 的 `register_agent_control_tools` 与
//! `state/workspace_service.rs` 的 `WorkspaceAccess::bind_agent_control_tools`
//! 原样搬入，行为与日志不变；只把“启动时安装能力”变成显式入口，供组合根在
//! 打开 `cron_runtime` 门之前调用并校验结果。

use super::*;

/// `install_agent_control_tools_for_app` 的只读结果：组合根凭它确认
/// wake/ops 两个弱引用 owner 确实已发布、global 控制工具绑定不是 `Failed`。
pub(crate) struct AgentControlStartupReceipt {
    pub(crate) wake_published: bool,
    pub(crate) ops_published: bool,
    pub(crate) global: crate::agent_control::AgentControlBindOutcome,
}

impl AgentControlStartupReceipt {
    /// 只有两个弱引用发布槽都已设置且 global 绑定未失败，才算安装完成。
    pub(crate) fn is_installed(&self) -> bool {
        self.wake_published
            && self.ops_published
            && !matches!(
                self.global,
                crate::agent_control::AgentControlBindOutcome::Failed { .. }
            )
    }
}

/// 启动能力入口（原 `AppState::register_agent_control_tools` 的主体）：
/// 发布进程级 `agent_control_wake` / `agent_control_ops` 两个 OnceLock，
/// 在 global primary 上绑定十项控制工具（`AgentControlBindingSlot::ensure` 幂等）。
pub(crate) async fn install_agent_control_tools_for_app(
    state: &Arc<AppState>,
) -> AgentControlStartupReceipt {
    let Some(task_runtime) = state.tasks.runtime.clone() else {
        tracing::warn!("Agent control tools require a TaskRuntimeStore");
        return AgentControlStartupReceipt {
            wake_published: state.agent_control_wake.get().is_some(),
            ops_published: state.agent_control_ops.get().is_some(),
            global: crate::agent_control::AgentControlBindOutcome::Failed {
                error: "Agent control tools require a TaskRuntimeStore".to_string(),
                repeated: false,
            },
        };
    };
    let weak_state = Arc::downgrade(state);
    // The wake and app-ops owners are process-stable: a repeated call must
    // reuse the published closure, otherwise the binding identity would
    // change on every call and defeat reuse.
    state.agent_control_wake.get_or_init(|| {
        Arc::new(move |target| {
            let Some(state) = weak_state.upgrade() else {
                return Err("AppState is no longer available".to_string());
            };
            state
                .agent_delivery()
                .kick_agent_delivery(target)
                .map_err(|error| error.to_string())
        }) as crate::agent_control::DeliveryWake
    });
    let _ = state.agent_control_ops.get_or_init(|| {
        Arc::new(AppStateAgentControlOps::new(state))
            as Arc<dyn crate::agent_control::AgentControlAppOps>
    });
    let global = state
        .workspace_access()
        .bind_agent_control_tools(
            &state.agent_control_binding,
            &state.connection.primary_agent(),
            task_runtime,
            state.workspace.global_conversation.store.clone(),
            "global",
            "global",
        )
        .await;
    AgentControlStartupReceipt {
        wake_published: state.agent_control_wake.get().is_some(),
        ops_published: state.agent_control_ops.get().is_some(),
        global,
    }
}

impl<'a> WorkspaceAccess<'a> {
    /// Bind the ten control tools for one execution owner, reusing the
    /// published binding unless the owner's actual identity changed.
    ///
    /// No service, Agent write lock or tool replacement happens on an
    /// unchanged read. The resources are captured before the admission and
    /// never re-resolved from focus, so an old owner cannot be retargeted at
    /// the workspace that happens to be focused when it is next read.
    ///
    /// 06d：返回值交给启动安装入口判断成败；`Reused|Installed|Failed`
    /// 的日志与语义保持原样。
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn bind_agent_control_tools(
        &self,
        slot: &crate::agent_control::AgentControlBindingSlot,
        agent: &crate::agent_handle::AgentHandle,
        task_runtime: Arc<crate::tasks::task_runtime::TaskRuntimeStore>,
        conversation_store: Option<Arc<dyn ConversationStore>>,
        workspace_id: &str,
        workspace_generation: &str,
    ) -> crate::agent_control::AgentControlBindOutcome {
        let delivery_wake = self.agent_control_wake.get().cloned();
        let app_ops = self.agent_control_ops.get().cloned();
        let identity = crate::agent_control::AgentControlBindingIdentity::capture(
            workspace_id,
            workspace_generation,
            agent,
            &task_runtime,
            conversation_store.as_ref(),
            app_ops.as_ref(),
            delivery_wake.as_ref(),
        )
        .await;
        let router = Arc::clone(self.agent_router);
        let registry = Arc::clone(&self.workspace.registry);
        let foreground_turns = self.session.foreground_turns.clone();
        let service_workspace_id = workspace_id.to_string();
        let outcome = slot
            .ensure(identity, move || {
                let task_runtime = task_runtime;
                let conversation_store = conversation_store;
                let delivery_wake = delivery_wake;
                let app_ops = app_ops;
                async move {
                    let mut service = crate::agent_control::AgentControlService::new(
                        router,
                        task_runtime,
                        registry,
                    )
                    .with_foreground_turns(foreground_turns);
                    if let Some(wake) = delivery_wake {
                        service = service.with_delivery_wake(wake);
                    }
                    if let Some(store) = conversation_store {
                        service = service.with_conversation_store(store, service_workspace_id);
                    }
                    if let Some(ops) = app_ops {
                        service = service.with_app_ops(ops);
                    }
                    Ok(crate::agent_control::register_agent_control_tools_on_agent(
                        agent,
                        Arc::new(service),
                    )
                    .await)
                }
            })
            .await;
        match &outcome {
            crate::agent_control::AgentControlBindOutcome::Reused => {}
            crate::agent_control::AgentControlBindOutcome::Installed {
                first: true,
                receipt,
            } => {
                tracing::info!(
                    added = receipt.added,
                    replaced = receipt.replaced,
                    "Registered unified model Agent control tools"
                );
            }
            crate::agent_control::AgentControlBindOutcome::Installed {
                first: false,
                receipt,
            } => {
                tracing::info!(
                    added = receipt.added,
                    replaced = receipt.replaced,
                    "Updated unified model Agent control tool binding"
                );
            }
            crate::agent_control::AgentControlBindOutcome::Failed { error, repeated } => {
                if !*repeated {
                    tracing::warn!(
                        %error,
                        "Agent control tool binding failed; the next read retries"
                    );
                }
            }
        }
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn startup_receipt(
        wake_published: bool,
        ops_published: bool,
        global: crate::agent_control::AgentControlBindOutcome,
    ) -> AgentControlStartupReceipt {
        AgentControlStartupReceipt {
            wake_published,
            ops_published,
            global,
        }
    }

    #[test]
    fn startup_receipt_requires_both_weak_owners_and_non_failed_global_binding() {
        assert!(
            startup_receipt(
                true,
                true,
                crate::agent_control::AgentControlBindOutcome::Reused,
            )
            .is_installed()
        );
        assert!(
            !startup_receipt(
                false,
                true,
                crate::agent_control::AgentControlBindOutcome::Reused,
            )
            .is_installed()
        );
        assert!(
            !startup_receipt(
                true,
                false,
                crate::agent_control::AgentControlBindOutcome::Reused,
            )
            .is_installed()
        );
        assert!(
            !startup_receipt(
                true,
                true,
                crate::agent_control::AgentControlBindOutcome::Failed {
                    error: "no task runtime".to_string(),
                    repeated: false,
                },
            )
            .is_installed()
        );
    }
}

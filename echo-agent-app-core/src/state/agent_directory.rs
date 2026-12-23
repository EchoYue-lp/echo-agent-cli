//! Agent 地址、组和原投递记录。端点查询先取得目标作用域的真实会话控制。

use super::*;

pub struct AgentDirectory<'a> {
    access: WorkspaceAccess<'a>,
    agent_router: &'a Arc<crate::agent_router::AgentRouter>,
}
impl<'a> AgentDirectory<'a> {
    pub(super) fn new(state: &'a AppState) -> Self {
        Self {
            access: state.workspace_access(),
            agent_router: &state.agent_router,
        }
    }

    /// Discover persisted conversation addresses from the existing workspace
    /// registry and per-workspace ConversationStores.
    pub async fn discover_agent_endpoints(
        &self,
    ) -> Result<Vec<crate::agent_router::AgentEndpoint>, AgentMessageSendError> {
        let workspaces = self
            .access
            .workspace
            .registry
            .list()
            .map_err(|error| AgentMessageSendError::Workspace(error.to_string()))?;
        let mut endpoints = Vec::new();
        for workspace in workspaces {
            if !self
                .access
                .workspace
                .runtimes
                .can_open_in_background(&workspace)
                .await
            {
                continue;
            }
            endpoints.extend(self.discover_workspace_agent_endpoints(&workspace).await);
        }
        endpoints.sort_by(|left, right| {
            left.workspace_name
                .cmp(&right.workspace_name)
                .then_with(|| {
                    left.address
                        .conversation_id
                        .cmp(&right.address.conversation_id)
                })
        });
        Ok(endpoints)
    }

    pub(super) async fn discover_workspace_agent_endpoints(
        &self,
        workspace: &crate::workspace::Workspace,
    ) -> Vec<crate::agent_router::AgentEndpoint> {
        let control = match self
            .access
            .conversation_control_for_scope(workspace.id.as_str())
            .await
        {
            Ok(control) => control,
            Err(error) => {
                tracing::warn!(workspace = %workspace.id, %error, "Agent endpoint discovery skipped an unavailable workspace");
                return Vec::new();
            }
        };
        let conversations = match control
            .store
            .list_conversation_summaries(Default::default())
            .await
        {
            Ok(conversations) => conversations,
            Err(error) => {
                tracing::warn!(workspace = %workspace.id, %error, "Agent endpoint discovery skipped an unreadable conversation store");
                return Vec::new();
            }
        };
        conversations
            .into_iter()
            .map(|conversation| crate::agent_router::AgentEndpoint {
                address: crate::agent_router::AgentAddress::new(
                    workspace.id.clone(),
                    conversation.conversation_id,
                ),
                workspace_name: workspace.name.clone(),
                conversation_title: conversation.title,
                updated_at: conversation.updated_at,
            })
            .collect()
    }

    /// Resolve a persisted conversation in the focused workspace into an
    /// optional Agent source address. Surfaces may still send one-way messages
    /// before their current conversation has been persisted.
    pub async fn current_agent_address(
        &self,
        conversation_id: Option<&str>,
    ) -> Result<Option<crate::agent_router::AgentAddress>, AgentMessageSendError> {
        let Some(conversation_id) = conversation_id.filter(|value| !value.trim().is_empty()) else {
            return Ok(None);
        };
        let Some((workspace_id, control)) = self
            .access
            .current_conversation_control()
            .await
            .map_err(|error| AgentMessageSendError::Workspace(error.to_string()))?
        else {
            return Ok(None);
        };
        let address = crate::agent_router::AgentAddress::new(workspace_id, conversation_id);
        let conversation = control
            .store
            .get_conversation(&address.conversation_id)
            .await
            .map_err(|error| AgentMessageSendError::Conversation(error.to_string()))?;
        Ok(conversation.map(|_| address))
    }

    /// Read the durable delivery projection for one persisted Agent endpoint.
    /// The router remains the only inbox owner; product surfaces render this
    /// projection without reading or folding inbox files themselves.
    pub async fn agent_delivery_records(
        &self,
        target: &crate::agent_router::AgentAddress,
    ) -> Result<Vec<crate::agent_router::AgentDeliveryRecord>, AgentMessageSendError> {
        self.validate_agent_address(target).await?;
        self.agent_router.records(target).await.map_err(Into::into)
    }

    pub async fn list_agent_groups(
        &self,
    ) -> Result<Vec<crate::agent_router::AgentGroup>, AgentMessageSendError> {
        self.agent_router.list_groups().await.map_err(Into::into)
    }

    pub async fn create_agent_group(
        &self,
        name: impl Into<String>,
        leader: crate::agent_router::AgentAddress,
        members: Vec<crate::agent_router::AgentGroupMember>,
    ) -> Result<crate::agent_router::AgentGroup, AgentMessageSendError> {
        self.validate_agent_group_addresses(&leader, &members)
            .await?;
        self.agent_router
            .create_group(name, leader, members)
            .await
            .map_err(Into::into)
    }

    pub async fn update_agent_group(
        &self,
        group_id: impl Into<String>,
        name: impl Into<String>,
        leader: crate::agent_router::AgentAddress,
        members: Vec<crate::agent_router::AgentGroupMember>,
    ) -> Result<crate::agent_router::AgentGroup, AgentMessageSendError> {
        self.validate_agent_group_addresses(&leader, &members)
            .await?;
        self.agent_router
            .update_group(group_id, name, leader, members)
            .await
            .map_err(Into::into)
    }

    pub async fn delete_agent_group(&self, group_id: &str) -> Result<bool, AgentMessageSendError> {
        self.agent_router
            .delete_group(group_id)
            .await
            .map_err(Into::into)
    }

    pub(super) async fn validate_agent_group_addresses(
        &self,
        leader: &crate::agent_router::AgentAddress,
        members: &[crate::agent_router::AgentGroupMember],
    ) -> Result<(), AgentMessageSendError> {
        self.validate_agent_address(leader).await?;
        for member in members {
            self.validate_agent_address(&member.address).await?;
        }
        Ok(())
    }

    pub(super) async fn validate_agent_address(
        &self,
        address: &crate::agent_router::AgentAddress,
    ) -> Result<(), AgentMessageSendError> {
        let control = self
            .access
            .conversation_control_for_scope(address.workspace_id.as_str())
            .await
            .map_err(|error| AgentMessageSendError::Workspace(error.to_string()))?;
        let conversation = control
            .store
            .get_conversation(&address.conversation_id)
            .await
            .map_err(|error| AgentMessageSendError::Conversation(error.to_string()))?;
        if conversation.is_none() {
            return Err(AgentMessageSendError::ConversationNotFound {
                workspace_id: address.workspace_id.to_string(),
                conversation_id: address.conversation_id.clone(),
            });
        }
        Ok(())
    }
}

//! Thin desktop controls for the single application channel runtime.
//! The frontend sends snake_case argument keys; make this explicit instead of
//! Tauri's default camelCase. This affects top-level IPC arguments, not patch serde fields.
use crate::tauri::{error::IpcError, state::TauriState};
use echo_agent_app_core::api::channel_runtime::{
    ChannelConfigurationPatch, ChannelControlAction, ManagedChannel, WecomQrStatus, WeixinQrStatus,
};

#[tauri::command(rename_all = "snake_case")]
pub async fn get_channel_configuration(
    state: tauri::State<'_, TauriState>,
) -> Result<serde_json::Value, IpcError> {
    state
        .channel_runtime
        .configuration()
        .await
        .map_err(IpcError::Internal)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn begin_wecom_login(
    state: tauri::State<'_, TauriState>,
    expected_revision: String,
) -> Result<WecomQrStatus, IpcError> {
    state
        .channel_runtime
        .begin_wecom_login(expected_revision)
        .await
        .map_err(IpcError::Validation)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn get_wecom_login_status(
    state: tauri::State<'_, TauriState>,
    challenge_id: Option<String>,
) -> Result<WecomQrStatus, IpcError> {
    state
        .channel_runtime
        .wecom_login_status(challenge_id)
        .await
        .map_err(IpcError::Validation)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn cancel_wecom_login(
    state: tauri::State<'_, TauriState>,
    challenge_id: String,
) -> Result<WecomQrStatus, IpcError> {
    state
        .channel_runtime
        .cancel_wecom_login(challenge_id)
        .await
        .map_err(IpcError::Validation)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn begin_qq_login(
    state: tauri::State<'_, TauriState>,
    expected_revision: String,
) -> Result<WecomQrStatus, IpcError> {
    state
        .channel_runtime
        .begin_qq_login(expected_revision)
        .await
        .map_err(IpcError::Validation)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn get_qq_login_status(
    state: tauri::State<'_, TauriState>,
    challenge_id: Option<String>,
) -> Result<WecomQrStatus, IpcError> {
    state
        .channel_runtime
        .qq_login_status(challenge_id)
        .await
        .map_err(IpcError::Validation)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn cancel_qq_login(
    state: tauri::State<'_, TauriState>,
    challenge_id: String,
) -> Result<WecomQrStatus, IpcError> {
    state
        .channel_runtime
        .cancel_qq_login(challenge_id)
        .await
        .map_err(IpcError::Validation)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn save_channel_session_settings(
    state: tauri::State<'_, TauriState>,
    expected_revision: String,
    auto_reset: bool,
    timeout_minutes: u64,
) -> Result<serde_json::Value, IpcError> {
    state
        .channel_runtime
        .save_session_settings(expected_revision, auto_reset, timeout_minutes)
        .await
        .map_err(IpcError::Validation)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn begin_weixin_login(
    state: tauri::State<'_, TauriState>,
    expected_revision: String,
) -> Result<WeixinQrStatus, IpcError> {
    state
        .channel_runtime
        .weixin_begin(expected_revision)
        .await
        .map_err(IpcError::Internal)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn get_weixin_login_status(
    state: tauri::State<'_, TauriState>,
    challenge_id: Option<String>,
) -> Result<WeixinQrStatus, IpcError> {
    state
        .channel_runtime
        .weixin_status(challenge_id)
        .await
        .map_err(IpcError::Internal)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn verify_weixin_login(
    state: tauri::State<'_, TauriState>,
    challenge_id: String,
    code: String,
) -> Result<WeixinQrStatus, IpcError> {
    state
        .channel_runtime
        .weixin_verify(challenge_id, code)
        .await
        .map_err(IpcError::Internal)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn cancel_weixin_login(
    state: tauri::State<'_, TauriState>,
    challenge_id: String,
) -> Result<WeixinQrStatus, IpcError> {
    state
        .channel_runtime
        .weixin_cancel(challenge_id)
        .await
        .map_err(IpcError::Internal)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn forget_weixin_login(
    state: tauri::State<'_, TauriState>,
    expected_revision: String,
) -> Result<(), IpcError> {
    state
        .channel_runtime
        .weixin_forget(expected_revision)
        .await
        .map_err(IpcError::Internal)
}
#[tauri::command(rename_all = "snake_case")]
pub async fn save_channel_configuration(
    state: tauri::State<'_, TauriState>,
    patch: ChannelConfigurationPatch,
) -> Result<serde_json::Value, IpcError> {
    state
        .channel_runtime
        .save_configuration(patch)
        .await
        .map_err(IpcError::Internal)
}
#[tauri::command(rename_all = "snake_case")]
pub async fn list_channel_status(
    state: tauri::State<'_, TauriState>,
) -> Result<serde_json::Value, IpcError> {
    state
        .channel_runtime
        .status()
        .await
        .map_err(IpcError::Internal)
}
#[tauri::command(rename_all = "snake_case")]
pub async fn control_channel(
    state: tauri::State<'_, TauriState>,
    channel: ManagedChannel,
    expected_revision: String,
    expected_mutation_epoch: Option<String>,
    expected_applied_revision: Option<String>,
    action: ChannelControlAction,
) -> Result<serde_json::Value, IpcError> {
    state
        .channel_runtime
        .control(
            channel,
            expected_revision,
            expected_mutation_epoch,
            expected_applied_revision,
            action,
        )
        .await
        .map_err(IpcError::Internal)
}

/// 用户明确放弃一条待恢复的原微信消息。身份/代次与队列版本由 app-core
/// 的原 journal authority 复核；这里只做参数透传与错误分类。
#[tauri::command(rename_all = "snake_case")]
pub async fn abandon_channel_recovery_input(
    state: tauri::State<'_, TauriState>,
    identity: echo_agent_app_core::api::conversation_input::ConversationInputIdentity,
    expected_queue_revision: u64,
) -> Result<serde_json::Value, IpcError> {
    state
        .channel_runtime
        .abandon_recovery_input(identity, expected_queue_revision)
        .await
        .map_err(IpcError::Validation)
}

/// Notification configuration belongs to EKO, not the framework CronTask.
async fn notification_task_workspace(
    state: &TauriState,
    task_id: &str,
    definition_id: &str,
) -> Result<String, IpcError> {
    let runner = state
        .app_state
        .scheduler
        .runner
        .as_ref()
        .ok_or_else(|| IpcError::Internal("Scheduler is unavailable".to_string()))?;
    let task = runner
        .list_tasks()
        .await
        .into_iter()
        .find(|task| task.id == task_id)
        .ok_or_else(|| IpcError::NotFound("Scheduled task no longer exists".to_string()))?;
    if task.definition_id != definition_id || definition_id.trim().is_empty() {
        return Err(IpcError::Validation(
            "Scheduled definition changed; reload before saving".to_string(),
        ));
    }
    echo_agent_app_core::api::scheduler::task_workspace_id(&task).map_err(IpcError::Validation)
}

fn weixin_notification_configuration_json(
    config: &echo_agent_app_core::api::config::EkoConfig,
    revision: &str,
    task_id: &str,
    definition_id: &str,
) -> serde_json::Value {
    let destination = config
        .channels
        .weixin
        .notifications
        .get(task_id)
        .or_else(|| config.channels.weixin.notifications.get(definition_id));
    let wecom = config
        .channels
        .wecom
        .notifications
        .get(task_id)
        .or_else(|| config.channels.wecom.notifications.get(definition_id));
    serde_json::json!({
        "source_im": config.channels.scheduled_im.get(task_id).map(|source|&source.channel),
        "source_destination":config.channels.scheduled_im.get(task_id).map(|s|serde_json::json!({"peer":s.peer_id,"group":s.group})),
        "enabled": destination.is_some(),
        "revision": revision,
        "account_id": destination.map(|value| value.account_id.clone()),
        "wecom": wecom.map(|dest| serde_json::json!({
            "group": dest.group,
            "peer": dest.peer,
            "bot_id": dest.bot_id,
        })),
        "wecom_available": config.channels.wecom.enabled,
    })
}

#[tauri::command(rename_all = "snake_case")]
pub async fn get_weixin_notification_configuration(
    state: tauri::State<'_, TauriState>,
    task_id: String,
    definition_id: String,
) -> Result<serde_json::Value, IpcError> {
    let (config, revision) = state.app_state.config.configuration_snapshot().await;
    Ok(weixin_notification_configuration_json(
        &config,
        &revision,
        &task_id,
        &definition_id,
    ))
}

#[tauri::command(rename_all = "snake_case")]
pub async fn configure_weixin_notification(
    state: tauri::State<'_, TauriState>,
    task_id: String,
    definition_id: String,
    expected_revision: String,
    enabled: bool,
) -> Result<serde_json::Value, IpcError> {
    let workspace_id = notification_task_workspace(&state, &task_id, &definition_id).await?;
    let target = if enabled {
        echo_agent_app_core::api::scheduler::notifications::SchedulerNotificationTarget::Channel(
            "weixin".into(),
        )
    } else {
        echo_agent_app_core::api::scheduler::notifications::SchedulerNotificationTarget::None
    };
    state
        .app_state
        .configure_scheduler_notification(
            echo_agent_app_core::api::scheduler::notifications::SchedulerNotificationRequest {
                task_id: task_id.clone(),
                definition_id: definition_id.clone(),
                workspace_id,
                expected_revision: Some(expected_revision),
                target,
                source: None,
                wecom_target: None,
            },
        )
        .await
        .map_err(IpcError::Validation)?;
    let (config, revision) = state.app_state.config.configuration_snapshot().await;
    Ok(weixin_notification_configuration_json(
        &config,
        &revision,
        &task_id,
        &definition_id,
    ))
}

#[tauri::command(rename_all = "snake_case")]
pub async fn get_weixin_notification_result(
    state: tauri::State<'_, TauriState>,
    run_id: String,
    workspace_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    let store = state
        .app_state
        .chat_runtime_for_scope(workspace_id.as_deref().unwrap_or("global"))
        .await
        .map_err(|_| IpcError::Internal("原任务工作区不可用".into()))?
        .task_runtime()
        .ok_or_else(|| IpcError::Internal("TaskRuntime is unavailable".to_string()))?;
    let route = store
        .frozen_weixin_notification(&run_id)
        .map_err(|_| IpcError::Internal("无法读取原通知目标".into()))?;
    let channel = route.as_ref().map(|r| r.channel()).unwrap_or("weixin");
    let status = store.weixin_notification_status(&run_id).map_err(|_| {
        IpcError::Internal("Unable to read original notification receipt".to_string())
    })?;
    Ok(match status {
        Some(record) => {
            serde_json::json!({"configured":true,"channel":channel,"run_id":run_id,"phase":record.phase.as_str(),
            "outcome":record.outcome.map(|outcome| outcome.as_str()),"reason":record.reason})
        }
        None => {
            let configured = route.is_some();
            serde_json::json!({"configured":configured,"channel":channel,"run_id":run_id,"phase":if configured {Some("awaiting_result")} else {None}})
        }
    })
}

#[tauri::command(rename_all = "snake_case")]
pub async fn get_wecom_background_notification(
    state: tauri::State<'_, TauriState>,
) -> Result<serde_json::Value, IpcError> {
    let (config, revision) = state.app_state.config.configuration_snapshot().await;
    let dest = config.channels.wecom.background;
    Ok(
        serde_json::json!({"revision":revision,"wecom":dest.map(|d|serde_json::json!({"peer":d.peer,"group":d.group,"bot_id":d.bot_id}))}),
    )
}

#[tauri::command(rename_all = "snake_case")]
pub async fn configure_wecom_notification(
    state: tauri::State<'_, TauriState>,
    expected_revision: String,
    task_id: Option<String>,
    definition_id: Option<String>,
    background: bool,
    peer: Option<String>,
    group: bool,
) -> Result<(), IpcError> {
    if background {
        if task_id.is_some() || definition_id.is_some() {
            return Err(IpcError::Validation("通知范围无效".into()));
        }
        let destination = match peer {
            Some(peer) => Some(
                state
                    .channel_runtime
                    .capture_wecom_notification(&expected_revision, peer, group)
                    .await
                    .map_err(IpcError::Validation)?,
            ),
            None => None,
        };
        state
            .app_state
            .update_channels_config_owned(expected_revision, move |channels| {
                channels.wecom.background = destination;
                Ok(())
            })
            .await
            .map_err(|_| IpcError::Validation("通知配置变更，请重新载入".into()))?;
        return Ok(());
    }
    let Some(task_id) = task_id else {
        return Err(IpcError::Validation("通知范围无效".into()));
    };
    let Some(definition_id) = definition_id else {
        return Err(IpcError::Validation("通知范围无效".into()));
    };
    let workspace_id = notification_task_workspace(&state, &task_id, &definition_id).await?;
    let (target, wecom_target) = match peer {
        Some(peer) => (
            echo_agent_app_core::api::scheduler::notifications::SchedulerNotificationTarget::Channel(
                "wecom".into(),
            ),
            Some(
                echo_agent_app_core::api::scheduler::notifications::WecomTargetSelection {
                    peer,
                    group,
                },
            ),
        ),
        None => (
            echo_agent_app_core::api::scheduler::notifications::SchedulerNotificationTarget::None,
            None,
        ),
    };
    state
        .app_state
        .configure_scheduler_notification(
            echo_agent_app_core::api::scheduler::notifications::SchedulerNotificationRequest {
                task_id,
                definition_id,
                workspace_id,
                expected_revision: Some(expected_revision),
                target,
                source: None,
                wecom_target,
            },
        )
        .await
        .map_err(|_| IpcError::Validation("通知配置变更，请重新载入".into()))?;
    Ok(())
}

#[tauri::command(rename_all = "snake_case")]
pub async fn get_task_notification_options(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
) -> Result<serde_json::Value, IpcError> {
    state
        .app_state
        .validate_scheduler_workspace_id(&workspace_id)
        .map_err(IpcError::Validation)?;
    state
        .channel_runtime
        .notification_options(&workspace_id)
        .await
        .map_err(IpcError::Validation)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn configure_task_notification(
    state: tauri::State<'_, TauriState>,
    task_id: String,
    definition_id: String,
    choice: echo_agent_app_core::api::channel_runtime::NotificationChoice,
) -> Result<serde_json::Value, IpcError> {
    let workspace = notification_task_workspace(&state, &task_id, &definition_id).await?;
    let request = state
        .channel_runtime
        .selected_notification(task_id.clone(), definition_id.clone(), workspace, choice)
        .await
        .map_err(IpcError::Validation)?;
    state
        .app_state
        .configure_scheduler_notification(request)
        .await
        .map_err(IpcError::Validation)?;
    let (config, revision) = state.app_state.config.configuration_snapshot().await;
    Ok(weixin_notification_configuration_json(
        &config,
        &revision,
        &task_id,
        &definition_id,
    ))
}

#[tauri::command(rename_all = "snake_case")]
pub async fn wecom_notification_selection(
    state: tauri::State<'_, TauriState>,
    workspace_id: String,
    expected_revision: String,
    group: bool,
    action: String,
    challenge_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    state
        .app_state
        .validate_scheduler_workspace_id(&workspace_id)
        .map_err(IpcError::Validation)?;
    state
        .channel_runtime
        .wecom_notification_selection(workspace_id, expected_revision, group, action, challenge_id)
        .await
        .map_err(IpcError::Validation)
}

//! Model-facing schedule tool schema and ToolParameters -> typed input.
//!
//! 05b: the tool layer keeps only syntax/shape conversion. Schedule validation,
//! time normalisation, name resolution and binding rules live in
//! `ScheduleService` (and the framework `preview` contract).

use anyhow::{Result, anyhow, bail};
use chrono::Utc;
use echo_agent::scheduler::{ExpectedDefinition, PreviewError, ScheduleInput, preview};
use echo_agent::tools::ToolParameters;
use serde_json::{Value, json};

use super::super::notifications::SchedulerNotificationTarget;

#[derive(Clone, Copy)]
pub(super) enum Operation {
    Create,
    List,
    Update,
    Pause,
    Delete,
    Run,
}

pub(super) fn tool_parameters(operation: Operation) -> Value {
    match operation {
        Operation::Create => json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "Task name"},
                "prompt": {"type": "string", "description": "Instruction at trigger time"},
                "cron_expr": {"type": "string", "description": "Five fields: minute hour day month weekday. 0/7=Sun, 1=Mon. Exclusive with at/every_minutes."},
                "at": {"type": "string", "description": "One-off local ISO-8601 or RFC3339. Exclusive with cron_expr/every_minutes."},
                "every_minutes": {"type": "integer", "minimum": 1, "description": "Aligned minutes dividing 60, or 2/3/4/6/8/12/24 hours. Other intervals require cron."},
                "timezone": {"type": "string", "description": "local (default), UTC or fixed ±HH:MM. No IANA names."},
                "notify_recipient":{"type":"string","description":"User-supplied ID, or omit for picker."},
                "notify_group":{"type":"boolean","description":"Group=true, direct=false."},
                "notify": {"type": "string", "enum": ["source", "weixin", "wecom", "dingtalk", "feishu", "qq", "none"], "description": "Omit to ask. source=this IM, none=paused manual setup."}
            },
            "required": ["name", "prompt"]
        }),
        Operation::List => json!({"type": "object", "properties": {}}),
        Operation::Update => json!({
            "type": "object",
            "properties": {
                "id": {"type": "string", "description": "Task id"},
                "task_name": {"type": "string", "description": "Exact task name if id unknown"},
                "name": {"type": "string", "description": "New task name"},
                "prompt": {"type": "string", "description": "New prompt"},
                "cron_expr": {"type": "string", "description": "New standard 5-field cron expression"},
                "at": {"type": "string", "description": "New one-off ISO-8601 time"},
                "every_minutes": {"type": "integer", "minimum": 1, "description": "New interval in minutes"},
                "timezone": {"type": "string", "description": "New task timezone: local, UTC or ±HH:MM"},
                "notify_recipient":{"type":"string","description":"User-supplied ID, or omit for picker."},
                "notify_group":{"type":"boolean","description":"Group=true, direct=false."},
                "notify": {"type": "string", "enum": ["source", "weixin", "wecom", "dingtalk", "feishu", "qq", "none"], "description": "New IM destination; none clears the binding"}
            }
        }),
        Operation::Pause => json!({
            "type": "object",
            "properties": {
                "id": {"type": "string"},
                "task_name": {"type": "string"},
                "paused": {"type": "boolean", "description": "true to pause, false to resume"}
            },
            "required": ["paused"]
        }),
        Operation::Delete | Operation::Run => json!({
            "type": "object",
            "properties": {
                "id": {"type": "string"},
                "task_name": {"type": "string"}
            }
        }),
    }
}

/// Raw schedule input before framework normalization.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScheduleSpec {
    Cron(String),
    At(String),
    EveryMinutes(u64),
}

/// How the caller selected one task. Agent tools resolve by id or exact name
/// inside their captured workspace scope; the service owns the rules.
#[derive(Clone, Debug)]
pub enum TaskSelector {
    Id(String),
    Name(String),
}

#[derive(Clone, Debug)]
pub struct CreateInput {
    pub name: String,
    pub prompt: String,
    pub spec: ScheduleSpec,
    pub timezone: Option<String>,
    pub notify: Option<SchedulerNotificationTarget>,
    pub notify_recipient: Option<String>,
    pub notify_group: Option<bool>,
}

#[derive(Clone, Debug)]
pub struct UpdateInput {
    pub selector: TaskSelector,
    pub name: Option<String>,
    pub prompt: Option<String>,
    pub spec: Option<ScheduleSpec>,
    pub timezone: Option<String>,
    pub notify: Option<SchedulerNotificationTarget>,
    pub notify_recipient: Option<String>,
    pub notify_group: Option<bool>,
    /// 05d: GUI 传入的原版本（definition_id + control_revision）。Agent 工具
    /// 由 selector 在已捕获工作区解析，保持 None。
    pub expected: Option<ExpectedDefinition>,
}

#[derive(Clone, Debug)]
pub struct PauseInput {
    pub selector: TaskSelector,
    pub paused: bool,
    /// 05d: GUI 传入的原版本；Agent 工具保持 None。
    pub expected: Option<ExpectedDefinition>,
}

#[derive(Clone, Debug)]
pub struct SelectorInput {
    pub selector: TaskSelector,
    /// 05d: GUI 传入的原版本；Agent 工具保持 None。
    pub expected: Option<ExpectedDefinition>,
}

pub(crate) fn parse_create(params: &ToolParameters) -> Result<CreateInput> {
    let name = required_text(params, "name")?;
    let prompt = required_text(params, "prompt")?;
    let spec = optional_schedule_spec(params)?
        .ok_or_else(|| anyhow!("provide exactly one of cron_expr, at, or every_minutes"))?;
    let timezone = optional_text(params, "timezone");
    let notify = parse_notify(params)?;
    let notify_recipient = optional_text(params, "notify_recipient");
    let notify_group = params.get("notify_group").and_then(Value::as_bool);
    if params.contains_key("notify_recipient") && notify_recipient.is_none()
        || params.contains_key("notify_group") && notify_group.is_none()
    {
        bail!("通知接收人或会话类型无效");
    }
    Ok(CreateInput {
        name,
        prompt,
        spec,
        timezone,
        notify,
        notify_recipient,
        notify_group,
    })
}

pub(crate) fn parse_update(params: &ToolParameters) -> Result<UpdateInput> {
    for field in ["name", "prompt", "timezone", "cron_expr", "at"] {
        if params.contains_key(field) && optional_text(params, field).is_none() {
            bail!("invalid schedule field '{field}'");
        }
    }
    if params.get("every_minutes").is_some_and(Value::is_null) {
        bail!("every_minutes must be an integer")
    }
    let selector = parse_selector(params)?;
    let name = optional_text(params, "name");
    let prompt = optional_text(params, "prompt");
    let timezone = optional_text(params, "timezone");
    let spec = optional_schedule_spec(params)?;
    let notify = parse_notify(params)?;
    let notify_recipient = optional_text(params, "notify_recipient");
    let notify_group = params.get("notify_group").and_then(Value::as_bool);
    if params.contains_key("notify_recipient") && notify_recipient.is_none()
        || params.contains_key("notify_group") && notify_group.is_none()
    {
        bail!("通知接收人或会话类型无效");
    }
    if name.is_none()
        && prompt.is_none()
        && spec.is_none()
        && timezone.is_none()
        && notify.is_none()
    {
        bail!("schedule_update needs at least one field to change");
    }
    if notify.is_none()
        && (params.contains_key("notify_recipient") || params.contains_key("notify_group"))
    {
        bail!("修改接收人时请明确指定通知渠道")
    }
    Ok(UpdateInput {
        selector,
        name,
        prompt,
        spec,
        timezone,
        notify,
        notify_recipient,
        notify_group,
        expected: None,
    })
}

pub(crate) fn parse_pause(params: &ToolParameters) -> Result<PauseInput> {
    let selector = parse_selector(params)?;
    let paused = params
        .get("paused")
        .and_then(Value::as_bool)
        .ok_or_else(|| anyhow!("paused is required (true to pause, false to resume)"))?;
    Ok(PauseInput {
        selector,
        paused,
        expected: None,
    })
}

pub(crate) fn parse_selector_input(params: &ToolParameters) -> Result<SelectorInput> {
    Ok(SelectorInput {
        selector: parse_selector(params)?,
        expected: None,
    })
}

pub(crate) fn parse_selector(params: &ToolParameters) -> Result<TaskSelector> {
    if params.contains_key("id") {
        return Ok(TaskSelector::Id(required_text(params, "id")?));
    }
    if let Some(name) = optional_text(params, "task_name") {
        return Ok(TaskSelector::Name(name));
    }
    bail!("task id or task_name is required")
}

fn optional_schedule_spec(params: &ToolParameters) -> Result<Option<ScheduleSpec>> {
    let cron = optional_text(params, "cron_expr");
    let at = optional_text(params, "at");
    let every = params
        .get("every_minutes")
        .filter(|value| !value.is_null())
        .map(|value| {
            value
                .as_i64()
                .ok_or_else(|| anyhow!("every_minutes must be an integer"))
        })
        .transpose()?;
    let provided =
        usize::from(cron.is_some()) + usize::from(at.is_some()) + usize::from(every.is_some());
    if provided > 1 {
        bail!("cron_expr, at, and every_minutes are mutually exclusive");
    }
    if let Some(cron_expr) = cron {
        return Ok(Some(ScheduleSpec::Cron(cron_expr)));
    }
    if let Some(at) = at {
        return Ok(Some(ScheduleSpec::At(at)));
    }
    if let Some(every) = every {
        if every <= 0 {
            bail!("every_minutes must be positive");
        }
        let minutes = u64::try_from(every).map_err(|_| anyhow!("every_minutes is too large"))?;
        return Ok(Some(ScheduleSpec::EveryMinutes(minutes)));
    }
    Ok(None)
}

pub(crate) fn optional_text(params: &ToolParameters, key: &str) -> Option<String> {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

pub(crate) fn required_text(params: &ToolParameters, key: &str) -> Result<String> {
    optional_text(params, key).ok_or_else(|| anyhow!("{key} is required"))
}

pub(crate) fn parse_notify(params: &ToolParameters) -> Result<Option<SchedulerNotificationTarget>> {
    let Some(value) = params.get("notify") else {
        return Ok(None);
    };
    let value = value
        .as_str()
        .ok_or_else(|| anyhow!("notify requires a channel name"))?;
    let value = value.trim().to_ascii_lowercase();
    let target = match value.as_str() {
        "" | "default" => bail!("omit notify to keep a binding or request a choice"),
        "source" => SchedulerNotificationTarget::Source,
        "none" | "off" | "disabled" => {
            if params.contains_key("notify_recipient") || params.contains_key("notify_group") {
                bail!("不能同时解除绑定和指定接收会话")
            }
            SchedulerNotificationTarget::None
        }
        "weixin" | "wechat" => SchedulerNotificationTarget::Channel("weixin".into()),
        "wecom" | "wecom_bot" => SchedulerNotificationTarget::Channel("wecom".into()),
        "dingtalk" => SchedulerNotificationTarget::Channel("dingtalk".into()),
        "feishu" => SchedulerNotificationTarget::Channel("feishu".into()),
        "qq" | "qqbot" => SchedulerNotificationTarget::Channel("qq".into()),
        other => bail!("unknown notify channel '{other}'"),
    };
    Ok(Some(target))
}

/// Compatibility helper for tests: parse a contiguous schedule choice.
#[cfg(test)]
pub(crate) fn schedule_spec(
    params: &ToolParameters,
    current: Option<&echo_agent::scheduler::CronTask>,
) -> Result<Option<ScheduleSpec>> {
    let spec = optional_schedule_spec(params)?;
    if spec.is_none() && current.is_none() {
        bail!("provide exactly one of cron_expr, at, or every_minutes");
    }
    Ok(spec)
}

pub(crate) fn preview_error_text(error: PreviewError) -> String {
    match error {
        PreviewError::InvalidCron => "无效的 Cron 表达式".to_string(),
        PreviewError::InvalidTimezone => "无效的时区".to_string(),
        PreviewError::InvalidAt => "at 必须是有效的 ISO-8601 时间或 RFC3339".to_string(),
        PreviewError::UnsupportedInterval { minutes } => format!(
            "every_minutes={minutes} 不支持：必须整除 60 分钟或为 2/3/4/6/8/12/24 小时；其他间隔请用 cron_expr"
        ),
        PreviewError::NonexistentLocalTime => {
            "该本地时间在任务时区不存在（夏令时切换），请改用明确的 UTC 或固定偏移时间".to_string()
        }
        PreviewError::AmbiguousLocalTime => {
            "该本地时间在任务时区有歧义（夏令时重叠），请改用明确的 UTC 或固定偏移时间".to_string()
        }
        PreviewError::Expired => "该计划没有下一次执行时间".to_string(),
        PreviewError::OutOfRange => "时间超出支持范围".to_string(),
        _ => "无效的定时设置".to_string(),
    }
}

pub(crate) fn normalize_schedule(
    spec: &ScheduleSpec,
    timezone: &str,
    now: chrono::DateTime<Utc>,
) -> Result<echo_agent::scheduler::SchedulePreview> {
    let input = match spec {
        ScheduleSpec::Cron(value) => ScheduleInput::Cron(value.as_str()),
        ScheduleSpec::At(value) => ScheduleInput::At(value.as_str()),
        ScheduleSpec::EveryMinutes(minutes) => ScheduleInput::EveryMinutes(*minutes),
    };
    preview(input, timezone, now).map_err(|error| anyhow!("{}", preview_error_text(error)))
}

/// Compatibility helpers used by old tests; implemented with the framework
/// preview so the at/interval normalization has a single source of truth.
#[cfg(test)]
pub(crate) fn one_off_cron(at: &str, timezone: &str) -> Result<String> {
    preview(ScheduleInput::At(at), timezone, Utc::now())
        .map(|preview| preview.cron_expr)
        .map_err(|error| anyhow!("{}", preview_error_text(error)))
}

#[cfg(test)]
pub(crate) fn interval_cron(minutes: i64) -> Result<String> {
    if minutes <= 0 {
        bail!("every_minutes must be positive");
    }
    let minutes = u64::try_from(minutes).map_err(|_| anyhow!("every_minutes is too large"))?;
    preview(ScheduleInput::EveryMinutes(minutes), "UTC", Utc::now())
        .map(|preview| preview.cron_expr)
        .map_err(|error| anyhow!("{}", preview_error_text(error)))
}

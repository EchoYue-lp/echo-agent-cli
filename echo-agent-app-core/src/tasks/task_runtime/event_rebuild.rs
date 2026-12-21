//! 原Run当前状态的纯领域转换；持久化从SQL当前行恢复，不重放历史。
use super::types::*;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

const MAX_RECORDED_STEERS: usize = 8;

#[cfg(test)]
pub(crate) struct RunFoldFixture(RunStateSnapshot);

#[cfg(test)]
impl RunFoldFixture {
    pub(crate) fn run_state_with_sequence(mut self, sequence: u64) -> RunStateSnapshot {
        self.0.journal_sequence = sequence;
        self.0
    }
}

/// Mechanism-test oracle only. Production restores the original SQL current rows.
#[cfg(test)]
pub(crate) fn fold_fixture_for_test(
    events: &[RuntimeTaskEvent],
) -> Result<RunFoldFixture, RebuildError> {
    let mut fold = EventFoldState::default();
    let mut previous = 0;
    for event in events {
        if event.seq <= previous {
            return Err(RebuildError::InvalidExecution(
                "fixture events are not in original increasing order".into(),
            ));
        }
        previous = event.seq;
        fold.apply_committed_event(event.clone());
    }
    let sequence = u64::try_from(previous)
        .map_err(|error| RebuildError::InvalidExecution(error.to_string()))?;
    Ok(RunFoldFixture(fold.snapshot(sequence)?))
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum RebuildError {
    #[error("run creation is absent")]
    NoRunCreated,
    #[error("invalid current run: {0}")]
    InvalidExecution(String),
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct RunProgressIndex {
    last: Option<(i64, RuntimeEventKind)>,
    active_turn_start: i64,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EventFoldState {
    progress: RunProgressIndex,
    query_projection_schema: Option<u8>,
    run: Option<TaskRun>,
    invalid_execution: Option<String>,
    background_cells: std::collections::BTreeMap<String, BackgroundCellState>,
    continuation: Option<RunContinuationState>,
    recent_constraints: Vec<RecordedUserSteer>,
    accepted_user_inputs: std::collections::BTreeMap<String, RunInputAcceptance>,
    execution_profile: TaskRunExecutionProfile,
    project_binding: Option<ProjectExecutionBinding>,
    domain_binding: Option<crate::domain_plugin::DomainBinding>,
    started_turns: std::collections::BTreeSet<String>,
    accounted_usage: std::collections::BTreeSet<String>,
    accounted_compactions: std::collections::BTreeSet<String>,
    finished_turns: std::collections::BTreeSet<String>,
    active_tools: std::collections::BTreeMap<String, ActiveToolBoundary>,
    recovery_blockers: std::collections::BTreeMap<String, RecoveryBlocker>,
    physical_owner_intents: std::collections::BTreeMap<String, PhysicalOwnerIntent>,
    physical_owner_intent_error: Option<String>,
    seen_run_ids: std::collections::BTreeSet<String>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EventFoldResidual {
    pub(crate) progress: RunProgressIndex,
    pub(crate) query_projection_schema: Option<u8>,
    pub(crate) invalid_execution: Option<String>,
    pub(crate) background_cells: std::collections::BTreeMap<String, BackgroundCellState>,
    pub(crate) continuation: Option<RunContinuationState>,
    pub(crate) recent_constraints: Vec<RecordedUserSteer>,
    pub(crate) accepted_user_inputs: std::collections::BTreeMap<String, RunInputAcceptance>,
    pub(crate) execution_profile: TaskRunExecutionProfile,
    pub(crate) project_binding: Option<ProjectExecutionBinding>,
    pub(crate) domain_binding: Option<crate::domain_plugin::DomainBinding>,
    pub(crate) started_turns: std::collections::BTreeSet<String>,
    pub(crate) accounted_usage: std::collections::BTreeSet<String>,
    pub(crate) accounted_compactions: std::collections::BTreeSet<String>,
    pub(crate) finished_turns: std::collections::BTreeSet<String>,
    pub(crate) active_tools: std::collections::BTreeMap<String, ActiveToolBoundary>,
    pub(crate) recovery_blockers: std::collections::BTreeMap<String, RecoveryBlocker>,
    pub(crate) physical_owner_intents: std::collections::BTreeMap<String, PhysicalOwnerIntent>,
    pub(crate) physical_owner_intent_error: Option<String>,
    pub(crate) seen_run_ids: std::collections::BTreeSet<String>,
}

/// 这些键在恢复后仍用于判重。只借用原集合，不创建第二份可写索引。
pub(crate) struct EventFoldDedupRef<'a> {
    pub(crate) accepted_user_inputs: &'a std::collections::BTreeMap<String, RunInputAcceptance>,
    pub(crate) started_turns: &'a std::collections::BTreeSet<String>,
    pub(crate) accounted_usage: &'a std::collections::BTreeSet<String>,
    pub(crate) accounted_compactions: &'a std::collections::BTreeSet<String>,
    pub(crate) finished_turns: &'a std::collections::BTreeSet<String>,
    pub(crate) seen_run_ids: &'a std::collections::BTreeSet<String>,
}

/// 格式 11 的只写视图。保持与 EventFoldResidual 完全相同的字段、顺序和层级。
/// 读端仍用原类型严格解码，活跃状态和判重键来自同一次不可变借用。
#[derive(Serialize)]
#[serde(rename = "EventFoldResidual")]
pub(crate) struct EventFoldResidualRef<'a> {
    pub(crate) progress: &'a RunProgressIndex,
    pub(crate) query_projection_schema: &'a Option<u8>,
    pub(crate) invalid_execution: &'a Option<String>,
    pub(crate) background_cells: &'a std::collections::BTreeMap<String, BackgroundCellState>,
    pub(crate) continuation: &'a Option<RunContinuationState>,
    pub(crate) recent_constraints: &'a [RecordedUserSteer],
    pub(crate) accepted_user_inputs: &'a std::collections::BTreeMap<String, RunInputAcceptance>,
    pub(crate) execution_profile: &'a TaskRunExecutionProfile,
    pub(crate) project_binding: &'a Option<ProjectExecutionBinding>,
    pub(crate) domain_binding: &'a Option<crate::domain_plugin::DomainBinding>,
    pub(crate) started_turns: &'a std::collections::BTreeSet<String>,
    pub(crate) accounted_usage: &'a std::collections::BTreeSet<String>,
    pub(crate) accounted_compactions: &'a std::collections::BTreeSet<String>,
    pub(crate) finished_turns: &'a std::collections::BTreeSet<String>,
    pub(crate) active_tools: &'a std::collections::BTreeMap<String, ActiveToolBoundary>,
    pub(crate) recovery_blockers: &'a std::collections::BTreeMap<String, RecoveryBlocker>,
    pub(crate) physical_owner_intents: &'a std::collections::BTreeMap<String, PhysicalOwnerIntent>,
    pub(crate) physical_owner_intent_error: &'a Option<String>,
    pub(crate) seen_run_ids: &'a std::collections::BTreeSet<String>,
}

pub(crate) struct EventFoldAuthorityParts {
    pub(crate) run: Option<TaskRun>,
    pub(crate) residual: EventFoldResidual,
}
fn fold_run_input_snapshot(
    event: &RuntimeTaskEvent,
    run: Option<&TaskRun>,
    accepted: &mut std::collections::BTreeMap<String, super::types::RunInputAcceptance>,
) -> Result<(), String> {
    use super::types::RunInputRole;
    let role: RunInputRole = serde_json::from_value(
        event
            .payload
            .get("role")
            .cloned()
            .ok_or_else(|| "任务输入接受缺少明确用途".to_string())?,
    )
    .map_err(|_| "任务输入接受用途无法恢复".to_string())?;
    let snapshot: super::types::RunInputSnapshot = serde_json::from_value(
        event
            .payload
            .get("input_snapshot")
            .cloned()
            .ok_or_else(|| "任务输入接受缺少原源快照".to_string())?,
    )
    .map_err(|_| "任务输入源快照无法恢复".to_string())?;
    snapshot.validate()?;
    let turn_id = json_string(&event.payload, "turn_id").unwrap_or_default();
    if turn_id.trim().is_empty()
        || run.is_none_or(|run| {
            run.run_id != event.run_id
                || run.workspace_id != snapshot.identity.address.workspace_id
                || run.conversation_id != snapshot.identity.address.conversation_id
                || (role == RunInputRole::InitialGoal
                    && (run.goal != snapshot.payload.text || run.root_message_id != turn_id))
        })
    {
        return Err("任务输入源不属于原运行地址或原始Goal".to_string());
    }
    let key = snapshot
        .key()
        .map_err(|_| "任务输入身份无法恢复".to_string())?;
    if let Some(previous) = accepted.get(&key) {
        if previous.identity != snapshot.identity
            || previous.source != snapshot.source
            || previous.turn_id != turn_id
            || previous.role != role
        {
            return Err("同一任务输入修订发生身份或目标冲突".to_string());
        }
        return Ok(());
    }
    if accepted.values().any(|previous| {
        previous.identity.address == snapshot.identity.address
            && previous.identity.input_id == snapshot.identity.input_id
            && previous.identity.revision > snapshot.identity.revision
    }) {
        return Err("任务输入旧修订迟于已接受的新修订".to_string());
    }
    accepted.insert(
        key,
        super::types::RunInputAcceptance {
            role,
            run_id: event.run_id.clone(),
            turn_id,
            source: snapshot.source,
            identity: snapshot.identity,
            journal_sequence: event.seq,
            duplicate: false,
        },
    );
    Ok(())
}
impl EventFoldState {
    pub(crate) fn has_current_query_projection_schema(&self) -> bool {
        self.query_projection_schema == Some(6)
    }
    pub(crate) fn current_run(&self) -> Option<&TaskRun> {
        self.run.as_ref()
    }
    pub(crate) fn execution_profile(&self) -> TaskRunExecutionProfile {
        self.execution_profile
    }

    pub(crate) fn dedup_ref(&self) -> EventFoldDedupRef<'_> {
        EventFoldDedupRef {
            accepted_user_inputs: &self.accepted_user_inputs,
            started_turns: &self.started_turns,
            accounted_usage: &self.accounted_usage,
            accounted_compactions: &self.accounted_compactions,
            finished_turns: &self.finished_turns,
            seen_run_ids: &self.seen_run_ids,
        }
    }

    pub(crate) fn residual_ref(&self) -> EventFoldResidualRef<'_> {
        let facts = self.dedup_ref();
        EventFoldResidualRef {
            progress: &self.progress,
            query_projection_schema: &self.query_projection_schema,
            invalid_execution: &self.invalid_execution,
            background_cells: &self.background_cells,
            continuation: &self.continuation,
            recent_constraints: &self.recent_constraints,
            accepted_user_inputs: facts.accepted_user_inputs,
            execution_profile: &self.execution_profile,
            project_binding: &self.project_binding,
            domain_binding: &self.domain_binding,
            started_turns: facts.started_turns,
            accounted_usage: facts.accounted_usage,
            accounted_compactions: facts.accounted_compactions,
            finished_turns: facts.finished_turns,
            active_tools: &self.active_tools,
            recovery_blockers: &self.recovery_blockers,
            physical_owner_intents: &self.physical_owner_intents,
            physical_owner_intent_error: &self.physical_owner_intent_error,
            seen_run_ids: facts.seen_run_ids,
        }
    }

    #[cfg(test)]
    pub(crate) fn split_authority(self) -> EventFoldAuthorityParts {
        EventFoldAuthorityParts {
            run: self.run,
            residual: EventFoldResidual {
                progress: self.progress,
                query_projection_schema: self.query_projection_schema,
                invalid_execution: self.invalid_execution,
                background_cells: self.background_cells,
                continuation: self.continuation,
                recent_constraints: self.recent_constraints,
                accepted_user_inputs: self.accepted_user_inputs,
                execution_profile: self.execution_profile,
                project_binding: self.project_binding,
                domain_binding: self.domain_binding,
                started_turns: self.started_turns,
                accounted_usage: self.accounted_usage,
                accounted_compactions: self.accounted_compactions,
                finished_turns: self.finished_turns,
                active_tools: self.active_tools,
                recovery_blockers: self.recovery_blockers,
                physical_owner_intents: self.physical_owner_intents,
                physical_owner_intent_error: self.physical_owner_intent_error,
                seen_run_ids: self.seen_run_ids,
            },
        }
    }
    pub(crate) fn from_authority(parts: EventFoldAuthorityParts) -> Self {
        Self {
            run: parts.run,
            progress: parts.residual.progress,
            query_projection_schema: parts.residual.query_projection_schema,
            invalid_execution: parts.residual.invalid_execution,
            background_cells: parts.residual.background_cells,
            continuation: parts.residual.continuation,
            recent_constraints: parts.residual.recent_constraints,
            accepted_user_inputs: parts.residual.accepted_user_inputs,
            execution_profile: parts.residual.execution_profile,
            project_binding: parts.residual.project_binding,
            domain_binding: parts.residual.domain_binding,
            started_turns: parts.residual.started_turns,
            accounted_usage: parts.residual.accounted_usage,
            accounted_compactions: parts.residual.accounted_compactions,
            finished_turns: parts.residual.finished_turns,
            active_tools: parts.residual.active_tools,
            recovery_blockers: parts.residual.recovery_blockers,
            physical_owner_intents: parts.residual.physical_owner_intents,
            physical_owner_intent_error: parts.residual.physical_owner_intent_error,
            seen_run_ids: parts.residual.seen_run_ids,
        }
    }
    /// 只核对当前折叠结果。无需返回快照的调用者不必复制工具、输入和用量集合。
    pub(crate) fn validate_current(&self) -> Result<&TaskRun, RebuildError> {
        if !self.has_current_query_projection_schema() {
            return Err(RebuildError::InvalidExecution(
                "unsupported run current-state shape".into(),
            ));
        }
        if let Some(error) = &self.invalid_execution {
            return Err(RebuildError::InvalidExecution(error.clone()));
        }
        self.run.as_ref().ok_or(RebuildError::NoRunCreated)
    }

    pub(crate) fn snapshot(&self, journal_sequence: u64) -> Result<RunStateSnapshot, RebuildError> {
        let run = self.validate_current()?;
        let view = self.residual_ref();
        Ok(RunStateSnapshot {
            run: run.clone(),
            continuation: view.continuation.clone(),
            background_cells: view.background_cells.values().cloned().collect(),
            recent_constraints: view.recent_constraints.to_vec(),
            execution_profile: *view.execution_profile,
            project_binding: view.project_binding.clone(),
            domain_binding: view.domain_binding.clone(),
            journal_sequence,
            event_index: RunStateEventIndex {
                accepted_user_inputs: view.accepted_user_inputs.clone(),
                started_turns: view.started_turns.clone(),
                accounted_usage: view.accounted_usage.clone(),
                accounted_compactions: view.accounted_compactions.clone(),
                finished_turns: view.finished_turns.clone(),
                active_tools: view.active_tools.values().cloned().collect(),
                recovery_blockers: view.recovery_blockers.values().cloned().collect(),
                physical_owner_intents: view.physical_owner_intents.values().cloned().collect(),
                physical_owner_intent_error: view.physical_owner_intent_error.clone(),
            },
        })
    }
    pub(crate) fn current_progress(&self) -> (String, bool) {
        let fingerprint = self
            .progress
            .last
            .as_ref()
            .map(|(seq, kind)| format!("{}:{}", kind.as_str(), seq))
            .unwrap_or_else(|| "run:no-progress".into());
        (
            fingerprint,
            self.progress
                .last
                .as_ref()
                .is_some_and(|(seq, _)| *seq > self.progress.active_turn_start),
        )
    }
    pub(crate) fn apply_committed_event(&mut self, event: RuntimeTaskEvent) {
        self.apply_runtime_event(&event);
    }
    fn apply_runtime_event(&mut self, event: &RuntimeTaskEvent) {
        if self
            .run
            .as_ref()
            .is_some_and(|run| run.run_id != event.run_id)
        {
            self.invalid_execution = Some("runtime event belongs to another original run".into());
            return;
        }
        if event.event_type == RuntimeEventKind::RunCreated && self.run.is_some() {
            self.invalid_execution =
                Some("RunCreated cannot replace an existing current run".into());
            return;
        }
        if event.event_type == RuntimeEventKind::RunGoalUpdated {
            let valid = self.run.as_ref().is_some_and(|run| {
                let goal = event
                    .payload
                    .get("new_goal")
                    .and_then(serde_json::Value::as_str);
                let revision = event
                    .payload
                    .get("new_goal_revision")
                    .and_then(serde_json::Value::as_u64);
                let hash = event
                    .payload
                    .get("new_goal_sha256")
                    .and_then(serde_json::Value::as_str);
                run.status == TaskRunStatus::Paused
                    && revision == run.goal_revision.checked_add(1)
                    && goal.is_some_and(|goal| {
                        !goal.trim().is_empty() && hash == Some(task_goal_sha256(goal).as_str())
                    })
            });
            if !valid {
                self.invalid_execution =
                    Some("invalid Goal revision/content/status transition".into());
                return;
            }
        }
        if super::store::is_run_progress_event(event) {
            self.progress.last = Some((event.seq, event.event_type));
        }
        let Self {
            progress,
            query_projection_schema,
            run,
            invalid_execution,
            background_cells,
            continuation,
            recent_constraints,
            accepted_user_inputs,
            execution_profile,
            project_binding,
            domain_binding,
            started_turns,
            accounted_usage,
            accounted_compactions,
            finished_turns,
            active_tools,
            recovery_blockers,
            physical_owner_intents,
            physical_owner_intent_error,
            seen_run_ids,
        } = self;
        *query_projection_schema = Some(6);
        use RuntimeEventKind as K;
        for ev in std::slice::from_ref(event) {
            seen_run_ids.insert(ev.run_id.clone());
            match ev.event_type {
                K::RunCreated => {
                    let p = &ev.payload;
                    *domain_binding = match p.get("domain_binding").filter(|value| !value.is_null())
                    {
                        None => None,
                        Some(value) => match serde_json::from_value::<
                            crate::domain_plugin::DomainBinding,
                        >(value.clone())
                        {
                            Ok(binding) => match binding.validate() {
                                Ok(()) => Some(binding),
                                Err(error) => {
                                    *invalid_execution = Some(error);
                                    None
                                }
                            },
                            Err(_) => {
                                *invalid_execution =
                                    Some("RunCreated has an invalid domain binding".to_string());
                                None
                            }
                        },
                    };
                    let goal = p
                        .get("goal")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    *run = Some(TaskRun {
                        run_id: ev.run_id.clone(),
                        workspace_id: p
                            .get("workspace_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        conversation_id: p
                            .get("conversation_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        root_message_id: p
                            .get("root_message_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        domain_profile: p
                            .get("domain_profile")
                            .and_then(|v| v.as_str())
                            .and_then(DomainProfile::from_str)
                            .unwrap_or_default(),
                        domain_binding: domain_binding
                            .as_ref()
                            .map(crate::domain_plugin::DomainBinding::reference),
                        status: TaskRunStatus::Pending,
                        goal_revision: p
                            .get("goal_revision")
                            .and_then(serde_json::Value::as_u64)
                            .unwrap_or(1),
                        goal_sha256: p
                            .get("goal_sha256")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_string)
                            .unwrap_or_else(|| super::types::task_goal_sha256(&goal)),
                        goal,
                        route: p
                            .get("route")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        attended_mode: p
                            .get("attended_mode")
                            .and_then(|v| v.as_str())
                            .and_then(AttendedMode::from_str)
                            .unwrap_or_default(),
                        attachments: p
                            .get("attachments")
                            .and_then(|v| serde_json::from_value(v.clone()).ok())
                            .unwrap_or_default(),
                        created_at: parse_event_dt(p, "created_at", ev.timestamp),
                        updated_at: ev.timestamp,
                    });
                    *execution_profile = p
                        .get("execution_profile")
                        .cloned()
                        .and_then(|value| serde_json::from_value(value).ok())
                        .unwrap_or_default();
                    match p.get("project_binding").filter(|value| !value.is_null()) {
                        None => *project_binding = None,
                        Some(value) => match serde_json::from_value(value.clone()) {
                            Ok(binding) => *project_binding = Some(binding),
                            Err(error) => {
                                *invalid_execution =
                                    Some(format!("RunCreated project binding is invalid: {error}"));
                            }
                        },
                    }
                }
                K::RunGoalUpdated => {
                    if let Some(r) = run.as_mut()
                        && let (Some(new_goal), Some(new_revision), Some(new_sha256)) = (
                            json_string(&ev.payload, "new_goal"),
                            ev.payload
                                .get("new_goal_revision")
                                .and_then(serde_json::Value::as_u64),
                            json_string(&ev.payload, "new_goal_sha256"),
                        )
                    {
                        r.goal = new_goal;
                        r.goal_revision = new_revision;
                        r.goal_sha256 = new_sha256;
                        r.updated_at = parse_event_dt(&ev.payload, "updated_at", ev.timestamp);
                    }
                    let state = continuation.get_or_insert_with(RunContinuationState::default);
                    state.deferred = true;
                    state.deferred_reason =
                        json_string(&ev.payload, "continuation_deferred_reason");
                }
                K::RunInputAccepted => {
                    if let Err(error) =
                        fold_run_input_snapshot(ev, run.as_ref(), accepted_user_inputs)
                    {
                        *invalid_execution = Some(error);
                    }
                }
                K::RunSteerRecorded => {
                    if let Some(text) = json_string(&ev.payload, "text") {
                        recent_constraints.push(RecordedUserSteer {
                            turn_id: json_string(&ev.payload, "turn_id").unwrap_or_default(),
                            text,
                            recorded_at: ev.timestamp,
                        });
                        // Bounded fold: keep the most recent constraints only.
                        let excess = recent_constraints.len().saturating_sub(MAX_RECORDED_STEERS);
                        recent_constraints.drain(0..excess);
                    }
                }
                K::RunStatusChanged => {
                    let next = json_string(&ev.payload, "to")
                        .as_deref()
                        .and_then(TaskRunStatus::from_str);
                    let from = json_string(&ev.payload, "from")
                        .as_deref()
                        .and_then(TaskRunStatus::from_str);
                    let interrupted_transition_is_boot_recovery = next
                        != Some(TaskRunStatus::Interrupted)
                        || (matches!(
                            from,
                            Some(
                                TaskRunStatus::Pending
                                    | TaskRunStatus::Running
                                    | TaskRunStatus::Paused
                            )
                        ) && ev
                            .payload
                            .pointer("/recovery/kind")
                            .and_then(serde_json::Value::as_str)
                            == Some("boot_recovery"));
                    match (run.as_mut(), from, next) {
                        (Some(current), Some(from), Some(next))
                            if current.status == from
                                && (from == next || from.can_transition_to(next))
                                && interrupted_transition_is_boot_recovery =>
                        {
                            current.status = next;
                            current.updated_at = ev.timestamp;
                        }
                        _ => {
                            *invalid_execution =
                                Some("illegal or stale original Run status transition".into());
                            continue;
                        }
                    }
                    if ev
                        .payload
                        .pointer("/recovery/kind")
                        .and_then(serde_json::Value::as_str)
                        == Some("boot_recovery")
                    {
                        apply_boot_recovery(ev, background_cells, continuation, finished_turns);
                        if let Some(tools) = ev
                            .payload
                            .pointer("/recovery/tools")
                            .and_then(serde_json::Value::as_array)
                        {
                            for tool in tools {
                                let execution = json_string(tool, "execution_id");
                                let call = json_string(tool, "call_id").unwrap_or_default();
                                active_tools
                                    .remove(&tool_boundary_key(execution.as_deref(), &call));
                            }
                        }
                    }
                }
                K::RunAttachmentsUpdated => {
                    // Attachments bound to the run (so plan-level subagents see the
                    // same user uploads as the main agent). Decoded the same way as
                    // the RunCreated `attachments` field above.
                    if let Some(r) = run.as_mut() {
                        r.attachments = ev
                            .payload
                            .get("attachments")
                            .and_then(|v| serde_json::from_value(v.clone()).ok())
                            .unwrap_or_default();
                        r.updated_at = ev.timestamp;
                    }
                }
                K::BackgroundCellStarted => {
                    let Some(cell_id) = ev.payload.get("cell_id").and_then(|value| value.as_str())
                    else {
                        continue;
                    };
                    background_cells
                        .entry(cell_id.to_string())
                        .or_insert_with(|| BackgroundCellState {
                            cell_id: cell_id.to_string(),
                            name: json_string(&ev.payload, "name").unwrap_or_default(),
                            command_hash: json_string(&ev.payload, "command_hash")
                                .unwrap_or_default(),
                            turn_id: json_string(&ev.payload, "turn_id"),
                            execution_id: json_string(&ev.payload, "execution_id"),
                            call_id: json_string(&ev.payload, "call_id"),
                            phase: json_enum(&ev.payload, "phase")
                                .unwrap_or(BackgroundCellPhase::Running),
                            terminal_cause: None,
                            terminal_message: None,
                            exit_code: None,
                            artifact_status: json_enum(&ev.payload, "artifact_status")
                                .unwrap_or(BackgroundCellArtifactStatus::NotRequested),
                            artifact_message: None,
                            total_output_bytes: 0,
                            output_truncated: false,
                            output_excerpt: None,
                            artifact_path: None,
                            artifact_sha256: None,
                            started_at: ev.timestamp,
                            finished_at: None,
                        });
                }
                K::BackgroundCellFinished => {
                    let Some(cell_id) = ev.payload.get("cell_id").and_then(|value| value.as_str())
                    else {
                        continue;
                    };
                    let cell = background_cells
                        .entry(cell_id.to_string())
                        .or_insert_with(|| BackgroundCellState {
                            cell_id: cell_id.to_string(),
                            name: json_string(&ev.payload, "name").unwrap_or_default(),
                            command_hash: String::new(),
                            turn_id: None,
                            execution_id: None,
                            call_id: None,
                            phase: BackgroundCellPhase::Unknown,
                            terminal_cause: None,
                            terminal_message: None,
                            exit_code: None,
                            artifact_status: BackgroundCellArtifactStatus::NotRequested,
                            artifact_message: None,
                            total_output_bytes: 0,
                            output_truncated: false,
                            output_excerpt: None,
                            artifact_path: None,
                            artifact_sha256: None,
                            started_at: ev.timestamp,
                            finished_at: None,
                        });
                    cell.name = json_string(&ev.payload, "name").unwrap_or_default();
                    cell.call_id = json_string(&ev.payload, "call_id");
                    cell.phase =
                        json_enum(&ev.payload, "phase").unwrap_or(BackgroundCellPhase::Unknown);
                    cell.terminal_cause = json_enum(&ev.payload, "terminal_cause");
                    cell.terminal_message = json_string(&ev.payload, "terminal_message");
                    cell.exit_code = ev
                        .payload
                        .get("exit_code")
                        .and_then(serde_json::Value::as_i64)
                        .and_then(|value| i32::try_from(value).ok());
                    cell.total_output_bytes = ev
                        .payload
                        .get("total_output_bytes")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0);
                    cell.output_truncated = ev
                        .payload
                        .get("output_truncated")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false);
                    cell.output_excerpt = json_string(&ev.payload, "output_excerpt");
                    cell.artifact_status = json_enum(&ev.payload, "artifact_status")
                        .unwrap_or(BackgroundCellArtifactStatus::NotRequested);
                    cell.artifact_message = json_string(&ev.payload, "artifact_message");
                    cell.artifact_path = json_string(&ev.payload, "artifact_path");
                    cell.artifact_sha256 = json_string(&ev.payload, "artifact_sha256");
                    cell.finished_at = Some(ev.timestamp);
                }
                K::ToolStarted => {
                    let call_id = json_string(&ev.payload, "call_id").unwrap_or_default();
                    if call_id.is_empty() {
                        *invalid_execution = Some("tool start lost actual call identity".into());
                        continue;
                    }
                    let execution_id =
                        json_string(&ev.payload, "execution_id").or_else(|| ev.step_id.clone());
                    active_tools.insert(
                        tool_boundary_key(execution_id.as_deref(), &call_id),
                        ActiveToolBoundary {
                            execution_id,
                            call_id,
                            tool_name: json_string(&ev.payload, "tool_name").unwrap_or_default(),
                            replay_safe: ev
                                .payload
                                .get("replay_safe")
                                .and_then(serde_json::Value::as_bool)
                                .unwrap_or(false),
                        },
                    );
                }
                K::ToolCompleted | K::ToolFailed => {
                    let call_id = json_string(&ev.payload, "call_id").unwrap_or_default();
                    let execution_id =
                        json_string(&ev.payload, "execution_id").or_else(|| ev.step_id.clone());
                    active_tools.remove(&tool_boundary_key(execution_id.as_deref(), &call_id));
                }
                K::RecoveryBlocked => {
                    if let Some(value) = ev.payload.get("physical_owner_intent") {
                        match serde_json::from_value::<PhysicalOwnerIntent>(value.clone()) {
                            Ok(intent)
                                if intent.run_id == ev.run_id && !intent.owner_id.is_empty() =>
                            {
                                physical_owner_intents.insert(intent.owner_id.clone(), intent);
                            }
                            _ => {
                                *physical_owner_intent_error =
                                    Some("invalid physical owner intent".into())
                            }
                        }
                        continue;
                    }
                    let execution_id =
                        json_string(&ev.payload, "execution_id").or_else(|| ev.step_id.clone());
                    let call_id = json_string(&ev.payload, "call_id");
                    let key = tool_boundary_key(
                        execution_id.as_deref(),
                        call_id.as_deref().unwrap_or("recovery"),
                    );
                    recovery_blockers.insert(
                        key,
                        RecoveryBlocker {
                            run_id: ev.run_id.clone(),
                            execution_id,
                            call_id,
                            tool_name: json_string(&ev.payload, "tool_name"),
                            reason: json_string(&ev.payload, "reason")
                                .unwrap_or_else(|| "effect remains unknown".into()),
                        },
                    );
                }
                K::RecoveryResolved => {
                    if let Some(value) = ev.payload.get("physical_owner_intent") {
                        if let Ok(intent) =
                            serde_json::from_value::<PhysicalOwnerIntent>(value.clone())
                        {
                            if physical_owner_intents.get(&intent.owner_id) == Some(&intent) {
                                physical_owner_intents.remove(&intent.owner_id);
                            }
                        } else {
                            *physical_owner_intent_error =
                                Some("invalid physical owner acknowledgment".into());
                        }
                        continue;
                    }
                    let execution_id =
                        json_string(&ev.payload, "execution_id").or_else(|| ev.step_id.clone());
                    let call_id = json_string(&ev.payload, "call_id");
                    recovery_blockers.remove(&tool_boundary_key(
                        execution_id.as_deref(),
                        call_id.as_deref().unwrap_or("recovery"),
                    ));
                }
                K::RunContinuationConfigured => {
                    let state = continuation.get_or_insert_with(RunContinuationState::default);
                    state.enabled = ev
                        .payload
                        .get("enabled")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(state.enabled);
                    if ev.payload.get("token_budget").is_some() {
                        state.token_budget = ev
                            .payload
                            .get("token_budget")
                            .and_then(serde_json::Value::as_u64);
                    }
                    if ev.payload.get("time_budget_seconds").is_some() {
                        state.time_budget_seconds = ev
                            .payload
                            .get("time_budget_seconds")
                            .and_then(serde_json::Value::as_u64);
                    }
                    if let Some(reason) = json_string(&ev.payload, "pause_reason")
                        .as_deref()
                        .and_then(RunPauseReason::from_wire)
                    {
                        state.pause = Some(RunPause {
                            reason,
                            detail: json_string(&ev.payload, "pause_detail"),
                            changed_at: ev.timestamp,
                        });
                        if let Some(run) = run.as_mut() {
                            run.status = TaskRunStatus::Paused;
                            run.updated_at = ev.timestamp;
                        }
                    }
                }
                K::RunTurnStarted => {
                    let state = continuation.get_or_insert_with(RunContinuationState::default);
                    let ordinal = ev
                        .payload
                        .get("ordinal")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(state.next_turn_ordinal);
                    let turn_id = json_string(&ev.payload, "turn_id")
                        .unwrap_or_else(|| format!("{}:turn:{ordinal}", ev.run_id));
                    if !started_turns.insert(turn_id.clone()) {
                        continue;
                    }
                    progress.active_turn_start = ev.seq;
                    let origin = json_string(&ev.payload, "origin")
                        .as_deref()
                        .and_then(RunTurnOrigin::from_wire)
                        .unwrap_or(RunTurnOrigin::Continuation);
                    let transcript_visibility =
                        match json_string(&ev.payload, "transcript_visibility").as_deref() {
                            Some("visible") => TurnVisibility::Visible,
                            _ => TurnVisibility::Internal,
                        };
                    state.next_turn_ordinal = ordinal.saturating_add(1);
                    state.active_turn = Some(RunTurnSummary {
                        turn_id,
                        ordinal,
                        origin,
                        status: RunTurnStatus::Running,
                        transcript_visibility,
                        started_at: ev.timestamp,
                        ended_at: None,
                        input_tokens: 0,
                        output_tokens: 0,
                        elapsed_seconds: 0,
                        compaction_count: 0,
                        final_message_id: None,
                        error_fingerprint: None,
                    });
                    state.pause = None;
                }
                K::RunTurnUsageAccounted => {
                    let Some(event_id) = json_string(&ev.payload, "event_id") else {
                        continue;
                    };
                    if !accounted_usage.insert(event_id) {
                        continue;
                    }
                    let state = continuation.get_or_insert_with(RunContinuationState::default);
                    let input_tokens = ev
                        .payload
                        .get("input_tokens")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0);
                    let output_tokens = ev
                        .payload
                        .get("output_tokens")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0);
                    state.tokens_used = state
                        .tokens_used
                        .saturating_add(input_tokens.saturating_add(output_tokens));
                    let elapsed_seconds = ev
                        .payload
                        .get("elapsed_seconds")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0);
                    state.time_used_seconds =
                        state.time_used_seconds.saturating_add(elapsed_seconds);
                    let turn_id = json_string(&ev.payload, "turn_id");
                    if let Some(active) = state.active_turn.as_mut()
                        && turn_id.as_deref() == Some(active.turn_id.as_str())
                    {
                        active.input_tokens = active.input_tokens.saturating_add(input_tokens);
                        active.output_tokens = active.output_tokens.saturating_add(output_tokens);
                    }
                    if let Some(reason) = json_string(&ev.payload, "pause_reason")
                        .as_deref()
                        .and_then(RunPauseReason::from_wire)
                    {
                        state.pause = Some(RunPause {
                            reason,
                            detail: json_string(&ev.payload, "pause_detail"),
                            changed_at: ev.timestamp,
                        });
                        if let Some(run) = run.as_mut() {
                            run.status = TaskRunStatus::Paused;
                            run.updated_at = ev.timestamp;
                        }
                    }
                }
                K::RunTurnCompacted => {
                    let Some(event_id) = json_string(&ev.payload, "event_id") else {
                        continue;
                    };
                    if !accounted_compactions.insert(event_id) {
                        continue;
                    }
                    let state = continuation.get_or_insert_with(RunContinuationState::default);
                    state.compaction_count = state.compaction_count.saturating_add(1);
                    let turn_id = json_string(&ev.payload, "turn_id");
                    if let Some(active) = state.active_turn.as_mut()
                        && turn_id.as_deref() == Some(active.turn_id.as_str())
                    {
                        active.compaction_count = active.compaction_count.saturating_add(1);
                    }
                }
                K::RunTurnFinished => {
                    let Some(turn_id) = json_string(&ev.payload, "turn_id") else {
                        continue;
                    };
                    if finished_turns.contains(&turn_id) {
                        continue;
                    }
                    let state = continuation.get_or_insert_with(RunContinuationState::default);
                    let mut finished = match state.active_turn.as_ref() {
                        Some(active) if active.turn_id == turn_id => {
                            finished_turns.insert(turn_id);
                            state.active_turn.take()
                        }
                        _ => continue,
                    };
                    if let Some(summary) = finished.as_mut() {
                        summary.status = json_string(&ev.payload, "status")
                            .as_deref()
                            .and_then(RunTurnStatus::from_wire)
                            .unwrap_or(RunTurnStatus::Failed);
                        if summary.status == RunTurnStatus::Ended {
                            state.provider_retry = None;
                        }
                        summary.ended_at = Some(ev.timestamp);
                        summary.elapsed_seconds = ev
                            .payload
                            .get("elapsed_seconds")
                            .and_then(serde_json::Value::as_u64)
                            .unwrap_or(0);
                        summary.final_message_id = json_string(&ev.payload, "final_message_id");
                        summary.error_fingerprint = json_string(&ev.payload, "error_fingerprint");
                        state.time_used_seconds = state
                            .time_used_seconds
                            .saturating_add(summary.elapsed_seconds);
                        state.last_turn = Some(summary.clone());
                    }
                    match ev
                        .payload
                        .get("made_progress")
                        .and_then(serde_json::Value::as_bool)
                    {
                        Some(true) => state.blocker_audit = None,
                        Some(false) => {
                            let blocker_fingerprint =
                                json_string(&ev.payload, "blocker_fingerprint")
                                    .unwrap_or_else(|| "stalled:unknown".to_string());
                            state.blocker_audit = Some(match state.blocker_audit.take() {
                                Some(previous) if previous.fingerprint == blocker_fingerprint => {
                                    BlockerAudit {
                                        fingerprint: blocker_fingerprint,
                                        consecutive_turns: previous
                                            .consecutive_turns
                                            .saturating_add(1),
                                    }
                                }
                                _ => BlockerAudit {
                                    fingerprint: blocker_fingerprint,
                                    consecutive_turns: 1,
                                },
                            });
                        }
                        None => {
                            let Some(progress_fingerprint) =
                                json_string(&ev.payload, "progress_fingerprint")
                            else {
                                continue;
                            };
                            state.blocker_audit = Some(match state.blocker_audit.take() {
                                Some(previous) if previous.fingerprint == progress_fingerprint => {
                                    BlockerAudit {
                                        fingerprint: progress_fingerprint,
                                        consecutive_turns: previous
                                            .consecutive_turns
                                            .saturating_add(1),
                                    }
                                }
                                _ => BlockerAudit {
                                    fingerprint: progress_fingerprint,
                                    consecutive_turns: 1,
                                },
                            });
                        }
                    }
                }
                K::RunProviderRetryScheduled => {
                    let state = continuation.get_or_insert_with(RunContinuationState::default);
                    let attempt_count = ev
                        .payload
                        .get("attempt_count")
                        .and_then(serde_json::Value::as_u64)
                        .and_then(|value| u32::try_from(value).ok())
                        .unwrap_or(1);
                    state.provider_retry = Some(ProviderRetryState {
                        attempt_count,
                        next_retry_at: parse_event_dt(&ev.payload, "next_retry_at", ev.timestamp),
                        error_fingerprint: json_string(&ev.payload, "error_fingerprint")
                            .unwrap_or_else(|| "provider:unknown".to_string()),
                        first_failure_at: parse_event_dt(
                            &ev.payload,
                            "first_failure_at",
                            ev.timestamp,
                        ),
                        exhausted: ev
                            .payload
                            .get("exhausted")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false),
                    });
                    if let Some(reason) = json_string(&ev.payload, "pause_reason")
                        .as_deref()
                        .and_then(RunPauseReason::from_wire)
                    {
                        state.pause = Some(RunPause {
                            reason,
                            detail: json_string(&ev.payload, "pause_detail"),
                            changed_at: ev.timestamp,
                        });
                        if let Some(run) = run.as_mut() {
                            run.status = TaskRunStatus::Paused;
                            run.updated_at = ev.timestamp;
                        }
                    }
                }
                K::RunContinuationDeferred => {
                    let state = continuation.get_or_insert_with(RunContinuationState::default);
                    state.deferred = true;
                    state.deferred_reason = json_string(&ev.payload, "reason");
                }
                K::RunContinuationResumed => {
                    let state = continuation.get_or_insert_with(RunContinuationState::default);
                    state.deferred = false;
                    state.deferred_reason = None;
                    state.blocker_audit = None;
                    if ev
                        .payload
                        .get("reset_provider_retry")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false)
                    {
                        state.provider_retry = None;
                    }
                }
                K::RunPauseReasonChanged => {
                    let state = continuation.get_or_insert_with(RunContinuationState::default);
                    state.pause = json_string(&ev.payload, "reason")
                        .as_deref()
                        .and_then(RunPauseReason::from_wire)
                        .map(|reason| RunPause {
                            reason,
                            detail: json_string(&ev.payload, "detail"),
                            changed_at: ev.timestamp,
                        });
                }
                _ => {}
            }
        }
    }
}
fn apply_boot_recovery(
    event: &RuntimeTaskEvent,
    background_cells: &mut std::collections::BTreeMap<String, BackgroundCellState>,
    continuation: &mut Option<RunContinuationState>,
    finished_turns: &mut std::collections::BTreeSet<String>,
) {
    let Some(recovery) = event.payload.get("recovery") else {
        return;
    };
    let state = continuation.get_or_insert_with(RunContinuationState::default);
    let target = event
        .payload
        .get("to")
        .and_then(serde_json::Value::as_str)
        .and_then(TaskRunStatus::from_str)
        .unwrap_or(TaskRunStatus::Paused);
    if let Some(turn_id) = recovery
        .get("active_turn")
        .and_then(|value| value.get("turn_id"))
        .and_then(serde_json::Value::as_str)
        && finished_turns.insert(turn_id.to_string())
        && state.active_turn.as_ref().map(|turn| turn.turn_id.as_str()) == Some(turn_id)
        && let Some(mut turn) = state.active_turn.take()
    {
        turn.status = if target == TaskRunStatus::Cancelled {
            RunTurnStatus::Cancelled
        } else {
            RunTurnStatus::Failed
        };
        turn.ended_at = Some(event.timestamp);
        turn.elapsed_seconds = 0;
        turn.final_message_id = None;
        turn.error_fingerprint = Some("process_interrupted".to_string());
        state.last_turn = Some(turn);
    }
    if target == TaskRunStatus::Interrupted {
        state.pause = None;
        state.deferred = false;
        state.deferred_reason = None;
    } else if recovery
        .get("preserve_pause")
        .and_then(serde_json::Value::as_bool)
        != Some(true)
    {
        state.pause = (target == TaskRunStatus::Paused).then(|| RunPause {
            reason: RunPauseReason::BootRecovery,
            detail: recovery
                .get("pause")
                .and_then(|value| value.get("detail"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
            changed_at: event.timestamp,
        });
    }

    if let Some(cells) = recovery.get("cells").and_then(serde_json::Value::as_array) {
        for recovered in cells {
            let Some(cell_id) = recovered.get("cell_id").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let cell = background_cells
                .entry(cell_id.to_string())
                .or_insert_with(|| BackgroundCellState {
                    cell_id: cell_id.to_string(),
                    name: json_string(recovered, "name").unwrap_or_default(),
                    command_hash: String::new(),
                    turn_id: None,
                    execution_id: None,
                    call_id: json_string(recovered, "call_id"),
                    phase: BackgroundCellPhase::Unknown,
                    terminal_cause: None,
                    terminal_message: None,
                    exit_code: None,
                    artifact_status: BackgroundCellArtifactStatus::NotRequested,
                    artifact_message: None,
                    total_output_bytes: 0,
                    output_truncated: false,
                    output_excerpt: None,
                    artifact_path: None,
                    artifact_sha256: None,
                    started_at: event.timestamp,
                    finished_at: None,
                });
            cell.phase = BackgroundCellPhase::Failed;
            cell.terminal_cause = Some(BackgroundCellTerminalCause::Interrupted);
            cell.terminal_message =
                Some("command cell was interrupted by process restart".to_string());
            cell.exit_code = None;
            cell.total_output_bytes = recovered
                .get("total_output_bytes")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(cell.total_output_bytes);
            cell.output_truncated = recovered
                .get("output_truncated")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(cell.output_truncated);
            cell.output_excerpt = json_string(recovered, "output_excerpt");
            cell.artifact_path = json_string(recovered, "artifact_path");
            cell.artifact_sha256 = json_string(recovered, "artifact_sha256");
            cell.finished_at = Some(event.timestamp);
        }
    }
}
fn tool_boundary_key(execution: Option<&str>, call: &str) -> String {
    format!("{}\0{call}", execution.unwrap_or(""))
}
fn json_string(payload: &serde_json::Value, key: &str) -> Option<String> {
    payload
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

fn json_enum<T: serde::de::DeserializeOwned>(payload: &serde_json::Value, key: &str) -> Option<T> {
    payload
        .get(key)
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok())
}
fn parse_event_dt(
    payload: &serde_json::Value,
    key: &str,
    fallback: DateTime<Utc>,
) -> DateTime<Utc> {
    payload
        .get(key)
        .and_then(|v| v.as_str())
        .and_then(parse_rfc3339)
        .unwrap_or(fallback)
}

fn parse_rfc3339(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

#[cfg(test)]
mod residual_tests {
    use super::*;
    use RuntimeEventKind as Kind;
    use serde_json::json;

    fn event(seq: i64, event_type: Kind, payload: serde_json::Value) -> RuntimeTaskEvent {
        RuntimeTaskEvent {
            seq,
            run_id: "residual-run".into(),
            step_id: None,
            event_type,
            payload,
            timestamp: DateTime::<Utc>::UNIX_EPOCH,
        }
    }

    fn running_fold() -> EventFoldState {
        let mut fold = EventFoldState::default();
        fold.apply_committed_event(event(1, Kind::RunCreated, json!({
            "workspace_id":"ws", "conversation_id":"conversation", "root_message_id":"turn",
            "goal":"原始目标 🌱", "domain_profile":"general", "attended_mode":"attended", "route":"chat"
        })));
        fold.apply_committed_event(event(
            2,
            Kind::RunStatusChanged,
            json!({"from":"pending","to":"running"}),
        ));
        fold.apply_committed_event(event(
            3,
            Kind::RunContinuationConfigured,
            json!({"enabled":true,"token_budget":u64::MAX}),
        ));
        fold.apply_committed_event(event(
            4,
            Kind::RunTurnStarted,
            json!({"turn_id":"turn","origin":"user","ordinal":1}),
        ));
        fold
    }

    // 旧类型独立生成对照字节，同时验证新写旧读、旧读再写，不能只比较字段数。
    fn round_trip(fold: &EventFoldState) -> anyhow::Result<EventFoldState> {
        let old = fold.clone().split_authority();
        let borrowed = fold.residual_ref();
        let bytes = serde_json::to_vec(&borrowed)?;
        assert_eq!(bytes, serde_json::to_vec(&old.residual)?);
        assert_eq!(
            echo_agent::utils::canonical_json::canonical_json_bytes(&borrowed)?,
            echo_agent::utils::canonical_json::canonical_json_bytes(&old.residual)?
        );
        let restored = EventFoldState::from_authority(EventFoldAuthorityParts {
            run: old.run,
            residual: serde_json::from_slice(&bytes)?,
        });
        assert_eq!(serde_json::to_vec(&restored)?, serde_json::to_vec(fold)?);
        assert_eq!(serde_json::to_vec(&restored.residual_ref())?, bytes);
        Ok(restored)
    }

    #[test]
    fn residual_borrow_preserves_all_fields_and_active_state_bytes() -> anyhow::Result<()> {
        round_trip(&EventFoldState::default())?;
        let mut fold = running_fold();
        fold.apply_committed_event(event(
            5,
            Kind::RunSteerRecorded,
            json!({"turn_id":"turn","text":"保留原文\n🌱"}),
        ));
        fold.apply_committed_event(event(
            6,
            Kind::BackgroundCellStarted,
            json!({"cell_id":"cell","name":"one","command_hash":"hash"}),
        ));
        fold.apply_committed_event(event(
            7,
            Kind::ToolStarted,
            json!({"execution_id":"exec","call_id":"call","tool_name":"write"}),
        ));
        fold.apply_committed_event(event(
            8,
            Kind::RecoveryBlocked,
            json!({"execution_id":"exec","call_id":"call","reason":"unknown"}),
        ));
        fold.apply_committed_event(event(
            9,
            Kind::RecoveryResolved,
            json!({"physical_owner_intent":null}),
        ));
        let view = fold.residual_ref();
        assert_eq!(
            serde_json::to_value(&view)?.as_object().map(|o| o.len()),
            Some(19)
        );
        assert_eq!(view.active_tools.len(), 1);
        assert_eq!(view.background_cells.len(), 1);
        assert_eq!(view.recovery_blockers.len(), 1);
        assert_eq!(view.recent_constraints.len(), 1);
        assert!(view.physical_owner_intent_error.is_some());
        assert!(std::ptr::eq(
            view.accepted_user_inputs,
            &fold.accepted_user_inputs
        ));
        assert!(std::ptr::eq(
            view.physical_owner_intents,
            &fold.physical_owner_intents
        ));
        assert!(std::ptr::eq(view.project_binding, &fold.project_binding));
        assert!(std::ptr::eq(view.domain_binding, &fold.domain_binding));
        let restored = round_trip(&fold)?;
        assert_eq!(
            serde_json::to_vec(&restored.snapshot(9)?)?,
            serde_json::to_vec(&fold.snapshot(9)?)?
        );
        let mut unknown = serde_json::to_value(&view)?;
        unknown["extra"] = json!(true);
        assert!(serde_json::from_value::<EventFoldResidual>(unknown).is_err());
        let mut missing = serde_json::to_value(&view)?;
        missing
            .as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("missing object"))?
            .remove("accounted_usage");
        assert!(serde_json::from_value::<EventFoldResidual>(missing).is_err());
        Ok(())
    }

    #[test]
    fn restored_residual_preserves_early_usage_compaction_and_boot_finish() -> anyhow::Result<()> {
        let mut fold = running_fold();
        let usage = |seq, i| {
            event(
                seq,
                Kind::RunTurnUsageAccounted,
                json!({
                    "event_id":format!("usage-{i}"),"turn_id":"turn",
                    "input_tokens":2,"output_tokens":3,"elapsed_seconds":1
                }),
            )
        };
        for i in 0..1000_i64 {
            fold.apply_committed_event(usage(5 + i, i));
        }
        let compact = |seq| {
            event(
                seq,
                Kind::RunTurnCompacted,
                json!({"turn_id":"turn","event_id":"usage-0"}),
            )
        };
        fold.apply_committed_event(compact(1005));
        let mut restored = round_trip(&fold)?;
        restored.apply_committed_event(usage(1006, 0));
        restored.apply_committed_event(compact(1007));
        let facts = restored.dedup_ref();
        assert_eq!(facts.accounted_usage.len(), 1000);
        assert!(facts.accounted_usage.contains("usage-0"));
        assert_eq!(facts.accounted_compactions.len(), 1);
        assert!(facts.started_turns.contains("turn"));
        assert!(facts.seen_run_ids.contains("residual-run"));
        assert!(facts.finished_turns.is_empty());
        let snapshot = restored.snapshot(1007)?;
        let totals = snapshot
            .continuation
            .ok_or_else(|| anyhow::anyhow!("missing continuation"))?;
        assert_eq!(
            (
                totals.tokens_used,
                totals.time_used_seconds,
                totals.compaction_count
            ),
            (5000, 1000, 1)
        );
        let active = totals
            .active_turn
            .ok_or_else(|| anyhow::anyhow!("missing original turn"))?;
        assert_eq!(
            (
                active.input_tokens,
                active.output_tokens,
                active.compaction_count
            ),
            (2000, 3000, 1)
        );
        restored.apply_committed_event(event(1008, Kind::RunStatusChanged, json!({
            "from":"running","to":"interrupted","recovery":{"kind":"boot_recovery","active_turn":{"turn_id":"turn"}}
        })));
        let mut recovered = round_trip(&restored)?;
        assert!(recovered.dedup_ref().finished_turns.contains("turn"));
        assert_eq!(
            recovered.validate_current()?.status,
            TaskRunStatus::Interrupted
        );
        recovered.apply_committed_event(event(
            1009,
            Kind::RunTurnFinished,
            json!({"turn_id":"turn","status":"ended","elapsed_seconds":100}),
        ));
        let after = recovered
            .snapshot(1009)?
            .continuation
            .ok_or_else(|| anyhow::anyhow!("missing recovered continuation"))?;
        assert!(after.active_turn.is_none());
        assert_eq!(after.time_used_seconds, 1000);
        assert_eq!(
            after.last_turn.map(|turn| turn.status),
            Some(RunTurnStatus::Failed)
        );
        Ok(())
    }

    #[test]
    fn validate_current_preserves_snapshot_error_precedence() -> anyhow::Result<()> {
        let check = |fold: &EventFoldState, expected: RebuildError| {
            assert_eq!(
                fold.validate_current().err().map(|e| e.to_string()),
                Some(expected.to_string())
            );
            assert_eq!(
                fold.snapshot(1).err().map(|e| e.to_string()),
                Some(expected.to_string())
            );
        };
        let mut empty = EventFoldState {
            invalid_execution: Some("invalid fold".into()),
            ..Default::default()
        };
        check(
            &empty,
            RebuildError::InvalidExecution("unsupported run current-state shape".into()),
        );
        empty.query_projection_schema = Some(6);
        check(
            &empty,
            RebuildError::InvalidExecution("invalid fold".into()),
        );
        empty.invalid_execution = None;
        check(&empty, RebuildError::NoRunCreated);
        let mut wrong = running_fold();
        let mut foreign = event(5, Kind::RunTurnCompacted, json!({"event_id":"foreign"}));
        foreign.run_id = "foreign".into();
        wrong.apply_committed_event(foreign);
        let restored = round_trip(&wrong)?;
        check(
            &restored,
            RebuildError::InvalidExecution("runtime event belongs to another original run".into()),
        );
        Ok(())
    }
}

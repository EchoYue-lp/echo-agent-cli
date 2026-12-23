/// 原 ChatEventLog 的只读派生累计；没有独立写入口、消息或执行状态权威。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct UsageTotals {
    pub attempts: u64,
    pub steps: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub cache_write_tokens: u64,
    pub missing_usage: u64,
    pub unidentified_steps: u64,
    pub conflicts: u64,
    pub pending_calls: u64,
    pub timed_output_tokens: u64,
    pub output_duration_ms: u64,
    pub latest_speed: Option<f64>,
    pub latest_input_tokens: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ConversationUsageProjection {
    first_observed_sequence: u64,
    through_sequence: u64,
    turns: u64,
    turns_known: bool,
    main: UsageTotals,
    subagent: UsageTotals,
    models: BTreeMap<String, UsageTotals>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationUsageSnapshot {
    pub workspace_id: String,
    pub conversation_id: String,
    pub journal_identity: Option<JournalIdentity>,
    pub through_sequence: u64,
    pub latest_sequence: u64,
    pub first_observed_sequence: Option<u64>,
    /// 仅说明原日志覆盖；provider 漏报与调用身份缺失另列，不能合并成零消耗。
    pub prefix_complete: bool,
    pub turns: u64,
    pub turns_known: bool,
    pub main: UsageTotals,
    pub subagent: UsageTotals,
    pub models: BTreeMap<String, UsageTotals>,
    pub auxiliary_coverage: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ObservedUsage {
    model: String,
    prompt_tokens: u64,
    completion_tokens: u64,
    cached_prompt_tokens: u64,
    cache_creation_prompt_tokens: u64,
    usage_reported: bool,
    #[serde(default)]
    observation: Option<echo_agent::agent::ModelCallObservation>,
}

#[derive(Deserialize)]
struct UsageSourceCoordinates {
    workspace_id: String,
    conversation_id: Option<String>,
    root_turn_id: Option<String>,
    turn_id: String,
    execution_id: Option<String>,
    event_id: String,
}

struct UsageFact {
    usage: ObservedUsage,
    main: bool,
    attempt_key: String,
    call_key: Option<String>,
    turn_key: String,
}

fn usage_fact(event: &ChatEventEnvelope) -> Result<Option<UsageFact>, ChatEventLogError> {
    use crate::tasks::task_runtime::RuntimeEventKind;
    use crate::tasks::task_runtime::executor::ExecEventScope;
    use echo_agent::agent::AgentEvent;
    let (usage, main, original_id, execution, root, turn) = match &event.payload {
        ChatDriverEvent::Agent(agent) => match &agent.payload {
            AgentEvent::LlmUsage {
                model,
                prompt_tokens,
                completion_tokens,
                cached_prompt_tokens,
                cache_creation_prompt_tokens,
                usage_reported,
                observation,
                ..
            } => (
                ObservedUsage {
                    model: model.clone(),
                    prompt_tokens: u64::try_from(*prompt_tokens).unwrap_or(u64::MAX),
                    completion_tokens: u64::try_from(*completion_tokens).unwrap_or(u64::MAX),
                    cached_prompt_tokens: u64::try_from(*cached_prompt_tokens).unwrap_or(u64::MAX),
                    cache_creation_prompt_tokens: u64::try_from(*cache_creation_prompt_tokens)
                        .unwrap_or(u64::MAX),
                    usage_reported: *usage_reported,
                    observation: observation.clone(),
                },
                event.turn_id == event.root_turn_id && event.message_id == event.root_turn_id,
                agent.event_id.to_string(),
                agent.execution_id.as_ref().map(ToString::to_string),
                event.root_turn_id.clone(),
                event.turn_id.clone(),
            ),
            _ => return Ok(None),
        },
        ChatDriverEvent::Execution(exec) if exec.event == RuntimeEventKind::Usage => {
            // 不把 TaskRun 的累计快照加回单次请求；只消费原 sink 的 usage_event_id。
            let Some(id) = exec
                .payload
                .get("usage_event_id")
                .and_then(serde_json::Value::as_str)
            else {
                return Ok(None);
            };
            let usage = serde_json::from_value::<ObservedUsage>(exec.payload.clone())
                .unwrap_or_else(|_| ObservedUsage {
                    model: "unknown".into(),
                    prompt_tokens: 0,
                    completion_tokens: 0,
                    cached_prompt_tokens: 0,
                    cache_creation_prompt_tokens: 0,
                    usage_reported: false,
                    observation: None,
                });
            let source = exec
                .payload
                .get("usage_source")
                .and_then(|raw| serde_json::from_value::<UsageSourceCoordinates>(raw.clone()).ok())
                .filter(|source| {
                    source.workspace_id == event.workspace_id
                        && source.conversation_id == event.conversation_id
                        && source.event_id == id
                        && !source.turn_id.trim().is_empty()
                        && source
                            .root_turn_id
                            .as_ref()
                            .is_none_or(|root| !root.trim().is_empty())
                });
            // 只转交原native坐标。Run ID不代表execution，旧投影缺字段就保持未知。
            let execution = source
                .as_ref()
                .and_then(|source| source.execution_id.clone())
                .filter(|id| !id.trim().is_empty())
                .or_else(|| exec.execution_id.clone());
            let root = source
                .as_ref()
                .and_then(|source| source.root_turn_id.clone())
                .unwrap_or_else(|| event.root_turn_id.clone());
            let turn = source
                .as_ref()
                .map(|source| source.turn_id.clone())
                .unwrap_or_else(|| event.turn_id.clone());
            (
                usage,
                exec.scope == ExecEventScope::Run,
                id.to_string(),
                execution,
                root,
                turn,
            )
        }
        _ => return Ok(None),
    };
    let turn_key = native_publication_key(
        "usage-turn",
        &(&event.workspace_id, &event.conversation_id, &root, &turn),
    )?;
    let identified_execution = execution.as_ref().is_some_and(|id| !id.trim().is_empty());
    let scope = (
        &event.workspace_id,
        &event.conversation_id,
        &root,
        &turn,
        execution,
    );
    let associated = usage
        .observation
        .as_ref()
        .filter(|value| !value.call_id.trim().is_empty() && !value.attempt_id.trim().is_empty());
    let attempt_key = if let Some(observation) = associated {
        native_publication_key(
            "usage-attempt",
            &(&scope, &observation.call_id, &observation.attempt_id),
        )?
    } else {
        native_publication_key("usage-attempt", &(&scope, original_id))?
    };
    let call_key = associated
        .filter(|_| identified_execution)
        .map(|observation| native_publication_key("usage-call", &(&scope, &observation.call_id)))
        .transpose()?;
    Ok(Some(UsageFact {
        usage,
        main,
        attempt_key,
        call_key,
        turn_key,
    }))
}

fn usage_turn_key(event: &ChatEventEnvelope) -> Result<Option<String>, ChatEventLogError> {
    let admitted = match &event.payload {
        ChatDriverEvent::TurnConfiguration { .. } => true,
        ChatDriverEvent::Agent(agent) => {
            matches!(&agent.payload,
            echo_agent::agent::AgentEvent::ExecutionStatus(status)
            if !status.adapter_generated && status.status == echo_agent::agent::ExecutionStatusKind::Started
                && agent.execution_id.as_ref().is_some_and(|id|id.as_str()==status.execution_id))
                && event.turn_id == event.root_turn_id
                && event.message_id == event.root_turn_id
        }
        _ => false,
    };
    if !admitted {
        return Ok(None);
    }
    usage_turn_scope_key(event).map(Some)
}

fn usage_turn_scope_key(event: &ChatEventEnvelope) -> Result<String, ChatEventLogError> {
    native_publication_key(
        "usage-turn",
        &(
            &event.workspace_id,
            &event.conversation_id,
            &event.root_turn_id,
            &event.turn_id,
        ),
    )
}

fn usage_started_key(
    event: &ChatEventEnvelope,
) -> Result<Option<(String, String)>, ChatEventLogError> {
    let ChatDriverEvent::Agent(agent) = &event.payload else {
        return Ok(None);
    };
    let echo_agent::agent::AgentEvent::ExecutionStatus(status) = &agent.payload else {
        return Ok(None);
    };
    if status.adapter_generated
        || status.status != echo_agent::agent::ExecutionStatusKind::Waiting
        || !agent
            .execution_id
            .as_ref()
            .is_some_and(|id| id.as_str() == status.execution_id)
        || event.turn_id != event.root_turn_id
        || event.message_id != event.root_turn_id
    {
        return Ok(None);
    }
    let Some(call) = status
        .request_id
        .as_ref()
        .filter(|value| !value.trim().is_empty())
    else {
        return Ok(None);
    };
    let scope = (
        &event.workspace_id,
        &event.conversation_id,
        &event.root_turn_id,
        &event.turn_id,
        agent.execution_id.as_ref().map(ToString::to_string),
    );
    Ok(Some((
        native_publication_key("usage-start", &(&scope, call))?,
        native_publication_key("usage-call", &(&scope, call))?,
    )))
}

fn usage_anchor_keys(event: &ChatEventEnvelope) -> Result<Vec<String>, ChatEventLogError> {
    let mut keys = Vec::new();
    if let Some((key, _)) = usage_started_key(event)? {
        keys.push(key);
    }
    if let Some(key) = usage_turn_key(event)? {
        keys.push(key);
    }
    if let Some(fact) = usage_fact(event)? {
        keys.push(fact.attempt_key);
        if let Some(key) = fact.call_key {
            keys.push(key);
        }
    }
    Ok(keys)
}

fn usage_anchor_seen(
    authority: &dyn NativeProjectionAuthority,
    key: &str,
    through: u64,
) -> Result<Option<ChatEventEnvelope>, ChatEventLogError> {
    let loaded = authority.load_anchor(key)?;
    if let Some(frame) = loaded {
        validate_native_anchor(authority, key, &frame)?;
        return Ok(frame
            .state
            .records
            .into_iter()
            .find(|event| event.sequence <= through));
    }
    Ok(None)
}

impl UsageTotals {
    fn record(&mut self, usage: &ObservedUsage, new_call: bool, identified: bool) {
        self.attempts = self.attempts.saturating_add(1);
        if new_call {
            self.steps = self.steps.saturating_add(1);
        }
        if !identified {
            self.unidentified_steps = self.unidentified_steps.saturating_add(1);
        }
        if !usage.usage_reported {
            self.missing_usage = self.missing_usage.saturating_add(1);
            return;
        }
        self.input_tokens = self.input_tokens.saturating_add(usage.prompt_tokens);
        self.output_tokens = self.output_tokens.saturating_add(usage.completion_tokens);
        self.cached_tokens = self
            .cached_tokens
            .saturating_add(usage.cached_prompt_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(usage.cache_creation_prompt_tokens);
        self.latest_input_tokens = Some(usage.prompt_tokens);
        if usage.cached_prompt_tokens > usage.prompt_tokens {
            self.conflicts = self.conflicts.saturating_add(1);
        }
        if let Some(observation) = &usage.observation
            && let Some(speed) =
                observation.observed_output_tokens_per_second(usage.completion_tokens)
        {
            self.latest_speed = Some(speed);
            if let Some(duration) = observation
                .last_output_ms
                .zip(observation.first_output_ms)
                .and_then(|(last, first)| last.checked_sub(first))
            {
                self.timed_output_tokens = self
                    .timed_output_tokens
                    .saturating_add(usage.completion_tokens);
                self.output_duration_ms = self.output_duration_ms.saturating_add(duration);
            }
        }
    }
}

fn fold_usage_event(
    authority: &dyn NativeProjectionAuthority,
    state: &mut ConversationUsageProjection,
    event: &ChatEventEnvelope,
) -> Result<(), ChatEventLogError> {
    let context_invalidated = match &event.payload {
        ChatDriverEvent::ContextCompressed { .. } => true,
        ChatDriverEvent::Agent(agent) => {
            matches!(
                agent.payload,
                echo_agent::agent::AgentEvent::ContextCompressed { .. }
            ) && event.turn_id == event.root_turn_id
                && event.message_id == event.root_turn_id
        }
        _ => false,
    };
    // 压缩令“最近已发送 prompt”不再代表当前上下文；已发生费用继续累计。
    // Option 保留未知和实际报告 0 的区别，冷开不能再次展示压缩前的占用。
    if context_invalidated {
        state.main.latest_input_tokens = None;
    }
    if let Some((start_key, call_key)) = usage_started_key(event)?
        && usage_anchor_seen(authority, &start_key, state.through_sequence)?.is_none()
        && usage_anchor_seen(authority, &call_key, state.through_sequence)?.is_none()
    {
        state.main.steps = state.main.steps.saturating_add(1);
        state.main.pending_calls = state.main.pending_calls.saturating_add(1);
    }
    if let Some(key) = usage_turn_key(event)?
        && usage_anchor_seen(authority, &key, state.through_sequence)?.is_none()
    {
        state.turns = state.turns.saturating_add(1);
    }
    if let Some(fact) = usage_fact(event)? {
        if fact.main
            && usage_anchor_seen(authority, &fact.turn_key, state.through_sequence)?.is_none()
        {
            state.turns_known = false;
        }
        let previous = usage_anchor_seen(authority, &fact.attempt_key, state.through_sequence)?;
        if let Some(previous) = previous {
            if let Some(previous) = usage_fact(&previous)?
                && serde_json::to_value(&previous.usage).ok()
                    != serde_json::to_value(&fact.usage).ok()
            {
                let totals = if fact.main {
                    &mut state.main
                } else {
                    &mut state.subagent
                };
                totals.conflicts = totals.conflicts.saturating_add(1);
            }
        } else {
            let first_usage_for_call = match &fact.call_key {
                Some(key) => usage_anchor_seen(authority, key, state.through_sequence)?.is_none(),
                None => false,
            };
            let started = if let Some(observation) = &fact.usage.observation {
                let start_key = fact
                    .call_key
                    .as_ref()
                    .map(|key| key.replacen("usage-call-", "usage-start-", 1));
                match start_key {
                    Some(key) if !observation.call_id.is_empty() => {
                        usage_anchor_seen(authority, &key, state.through_sequence)?.is_some()
                    }
                    _ => false,
                }
            } else {
                false
            };
            let new_call = first_usage_for_call && !started;
            let totals = if fact.main {
                &mut state.main
            } else {
                &mut state.subagent
            };
            if started && first_usage_for_call {
                totals.pending_calls = totals.pending_calls.saturating_sub(1);
            }
            totals.record(&fact.usage, new_call, fact.call_key.is_some());
            if fact.main {
                state
                    .models
                    .entry(fact.usage.model.clone())
                    .or_default()
                    .record(&fact.usage, first_usage_for_call, fact.call_key.is_some());
            }
        }
    }
    // 事实锚先落盘，后提交累计覆盖。若进程中断，锚 sequence > 已提交 through，
    // 恢复会重新累计那次原事件；不能把“文件已存在”误当“已计费”。
    for key in usage_anchor_keys(event)? {
        preserve_native_publication_key(authority, event, &key, state.through_sequence)?;
    }
    state.through_sequence = event.sequence;
    Ok(())
}

/// Kind of one `chat_usage` row.
///
/// A current row set cannot express "a call started but has no report yet" or
/// "the last prompt size was invalidated by compression" through token facts
/// alone, so those two states are stored as their own rows and folded back by
/// `conversation_usage` in commit order - never by replaying the change log.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum UsageFactKind {
    /// A provider call report (the original uploaded usage).
    #[default]
    Call,
    /// A main-turn provider call has started (`Waiting` execution status).
    CallStarted,
    /// The main context was compressed: the last prompt size is no longer current.
    ContextInvalidated,
    /// One conversation turn was admitted (the old `usage-turn` anchor).
    TurnAdmitted,
}

/// One stored usage fact: the original observation plus whether it belongs to
/// the main turn or to a subagent execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedUsageFact {
    usage: ObservedUsage,
    main: bool,
    #[serde(default)]
    kind: UsageFactKind,
}

/// Stable row key of the "main call started" fact of one requested call.
fn pending_call_attempt_key(call: &str) -> String {
    format!("pending:{call}")
}

/// The requested call id of a `Waiting` main-turn execution status.
fn pending_call_id(event: &ChatEventEnvelope) -> Option<String> {
    let ChatDriverEvent::Agent(agent) = &event.payload else {
        return None;
    };
    let echo_agent::agent::AgentEvent::ExecutionStatus(status) = &agent.payload else {
        return None;
    };
    if status.adapter_generated
        || status.status != echo_agent::agent::ExecutionStatusKind::Waiting
        || !agent
            .execution_id
            .as_ref()
            .is_some_and(|id| id.as_str() == status.execution_id)
        || event.turn_id != event.root_turn_id
        || event.message_id != event.root_turn_id
    {
        return None;
    }
    status
        .request_id
        .as_ref()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn context_invalidated(event: &ChatEventEnvelope) -> bool {
    match &event.payload {
        ChatDriverEvent::ContextCompressed { .. } => true,
        ChatDriverEvent::Agent(agent) => {
            matches!(
                agent.payload,
                echo_agent::agent::AgentEvent::ContextCompressed { .. }
            ) && event.turn_id == event.root_turn_id
                && event.message_id == event.root_turn_id
        }
        _ => false,
    }
}

/// Usage row committed together with the change that reported it.
///
/// The row id is the stable attempt key scoped to the change position, so a
/// provider that transports the same fact twice keeps both rows and a changed
/// payload stays observable as a conflict instead of overwriting the first one.
fn usage_commit_for_event(envelope: &ChatEventEnvelope) -> Vec<ChatUsageFact> {
    let mut facts = Vec::new();
    if context_invalidated(envelope) {
        facts.push(ChatUsageFact {
            attempt_key: "context-invalidated".to_string(),
            payload: serde_json::to_value(PersistedUsageFact {
                usage: ObservedUsage {
                    model: String::new(),
                    prompt_tokens: 0,
                    completion_tokens: 0,
                    cached_prompt_tokens: 0,
                    cache_creation_prompt_tokens: 0,
                    usage_reported: false,
                    observation: None,
                },
                main: true,
                kind: UsageFactKind::ContextInvalidated,
            })
            .unwrap_or(serde_json::Value::Null),
        });
    }
    if let Some(call) = pending_call_id(envelope) {
        facts.push(ChatUsageFact {
            attempt_key: pending_call_attempt_key(&call),
            payload: serde_json::to_value(PersistedUsageFact {
                usage: ObservedUsage {
                    model: String::new(),
                    prompt_tokens: 0,
                    completion_tokens: 0,
                    cached_prompt_tokens: 0,
                    cache_creation_prompt_tokens: 0,
                    usage_reported: false,
                    observation: None,
                },
                main: true,
                kind: UsageFactKind::CallStarted,
            })
            .unwrap_or(serde_json::Value::Null),
        });
    }
    if let Some(key) = usage_turn_key(envelope).ok().flatten() {
        facts.push(ChatUsageFact {
            attempt_key: format!("turn:{key}"),
            payload: serde_json::to_value(PersistedUsageFact {
                usage: ObservedUsage {
                    model: String::new(),
                    prompt_tokens: 0,
                    completion_tokens: 0,
                    cached_prompt_tokens: 0,
                    cache_creation_prompt_tokens: 0,
                    usage_reported: false,
                    observation: None,
                },
                main: true,
                kind: UsageFactKind::TurnAdmitted,
            })
            .unwrap_or(serde_json::Value::Null),
        });
    }
    if let Some(fact) = usage_fact(envelope).ok().flatten()
        && let Ok(payload) = serde_json::to_value(PersistedUsageFact {
            usage: fact.usage,
            main: fact.main,
            kind: UsageFactKind::Call,
        })
    {
        facts.push(ChatUsageFact {
            attempt_key: fact.attempt_key,
            payload,
        });
    }
    facts
}

impl ChatEventLog {
    /// Current usage of one conversation, aggregated from the business rows.
    ///
    /// `chat_usage` rows carry the original provider observation (written in the
    /// same transaction as the change that reported it) and `chat_turn` rows
    /// supply the turn identity. Nothing is replayed: the totals are a query over
    /// the current row set.
    pub fn conversation_usage(
        &self,
        workspace: &str,
        conversation: &str,
    ) -> Result<ConversationUsageSnapshot, ChatEventLogError> {
        let store = self.store.get()?;
        let turns = store.turn_ids_for_conversation(workspace, conversation)?;
        let usage_rows = store.usage_rows_for_conversation(workspace, conversation)?;
        let latest_sequence = store.current_change_position(workspace, conversation)?;
        let first_observed_sequence = store.earliest_change_position(workspace, conversation)?;
        // An identity is only published for a conversation that really exists in
        // the current rows. A fork target with no change row and no turn row has no
        // journal, so `None` stays the honest "absent" answer for its consumers.
        let exists = latest_sequence > 0 || !turns.is_empty();
        let mut result = ConversationUsageSnapshot {
            workspace_id: workspace.into(),
            conversation_id: conversation.into(),
            journal_identity: if exists {
                store.current_generation(workspace, conversation)?
            } else {
                None
            },
            through_sequence: latest_sequence,
            latest_sequence,
            first_observed_sequence,
            prefix_complete: first_observed_sequence.is_some_and(|first| first == 1),
            // Filled in below from the admitted-turn rows: a turn row also exists
            // for trace/subagent roots, so counting rows would inflate it.
            turns: 0,
            turns_known: true,
            main: UsageTotals::default(),
            subagent: UsageTotals::default(),
            models: BTreeMap::new(),
            auxiliary_coverage: "unobserved".into(),
        };
        let turn_ids = turns.iter().map(String::as_str).collect::<HashSet<_>>();
        // Rows are folded in commit order (the write appends `@{position}` to every
        // row id), so "started, then reported" and "reported, then compressed"
        // keep their real order without reading the change log.
        let mut usage_rows = usage_rows;
        usage_rows.sort_by_key(|(turn_id, usage)| {
            let position = usage
                .usage_id
                .rsplit_once('@')
                .and_then(|(_, position)| position.parse::<u64>().ok())
                .unwrap_or(0);
            (position, turn_id.clone())
        });
        let mut first_fact: BTreeMap<String, PersistedUsageFact> = BTreeMap::new();
        let mut seen_calls: HashSet<String> = HashSet::new();
        let mut started_calls: HashSet<String> = HashSet::new();
        let mut reported_started: HashSet<String> = HashSet::new();
        let mut admitted_turns: HashSet<String> = HashSet::new();
        for (turn_id, usage) in usage_rows {
            let attempt_key = usage
                .usage_id
                .rsplit_once('@')
                .map(|(key, _)| key.to_string())
                .unwrap_or_else(|| usage.usage_id.clone());
            let Ok(fact) = serde_json::from_value::<PersistedUsageFact>(usage.payload) else {
                continue;
            };
            match fact.kind {
                UsageFactKind::ContextInvalidated => {
                    // The last sent prompt size no longer describes the current
                    // context; already incurred cost stays counted.
                    result.main.latest_input_tokens = None;
                    continue;
                }
                UsageFactKind::TurnAdmitted => {
                    admitted_turns.insert(attempt_key);
                    continue;
                }
                UsageFactKind::CallStarted => {
                    let call = attempt_key
                        .strip_prefix("pending:")
                        .unwrap_or(&attempt_key)
                        .to_string();
                    if started_calls.insert(call.clone()) && !seen_calls.contains(&call) {
                        result.main.steps = result.main.steps.saturating_add(1);
                    }
                    continue;
                }
                UsageFactKind::Call => {}
            }
            // One provider call is identified by the reported call id; a start fact
            // carries the requested id, so a later report consumes its pending slot.
            let reported_call = fact
                .usage
                .observation
                .as_ref()
                .map(|observation| observation.call_id.trim().to_string())
                .filter(|call_id| !call_id.is_empty());
            let call_key = reported_call.clone().unwrap_or_else(|| attempt_key.clone());
            let first_for_call = seen_calls.insert(call_key.clone());
            let started = reported_call
                .as_ref()
                .is_some_and(|call_id| started_calls.contains(call_id));
            if first_for_call && started {
                reported_started.insert(call_key.clone());
            }
            if fact.main && !turn_ids.contains(turn_id.as_str()) {
                result.turns_known = false;
            }
            match first_fact.get(&attempt_key) {
                None => {
                    first_fact.insert(attempt_key, fact.clone());
                }
                Some(previous)
                    if serde_json::to_value(&previous.usage).ok()
                        != serde_json::to_value(&fact.usage).ok() =>
                {
                    let totals = if fact.main {
                        &mut result.main
                    } else {
                        &mut result.subagent
                    };
                    totals.conflicts = totals.conflicts.saturating_add(1);
                    continue;
                }
                Some(_) => continue,
            }
            let identified = fact.usage.observation.is_some();
            let new_step = first_for_call && !started;
            let totals = if fact.main {
                &mut result.main
            } else {
                &mut result.subagent
            };
            totals.record(&fact.usage, new_step, identified);
            if fact.main {
                result
                    .models
                    .entry(fact.usage.model.clone())
                    .or_default()
                    .record(&fact.usage, new_step, identified);
            }
        }
        result.main.pending_calls =
            u64::try_from(started_calls.len().saturating_sub(reported_started.len()))
                .unwrap_or(u64::MAX);
        result.turns = u64::try_from(admitted_turns.len()).unwrap_or(u64::MAX);
        result.auxiliary_coverage = if result.prefix_complete {
            "complete".to_string()
        } else {
            "pruned-prefix".to_string()
        };
        Ok(result)
    }

    pub async fn conversation_usage_async(
        self: &Arc<Self>,
        workspace: &str,
        conversation: &str,
        cancel: &echo_agent::agent::CancellationToken,
    ) -> Result<ConversationUsageSnapshot, ChatEventLogError> {
        loop {
            if cancel.is_cancelled() {
                return Err(ChatEventLogError::NativeHistoryReadCancelled);
            }
            let permit = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ChatEventLogError::NativeHistoryReadCancelled),
                permit = PROCESS_CHAT_EVENT_IO.clone().acquire_owned() => permit
                    .map_err(|error| ChatEventLogError::Serialization(error.to_string()))?,
            };
            let log = Arc::clone(self);
            let workspace = workspace.to_string();
            let conversation = conversation.to_string();
            let result = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                log.conversation_usage(&workspace, &conversation)
            })
            .await
            .map_err(|error| ChatEventLogError::Serialization(error.to_string()))?;
            match result {
                Err(ChatEventLogError::NativeHistoryPending { .. }) => {
                    tokio::task::yield_now().await
                }
                result => return result,
            }
        }
    }
}

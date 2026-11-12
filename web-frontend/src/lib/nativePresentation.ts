import type {
  ChatEventEnvelope,
  NativeJournalCursor,
  NativePresentationRecord,
  NativePresentationSupplement,
  NativeTurnSource,
  SavedMessage,
} from '../types/api';

export function nativeSourceKey(source: NativeTurnSource): string {
  return JSON.stringify([
    source.workspace_id,
    source.conversation_id,
    source.root_turn_id,
    source.turn_id,
    source.execution_id,
  ]);
}

export function isNativeJournalCursor(
  value: NativeJournalCursor | null | undefined
): value is NativeJournalCursor {
  return Boolean(
    value && value.stream_id && Number.isSafeInteger(value.sequence) && value.sequence > 0
  );
}

export function earliestNativeJournalCursor(
  previous: NativeJournalCursor | null | undefined,
  next: NativeJournalCursor | null | undefined
): NativeJournalCursor | null | undefined {
  if (previous === null) return null;
  if (!isNativeJournalCursor(next)) return previous;
  if (!isNativeJournalCursor(previous)) return next;
  if (previous.stream_id !== next.stream_id) return null;
  return next.sequence < previous.sequence ? next : previous;
}

/** Keep the same Unicode preview contract as the original journal projection. */
function boundedQuestionPrompt(prompt: string): string {
  let preview = '';
  let count = 0;
  for (const character of prompt.replace(/^\p{White_Space}+|\p{White_Space}+$/gu, '')) {
    if (count >= 500) return `${preview}…`;
    preview += character;
    count += 1;
  }
  return preview;
}

/** 只从同一个已解码原envelope摘引用；不构造发布、终态或用量事件。 */
export function presentationRecordFromEnvelope(
  envelope: ChatEventEnvelope
): NativePresentationRecord | null {
  const cursor = { stream_id: envelope.stream_id, sequence: envelope.sequence };
  if (!isNativeJournalCursor(cursor)) return null;
  let payload: NativePresentationRecord['payload'];
  const source = envelope.payload.source;
  if (
    source === 'approval_request' ||
    source === 'input_request' ||
    source === 'selection_request'
  ) {
    const event = envelope.payload.event;
    const identity = event.identity;
    if (
      !identity ||
      identity.request_id !== event.request_id ||
      (source === 'approval_request' && identity.kind !== 'approval') ||
      (source === 'input_request' && identity.kind !== 'input') ||
      (source === 'selection_request' && identity.kind !== 'selection')
    )
      return null;
    payload = {
      kind: 'question_request',
      data: { request_id: event.request_id, identity, prompt: boundedQuestionPrompt(event.prompt) },
    };
  } else if (source === 'hitl_request_released') {
    payload = {
      kind: 'question_released',
      data: {
        identity: envelope.payload.event.identity,
        outcome: envelope.payload.event.outcome,
      },
    };
  } else if (source === 'agent') {
    const agent = envelope.payload.event;
    if (
      agent.conversation_id !== envelope.conversation_id ||
      agent.turn_id !== envelope.turn_id ||
      agent.message_id !== envelope.message_id
    )
      return null;
    const event = agent.payload;
    if (event.type === 'tool_call')
      payload = {
        kind: 'tool_call',
        data: {
          execution_id: agent.execution_id,
          publication_event_id: agent.event_id,
          call_id: event.data.call_id,
          name: event.data.invocation.name,
        },
      };
    else if (event.type === 'chart')
      payload = {
        kind: 'chart',
        data: {
          execution_id: agent.execution_id,
          publication_event_id: agent.event_id,
          spec: event.data.spec,
        },
      };
    else return null;
  } else if (envelope.payload.source === 'execution') {
    const event = envelope.payload.event;
    if (
      event.workspace_id !== envelope.workspace_id ||
      event.conversation_id !== envelope.conversation_id
    )
      return null;
    if (
      event.scope === 'subagent' &&
      [
        'started',
        'completed',
        'failed',
        'cancelled',
        'timed_out',
        'subagent_stream_gap',
        'isolation_observed',
      ].includes(event.event)
    )
      payload = { kind: 'subagent', data: { event } };
    else if (event.scope === 'run' && event.event === 'plan_revision_committed')
      payload = { kind: 'task_revision', data: { event } };
    else return null;
  } else return null;
  return {
    cursor,
    event_id: envelope.event_id,
    content_hash: envelope.content_hash,
    timestamp: envelope.timestamp,
    scope: {
      workspace_id: envelope.workspace_id,
      conversation_id: envelope.conversation_id,
      root_turn_id: envelope.root_turn_id,
      turn_id: envelope.turn_id,
      message_id: envelope.message_id,
    },
    payload,
  };
}

export function recordBelongsToTurn(
  record: NativePresentationRecord,
  source: NativeTurnSource
): boolean {
  if (
    record.scope.workspace_id !== source.workspace_id ||
    record.scope.conversation_id !== source.conversation_id ||
    record.scope.root_turn_id !== source.root_turn_id
  )
    return false;
  // 运行级提交通常没有父execution见证；root/cursor只能排序，不能授权归属。
  // 无精确关联的记录由会话级运行活动区去重展示，不能复制到同root每个续接轮。
  if (record.payload.kind === 'task_revision')
    return (
      record.scope.turn_id === source.turn_id &&
      record.payload.data.event.framework_event?.parent_execution_id === source.execution_id
    );
  if (record.payload.kind === 'question_request' || record.payload.kind === 'question_released') {
    const scope = record.payload.data.identity.scope;
    return (
      (scope.workspace_id == null || scope.workspace_id === source.workspace_id) &&
      (scope.conversation_id == null || scope.conversation_id === source.conversation_id) &&
      (scope.turn_id == null || scope.turn_id === source.turn_id)
    );
  }
  if (record.payload.kind === 'subagent') {
    const event = record.payload.data.event;
    return (
      event.workspace_id === source.workspace_id &&
      event.conversation_id === source.conversation_id &&
      event.framework_event?.parent_execution_id === source.execution_id
    );
  }
  return (
    record.payload.data.execution_id === source.execution_id &&
    record.scope.turn_id === source.turn_id &&
    record.scope.message_id === source.root_turn_id
  );
}

export function uniquePresentationRecords(
  records: readonly NativePresentationRecord[]
): NativePresentationRecord[] {
  const seen = new Set<string>();
  return records.filter((record) => {
    const key = JSON.stringify([record.cursor.stream_id, record.event_id, record.content_hash]);
    if (seen.has(key)) return false;
    seen.add(key);
    return true;
  });
}

/**
 * 冷恢复后这份记录能支持多精确的展示口径。
 *
 * 只复用已解码的补充事实，不重新解析事件：
 * - `presentation_unavailable`：后端明确说补充不可读；
 * - 同一 source 的两份补充 `journal_identity` 不一致：`savedPresentationBySource`
 *   已置为 null，说明无法判断哪一份才是同一条日志；
 * - `prefix_complete === false`：只看到了一段前缀，缺口之前可能还有记录；
 * - 有 turn_source 却完全没有补充：老记录或写入失败，不能当作"从未启动子智能体"。
 */
export interface PresentationReadAssessment {
  status: 'complete' | 'incomplete';
  reasons: string[];
}

export function assessPresentationRead(
  messages: readonly SavedMessage[],
  sources: Map<string, NativePresentationSupplement | null>
): PresentationReadAssessment {
  const reasons = new Set<string>();
  for (const message of messages) {
    if (message.presentation_unavailable) reasons.add('展示补充不可用');
    const source = message.turn_source;
    if (!source) {
      if (message.role === 'assistant') reasons.add('历史回复缺少可信执行来源');
      continue;
    }
    const key = nativeSourceKey(source);
    const value = sources.get(key);
    if (value === undefined) {
      reasons.add('历史记录缺少展示补充');
      continue;
    }
    if (value === null) {
      reasons.add('同一来源的展示补充存在冲突');
      continue;
    }
    if (!value.prefix_complete) reasons.add('展示补充只包含事件前缀');
  }
  return {
    status: reasons.size === 0 ? 'complete' : 'incomplete',
    reasons: [...reasons],
  };
}

/** 一页只传一份源补充，恢复时共享给同source的所有行，不受可见窗口/页首影响。 */
export function savedPresentationBySource(
  messages: readonly SavedMessage[]
): Map<string, NativePresentationSupplement | null> {
  const sources = new Map<string, NativePresentationSupplement | null>();
  for (const message of messages) {
    const value = message.native_presentation;
    if (!value) continue;
    const key = nativeSourceKey(value.source);
    const previous = sources.get(key);
    if (previous === null) continue;
    if (
      previous &&
      JSON.stringify(previous.journal_identity) !== JSON.stringify(value.journal_identity)
    ) {
      sources.set(key, null);
    } else if (previous) {
      sources.set(key, {
        ...value,
        prefix_complete: value.prefix_complete && previous.prefix_complete,
        records: uniquePresentationRecords([...previous.records, ...value.records]),
      });
    } else sources.set(key, value);
  }
  return sources;
}

/** Bind tools only inside the message's independently verified runtime source. */
export function nativeToolMessageBindings(
  messages: readonly SavedMessage[],
  presentations: ReadonlyMap<string, NativePresentationSupplement | null>,
  workspaceId: string,
  conversationId: string
): ReadonlyMap<string, string> {
  const counts = new Map<string, number>();
  for (const message of messages)
    for (const call of message.tool_calls ?? [])
      counts.set(call.id, (counts.get(call.id) ?? 0) + 1);

  const calls = new Map<string, { source: NativeTurnSource; record: NativePresentationRecord }[]>();
  for (const value of presentations.values()) {
    if (
      !value?.prefix_complete ||
      value.source.workspace_id !== workspaceId ||
      value.source.conversation_id !== conversationId
    )
      continue;
    for (const record of uniquePresentationRecords(value.records)) {
      if (
        record.payload.kind !== 'tool_call' ||
        !record.payload.data.publication_event_id ||
        !record.event_id ||
        !record.content_hash ||
        !isNativeJournalCursor(record.cursor) ||
        record.cursor.sequence > value.through_sequence ||
        !recordBelongsToTurn(record, value.source)
      )
        continue;
      const entries = calls.get(record.payload.data.call_id) ?? [];
      entries.push({ source: value.source, record });
      calls.set(record.payload.data.call_id, entries);
    }
  }

  const owners = new Map<string, string>();
  for (const message of messages) {
    const requested = message.tool_calls ?? [];
    if (
      message.role !== 'assistant' ||
      message.internal_agent ||
      message.presentation_unavailable ||
      !message.turn_source ||
      requested.length === 0
    )
      continue;
    const sourceKey = nativeSourceKey(message.turn_source);
    const matches = requested.map((call) =>
      counts.get(call.id) !== 1
        ? []
        : (calls.get(call.id) ?? []).filter(
            ({ source, record }) =>
              record.payload.kind === 'tool_call' &&
              record.payload.data.name === call.function.name &&
              nativeSourceKey(source) === sourceKey
          )
    );
    if (matches.some((entries) => entries.length !== 1)) continue;
    for (const entries of matches) {
      const binding = entries.at(0);
      if (binding?.record.payload.kind === 'tool_call')
        owners.set(binding.record.payload.data.call_id, binding.record.scope.message_id);
    }
  }
  return owners;
}

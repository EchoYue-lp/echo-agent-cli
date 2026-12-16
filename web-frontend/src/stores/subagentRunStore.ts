import { nativeSequence, compareNativeSequence, type NativeSequence } from '../lib/nativeSequence';
/**
 * Canonical SubagentRun execution-flow store.
 *
 * Consumes lifecycle events from the canonical journaled `chat://event`
 * ingress and persisted replay. `execution://event` carries secondary tool summaries. The
 * legacy `subagent://trace` / `subagent://event` channels and their stores
 * (`subagentTraceStore`, `subagentStore`) were deleted in Phase 4c; this is now
 * the single source of truth for subagent execution-flow events.
 *
 * 以原run与真实execution聚合普通调用；独立session与每次调用分别标识。
 * UI技术字段subagent_run_id不是正式图尝试，也不解析ID格式推断节点或重试。
 */

import { create } from 'zustand';
import type { AgentEventEnvelope } from '../types/api';
import { isCanonicalUsageEvent } from '../components/compress/subagentUsage';
import {
  readScopeKey,
  type RuntimeReadStatus,
  type RuntimePresentationScope,
} from '../lib/conversationRuntimePresentation';
import type {
  ExecEvent as GeneratedExecEvent,
  RuntimeTaskEvent,
  RuntimeEventKind,
  SubagentArtifact,
  SubagentEvidence,
  SubagentStatus as FrameworkSubagentStatus,
  SubagentOutcome,
  SubagentTouchedFiles,
  SubagentVerification,
  TaskRun,
  SubagentEventMetadata,
} from '../generated';

export type SubagentStatus =
  | FrameworkSubagentStatus
  | 'accepted'
  | 'paused'
  | 'unknown'
  | 'interrupted'
  | 'rejected';
import type { AgentInvocation } from '../types/ordinaryWork';
import type { ProductDataScope } from '../api/endpoints';

/** Event variants carried on execution://event with kind="subagent". */
export type SubagentRunEventKind = Extract<
  RuntimeEventKind,
  | 'started'
  | 'usage'
  | 'isolation_observed'
  | 'thinking_started'
  | 'thinking_delta'
  | 'thinking_ended'
  | 'token_delta'
  | 'note'
  | 'tool_started'
  | 'tool_completed'
  | 'subagent_escalation_requested'
  | 'subagent_stream_gap'
  | 'completed'
  | 'failed'
  | 'timed_out'
  | 'cancelled'
>;

interface WireSubagentArtifact {
  path: string;
  kind: string;
  bytes?: number | string | bigint | null;
  sha256?: string | null;
  producer_execution_id?: string | null;
  available: boolean;
}

type GeneratedExecutionAddress = Pick<
  GeneratedExecEvent,
  'workspace_id' | 'conversation_id' | 'run_id'
>;

/** UI projection derived from the generated Rust `ExecEvent` contract. */
export type ExecutionEvent = GeneratedExecutionAddress & {
  kind: 'subagent';
  subagent_run_id: string;
  agent: string;
  event: SubagentRunEventKind;
  // event-specific fields (any of the below may be absent depending on `event`)
  parent?: string;
  task?: string;
  mode?: string;
  prompt_tokens?: number;
  completion_tokens?: number;
  duration_ms?: number;
  tokens_used?: number;
  iteration_count?: number;
  output?: string;
  error?: string;
  prompt_source?: string;
  isolation_requested?: string;
  isolation_observed?: string;
  context_in?: string;
  returns?: string;
  // LLM cache diagnostics (present on `usage` events, emitted per model call)
  message_id?: string;
  model?: string;
  total_tokens?: number;
  cached_prompt_tokens?: number;
  cache_creation_prompt_tokens?: number;
  usage_reported?: boolean;
  usage_event_id?: string;
  /** Background dispatch flag (from DispatchStarted). */
  background?: boolean;
  /** Millisecond timestamp supplied by durable TaskRuntime event replay. */
  started_at?: number;
  /** Parent-facing summary on completed events. */
  summary?: string;
  contract_version?: number;
  terminal_status?: 'completed' | 'failed' | 'cancelled' | 'timed_out';
  artifacts?: WireSubagentArtifact[];
  evidence?: SubagentEvidence[];
  verification?: SubagentVerification[];
  remaining_work?: string[];
  touched_files?: SubagentTouchedFiles;
  /** Original canonical envelope, retained without flattening phase or provenance. */
  agent_envelope?: AgentEventEnvelope;
  native_decode_error?: string;
  runtime_sequence?: string;
  journal_stream_id?: string;
  journal_sequence?: NativeSequence;
  history_preview_only?: boolean;
  runtime_replay?: boolean;
  live_observed?: boolean;
  framework_event?: SubagentEventMetadata | null;
  event_id?: string;
  stream_id?: string;
  sequence?: NativeSequence;
  timestamp?: string;
  parent_event_id?: string;
  requested_after?: number;
  available_from?: number | null;
  latest_sequence?: number;
  [key: string]: unknown;
};

export interface SubagentRunState {
  subagentRunId: string;
  runId: string;
  /** Workspace captured from the lifecycle event; controls must target this
   * run's immutable workspace instead of the currently focused TaskRun. */
  workspaceId?: string;
  /** 原Framework metadata中的独立子会话，不改变父事件的观察地址。 */
  agentSessionId?: string;
  childConversationId?: string;
  childTurnId?: string;
  childMessageId?: string;
  childTargetConflict?: boolean;
  agent: string;
  parent?: string;
  task?: string;
  mode?: string;
  /** Conversation this run belongs to (captured from run_started's
   * conversation_id). Used by TaskRuntimePanel to show ALL inline subagent runs
   * in the current conversation, not just the single activeRun (P1.0: each
   * inline subagent now has its own run_id). */
  conversationId?: string;
  status: SubagentStatus;
  invocation?: AgentInvocation;
  controlScope?: ProductDataScope;
  startedAt: number;
  durationMs?: number;
  tokensUsed?: number;
  iterationCount?: number;
  /** Full terminal model output. The presentation layer removes the protocol envelope. */
  finalOutput?: string;
  error?: string;
  promptSource?: string;
  isolationRequested?: string;
  isolationObserved?: string;
  contextIn?: string;
  returns?: string;
  /** Message id that triggered the run (chat message_key); pins this run to a
   * chat message block. Absent for non-chat paths (cron). */
  messageId?: string;
  /** True when started via background dispatch (agent_tool background=true or
   * role is_background). Completion raises a toast without duplicating chat. */
  background?: boolean;
  /** Runtime-owned terminal outcome. Absent while running. */
  outcome?: SubagentOutcome;
  /** Accumulated LLM usage across all model calls in this run (for cache diagnostics). */
  usageEvents?: ExecutionEvent[];
  /** Bounded lifecycle and usage event log. Tool details live in toolExecutionStore. */
  events: ExecutionEvent[];
  /** 当前读取批次内已确认的缺口，独立于有界的事件明细。 */
  hasStreamGap?: boolean;
}

interface SubagentRunStore {
  runs: Record<string, SubagentRunState>;
  /**
   * 最近一次冷恢复的读取范围与完整性。实时事件不会清除或改写它：一次后续
   * 事件覆盖不了旧缺口，只有覆盖该缺口的下一批读取才能恢复精确口径。
   */
  readBinding: SubagentReadBinding | null;
  /** Ingest one normalized lifecycle event (kind must be "subagent"). */
  ingest: (ev: ExecutionEvent) => void;
  /** 与 reducer 同一准入批次提交读取范围，避免旧集合配新完整性。 */
  setReadBinding: (binding: SubagentReadBinding | null) => void;
  clear: () => void;
}

/**
 * 会话读取范围绑定的非持久化元信息。
 *
 * 只描述"这份集合是怎么读出来的"，不承载运行状态，也不进入 localStorage；
 * 组件据此在读取不完整时显示"状态不完整"而不是精确计数。
 */
export interface SubagentReadBinding {
  workspaceId: string;
  workspaceGeneration: string;
  conversationId: string | null;
  status: RuntimeReadStatus;
  reasons: string[];
}

/** 范围不一致的绑定不得套用到新会话；未读到任何绑定视为仍在加载。 */
export function readInputForScope(
  binding: SubagentReadBinding | null,
  scope: RuntimePresentationScope
): { status: RuntimeReadStatus; reasons: string[] } {
  if (!binding || readScopeKey(binding) !== readScopeKey(scope)) {
    return { status: 'loading', reasons: [] };
  }
  return { status: binding.status, reasons: binding.reasons };
}

const MAX_EVENTS_PER_RUN = 300;
const STORED_SUBAGENT_EVENTS = new Set<string>([
  'started',
  'usage',
  'isolation_observed',
  'thinking_started',
  'thinking_delta',
  'thinking_ended',
  'token_delta',
  'note',
  'tool_started',
  'tool_completed',
  'subagent_escalation_requested',
  'subagent_stream_gap',
  'completed',
  'failed',
  'timed_out',
  'cancelled',
]);

export function subagentRunStoreKey(runId: string, subagentRunId: string): string {
  return `${runId}\u0000${subagentRunId}`;
}

function statusFromEvent(event: SubagentRunEventKind): FrameworkSubagentStatus | null {
  switch (event) {
    case 'started':
      return 'running';
    case 'completed':
      return 'completed';
    case 'failed':
      return 'failed';
    case 'timed_out':
      return 'timed_out';
    case 'cancelled':
      return 'cancelled';
    default:
      return null;
  }
}

function artifactBytes(value: WireSubagentArtifact['bytes']): bigint | null {
  if (typeof value === 'bigint') return value;
  if (typeof value === 'number' && Number.isFinite(value) && value >= 0) {
    return BigInt(Math.trunc(value));
  }
  if (typeof value === 'string') {
    try {
      const parsed = BigInt(value);
      return parsed >= 0n ? parsed : null;
    } catch {
      return null;
    }
  }
  return null;
}

function normalizeArtifact(artifact: WireSubagentArtifact): SubagentArtifact {
  return {
    path: artifact.path,
    kind: artifact.kind,
    bytes: artifactBytes(artifact.bytes),
    sha256: artifact.sha256 ?? null,
    producer_execution_id: artifact.producer_execution_id ?? null,
    available: artifact.available,
  };
}

function terminalOutcome(
  ev: ExecutionEvent,
  status: FrameworkSubagentStatus | null
): SubagentOutcome | undefined {
  if (!status || status === 'running' || ev.history_preview_only) return undefined;
  const summary =
    (typeof ev.summary === 'string' && ev.summary.trim()) ||
    (typeof ev.error === 'string' && ev.error.trim()) ||
    '';
  return {
    contract_version: typeof ev.contract_version === 'number' ? ev.contract_version : 0,
    status,
    summary,
    artifacts: Array.isArray(ev.artifacts) ? ev.artifacts.map(normalizeArtifact) : [],
    evidence: Array.isArray(ev.evidence) ? ev.evidence : [],
    verification: Array.isArray(ev.verification) ? ev.verification : [],
    remaining_work: Array.isArray(ev.remaining_work) ? ev.remaining_work : [],
    touched_files:
      ev.touched_files && typeof ev.touched_files === 'object'
        ? ev.touched_files
        : { read: [], written: [] },
  };
}

type JsonRecord = Record<string, unknown>;

function jsonRecord(value: unknown): JsonRecord | null {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
    ? (value as JsonRecord)
    : null;
}

function jsonString(value: unknown): string | undefined {
  return typeof value === 'string' ? value : undefined;
}

function jsonNumber(value: unknown): number | undefined {
  return typeof value === 'number' && Number.isFinite(value) ? value : undefined;
}

function jsonStringArray(value: unknown): string[] {
  return Array.isArray(value)
    ? value.filter((item): item is string => typeof item === 'string')
    : [];
}

type TerminalSubagentRunEventKind = 'completed' | 'failed' | 'timed_out' | 'cancelled';

function runtimeTerminalEvent(value: unknown): TerminalSubagentRunEventKind | null {
  switch (value) {
    case 'completed':
    case 'failed':
    case 'timed_out':
    case 'cancelled':
      return value;
    default:
      return null;
  }
}

function runtimeArtifacts(value: unknown): WireSubagentArtifact[] {
  if (!Array.isArray(value)) return [];
  const artifacts: WireSubagentArtifact[] = [];
  for (const item of value) {
    const artifact = jsonRecord(item);
    const path = jsonString(artifact?.path);
    const kind = jsonString(artifact?.kind);
    if (!artifact || !path || !kind) continue;
    artifacts.push({
      path,
      kind,
      bytes:
        typeof artifact.bytes === 'number' ||
        typeof artifact.bytes === 'string' ||
        typeof artifact.bytes === 'bigint'
          ? artifact.bytes
          : null,
      sha256: jsonString(artifact.sha256) ?? null,
      producer_execution_id: jsonString(artifact.producer_execution_id) ?? null,
      available: typeof artifact.available === 'boolean' ? artifact.available : false,
    });
  }
  return artifacts;
}

function runtimeVerification(value: unknown): SubagentVerification[] {
  if (!Array.isArray(value)) return [];
  const verification: SubagentVerification[] = [];
  for (const item of value) {
    const candidate = jsonRecord(item);
    const check = jsonString(candidate?.check);
    const details = jsonString(candidate?.details);
    const status = candidate?.status;
    const source = candidate?.source;
    if (
      !check ||
      details === undefined ||
      (status !== 'passed' && status !== 'failed' && status !== 'not_run') ||
      (source !== 'observed' && source !== 'reported')
    ) {
      continue;
    }
    verification.push({ check, details, status, source });
  }
  return verification;
}

function runtimeTouchedFiles(value: unknown): SubagentTouchedFiles | undefined {
  const touchedFiles = jsonRecord(value);
  if (!touchedFiles) return undefined;
  return {
    read: jsonStringArray(touchedFiles.read),
    written: jsonStringArray(touchedFiles.written),
  };
}

function nativeEnvelopeMatchesParentEvent(
  native: AgentEventEnvelope,
  event: GeneratedExecEvent,
  metadata: SubagentEventMetadata | null
): boolean {
  if (native.run_id !== event.run_id || native.execution_id !== event.execution_id) return false;
  if (native.conversation_id === event.conversation_id)
    return native.turn_id === event.execution_id;
  return Boolean(
    metadata?.execution_id === event.execution_id &&
    metadata.child_conversation_id === native.conversation_id &&
    typeof metadata.child_conversation_id === 'string' &&
    metadata.child_conversation_id.trim() &&
    (metadata.child_turn_id == null || metadata.child_turn_id === native.turn_id) &&
    (metadata.child_message_id == null || metadata.child_message_id === native.message_id)
  );
}

/** Convert the generated Rust wire contract into the view-only event shape. */
export function subagentExecutionEventFromWire(
  event: GeneratedExecEvent,
  journal?: { event_id: string; stream_id: string; sequence: NativeSequence; timestamp: string }
): ExecutionEvent | null {
  if (
    event.scope !== 'subagent' ||
    !event.execution_id ||
    !STORED_SUBAGENT_EVENTS.has(event.event)
  ) {
    return null;
  }
  const payload = jsonRecord(event.payload) ?? {};
  if (event.event === 'note' && payload.kind !== 'native_agent_event') return null;
  const metadata = event.framework_event;
  const original = jsonRecord(payload.agent_envelope);
  const originalNative = nativeSubagentEnvelope(payload.agent_envelope);
  if (originalNative && !nativeEnvelopeMatchesParentEvent(originalNative, event, metadata))
    return null;
  const native = originalNative;
  const decodeError =
    event.event === 'note' && (!original || !native) ? '原生事件不可读，原始记录仍保留' : undefined;
  const outcome = jsonRecord(payload.outcome);
  const terminalStatus = runtimeTerminalEvent(payload.terminal_status ?? outcome?.status);
  if (native && !nativeEnvelopeMatchesParentEvent(native, event, metadata)) return null;
  const timestamp = native?.timestamp ?? metadata?.timestamp ?? journal?.timestamp;
  const startedAt = timestamp ? runtimeEventTimestamp(timestamp) : undefined;
  const artifacts = runtimeArtifacts(outcome?.artifacts ?? payload.artifacts);
  const verification = runtimeVerification(outcome?.verification ?? payload.verification);
  const touchedFiles = runtimeTouchedFiles(outcome?.touched_files ?? payload.touched_files);
  const evidence = Array.isArray(outcome?.evidence ?? payload.evidence)
    ? ((outcome?.evidence ?? payload.evidence) as SubagentEvidence[])
    : undefined;

  return {
    ...payload,
    kind: 'subagent',
    workspace_id: event.workspace_id,
    conversation_id: event.conversation_id,
    run_id: event.run_id,
    subagent_run_id: event.execution_id,
    agent: event.agent ?? metadata?.agent_name ?? 'subagent',
    event: event.event as SubagentRunEventKind,
    parent: metadata?.parent_execution_id ?? undefined,
    message_id: metadata?.message_id ?? jsonString(payload.message_id),
    started_at: startedAt,
    task: jsonString(payload.task),
    mode: jsonString(payload.mode),
    duration_ms: jsonNumber(payload.duration_ms),
    tokens_used: jsonNumber(payload.tokens_used),
    iteration_count: jsonNumber(payload.iterations ?? payload.iteration_count),
    output: jsonString(payload.output),
    error: jsonString(payload.error),
    isolation_observed: jsonString(payload.isolation ?? payload.isolation_observed),
    summary: jsonString(outcome?.summary ?? payload.summary),
    contract_version: jsonNumber(outcome?.contract_version ?? payload.contract_version),
    terminal_status: terminalStatus ?? undefined,
    artifacts,
    evidence,
    verification,
    remaining_work: jsonStringArray(outcome?.remaining_work ?? payload.remaining_work),
    touched_files: touchedFiles,
    journal_stream_id: journal?.stream_id,
    journal_sequence: journal?.sequence,
    agent_envelope: native,
    native_decode_error: decodeError,
    framework_event: metadata,
    event_id: native?.event_id ?? metadata?.event_id ?? journal?.event_id,
    stream_id:
      native?.stream_id ??
      metadata?.stream_id ??
      (event.event === 'subagent_stream_gap' ? jsonString(payload.stream_id) : journal?.stream_id),
    // A synthetic gap describes the framework stream but is itself sequenced
    // by ChatEventLog. Do not compare that outer sequence with framework data.
    sequence:
      native?.sequence ??
      metadata?.sequence ??
      (event.event === 'subagent_stream_gap' ? undefined : journal?.sequence),
    timestamp,
    parent_event_id: metadata?.parent_event_id ?? undefined,
    requested_after: jsonNumber(payload.requested_after),
    available_from: payload.available_from === null ? null : jsonNumber(payload.available_from),
    latest_sequence: jsonNumber(payload.latest_sequence),
  };
}

function runtimeEventTimestamp(timestamp: string): number | undefined {
  const value = Date.parse(timestamp);
  return Number.isFinite(value) ? value : undefined;
}

/**
 * Translate durable TaskRuntime boundaries into the existing
 * realtime Subagent lifecycle stream. It restores the same GUI cards after a
 * page reload without introducing a second Subagent state machine.
 */
export function taskRuntimeSubagentExecutionEvents(
  run: TaskRun,
  events: readonly RuntimeTaskEvent[]
): ExecutionEvent[] {
  const projected: ExecutionEvent[] = [];
  for (const event of events) {
    if (event.run_id !== run.run_id) continue;
    const payload = jsonRecord(event.payload);
    if (event.event_type === 'tool_started' || event.event_type === 'tool_completed') {
      const execution = jsonString(payload?.execution_id);
      if (!execution) continue;
      const tool = subagentExecutionEventFromWire({
        workspace_id: run.workspace_id,
        conversation_id: run.conversation_id,
        run_id: run.run_id,
        scope: 'subagent',
        execution_id: execution,
        agent: null,
        event: event.event_type,
        payload,
        framework_event: null,
      });
      if (tool)
        projected.push({
          ...tool,
          event_id: `runtime:${event.seq}`,
          timestamp: event.timestamp,
          runtime_sequence: event.seq,
          runtime_replay: true,
        });
      continue;
    }
    if (event.event_type !== 'note') continue;
    const execution = jsonString(payload?.execution_id) ?? event.step_id;
    if (payload?.kind !== 'native_agent_event' || !execution) continue;
    const value = subagentExecutionEventFromWire({
      workspace_id: run.workspace_id,
      conversation_id: run.conversation_id,
      run_id: run.run_id,
      scope: 'subagent',
      execution_id: execution,
      agent: jsonString(payload.agent) ?? null,
      event: 'note',
      payload,
      framework_event: null,
    });
    if (value) projected.push({ ...value, runtime_sequence: event.seq, runtime_replay: true });
  }
  return projected;
}

/** 普通调用逐execution呈现，不能按已退役的节点attempt合并或隐藏旧调用。 */
export function latestSubagentRunsByTask(runs: readonly SubagentRunState[]): SubagentRunState[] {
  return [...runs];
}

/** 本次父运行与稳定存储 owner 各有来源；已捕获数据库见证不借用 GUI 代际。 */
export function ordinaryInvocationMatchesParent(
  call: AgentInvocation,
  parent: Pick<TaskRun, 'run_id' | 'workspace_id'>,
  database: { database_id: string; product_data_generation: string }
): boolean {
  return (
    call.parent_run_id === parent.run_id &&
    call.owner.scope_id === parent.workspace_id &&
    Boolean(call.owner.owner_run_id.trim() && call.owner.owner_conversation_id.trim()) &&
    Boolean(database.database_id.trim() && database.product_data_generation.trim()) &&
    call.owner.database_id === database.database_id &&
    call.owner.product_data_generation === database.product_data_generation &&
    call.owner.scope_generation === database.product_data_generation
  );
}

export function ingestOrdinaryInvocations(
  calls: readonly AgentInvocation[],
  scope: ProductDataScope,
  parent?: Pick<TaskRun, 'run_id' | 'workspace_id' | 'conversation_id'>
) {
  useSubagentRunStore.setState((state) => {
    const runs = { ...state.runs };
    for (const call of calls) {
      if (
        parent &&
        (call.parent_run_id !== parent.run_id || call.owner.scope_id !== parent.workspace_id)
      )
        continue;
      const key = subagentRunStoreKey(call.parent_run_id, call.execution_id);
      const old = runs[key];
      if (old?.invocation && BigInt(old.invocation.revision) > BigInt(call.revision)) continue;
      const status: SubagentStatus =
        call.status === 'settled' ? (call.outcome ?? 'unknown') : call.status;
      runs[key] = {
        ...old,
        subagentRunId: call.execution_id,
        runId: call.parent_run_id,
        workspaceId: call.owner.scope_id,
        conversationId: parent?.conversation_id ?? call.owner.owner_conversation_id,
        agent: call.agent_role,
        status,
        invocation: call,
        controlScope: { ...scope },
        startedAt: old?.startedAt ?? 0,
        agentSessionId: call.session_id,
        childConversationId: call.conversation_id,
        childTurnId: call.turn_id,
        childMessageId: old?.childMessageId,
        events: old?.events ?? [],
        usageEvents: old?.usageEvents ?? [],
      };
    }
    return { runs };
  });
}

function childInvocationTarget(ev: ExecutionEvent) {
  const metadata = ev.framework_event;
  if (!metadata || metadata.execution_id !== ev.subagent_run_id) return {};
  const target = {
    agentSessionId: metadata.agent_session_id,
    childConversationId: metadata.child_conversation_id,
    childTurnId: metadata.child_turn_id,
    childMessageId: metadata.child_message_id,
  };
  if (!Object.values(target).every((value) => typeof value === 'string' && value.trim())) return {};
  return target as {
    agentSessionId: string;
    childConversationId: string;
    childTurnId: string;
    childMessageId: string;
  };
}

export const useSubagentRunStore = create<SubagentRunStore>((set) => ({
  runs: {},
  readBinding: null,

  ingest: (ev) => {
    set((s) => {
      // TaskRuntime tool/thinking events share kind="subagent" on the wire but
      // belong to their dedicated stores. Keep this lifecycle log type-safe.
      if (!STORED_SUBAGENT_EVENTS.has(ev.event)) return s;
      if (ev.event === 'note' && !ev.agent_envelope && !ev.native_decode_error) return s;
      const id = ev.subagent_run_id;
      const storeKey = subagentRunStoreKey(ev.run_id, id);
      const prev = s.runs[storeKey];
      const newStatus = statusFromEvent(ev.event);
      const duplicate = prev?.events.findIndex(
        (candidate) =>
          (ev.event_id && candidate.event_id === ev.event_id) ||
          ((ev.runtime_replay || candidate.runtime_replay) &&
            ['tool_started', 'tool_completed'].includes(ev.event) &&
            candidate.event === ev.event &&
            candidate.call_id === ev.call_id)
      );
      const previousEvent =
        duplicate != null && duplicate >= 0 ? prev?.events[duplicate] : undefined;
      const upgradesPreview = previousEvent?.history_preview_only && !ev.history_preview_only;
      if (prev && duplicate != null && duplicate >= 0 && !upgradesPreview) {
        if (ev.runtime_sequence == null && ev.journal_sequence == null) return s;
        const events = prev.events.map((candidate, index) =>
          index === duplicate
            ? {
                ...ev,
                ...candidate,
                history_preview_only: candidate.history_preview_only,
                runtime_sequence: ev.runtime_sequence ?? candidate.runtime_sequence,
                runtime_replay: ev.runtime_replay ?? candidate.runtime_replay,
                journal_stream_id: ev.journal_stream_id ?? candidate.journal_stream_id,
                journal_sequence: ev.journal_sequence ?? candidate.journal_sequence,
                live_observed: ev.journal_sequence != null ? false : candidate.live_observed,
              }
            : candidate
        );
        return { runs: { ...s.runs, [storeKey]: { ...prev, events: orderNativeHistory(events) } } };
      }
      // Keep the original stale lifecycle fence while admitting unseen history.
      if (
        prev &&
        newStatus !== null &&
        !ev.runtime_replay &&
        ev.sequence != null &&
        prev.events.some(
          (candidate) =>
            candidate !== previousEvent &&
            candidate.stream_id === ev.stream_id &&
            candidate.sequence != null &&
            (compareNativeSequence(candidate.sequence, ev.sequence) ?? -1) >= 0
        )
      )
        return s;
      // Synthetic TaskRuntime recovery may settle before the canonical chat
      // replay arrives. It cannot be overwritten by another synthetic event,
      // but framework-sequenced history may still fill the timeline and enrich
      // the same terminal outcome.
      const previousTerminal = Boolean(
        prev && !['accepted', 'running', 'paused'].includes(prev.status)
      );
      const frameworkSequenced = Boolean(
        ev.framework_event || ev.agent_envelope || ev.runtime_replay || ev.native_decode_error
      );
      // gap 由应用投影而没有 framework_event；它补充读取完整性，不改写既有终态。
      if (previousTerminal && !frameworkSequenced && ev.event !== 'subagent_stream_gap') {
        return s;
      }
      const compatibleTerminal =
        !previousTerminal || newStatus === null || newStatus === prev?.status;
      // P1.0: capture conversation_id (present on run_started; carried via the
      // ExecutionEvent's index signature). Persists on the run record so
      // TaskRuntimePanel can group all inline subagent runs per conversation.
      const evConvId = ev.conversation_id as string | undefined;
      // Lazily create the run on first sight (any event may arrive first in
      // principle, though `started` normally does).
      const run: SubagentRunState = prev ?? {
        subagentRunId: id,
        runId: ev.run_id,
        workspaceId: ev.workspace_id,
        agent: ev.agent,
        parent: ev.parent,
        task: ev.task,
        mode: ev.mode,
        conversationId: evConvId,
        status: 'running',
        startedAt:
          typeof ev.started_at === 'number' && Number.isFinite(ev.started_at)
            ? ev.started_at
            : Date.now(),
        events: [],
        usageEvents: [],
      };
      // Append the event, capping the log.
      const olderSource =
        ev.sequence != null &&
        run.events.some(
          (candidate) =>
            candidate.stream_id === ev.stream_id &&
            candidate.sequence != null &&
            compareNativeSequence(candidate.sequence, ev.sequence) === 1
        );
      const incoming = {
        ...ev,
        journal_stream_id: ev.journal_stream_id ?? previousEvent?.journal_stream_id,
        journal_sequence: ev.journal_sequence ?? previousEvent?.journal_sequence,
        live_observed:
          ev.live_observed ??
          (!ev.runtime_replay &&
            ev.journal_sequence == null &&
            !olderSource &&
            Boolean(
              ev.agent_envelope ||
              ev.framework_event ||
              ['tool_started', 'tool_completed'].includes(ev.event)
            )),
      };
      const events = orderNativeHistory([
        ...run.events.filter((candidate) => candidate !== previousEvent),
        incoming,
      ]);
      if (events.length > MAX_EVENTS_PER_RUN) events.splice(0, events.length - MAX_EVENTS_PER_RUN);
      // Accumulate LLM usage events separately (uncapped, but bounded by the
      // number of model calls — typically small) for cache-diagnostics panels.
      const usageEvents = isCanonicalUsageEvent(ev)
        ? [...(run.usageEvents ?? []), ev]
        : run.usageEvents;
      const outcome =
        (compatibleTerminal ? terminalOutcome(ev, newStatus) : undefined) ?? run.outcome;
      const childTarget = childInvocationTarget(ev);
      const childTargetConflict =
        run.childTargetConflict ||
        (Object.keys(childTarget) as Array<keyof typeof childTarget>).some(
          (key) => run[key] !== undefined && run[key] !== childTarget[key]
        );
      const next: SubagentRunState = {
        ...run,
        ...(!childTargetConflict ? childTarget : {}),
        ...(childTargetConflict ? { childTargetConflict: true } : {}),
        workspaceId: ev.workspace_id || run.workspaceId,
        // Preserve any field present on the event (overwrites prev).
        parent: ev.parent ?? run.parent,
        task: ev.task ?? run.task,
        mode: ev.mode ?? run.mode,
        conversationId: evConvId ?? run.conversationId,
        status: compatibleTerminal ? (newStatus ?? run.status) : run.status,
        durationMs: ev.duration_ms ?? run.durationMs,
        tokensUsed: ev.tokens_used ?? run.tokensUsed,
        iterationCount: ev.iteration_count ?? run.iterationCount,
        finalOutput: compatibleTerminal ? (ev.output ?? run.finalOutput) : run.finalOutput,
        error: compatibleTerminal ? (ev.error ?? run.error) : run.error,
        promptSource: ev.prompt_source ?? run.promptSource,
        isolationRequested: ev.isolation_requested ?? run.isolationRequested,
        isolationObserved: ev.isolation_observed ?? run.isolationObserved,
        contextIn: ev.context_in ?? run.contextIn,
        returns: ev.returns ?? run.returns,
        messageId: ev.message_id ?? run.messageId,
        background: typeof ev.background === 'boolean' ? ev.background : run.background,
        outcome,
        usageEvents,
        hasStreamGap: run.hasStreamGap || ev.event === 'subagent_stream_gap',
        events,
      };
      return { runs: { ...s.runs, [storeKey]: next } };
    });
  },

  setReadBinding: (binding) => set({ readBinding: binding }),

  clear: () => set({ runs: {}, readBinding: null }),
}));

/** Shared live/replay ingress for the generated Rust execution contract. */
export function ingestSubagentExecEvent(
  event: GeneratedExecEvent,
  journal?: {
    event_id: string;
    stream_id: string;
    sequence: NativeSequence;
    timestamp: string;
    preview_only?: boolean;
  }
): void {
  const projected = subagentExecutionEventFromWire(event, journal);
  if (projected) {
    if (journal?.preview_only) projected.history_preview_only = true;
    useSubagentRunStore.getState().ingest(projected);
  }
}

export function ingestTaskRuntimeSubagentEvents(
  run: TaskRun,
  events: readonly RuntimeTaskEvent[]
): void {
  for (const event of taskRuntimeSubagentExecutionEvents(run, events)) {
    useSubagentRunStore.getState().ingest(event);
  }
}

/** Native observations never provide lifecycle status to statusFromEvent. */
export function nativeSubagentEnvelope(value: unknown): AgentEventEnvelope | undefined {
  const envelope = jsonRecord(value);
  const payload = jsonRecord(envelope?.payload);
  if (
    !envelope ||
    !payload ||
    typeof envelope.schema_version !== 'number' ||
    !Number.isSafeInteger(envelope.schema_version) ||
    typeof envelope.content_hash !== 'string' ||
    typeof envelope.timestamp !== 'string' ||
    typeof envelope.event_id !== 'string' ||
    typeof envelope.stream_id !== 'string' ||
    typeof envelope.turn_id !== 'string' ||
    typeof envelope.run_id !== 'string' ||
    typeof envelope.conversation_id !== 'string' ||
    typeof envelope.execution_id !== 'string' ||
    nativeSequence(envelope.sequence) === undefined
  )
    return undefined;
  const data = jsonRecord(payload.data);
  if (payload.type === 'assistant_message') {
    const block = jsonRecord(data?.block);
    if (
      !block ||
      typeof block.block_id !== 'string' ||
      typeof block.request_id !== 'string' ||
      typeof block.delta !== 'string' ||
      typeof block.complete !== 'boolean' ||
      !['reasoning', 'commentary', 'partial_answer', 'final_answer', 'unknown'].includes(
        String(block.phase)
      )
    )
      return undefined;
  } else if (payload.type === 'execution_status') {
    if (
      !data ||
      typeof data.execution_id !== 'string' ||
      ![
        'started',
        'waiting',
        'tool_pending',
        'candidate',
        'settled',
        'cancelled',
        'failed',
      ].includes(String(data.status)) ||
      (data.reason != null && typeof data.reason !== 'string')
    )
      return undefined;
  } else if (payload.type === 'error') {
    if (!data || typeof data.message !== 'string') return undefined;
  } else if (payload.type === 'final_answer') {
    if (typeof payload.data !== 'string') return undefined;
  } else if (payload.type !== 'cancelled') return undefined;
  return value as AgentEventEnvelope;
}

/** Stable presentation merge of original sequence facts, never execution scheduling. */
function orderNativeHistory(events: ExecutionEvent[]): ExecutionEvent[] {
  const links = events.map(() => new Set<number>());
  const incoming = events.map(() => 0);
  const connect = (from: number, to: number) => {
    const edges = links[from];
    if (from === to || edges.has(to)) return;
    edges.add(to);
    incoming[to] += 1;
  };
  const join = (indices: number[]) =>
    indices.forEach((id, index) => {
      if (index > 0) connect(indices[index - 1], id);
    });
  join(
    events.map((event, index) => (event.live_observed ? index : -1)).filter((index) => index >= 0)
  );
  join(
    events
      .map((event, index) => (event.runtime_sequence != null ? index : -1))
      .filter((index) => index >= 0)
      .sort((a, b) =>
        compareRuntimeSequence(events[a].runtime_sequence!, events[b].runtime_sequence!)
      )
  );
  const journalStreams = new Map<string, number[]>();
  events.forEach((event, index) => {
    if (event.journal_stream_id && event.journal_sequence != null) {
      journalStreams.set(event.journal_stream_id, [
        ...(journalStreams.get(event.journal_stream_id) ?? []),
        index,
      ]);
    }
  });
  journalStreams.forEach((indices) =>
    join(
      indices.sort(
        (a, b) => compareNativeSequence(events[a].journal_sequence, events[b].journal_sequence) ?? 0
      )
    )
  );
  const streams = new Map<string, number[]>();
  events.forEach((event, index) => {
    const envelope = event.agent_envelope ?? event.framework_event;
    if (!envelope) return;
    const key = JSON.stringify([envelope.stream_id, envelope.turn_id, envelope.execution_id]);
    streams.set(key, [...(streams.get(key) ?? []), index]);
  });
  streams.forEach((indices) =>
    join(
      indices.sort(
        (a, b) =>
          compareNativeSequence(
            (events[a].agent_envelope ?? events[a].framework_event)!.sequence,
            (events[b].agent_envelope ?? events[b].framework_event)!.sequence
          ) ?? 0
      )
    )
  );
  const ready = incoming.flatMap((count, index) => (count === 0 ? [index] : []));
  const ordered: ExecutionEvent[] = [];
  while (ready.length) {
    const index = ready.shift()!;
    ordered.push(events[index]);
    links[index].forEach((next) => {
      incoming[next] -= 1;
      if (incoming[next] !== 0) return;
      const place = ready.findIndex((value) => value > next);
      if (place < 0) ready.push(next);
      else ready.splice(place, 0, next);
    });
  }
  return ordered.length === events.length ? ordered : events;
}

function compareRuntimeSequence(left: string, right: string): number {
  if (!/^\d+$/.test(left) || !/^\d+$/.test(right)) return 0;
  const a = BigInt(left),
    b = BigInt(right);
  return a < b ? -1 : a > b ? 1 : 0;
}

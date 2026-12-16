import { sameNativeSequence } from '../lib/nativeSequence';
/**
 * Shared chat event handler — eliminates the ~120-line switch duplication
 * between useTauriChat and useWebSocket (Phase 6.3).
 *
 * Both transports produce the same logical events; this function contains the
 * single canonical dispatch logic.  Each transport hook calls handleChatEvent
 * with its own store/ref accessors.
 */

import { useChatStore } from '../stores/chatStore';
import { captureConversationView, useConversationStore } from '../stores/conversationStore';
import { useWorkspaceStore } from '../stores/workspaceStore';
import { productDataScope, sameProductDataScope } from '../lib/productDataScope';
import { conversationApi } from '../api/endpoints';
import { isHitlRequestIdentity } from '../types/api';
import {
  nativeSourceKey,
  recordBelongsToTurn,
  savedPresentationBySource,
  presentationRecordFromEnvelope,
} from '../lib/nativePresentation';
import {
  ingestSubagentExecEvent,
  subagentRunStoreKey,
  useSubagentRunStore,
} from '../stores/subagentRunStore';
import { useToastStore } from '../stores/toastStore';
import { useTaskRuntimeStore } from '../stores/taskRuntimeStore';
import type {
  AgentEvent,
  ChatEvent,
  ChatEventEnvelope,
  NativeTurnSource,
  SavedMessage,
  HitlRequestIdentity,
} from '../types/api';
import type { ExecEvent } from '../generated';

interface EventContext {
  assistantIdRef: React.MutableRefObject<string | null>;
  currentMessageKeyRef: React.MutableRefObject<string | null>;
  currentMessageIdRef: React.MutableRefObject<string | null>;
  isCancelledRef: React.MutableRefObject<boolean>;
  currentThinkingIdRef: React.MutableRefObject<string | null>;
  onInputLifecycle?: (workspaceId: string, conversationId: string) => void;
  onHitlCurrentChanged?: (workspaceId: string, conversationId: string) => void;
  captureProjection?: () => () => boolean;
}

export function currentGuiHitlEventIdentity(
  envelope: ChatEventEnvelope
): HitlRequestIdentity | null {
  const payload = envelope.payload;
  if (
    payload.source !== 'approval_request' &&
    payload.source !== 'input_request' &&
    payload.source !== 'selection_request' &&
    payload.source !== 'hitl_request_released'
  )
    return null;
  const identity = payload.event.identity;
  if (
    !isHitlRequestIdentity(identity) ||
    identity.scope.workspace_id !== envelope.workspace_id ||
    identity.scope.conversation_id !== envelope.conversation_id ||
    identity.scope.root_turn_id !== envelope.root_turn_id ||
    identity.scope.turn_id !== envelope.turn_id
  )
    return null;
  if (
    payload.source !== 'hitl_request_released' &&
    (payload.event.request_id !== identity.request_id ||
      payload.source !== `${identity.kind}_request`)
  )
    return null;
  return identity;
}

export function handleChatEventEnvelope(envelope: ChatEventEnvelope, ctx: EventContext): void {
  const payload = envelope.payload;
  if (
    payload.source === 'approval_request' ||
    payload.source === 'input_request' ||
    payload.source === 'selection_request' ||
    payload.source === 'hitl_request_released'
  ) {
    if (!currentGuiHitlEventIdentity(envelope)) return;
    const presentation = presentationRecordFromEnvelope(envelope);
    if (presentation) useChatStore.getState().recordNativePresentation(presentation);
  }
  switch (payload.source) {
    case 'agent': {
      const agent = payload.event;
      const messageId = ctx.assistantIdRef.current;
      if (
        messageId &&
        !ctx.isCancelledRef.current &&
        ctx.currentMessageKeyRef.current === envelope.root_turn_id &&
        agent.execution_id &&
        agent.conversation_id === envelope.conversation_id &&
        agent.turn_id === envelope.turn_id &&
        agent.message_id === envelope.message_id &&
        envelope.root_turn_id === envelope.message_id &&
        envelope.conversation_id
      ) {
        useChatStore.getState().observeTurnSource(messageId, {
          workspace_id: envelope.workspace_id,
          conversation_id: envelope.conversation_id,
          root_turn_id: envelope.root_turn_id,
          turn_id: envelope.turn_id,
          execution_id: agent.execution_id,
        });
      }
      const scope = JSON.stringify([
        envelope.workspace_id,
        envelope.conversation_id,
        envelope.root_turn_id,
        envelope.turn_id,
      ]);
      const at = Date.parse(envelope.timestamp);
      const activity = useChatStore.getState().activity;
      const ownsOperation =
        !ctx.isCancelledRef.current &&
        ctx.currentMessageKeyRef.current === envelope.root_turn_id &&
        (!activity?.scope || activity.scope === scope) &&
        Number.isFinite(at);
      // 重放保留原事件时刻；其它会话的frontier通知不推进当前操作时钟。
      if (ownsOperation) useChatStore.getState().noteActivityEvent(at);
      const presentation = presentationRecordFromEnvelope(envelope);
      if (presentation) useChatStore.getState().recordNativePresentation(presentation);
      const saveScope = JSON.stringify([
        envelope.workspace_id,
        envelope.conversation_id ?? envelope.root_turn_id,
      ]);
      const saveAlreadyObserved =
        useChatStore
          .getState()
          .transcriptSaves[saveScope]?.some((entry) => entry.eventId === agent.event_id) === true;
      handleAgentEvent(
        payload.event.payload,
        ctx,
        ownsOperation ? { at, scope, eventId: envelope.event_id } : undefined,
        payload.event.execution_id,
        payload.event.event_id,
        {
          rootTurnId: envelope.root_turn_id,
          timestamp: at,
          sequence: envelope.sequence,
          journalSource: { stream_id: envelope.stream_id, sequence: envelope.sequence },
          saveScope: JSON.stringify([
            envelope.workspace_id,
            envelope.conversation_id ?? envelope.root_turn_id,
          ]),
        }
      );
      if (
        messageId &&
        ownsOperation &&
        !saveAlreadyObserved &&
        agent.payload.type === 'transcript_projection_settlement'
      ) {
        const receipt = agent.payload.data;
        const admitted = useChatStore
          .getState()
          .transcriptSaves[saveScope]?.some((entry) => entry.eventId === agent.event_id);
        if (
          admitted &&
          receipt.status === 'settled' &&
          receipt.operation_id &&
          receipt.generation_id &&
          receipt.attempt > 0 &&
          receipt.error_class === null &&
          receipt.conversation_id === envelope.conversation_id
        ) {
          void refreshNativeChartsAfterSave(
            envelope,
            messageId,
            ctx.captureProjection?.() ?? captureConversationView()
          );
        }
      }
      break;
    }
    case 'turn_status': {
      const messageId = ctx.assistantIdRef.current;
      handleChatEvent({ type: 'run_status', status: payload.event.status }, ctx);
      if (messageId && payload.event.status === 'completed')
        void refreshNativeFinalPresentation(
          envelope,
          messageId,
          ctx.captureProjection?.() ?? captureConversationView()
        );
      break;
    }
    case 'execution_path':
      handleChatEvent({ type: 'execution_path', ...payload.event }, ctx);
      break;
    case 'interrupt':
      handleChatEvent({ type: 'interrupt_prompt', ...payload.event }, ctx);
      break;
    case 'input_lifecycle':
      if (envelope.conversation_id) {
        ctx.onInputLifecycle?.(envelope.workspace_id, envelope.conversation_id);
      }
      break;
    case 'approval_request':
      handleChatEvent({ type: 'approval_request', ...payload.event }, ctx);
      break;
    case 'input_request':
      handleChatEvent({ type: 'input_request', ...payload.event }, ctx);
      break;
    case 'selection_request':
      handleChatEvent({ type: 'selection_request', ...payload.event }, ctx);
      break;
    case 'hitl_request_released':
      handleChatEvent({ type: 'hitl_request_released', ...payload.event }, ctx);
      break;
    case 'context_compressed':
      handleChatEvent({ type: 'context_compressed', ...payload.event }, ctx);
      break;
    case 'command_cell_started':
      handleChatEvent(
        {
          type: 'notice',
          level: 'info',
          code: 'command_cell_started',
          message: `Command cell ${payload.event.cell.cell_id} started: ${payload.event.cell.name}`,
        },
        ctx
      );
      break;
    case 'command_cell_settled': {
      const cell = payload.event.cell;
      handleChatEvent(
        {
          type: 'notice',
          level: cell.phase === 'succeeded' ? 'info' : 'warning',
          code: 'command_cell_settled',
          message: `Command cell ${cell.cell_id} settled: ${cell.phase}`,
        },
        ctx
      );
      break;
    }
    case 'command_cell_watch_ready': {
      const result = payload.event.result;
      handleChatEvent(
        {
          type: 'notice',
          level: result.cell.phase === 'succeeded' ? 'info' : 'warning',
          code: 'command_cell_watch_ready',
          message: `Command cell watch ${result.receipt.execution_id}: cell ${result.cell.cell_id} ${result.cell.phase}`,
        },
        ctx
      );
      break;
    }
    case 'command_cell_watch_delivery_started':
    case 'command_cell_watch_acknowledged':
      break;
    case 'execution': {
      applyExecutionEvent(payload.event, envelope);
      const presentation = presentationRecordFromEnvelope(envelope);
      if (presentation) useChatStore.getState().recordNativePresentation(presentation);
      break;
    }
    default:
      assertNever(payload, 'chat driver event');
  }
}

/** One ingress for both live ChatEventEnvelope delivery and journal replay. */
export function applyExecutionEvent(
  event: ExecEvent,
  journal?: Pick<ChatEventEnvelope, 'event_id' | 'stream_id' | 'sequence' | 'timestamp'>
): void {
  if (event.scope === 'run' && event.event === 'run_started') {
    void useTaskRuntimeStore
      .getState()
      .loadByConversation(event.workspace_id, event.conversation_id)
      .catch((error) => console.warn('[ChatEvent] Failed to refresh TaskRun projection:', error));
    return;
  }
  if (event.scope !== 'subagent' || !event.execution_id) return;
  const key = subagentRunStoreKey(event.run_id, event.execution_id);
  const previous = useSubagentRunStore.getState().runs[key];
  ingestSubagentExecEvent(event, journal);
  const current = useSubagentRunStore.getState().runs[key];
  if (event.event === 'completed' && current?.background && previous?.status !== 'completed') {
    useToastStore
      .getState()
      .addToast('success', `Subagent ${current.agent || event.execution_id} 已完成`);
  }
}

function handleAgentEvent(
  event: AgentEvent,
  ctx: EventContext,
  observation?: { at: number; scope: string; eventId: string },
  executionId?: string | null,
  publicationEventId?: string,
  journal?: {
    rootTurnId: string;
    timestamp: number;
    sequence: number;
    saveScope: string;
    journalSource?: import('../types/api').NativeJournalCursor;
  }
): void {
  switch (event.type) {
    case 'execution_status': {
      const id = ctx.assistantIdRef.current;
      if (id && !ctx.isCancelledRef.current && executionId === event.data.execution_id)
        useChatStore.getState().observeExecutionStatus(id, event.data);
      if (
        observation &&
        event.data.phase === 'Thinking' &&
        (event.data.status === 'started' || event.data.status === 'waiting')
      ) {
        useChatStore
          .getState()
          .observeActivity(
            `request:${event.data.request_id ?? event.data.execution_id}`,
            '模型正在响应',
            observation.at,
            observation.scope
          );
      }
      // 执行观测（含Settled）不发布最终正文、不改变TaskRun或TurnStatus。
      break;
    }
    case 'assistant_message': {
      const id = ctx.assistantIdRef.current;
      if (id && !ctx.isCancelledRef.current) {
        useChatStore
          .getState()
          .appendAssistantBlock(
            id,
            event.data.block,
            executionId,
            publicationEventId,
            journal?.journalSource
          );
        if (
          observation &&
          useChatStore.getState().activity?.key !== `request:${event.data.block.request_id}`
        ) {
          useChatStore
            .getState()
            .observeActivity(
              `request:${event.data.block.request_id}`,
              '模型正在响应',
              observation.at,
              observation.scope
            );
        }
      }
      break;
    }
    case 'llm_usage':
      handleChatEvent({ type: 'llm_usage', ...event.data }, ctx);
      break;
    case 'context_compressed':
      handleChatEvent({ type: 'context_compressed', ...event.data }, ctx);
      break;
    case 'transcript_projection_settlement': {
      // 事实已由原journal发布；错误/取消后仍可呈现，但不能复活执行或重写正文。
      if (!publicationEventId || !journal) break;
      const store = useChatStore.getState();
      store.observeTranscriptSave(journal.saveScope, {
        eventId: publicationEventId,
        sequence: journal.sequence,
        timestamp: journal.timestamp,
        receipt: event.data,
      });
      break;
    }
    case 'tool_call':
      handleChatEvent({ type: 'run_status', status: 'using_tool' }, ctx);
      if (observation)
        useChatStore
          .getState()
          .observeActivity(
            `tool:${event.data.call_id}`,
            `执行工具 ${event.data.invocation.name}`,
            observation.at,
            observation.scope
          );
      break;
    case 'tool_batch_start':
      handleChatEvent({ type: 'tool_batch_start', tool_count: event.data.tool_count }, ctx);
      break;
    case 'tool_batch_end':
      handleChatEvent({ type: 'tool_batch_end' }, ctx);
      break;
    case 'chart':
      // 原envelope的图表已按只读引用保存；不再另添一个无身份副本。
      if (!publicationEventId || !journal?.journalSource || !executionId)
        handleChatEvent({ type: 'chart', spec: event.data.spec }, ctx);
      break;
    case 'final_answer':
      handleChatEvent({ type: 'final_answer', data: event.data, execution_id: executionId }, ctx);
      break;
    case 'cancelled':
      handleChatEvent({ type: 'cancelled' }, ctx);
      break;
    case 'error':
      if (event.data.failure.terminal_kind === 'cancelled') {
        handleChatEvent({ type: 'cancelled' }, ctx);
      } else {
        const message = `${event.data.source}: ${event.data.message}`;
        if (!ctx.assistantIdRef.current && publicationEventId && journal) {
          const store = useChatStore.getState();
          const alreadyVisible = store.messages.some(
            (item) => item.id === journal.rootTurnId && item.content.includes(`[Error] ${message}`)
          );
          if (!alreadyVisible)
            store.appendLocalAssistantNote(`[Error] ${message}`, {
              id: `journal-error:${publicationEventId}`,
              timestamp: journal.timestamp,
            });
        }
        handleChatEvent({ type: 'error', message }, ctx);
      }
      break;
    case 'budget_decision':
    case 'guard_triggered':
    case 'memory_recalled':
    case 'safety_notice':
    case 'parameter_error':
      handleChatEvent(
        {
          type: 'notice',
          level: 'info',
          code: event.type,
          message: JSON.stringify(event.data),
        },
        ctx
      );
      break;
    case 'tool_stream':
    case 'tool_result':
      // Tool facts are rendered from the already-persisted detail projection.
      break;
    default:
      assertNever(event, 'agent event');
  }
}

function assertNever(value: never, label: string): never {
  throw new Error(`Unsupported ${label}: ${JSON.stringify(value)}`);
}

export function handleChatEvent(event: ChatEvent, ctx: EventContext): void {
  const store = useChatStore.getState();

  switch (event.type) {
    case 'llm_usage': {
      // 更新上下文窗口占用快照（不作为聊天消息渲染，仅驱动 footer 指示器）。
      // 对齐 Claude Code statusline：用真实 prompt_tokens 表示当前上下文长度。
      // usage_reported=false 时不更新（避免闪 0 / 污染命中率）。
      if (event.usage_reported === false) {
        break;
      }
      store.setContextWindow({
        inputTokens: event.prompt_tokens,
        cachedTokens: event.cached_prompt_tokens,
        cacheCreationTokens: event.cache_creation_prompt_tokens,
        outputTokens: event.completion_tokens,
        usageReported: true,
      });
      store.recordUsage(event.prompt_tokens, event.cached_prompt_tokens);
      break;
    }
    case 'context_compressed': {
      // 方案 A：压缩后 Snapshot 置空，Accumulator 保留（会话级缓存率跨压缩）。
      store.clearContextWindow();
      break;
    }
    case 'tool_batch_start': {
      if (ctx.isCancelledRef.current) break;
      // 批次仅观测；真实summary→recordToolStart维护工具状态和顺序，不重开已结算stream。
      break;
    }
    case 'tool_batch_end': {
      if (ctx.isCancelledRef.current) break;
      // 工具顺序由真实summary started→recordToolStart维护；batch结束不制造完成事实。
      break;
    }
    case 'chart': {
      if (ctx.isCancelledRef.current) break;
      if (event.spec) store.addChartMessage(event.spec, ctx.assistantIdRef.current);
      break;
    }
    case 'final_answer': {
      if (ctx.isCancelledRef.current) break;
      store.clearHitlRequests();
      ctx.currentThinkingIdRef.current = null;
      const id = ctx.assistantIdRef.current;
      if (id) {
        store.applyFinalAnswer(id, event.data, event.execution_id);
      }
      break;
    }
    case 'hitl_request_released':
      // None releases this GUI reservation, not the paired business request.
      store.removeHitlRequest(event.identity, !event.outcome);
      if (event.identity.scope.workspace_id && event.identity.scope.conversation_id)
        ctx.onHitlCurrentChanged?.(
          event.identity.scope.workspace_id,
          event.identity.scope.conversation_id
        );
      break;
    case 'approval_request': {
      if (
        !isHitlRequestIdentity(event.identity) ||
        event.identity.request_id !== event.request_id ||
        event.identity.kind !== 'approval'
      )
        break;
      if (event.identity.scope.workspace_id && event.identity.scope.conversation_id)
        ctx.onHitlCurrentChanged?.(
          event.identity.scope.workspace_id,
          event.identity.scope.conversation_id
        );
      break;
    }
    case 'input_request': {
      if (
        !isHitlRequestIdentity(event.identity) ||
        event.identity.request_id !== event.request_id ||
        event.identity.kind !== 'input'
      )
        break;
      if (event.identity.scope.workspace_id && event.identity.scope.conversation_id)
        ctx.onHitlCurrentChanged?.(
          event.identity.scope.workspace_id,
          event.identity.scope.conversation_id
        );
      break;
    }
    case 'selection_request': {
      if (
        !isHitlRequestIdentity(event.identity) ||
        event.identity.request_id !== event.request_id ||
        event.identity.kind !== 'selection'
      )
        break;
      if (event.identity.scope.workspace_id && event.identity.scope.conversation_id)
        ctx.onHitlCurrentChanged?.(
          event.identity.scope.workspace_id,
          event.identity.scope.conversation_id
        );
      break;
    }
    case 'error': {
      ctx.isCancelledRef.current = true;
      if (ctx.assistantIdRef.current) {
        store.projectAssistantError(ctx.assistantIdRef.current, event.message);
      }
      break;
    }
    case 'cancelled': {
      // Reject late deltas, but leave lifecycle state and control refs intact
      // until the canonical turn_status fact closes the turn.
      ctx.isCancelledRef.current = true;
      break;
    }
    case 'run_status': {
      const terminal = ['completed', 'failed', 'cancelled'].includes(event.status);
      if (!ctx.isCancelledRef.current || terminal) {
        switch (event.status) {
          case 'idle':
          case 'running':
          case 'thinking':
          case 'using_tool':
          case 'waiting_approval':
          case 'waiting_input':
          case 'completed':
          case 'failed':
          case 'cancelled':
            store.setRunStatus(event.status);
            break;
          default:
            assertNever(event.status, 'chat run status');
        }
      }
      if (terminal) settleTurnProjection(store, ctx);
      break;
    }
    case 'notice': {
      if (ctx.isCancelledRef.current) break;
      const prefix =
        event.level === 'error' ? '[Error]' : event.level === 'warning' ? '[Warning]' : '[Info]';
      store.appendLocalAssistantNote(`${prefix} ${event.message}`);
      break;
    }
    case 'execution_path': {
      // 原执行路径已保存在后端 journal，作为内部诊断，不生成用户聊天气泡。
      break;
    }
    case 'interrupt_prompt': {
      // The typed send admission response owns the decision callback. This
      // journal event is replay evidence and must not create an actionless
      // duplicate dialog.
      break;
    }
  }
}

function settleTurnProjection(store: ReturnType<typeof useChatStore.getState>, ctx: EventContext) {
  store.clearHitlRequests();
  if (ctx.assistantIdRef.current) {
    store.settleAssistantMessage(ctx.assistantIdRef.current);
  }
  ctx.assistantIdRef.current = null;
  ctx.currentMessageKeyRef.current = null;
  ctx.currentMessageIdRef.current = null;
  ctx.isCancelledRef.current = false;
  ctx.currentThinkingIdRef.current = null;
}

/** 复用既有 conversation.get 的 publication 视图，不新建 transcript 或执行状态。 */
async function refreshNativeFinalPresentation(
  envelope: ChatEventEnvelope,
  messageId: string,
  canProject: () => boolean
) {
  const address = useConversationStore.getState();
  const ownsView = captureConversationView();
  const scope = productDataScope(useWorkspaceStore.getState().current);
  const message = useChatStore.getState().messages.find((entry) => entry.id === messageId);
  const status = message?.executionStatus;
  if (
    !envelope.conversation_id ||
    address.workspaceId !== envelope.workspace_id ||
    address.activeId !== envelope.conversation_id ||
    scope.workspaceId !== envelope.workspace_id ||
    !message?.finalAnswerConfirmed ||
    status?.status !== 'settled' ||
    message.finalAnswerExecutionId !== status.execution_id
  )
    return;
  try {
    const record = await conversationApi.get(envelope.workspace_id, envelope.conversation_id);
    const currentAddress = useConversationStore.getState();
    if (
      !canProject() ||
      !ownsView() ||
      currentAddress.workspaceId !== envelope.workspace_id ||
      currentAddress.activeId !== envelope.conversation_id ||
      !sameProductDataScope(scope, productDataScope(useWorkspaceStore.getState().current))
    )
      return;
    if (message?.turnSource)
      applyReadOnlyChartSupplement(record.messages, messageId, message.turnSource);
    const matches = record.messages.filter((entry) => {
      const source = entry.final_answer_source;
      return (
        entry.final_answer_confirmed &&
        source &&
        source.execution_id === status.execution_id &&
        source.request_id === status.request_id &&
        sameNativeSequence(source.sequence, status.sequence)
      );
    });
    const source = matches.length === 1 ? matches.at(0)?.final_answer_source : undefined;
    if (source) useChatStore.getState().applyFinalAnswerSource(messageId, source);
  } catch {
    // 来源缺失时保留普通消息；不能用同文或末块位置补造 candidate identity。
  }
}

/** 只消费Rust原journal/checkpoint的公开产物；不在前端解析ToolResult或重造Chart事件。 */
function applyReadOnlyChartSupplement(
  saved: SavedMessage[],
  messageId: string,
  source: NativeTurnSource
): void {
  const current = useChatStore.getState().messages.find((message) => message.id === messageId);
  if (!current?.turnSource || nativeSourceKey(current.turnSource) !== nativeSourceKey(source))
    return;
  const calls = (current.presentationRecords ?? []).filter(
    (record) =>
      recordBelongsToTurn(record, source) &&
      record.payload.kind === 'tool_call' &&
      record.payload.data.name === 'generate_chart'
  );
  if (calls.length === 0) return;
  const supplement = savedPresentationBySource(saved).get(nativeSourceKey(source));
  if (
    !supplement ||
    !calls.some((call) =>
      supplement.records.some(
        (record) =>
          record.payload.kind === 'tool_call' &&
          record.event_id === call.event_id &&
          record.content_hash === call.content_hash &&
          record.cursor.stream_id === call.cursor.stream_id &&
          sameNativeSequence(record.cursor.sequence, call.cursor.sequence) &&
          recordBelongsToTurn(record, source)
      )
    )
  )
    return;
  for (const record of supplement.records) {
    if (record.payload.kind === 'chart' && recordBelongsToTurn(record, source))
      useChatStore.getState().recordNativePresentation(record);
  }
}

async function refreshNativeChartsAfterSave(
  envelope: ChatEventEnvelope,
  messageId: string,
  canProject: () => boolean
): Promise<void> {
  const message = useChatStore.getState().messages.find((entry) => entry.id === messageId);
  const source = message?.turnSource;
  const address = useConversationStore.getState();
  const scope = productDataScope(useWorkspaceStore.getState().current);
  const ownsView = captureConversationView();
  if (
    !canProject() ||
    !source ||
    !envelope.conversation_id ||
    source.workspace_id !== envelope.workspace_id ||
    source.conversation_id !== envelope.conversation_id ||
    source.root_turn_id !== envelope.root_turn_id ||
    source.turn_id !== envelope.turn_id ||
    address.workspaceId !== envelope.workspace_id ||
    address.activeId !== envelope.conversation_id ||
    scope.workspaceId !== envelope.workspace_id ||
    !(message.presentationRecords ?? []).some(
      (record) =>
        recordBelongsToTurn(record, source) &&
        record.payload.kind === 'tool_call' &&
        record.payload.data.name === 'generate_chart'
    )
  )
    return;
  try {
    const record = await conversationApi.get(envelope.workspace_id, envelope.conversation_id);
    if (
      !canProject() ||
      !ownsView() ||
      !sameProductDataScope(scope, productDataScope(useWorkspaceStore.getState().current))
    )
      return;
    applyReadOnlyChartSupplement(record.messages, messageId, source);
  } catch {
    // 读取失败只保留原未恢复状态；后续原保存/最终确认可再次取同一原Supplement。
  }
}

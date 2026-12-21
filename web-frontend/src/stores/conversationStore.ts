import { forgetChatEventStream } from '../hooks/chatEventSequencer';
import type { TaskRun } from '../generated';
import { bindToolExecutionScope } from '../lib/toolExecutionScope';
import { isSubagentSession } from '../lib/conversationIdentity';
import { mergeResourceHistoryPage } from '../lib/resourceHistoryRead';
import { parseNativeHistoryJson } from '../lib/nativeHistoryJson';
import {
  verifyHistoryBody,
  nativeFragmentKey,
  mergeApprovedNativeFragment,
  verifiedNativeActivityRecord,
  type NativeDisplaySession,
} from '../lib/nativeHistoryRead';
import { restoredAgentInput } from '../lib/agentCommunication';
import { create } from 'zustand';
import { useChatStore } from './chatStore';
import {
  sessionApi,
  conversationApi,
  type ConversationForkRequest,
  type ConversationForkReceipt,
  type ProductDataScope,
} from '../api/endpoints';
import { useWorkspaceStore } from './workspaceStore';
import { productDataScope, sameProductDataScope } from '../lib/productDataScope';
import { errorMessage } from '../lib/tauri-bridge';
import { useToastStore } from './toastStore';
import { useToolExecutionStore } from './toolExecutionStore';
import { ingestSubagentExecEvent, useSubagentRunStore } from './subagentRunStore';
import { useTaskRuntimeStore } from './taskRuntimeStore';
import {
  assessPresentationRead,
  nativeSourceKey,
  nativeToolMessageBindings,
  savedPresentationBySource,
} from '../lib/nativePresentation';
import type { RuntimeReadStatus } from '../lib/conversationRuntimePresentation';
import { transcriptToolExecution } from '../types/api';
import { GLOBAL_WORKSPACE_ID, viewAddress, type ViewAddress } from '../lib/viewAddress';
import type {
  ChatMessage,
  ConversationHistoryPage,
  ConversationHistoryPageMeta,
  ConversationListItem,
  ConversationRestorePhase,
  ExecutionStep,
  SavedMessage,
  SideConversationEntry,
  TranscriptToolRecord,
  ToolExecution,
  ConversationHistoryMessageRef,
  HistoryMetadataNode,
  NativePresentationRecord,
  NativeHistoryActivityRead,
  NativeHistoryDisplayFragment,
} from '../types/api';

let listGeneration = 0;
let loadGeneration = 0;
let loadingConversationId: string | null = null;
const allowProjection = () => true;
const CONVERSATION_LIST_PAGE_SIZE = 50;
const nativeReadSessions = new Map<string, NativeDisplaySession>();
const nativeReadControllers = new Map<string, AbortController>();

function hydratePageToolSummaries(
  tools: readonly ToolExecution[],
  scope: ProductDataScope,
  conversationId: string,
  databaseId: string | undefined
): void {
  const local = tools.filter(
    (tool) => tool.workspace_id === scope.workspaceId && tool.conversation_id === conversationId
  );
  const bound = bindToolExecutionScope(local, scope, conversationId, databaseId);
  useToolExecutionStore.getState().hydrateConversation(scope.workspaceId, conversationId, bound);
}

function ingestHistoryActivities(records: readonly NativePresentationRecord[]): void {
  for (const record of records)
    if (record.payload.kind === 'subagent')
      ingestSubagentExecEvent(record.payload.data.event, {
        event_id: record.event_id,
        stream_id: record.cursor.stream_id,
        sequence: record.cursor.sequence,
        timestamp: record.timestamp,
      });
}

function cancelNativeReads(): void {
  for (const controller of nativeReadControllers.values()) controller.abort();
  nativeReadControllers.clear();
  nativeReadSessions.clear();
}

async function readVerifiedHistoryBody(
  scope: ProductDataScope,
  conversationId: string,
  reference: ConversationHistoryMessageRef,
  owns: () => boolean
): Promise<string> {
  let cursor: string | null = null;
  const parts: string[] = [];
  let bytes = 0n;
  const seen = new Set<string>();
  let complete = false;
  while (!complete) {
    const page = await conversationApi.historyContent(scope, conversationId, reference.ref, cursor);
    if (!owns()) throw new Error('历史读取已取消或归属变化');
    if (page.ref !== reference.ref || page.bytes !== reference.bytes)
      throw new Error('历史正文原引用发生变化');
    parts.push(page.content);
    bytes += BigInt(new TextEncoder().encode(page.content).byteLength);
    if (bytes > BigInt(reference.bytes)) throw new Error('历史正文超过原引用');
    complete = page.complete;
    if (complete) break;
    if (!page.next_cursor || seen.has(page.next_cursor) || !page.content)
      throw new Error('历史正文游标没有前进');
    cursor = page.next_cursor;
    seen.add(cursor);
  }
  const body = parts.join('');
  await verifyHistoryBody(body, reference);
  return body;
}

function primeDialogueBodies(messages: readonly ChatMessage[]): void {
  const latest = messages.at(-1);
  const latestInput = messages.findLast(
    (message) => message.role === 'user' && !message.internalAgent
  );
  const finalAnswer = messages.findLast((message) => message.finalAnswerConfirmed);
  for (const message of new Set([latest, latestInput, finalAnswer])) {
    if (message?.contentRef)
      void useConversationStore.getState().loadHistoryMessageContent(message.id);
  }
}

function primeNativeHistory(messages: readonly ChatMessage[]): void {
  const generation = loadGeneration;
  const pending = messages
    .filter((message) => message.nativeHistory?.state === 'unloaded')
    .reverse();
  const consume = async () => {
    for (let message = pending.shift(); message; message = pending.shift()) {
      if (loadGeneration !== generation) return;
      await useConversationStore.getState().loadNativeHistoryMessage(message.id);
    }
  };
  void Promise.allSettled([consume(), consume()]);
}

/**
 * 首屏与向前翻页的产品页大小。后端必须按稳定游标取这一页（索引定位），
 * 不允许整段读取后在内存里切片。
 */
export const HISTORY_PAGE_LIMIT = 50;

/**
 * 分页视图的内存上限。实时流式路径的 MAX_MESSAGES 保护不由本文件改写；
 * 历史视图按用户显式请求向前增长，达到本上限时停止继续读取并明确呈现，
 * 而不是静默丢弃已装载的页面或冒充"已到最早"。
 */
export const HISTORY_VIEW_MESSAGE_LIMIT = 1000;

/**
 * 分页读取状态。游标、快照与请求归属都绑定当前 workspace、会话和后端快照；
 * `restore` 与正文呈现相互独立：正文可读不等于模型上下文已恢复。
 */
export interface ConversationHistoryReadState {
  /** 本页读取所属会话；null 表示没有已装载的历史页。 */
  conversationId: string | null;
  workspaceId: string;
  /** Original first-page generation; a same-ID replacement must restore anew. */
  workspaceGeneration?: string;
  dialogueOnly?: boolean;
  viewGeneration?: number;
  /** 后端不透明快照身份；null 表示后端未提供分页边界（视为完整 transcript）。 */
  snapshotId: string | null;
  hasMore: boolean;
  /** 下一页排他游标，由后端生成；前端原样回传。 */
  nextBeforeId: string | null;
  pages: number;
  loadingOlder: boolean;
  /** 旧页读取失败信息；失败不清空已成功装载的页面。 */
  olderError: string | null;
  /** 后端快照与当前视图不一致：旧游标已失效，需要重新打开会话。 */
  snapshotStale: boolean;
  /** false 表示本页工具/子代理详情仍需按需读取，不能报告为完整历史。 */
  presentationComplete: boolean;
  pendingDetailCount: number;
  /** 达到视图内存上限后停止继续向前读取。 */
  windowLimited: boolean;
  /**
   * 已装载页面的最早展示身份。实时窗口裁剪或清理会改变可见首条，
   * 与游标链不再对应时必须停止继续合并，避免错序或缺页。
   */
  oldestMessageId: string | null;
  /** 正文呈现与模型上下文恢复是两个独立事实。 */
  restore: ConversationRestorePhase;
  restoreError: string | null;
}

export const initialHistoryReadState: ConversationHistoryReadState = {
  conversationId: null,
  workspaceId: GLOBAL_WORKSPACE_ID,
  snapshotId: null,
  hasMore: false,
  nextBeforeId: null,
  pages: 0,
  loadingOlder: false,
  olderError: null,
  snapshotStale: false,
  presentationComplete: true,
  pendingDetailCount: 0,
  windowLimited: false,
  oldestMessageId: null,
  restore: 'idle',
  restoreError: null,
};

/**
 * 把当前读取范围与完整性交给子智能体投影。
 *
 * 绑定必须与 reducer 的同一批复用同一 scope：范围不一致的旧绑定在
 * `readInputForScope` 里会退化为 loading，因此这里不需要额外清理时序。
 * 空白新会话显式绑定为 complete + 0 记录，避免顶部一直显示"同步中"。
 */
function bindSubagentRead(
  conversationId: string | null,
  status: RuntimeReadStatus,
  reasons: string[] = []
): void {
  const scope = productDataScope(useWorkspaceStore.getState().current);
  useSubagentRunStore.getState().setReadBinding({
    workspaceId: scope.workspaceId,
    workspaceGeneration: scope.workspaceGeneration,
    conversationId,
    status,
    reasons,
  });
}

// ── Types ──

export interface ConversationMeta {
  id: string;
  title: string;
  lastMessage: string;
  createdAt: number;
  updatedAt: number;
  /** Workspace this conversation belongs to */
  workspaceId?: string;
  /** Archived in EKO's workspace-scoped conversation projection. */
  archived?: boolean;
}

/** 创建弹窗的来源快照只约束前端准入和导航；后端仍拥有支线关系与首轮生命周期。 */
export interface SideConversationSource {
  scope: ProductDataScope;
  conversationId: string;
  conversationEpoch: number;
  navigationEpoch: number;
}

function conversationMeta(item: ConversationListItem, workspaceId: string): ConversationMeta {
  return {
    id: item.conversation_id,
    title: item.title ?? '',
    lastMessage: '',
    createdAt: new Date(item.created_at).getTime(),
    updatedAt: new Date(item.updated_at).getTime(),
    workspaceId,
    archived: item.archived ?? false,
  };
}

interface ConversationState {
  /** Workspace owning this list and active conversation projection. */
  workspaceId: string;
  /** All conversations sorted by updatedAt desc */
  conversations: ConversationMeta[];
  /** Offset for the next metadata page; null means the list is complete. */
  conversationListNextOffset: number | null;
  loadingMoreConversations: boolean;
  /** Durable parent/member projection from AgentRouter groups. */
  sideConversations: SideConversationEntry[];
  /** Conversation ids archived locally for the active workspace. */
  archivedConversationIds: string[];
  /** Currently active conversation ID */
  activeId: string | null;
  /** Increments for every explicit new-chat action, including null -> null transitions. */
  newConversationEpoch: number;
  /** 仅显式新建才重置输入框，选择工作空间时保留正在编辑的内容。 */
  taskDraftEpoch: number | null;
  /** Whether we're loading a conversation */
  isLoading: boolean;
  loadingId: string | null;
  /** Selected conversation whose transcript failed while current requests remain readable. */
  failedHistoryId: string | null;
  /** 有界历史分页状态；绑定当前 workspace、会话与后端快照。 */
  history: ConversationHistoryReadState;

  /** Initialize: load from backend */
  init: (workspaceId: string) => Promise<void>;
  /** Load the next bounded metadata page. */
  loadMoreConversations: () => Promise<void>;
  /** Immediately detach the visible conversation projection during a workspace transition. */
  detachForWorkspace: (workspaceId: string) => void;
  /** Save current chat messages as a conversation (upsert) */
  saveCurrent: (
    messages: ChatMessage[],
    onCreated?: (address: ViewAddress) => void
  ) => Promise<ViewAddress | null>;
  /** 仅本次已投影 transcript 时返回 true；包含上下文恢复失败后的只读历史。 */
  loadConversation: (
    id: string,
    canProject?: () => boolean,
    deferProjectionUntilRestored?: boolean,
    onProjected?: () => void,
    dialogue?: boolean
  ) => Promise<boolean>;
  refreshBackgroundDialogue: (
    scope: ProductDataScope,
    run: Pick<TaskRun, 'workspace_id' | 'conversation_id' | 'status' | 'root_message_id'>
  ) => Promise<boolean>;
  /** 保留已经显示的会话，撤销另一条尚未投影的选择；自身恢复仍保持加载。 */
  retainCurrentSelection: (id: string) => boolean;
  /**
   * 向前读取更早一页。用后端稳定身份合并，保持滚动锚点；
   * 失败保留已装载页面，可由 `retryEarlierHistory` 重试。
   */
  loadEarlierHistory: () => Promise<boolean>;
  /** 清除分页错误并重试上一游标；快照已失效时要求重新打开会话。 */
  retryEarlierHistory: () => Promise<boolean>;
  /** 按后端内容引用读取一条超大正文的全文。 */
  loadHistoryMessageContent: (messageId: string) => Promise<boolean>;
  loadNativeHistoryMessage: (messageId: string, all?: boolean) => Promise<boolean>;
  cancelNativeHistoryMessage: (messageId: string) => void;
  loadNativeHistoryActivity: (messageId: string, reference: string) => Promise<boolean>;
  cancelNativeHistoryActivity: (messageId: string, reference: string) => void;
  loadHistoryResource: (
    messageId: string,
    key: string,
    field?: { collection: 'parts' | 'attachments'; position: string; name: string }
  ) => Promise<boolean>;
  cancelHistoryResource: (messageId: string, key: string) => void;
  loadHistoryMessageDetails: (messageId: string) => Promise<boolean>;
  loadHistoryMetadataPage: (
    messageId: string,
    reference?: string,
    more?: boolean
  ) => Promise<boolean>;
  readHistoryMetadataValue: (
    messageId: string,
    reference: ConversationHistoryMessageRef
  ) => Promise<string | null>;
  /** Branch the canonical transcript immediately before one user turn. */
  branchCurrent: (messageId: string) => Promise<{
    id: string;
    targetContent: string;
    /** Ephemeral original target-view token; it grants no backend authority. */
    canSend: () => boolean;
  }>;
  /** Copy through a completed reply, refresh the list, and open the ordinary fork. */
  operationAnchor: (messageId: string) => import('../api/endpoints').ConversationOperationAnchor;
  forkCurrent: (
    fork: ConversationForkRequest,
    canOpen?: () => boolean
  ) => Promise<ConversationForkReceipt & { opened: boolean; open_error?: string }>;
  /** Create and immediately open a Side Conversation. */
  createSideConversation: (input: {
    requestId: string;
    prompt: string;
    title?: string;
    modelId?: string;
    source?: SideConversationSource;
    canProject?: () => boolean;
    onCreated?: (canProject: () => boolean) => void | Promise<void>;
  }) => Promise<SideConversationEntry>;
  /** Update one child-local model; null means inherit the primary model. */
  updateSideConversationModel: (conversationId: string, modelId: string | null) => Promise<void>;
  /** Retry the stable initial prompt after a synchronous launch failure. */
  retrySideConversation: (conversationId: string) => Promise<void>;
  /** Publish a rebuildable running hint until the backend lifecycle poll settles. */
  noteSideConversationTurnStarted: (conversationId: string) => void;
  /** Archive a conversation in the active workspace projection. */
  archiveConversation: (id: string) => Promise<void>;
  /** Restore an archived conversation. */
  restoreConversation: (id: string) => Promise<void>;
  /** Delete a conversation */
  deleteConversation: (id: string) => Promise<void>;
  /** Rename a conversation */
  renameConversation: (id: string, title: string, scope?: ProductDataScope) => Promise<void>;
  /** Start a brand new chat */
  startNew: () => Promise<void>;
  /** Clear current chat immediately without saving it */
  clearCurrent: () => Promise<void>;
  /** Get all conversations grouped by date */
  getGroupedConversations: () => ConversationGroup[];
}

// ── Date grouping ──

export interface ConversationGroup {
  label: string;
  conversations: ConversationMeta[];
}

function groupByDate(conversations: ConversationMeta[]): ConversationGroup[] {
  const now = new Date();
  const today = new Date(now.getFullYear(), now.getMonth(), now.getDate()).getTime();
  const yesterday = today - 86400000;
  const lastWeek = today - 7 * 86400000;
  const lastMonth = today - 30 * 86400000;

  const groups: { key: string; label: string; items: ConversationMeta[] }[] = [
    { key: 'today', label: 'Today', items: [] },
    { key: 'yesterday', label: 'Yesterday', items: [] },
    { key: 'week', label: 'Previous 7 Days', items: [] },
    { key: 'month', label: 'Previous 30 Days', items: [] },
    { key: 'older', label: 'Older', items: [] },
  ];

  for (const c of conversations) {
    if (c.updatedAt >= today) {
      groups[0].items.push(c);
    } else if (c.updatedAt >= yesterday) {
      groups[1].items.push(c);
    } else if (c.updatedAt >= lastWeek) {
      groups[2].items.push(c);
    } else if (c.updatedAt >= lastMonth) {
      groups[3].items.push(c);
    } else {
      groups[4].items.push(c);
    }
  }

  return groups
    .filter((g) => g.items.length > 0)
    .map((g) => ({ label: g.label, conversations: g.items }));
}

// ── Helpers ──

function generateId(): string {
  return `conv-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
}

function isTextAttachment(name: string, mimeType: string): boolean {
  if (
    mimeType.startsWith('text/') ||
    ['application/json', 'application/xml', 'application/yaml'].includes(mimeType)
  ) {
    return true;
  }
  const extension = name.split('.').pop()?.toLowerCase();
  return Boolean(
    extension &&
    [
      'txt',
      'log',
      'md',
      'markdown',
      'json',
      'xml',
      'yaml',
      'yml',
      'csv',
      'tsv',
      'rs',
      'py',
      'js',
      'ts',
      'tsx',
      'jsx',
      'go',
      'java',
      'c',
      'cpp',
      'h',
      'sh',
      'toml',
      'ini',
      'sql',
    ].includes(extension)
  );
}

export function chatMessagesToSaved(messages: ChatMessage[]): SavedMessage[] {
  const saved: SavedMessage[] = [];

  for (const m of messages) {
    // AgentRouter owns these observations; they must never become user input rows.
    if (m.agentInput) continue;
    // Save the main message
    const entry: SavedMessage = {
      message_id: m.id,
      role: m.role,
      created_at: new Date(m.timestamp).toISOString(),
      content: m.content,
      internal_agent: m.internalAgent,
      assistant_blocks: m.assistantBlocks,
      final_answer_confirmed: m.finalAnswerConfirmed,
      execution_status: m.executionStatus,
      final_answer_source: m.finalAnswerSource,
      turn_source: m.turnSource,
    };

    // Save execution steps (chronological order of thinking/tool interleaving)
    if (m.executionSteps && m.executionSteps.length > 0) {
      entry.execution_steps = m.executionSteps.map((s) =>
        s.type === 'assistant'
          ? { type: s.type, index: s.index }
          : { type: s.type, call_id: s.callId }
      );
    }

    // Save user-uploaded attachments (data URLs) so the message renders on reload
    if (m.attachments && m.attachments.length > 0) {
      entry.attachments = m.attachments.map((a) => ({
        name: a.name,
        mime_type: a.mime_type,
        // Large/pasted text is durably represented by the backend's canonical
        // message projection. Do not duplicate its body as a data URL in the
        // UI projection.
        url:
          isTextAttachment(a.name, a.mime_type) &&
          (a.source === 'paste' || a.url.length > 64 * 1024)
            ? ''
            : a.url,
        size: a.size,
        source: a.source,
      }));
    }

    saved.push(entry);
  }

  return saved;
}

function canonicalMessageTimestamp(message: SavedMessage): number {
  const timestamp = Date.parse(message.created_at);
  if (!Number.isFinite(timestamp)) throw new Error('会话消息缺少有效的原始时间');
  return timestamp;
}

export function restoredMessageId(
  conversationId: string,
  index: number,
  message: SavedMessage
): string {
  return message.message_id ?? `loaded-${conversationId}-${index}`;
}

/**
 * 分页消息身份：优先使用后端稳定的 `history_message_id`，其次沿用既有
 * `message_id`。页级键把同一页内的位置身份与其它页隔开，避免"第 3 条"
 * 在不同页里被当成同一条消息合并。
 */
export function restoredHistoryMessageId(
  conversationId: string,
  index: number,
  message: SavedMessage,
  pageKey: string | null
): string {
  const stable = message.history_message_id?.trim() || message.message_id?.trim();
  if (pageKey) return `history:${pageKey}:${stable ?? index}`;
  if (message.history_message_id?.trim()) return `history:${stable}`;
  return restoredMessageId(conversationId, index, message);
}

/** Restore display references without turning transcript text into runtime state. */
function restoreTranscriptTools(
  saved: SavedMessage[],
  messages: ChatMessage[],
  workspaceId: string,
  conversationId: string,
  tools: Readonly<Record<string, ToolExecution>>,
  nativeToolMessageIds: ReadonlyMap<string, string>,
  pageKey: string | null = null
): ChatMessage[] {
  const callCounts = new Map<string, number>();
  for (const message of saved) {
    for (const call of message.tool_calls ?? []) {
      callCounts.set(call.id, (callCounts.get(call.id) ?? 0) + 1);
    }
  }
  const resultMeta = saved.map((message) => {
    if (message.role !== 'tool' || !message.tool_result) return null;
    try {
      const value: unknown = JSON.parse(message.tool_result);
      if (!value || typeof value !== 'object') return null;
      const fields = value as Record<string, unknown>;
      return {
        callId: typeof fields.tool_call_id === 'string' ? fields.tool_call_id : undefined,
        name: typeof fields.name === 'string' ? fields.name : undefined,
      };
    } catch {
      return null;
    }
  });
  const pairedResults = new Set<number>();
  const byIndex = new Map<number, ChatMessage>();
  let visibleIndex = 0;
  saved.forEach((source, sourceIndex) => {
    if (source.role !== 'user' && source.role !== 'assistant') return;
    const message = messages.at(visibleIndex);
    visibleIndex += 1;
    if (!message) return;
    byIndex.set(sourceIndex, message);
    if (source.role !== 'assistant') return;
    const legacyOwner =
      !source.turn_source ||
      (source.turn_source.workspace_id === workspaceId &&
        source.turn_source.conversation_id === conversationId &&
        source.message_id === source.turn_source.root_turn_id)
        ? source.message_id
        : undefined;
    const existingIds = new Set([
      ...(message.executionSteps?.flatMap((step) => (step.type === 'tool' ? [step.callId] : [])) ??
        []),
    ]);
    const claimedReferences = new Set<string>();
    const records = (source.tool_calls ?? []).map((call, callIndex): TranscriptToolRecord => {
      const unique = callCounts.get(call.id) === 1;
      const record: TranscriptToolRecord = {
        canonicalDetailAvailable: source.canonical_detail_available,
        id: `transcript:${JSON.stringify(
          pageKey
            ? [pageKey, workspaceId, conversationId, sourceIndex, callIndex, call.id]
            : [workspaceId, conversationId, sourceIndex, callIndex, call.id]
        )}`,
        workspaceId,
        conversationId,
        messageId: nativeToolMessageIds.get(call.id) ?? legacyOwner,
        callId: call.id,
        callType: call.type,
        name: call.function.name,
        requestedArguments: call.function.arguments,
        identityAmbiguous: !unique,
      };
      const summary = transcriptToolExecution(record, tools);
      // An old opaque reference can identify a display row without proving its
      // runtime owner. Reusing that key never grants a terminal status.
      const matchingReferences = [...existingIds].filter((id) => {
        const referenced = tools[id];
        return (
          !claimedReferences.has(id) &&
          referenced &&
          referenced.workspace_id === workspaceId &&
          referenced.conversation_id === conversationId &&
          referenced.call_id === call.id &&
          referenced.name === call.function.name
        );
      });
      if (summary && existingIds.has(summary.id)) record.id = summary.id;
      else if (existingIds.has(call.id) && !claimedReferences.has(call.id)) record.id = call.id;
      else if (matchingReferences.length === 1) record.id = matchingReferences.at(0) ?? record.id;
      else if (summary) record.id = summary.id;
      if (existingIds.has(record.id)) claimedReferences.add(record.id);
      const resultIndexes: number[] = [];
      if (unique) {
        for (let index = sourceIndex + 1; index < saved.length; index += 1) {
          if (saved.at(index)?.role === 'user') break;
          const meta = resultMeta.at(index);
          if (meta?.callId === call.id && meta.name === call.function.name)
            resultIndexes.push(index);
        }
      }
      if (resultIndexes.length === 1) {
        const resultIndex = resultIndexes.at(0);
        if (resultIndex != null) {
          record.recordedOutput = saved.at(resultIndex)?.content ?? '';
          pairedResults.add(resultIndex);
        }
      }
      return record;
    });
    // Every retained reference gets the same message-bound status gate. A bare
    // execution key with no source owner must not bypass it through tools[id].
    for (const id of existingIds) {
      if (records.some((record) => record.id === id)) continue;
      const referenced = tools[id];
      const exactOwner =
        referenced &&
        legacyOwner &&
        referenced.workspace_id === workspaceId &&
        referenced.conversation_id === conversationId &&
        referenced.owner.kind === 'chat' &&
        referenced.owner.message_id === legacyOwner;
      records.push({
        canonicalDetailAvailable: source.canonical_detail_available,
        id,
        workspaceId,
        conversationId,
        messageId: legacyOwner,
        callId: exactOwner ? referenced.call_id : undefined,
        name: exactOwner ? referenced.name : undefined,
        identityAmbiguous: !exactOwner || (callCounts.get(referenced.call_id) ?? 0) > 1,
      });
    }
    message.transcriptTools = records;
    const missing = records.filter((record) => !existingIds.has(record.id));
    if (missing.length === 0) return;
    message.executionSteps = [
      ...(message.executionSteps ?? []),
      ...missing.map((record) => ({ type: 'tool' as const, callId: record.id })),
    ];
  });
  return saved.flatMap((source, sourceIndex) => {
    const message = byIndex.get(sourceIndex);
    if (message) return [message];
    if (source.role !== 'tool' || pairedResults.has(sourceIndex)) return [];
    const id = `transcript-result:${JSON.stringify(
      pageKey
        ? [pageKey, workspaceId, conversationId, sourceIndex]
        : [workspaceId, conversationId, sourceIndex]
    )}`;
    const meta = resultMeta.at(sourceIndex);
    return [
      {
        id,
        role: 'tool' as const,
        content: source.content ?? '',
        internalAgent: source.internal_agent ?? false,
        isStreaming: false,
        timestamp: canonicalMessageTimestamp(source),
        transcriptTools: [
          {
            canonicalDetailAvailable: source.canonical_detail_available,
            id,
            workspaceId,
            conversationId,
            callId: meta?.callId,
            name: meta?.name,
            recordedOutput: source.content ?? '',
            identityAmbiguous: true,
          },
        ],
      },
    ];
  });
}

function projectSideInitialPrompt(conversationId: string, messageId: string, prompt: string): void {
  if (useConversationStore.getState().activeId !== conversationId) return;
  const chatStore = useChatStore.getState();
  if (chatStore.messages.some((message) => message.id === messageId)) return;
  chatStore.replaceMessages([
    ...chatStore.messages,
    {
      id: messageId,
      role: 'user',
      content: prompt,
      timestamp: Date.now(),
    },
  ]);
}

/**
 * 把后端一页 SavedMessage 投影为展示消息。
 *
 * 首屏(`pageKey=null`)保持既有身份语义；更早页面用页级键隔离位置身份，
 * 因此同一 turn 出现在不同页时不会被误判成同一条消息。
 */
function projectSavedHistoryPage({
  saved,
  workspaceId,
  conversationId,
  tools,
  presentations,
  nativeBindings,
  pageKey,
  snapshotId,
  workspaceGeneration,
  dialogueOnly,
}: {
  saved: SavedMessage[];
  workspaceId: string;
  conversationId: string;
  tools: Readonly<Record<string, ToolExecution>>;
  presentations: ReturnType<typeof savedPresentationBySource>;
  nativeBindings: ReadonlyMap<string, string>;
  pageKey: string | null;
  snapshotId: string;
  workspaceGeneration: string;
  dialogueOnly?: boolean;
}): ChatMessage[] {
  const chatMessages: ChatMessage[] = saved
    .filter((message) => message.role === 'user' || message.role === 'assistant')
    .map((m, idx) => {
      const base: ChatMessage = {
        // 首屏用稳定身份（有后端 id 时），否则沿用会话 id + 索引；
        // 时间只读后端原始 created_at，不用加载时刻冒消息顺序。
        id: restoredHistoryMessageId(conversationId, idx, m, pageKey),
        dialogueHistory: dialogueOnly,
        role: m.role as 'user' | 'assistant',
        content: m.content || '',
        internalAgent: m.internal_agent ?? false,
        presentationRecords: m.turn_source
          ? presentations.get(nativeSourceKey(m.turn_source))?.records
          : undefined,
        presentationUnavailable:
          m.presentation_unavailable ||
          (m.turn_source && presentations.get(nativeSourceKey(m.turn_source)) === null) ||
          false,
        assistantBlocks: m.assistant_blocks,
        finalAnswerConfirmed: m.final_answer_confirmed,
        executionStatus: m.execution_status,
        finalAnswerSource: m.final_answer_source,
        turnSource: m.turn_source,
        canonicalDetailAvailable: m.canonical_detail_available,
        finalAnswerExecutionId: m.final_answer_confirmed
          ? (m.final_answer_source?.execution_id ?? m.execution_status?.execution_id)
          : undefined,
        isStreaming: false,
        // 会话时间只读原canonical行，来源payload的创建时间不覆盖接收顺序。
        timestamp: canonicalMessageTimestamp(m),
        ...(m.agent_input ? restoredAgentInput(m.agent_input, workspaceId, conversationId) : {}),
      };
      if (m.history_message_id) {
        base.historyMessageId = m.history_message_id;
        base.historySnapshotId = snapshotId;
        base.historyWorkspaceGeneration = workspaceGeneration;
      }
      if (m.native_message_info && m.native_display_ref) {
        base.nativeHistory = {
          displayRef: m.native_display_ref,
          cursor: null,
          state: 'unloaded',
          hasMore: true,
          error: null,
          pendingDetailCount: 1,
          parts: [],
          info: m.native_message_info,
        };
      }
      if (m.deferred_fields) {
        base.deferredHistoryFields = m.deferred_fields;
        base.metadataLoadState = 'unloaded';
      }
      // 超预算正文只有引用：正文为空不代表原消息为空，必须显式标为未加载。
      if (m.content_ref) {
        base.contentRef = m.content_ref;
        base.contentLoadState = 'unloaded';
      }

      // Restore chronological order using stable tool execution IDs.
      if (m.execution_steps && m.execution_steps.length > 0) {
        base.executionSteps = m.execution_steps.reduce<ExecutionStep[]>((steps, step) => {
          if (step.type === 'assistant' && step.index != null) {
            steps.push({ type: 'assistant', index: step.index });
          }
          if (step.type === 'tool' && step.call_id) {
            steps.push({ type: 'tool', callId: step.call_id });
          }
          return steps;
        }, []);
      }

      // Restore attachments (data URLs) so images/files render on reload.
      if (m.attachments && m.attachments.length > 0) {
        base.attachments = m.attachments.map((a) => ({
          name: a.name,
          mime_type: a.mime_type,
          url: a.url,
          size: a.size,
          source: a.source,
        }));
      }

      return base;
    });

  return restoreTranscriptTools(
    saved,
    chatMessages,
    workspaceId,
    conversationId,
    tools,
    nativeBindings,
    pageKey
  );
}

/** 只替换消息列表，保留实时/恢复标志：翻页不是一次新的历史装载。 */
function mergeOlderHistoryMessages(older: ChatMessage[]): { merged: ChatMessage[]; added: number } {
  const current = useChatStore.getState().messages;
  const seenIds = new Set(current.map((message) => message.id));
  // 页级展示身份各自独立，因此去重还要比对后端稳定消息身份，
  // 否则同一后端消息在首屏和旧页会出现两次。
  const seenHistoryIds = new Set(
    current.flatMap((message) => (message.historyMessageId ? [message.historyMessageId] : []))
  );
  const unique = older.filter((message) => {
    if (seenIds.has(message.id)) return false;
    if (message.historyMessageId && seenHistoryIds.has(message.historyMessageId)) return false;
    return true;
  });
  if (unique.length === 0) return { merged: current, added: 0 };
  const merged = [...unique, ...current];
  // replaceMessages 会重置实时标志、usage 与 HITL 队列（历史装载语义），
  // 翻页只需把更早消息插到前面，因此这里只更新消息数组。
  useChatStore.setState({ messages: merged });
  return { merged, added: unique.length };
}

/** 只更新一条已装载消息的正文状态；不触发历史装载或实时标志重置。 */
function updateHistoryMessage(
  messageId: string,
  patch: Partial<Pick<ChatMessage, 'content' | 'contentRef' | 'contentLoadState' | 'nativeHistory'>>
): void {
  const chatStore = useChatStore.getState();
  const index = chatStore.messages.findIndex((message) => message.id === messageId);
  if (index < 0) return;
  const messages = [...chatStore.messages];
  const current = messages[index];
  if (!current) return;
  messages[index] = { ...current, ...patch };
  useChatStore.setState({ messages });
}

function historyWindowFull(): boolean {
  return useChatStore.getState().messages.length >= HISTORY_VIEW_MESSAGE_LIMIT;
}

/** 分页失败与快照失效共用同一份可观察状态；不修改已装载的消息。 */
function historyFailurePatch(error: string, stale: boolean): Partial<ConversationHistoryReadState> {
  return {
    loadingOlder: false,
    olderError: error,
    snapshotStale: stale,
    // 快照失效时旧游标已不可继续使用；保留已装载页面但不谎称还能翻页。
    ...(stale ? { hasMore: false, nextBeforeId: null } : {}),
  };
}

function firstPageHistoryState(
  record: {
    conversation_id?: string;
    workspace_generation?: string;
    history?: ConversationHistoryPageMeta | null;
    dialogue_only?: boolean;
  },
  workspaceId: string,
  conversationId: string,
  restore: ConversationRestorePhase,
  restoreError: string | null = null,
  oldestMessageId: string | null = null
): ConversationHistoryReadState {
  const meta = record.history ?? null;
  const nextBeforeId = meta?.next_before_id ?? null;
  return {
    ...initialHistoryReadState,
    conversationId,
    workspaceId,
    workspaceGeneration: record.workspace_generation,
    dialogueOnly: record.dialogue_only,
    viewGeneration: loadGeneration,
    snapshotId: meta?.snapshot_id ?? null,
    // 有更多页但没有后端游标属于接口违约：不伪造可翻页状态。
    hasMore: Boolean(meta?.has_more && nextBeforeId != null),
    nextBeforeId,
    pages: 1,
    presentationComplete: meta?.presentation_complete ?? true,
    pendingDetailCount: meta?.pending_detail_count ?? 0,
    oldestMessageId,
    restore,
    restoreError,
  };
}

// ── Store ──

export const useConversationStore = create<ConversationState>((set, get) => ({
  workspaceId: GLOBAL_WORKSPACE_ID,
  conversations: [],
  conversationListNextOffset: null,
  loadingMoreConversations: false,
  sideConversations: [],
  archivedConversationIds: [],
  activeId: null,
  newConversationEpoch: 0,
  taskDraftEpoch: null,
  isLoading: false,
  loadingId: null,
  failedHistoryId: null,
  history: initialHistoryReadState,

  init: async (workspaceId: string) => {
    const generation = listGeneration + 1;
    listGeneration = generation;
    const sameWorkspace = get().workspaceId === workspaceId;
    if (!sameWorkspace) {
      loadGeneration += 1;
      cancelNativeReads();
      loadingConversationId = null;
      set({
        workspaceId,
        conversations: [],
        conversationListNextOffset: null,
        loadingMoreConversations: false,
        sideConversations: [],
        archivedConversationIds: [],
        isLoading: false,
      });
    } else {
      set({ workspaceId });
    }
    try {
      const page = await conversationApi.listPage(workspaceId, 0, CONVERSATION_LIST_PAGE_SIZE);
      if (generation !== listGeneration || get().workspaceId !== workspaceId) return;
      const previous = get();
      const preserveLoadedPages =
        sameWorkspace && previous.conversations.length > CONVERSATION_LIST_PAGE_SIZE;
      if (import.meta.env.DEV)
        console.debug('[conversationStore] init: loaded', page.items.length, 'conversations');
      const firstPage = page.items.map((item) => conversationMeta(item, workspaceId));
      const metasById = new Map(firstPage.map((item) => [item.id, item]));
      if (preserveLoadedPages) {
        for (const item of previous.conversations)
          metasById.set(item.id, metasById.get(item.id) ?? item);
      }
      const metas = [...metasById.values()].sort((a, b) => b.updatedAt - a.updatedAt);
      const activeId = get().activeId;
      const sideEntries = new Map(
        page.sideConversations.map((entry) => [entry.conversation_id, entry])
      );
      if (preserveLoadedPages) {
        for (const entry of previous.sideConversations)
          sideEntries.set(entry.conversation_id, sideEntries.get(entry.conversation_id) ?? entry);
      }
      const sideConversations = [...sideEntries.values()].map((entry) =>
        entry.conversation_id === activeId ? { ...entry, unread_count: 0 } : entry
      );
      set({
        conversations: metas,
        conversationListNextOffset:
          page.nextOffset ?? (preserveLoadedPages ? previous.conversationListNextOffset : null),
        sideConversations,
        archivedConversationIds: metas.filter((item) => item.archived).map((item) => item.id),
      });
      if (
        activeId &&
        page.sideConversations.some(
          (entry) => entry.conversation_id === activeId && entry.unread_count > 0
        )
      ) {
        void conversationApi.markSideViewed(workspaceId, activeId).catch((error) => {
          console.error('[conversationStore] mark Side Conversation viewed FAILED:', error);
        });
      }
    } catch (e) {
      console.error('[conversationStore] init FAILED:', e);
      if (generation === listGeneration && get().workspaceId === workspaceId) {
        set({
          conversations: [],
          conversationListNextOffset: null,
          loadingMoreConversations: false,
          sideConversations: [],
        });
      }
    }
  },

  loadMoreConversations: async () => {
    const state = get();
    const offset = state.conversationListNextOffset;
    if (offset === null || state.loadingMoreConversations) return;
    const workspaceId = state.workspaceId;
    const generation = listGeneration;
    set({ loadingMoreConversations: true });
    try {
      const page = await conversationApi.listPage(workspaceId, offset, CONVERSATION_LIST_PAGE_SIZE);
      if (
        generation !== listGeneration ||
        get().workspaceId !== workspaceId ||
        get().conversationListNextOffset !== offset
      )
        return;
      set((current) => {
        const metas = new Map(current.conversations.map((item) => [item.id, item]));
        for (const item of page.items) {
          const meta = conversationMeta(item, workspaceId);
          metas.set(meta.id, meta);
        }
        const sideEntries = new Map(
          current.sideConversations.map((entry) => [entry.conversation_id, entry])
        );
        for (const entry of page.sideConversations) sideEntries.set(entry.conversation_id, entry);
        const ordered = [...metas.values()].sort((a, b) => b.updatedAt - a.updatedAt);
        return {
          conversations: ordered,
          conversationListNextOffset: page.nextOffset,
          sideConversations: [...sideEntries.values()],
          archivedConversationIds: ordered.filter((item) => item.archived).map((item) => item.id),
        };
      });
    } catch (error) {
      console.error('[conversationStore] loading more conversations FAILED:', error);
    } finally {
      if (generation === listGeneration && get().workspaceId === workspaceId)
        set({ loadingMoreConversations: false });
    }
  },

  detachForWorkspace: (workspaceId: string) => {
    listGeneration += 1;
    loadGeneration += 1;
    cancelNativeReads();
    loadingConversationId = null;
    // 切工作区等于丢弃上一个 generation 的展示集合，避免旧会话记录被新范围统计。
    useSubagentRunStore.getState().clear();
    bindSubagentRead(null, 'complete');
    set((state) => ({
      workspaceId,
      conversations: [],
      conversationListNextOffset: null,
      loadingMoreConversations: false,
      sideConversations: [],
      archivedConversationIds: [],
      activeId: null,
      newConversationEpoch: state.newConversationEpoch + 1,
      isLoading: false,
      loadingId: null,
      failedHistoryId: null,
      history: initialHistoryReadState,
    }));
  },

  saveCurrent: async (messages: ChatMessage[], onCreated?: (address: ViewAddress) => void) => {
    const activeId = get().activeId;
    const workspaceId = get().workspaceId;
    const originalScope = productDataScope(useWorkspaceStore.getState().current);
    const originalLoadGeneration = loadGeneration;
    const originalNewConversationEpoch = get().newConversationEpoch;
    if (messages.length === 0) return null;
    let savedId = activeId;

    const firstUserMsg = messages.find(
      (m) => m.role === 'user' && !m.internalAgent && !m.agentInput
    );
    // A received observation cannot create or rename a conversation as if the user submitted it.
    if (!firstUserMsg) return activeId ? viewAddress(workspaceId, activeId) : null;
    if (import.meta.env.DEV)
      console.debug('[saveCurrent] activeId:', activeId, 'msgCount:', messages.length);

    try {
      if (!activeId) {
        // Create new
        const newId = generateId();
        const res = await conversationApi.save(workspaceId, {
          id: newId,
          title: '新对话',
          firstInput: firstUserMsg.content,
          workspaceGeneration: originalScope.workspaceGeneration,
          // The Agent backend is the sole transcript writer. Creating the
          // conversation before dispatch only establishes its stable identity.
          messages: [],
        });
        if (import.meta.env.DEV) console.debug('[saveCurrent] save result:', res, 'newId:', newId);
        if (!res?.id || typeof res.id !== 'string')
          throw new Error('Conversation save did not return its identity');
        savedId = res.id;
        // The save belongs to its original address even when selection moved.
        // Only its original view may adopt the newly created identity.
        const ownsCreation = () =>
          get().workspaceId === workspaceId &&
          get().activeId === activeId &&
          loadGeneration === originalLoadGeneration &&
          get().newConversationEpoch === originalNewConversationEpoch &&
          sameProductDataScope(
            originalScope,
            productDataScope(useWorkspaceStore.getState().current)
          );
        if (ownsCreation()) {
          // Let the original sender bind its existing admission before the
          // selection effect observes this one legitimate null-to-id change.
          // A view observer failure cannot undo the successful canonical save.
          try {
            onCreated?.(viewAddress(workspaceId, savedId));
          } catch (error) {
            console.error('[saveCurrent] identity observer FAILED:', error);
          }
          // 新记录在分发首轮前创建且没有历史；身份接纳时同时绑定读取范围。
          // observer 也可能导航或新建草稿，不能让旧创建回执覆盖它。
          if (ownsCreation()) {
            bindSubagentRead(savedId, 'complete');
            set({ activeId: savedId, history: initialHistoryReadState });
          }
        }
      }
    } catch (e) {
      console.error('[saveCurrent] FAILED:', e);
      return null; // Don't attempt list refresh if save failed
    }
    if (!savedId) return null;
    const savedAddress = viewAddress(workspaceId, savedId);
    if (get().workspaceId !== workspaceId) return savedAddress;

    // Refresh list (best-effort, must not throw)
    const refreshGeneration = listGeneration;
    try {
      const page = await conversationApi.listPage(workspaceId, 0, CONVERSATION_LIST_PAGE_SIZE);
      if (
        get().workspaceId !== workspaceId ||
        listGeneration !== refreshGeneration ||
        !sameProductDataScope(originalScope, productDataScope(useWorkspaceStore.getState().current))
      )
        return savedAddress;
      if (import.meta.env.DEV)
        console.debug('[saveCurrent] refreshed list:', page.items.length, 'conversations');
      const current = get();
      const metasById = new Map(
        page.items.map((item) => {
          const meta = conversationMeta(item, workspaceId);
          return [meta.id, meta] as const;
        })
      );
      if (current.conversations.length > CONVERSATION_LIST_PAGE_SIZE) {
        for (const meta of current.conversations)
          metasById.set(meta.id, metasById.get(meta.id) ?? meta);
      }
      const metas = [...metasById.values()].sort((a, b) => b.updatedAt - a.updatedAt);
      set({
        conversations: metas,
        conversationListNextOffset: page.nextOffset ?? current.conversationListNextOffset,
        archivedConversationIds: metas.filter((item) => item.archived).map((item) => item.id),
      });
    } catch (e) {
      console.error('[saveCurrent] refresh FAILED:', e);
    }
    return savedAddress;
  },

  retainCurrentSelection: (id: string) => {
    const state = get();
    if (state.activeId !== id) return false;
    if (state.loadingId === id) return true;
    // 可读历史可以保留。快照失效或恢复失败时，重新选择会话会重新取首屏。
    if (
      useChatStore.getState().isHistoryView &&
      (state.history.snapshotStale || state.history.restore === 'failed')
    )
      return false;
    if (state.loadingId !== null || state.failedHistoryId !== null) {
      loadGeneration += 1;
      cancelNativeReads();
      loadingConversationId = null;
      set({
        isLoading: false,
        loadingId: null,
        failedHistoryId: null,
        history: {
          ...state.history,
          ...(state.history.restore === 'restoring' && { restore: 'idle' }),
        },
      });
    }
    return true;
  },

  loadEarlierHistory: async () => {
    const state = get();
    const history = state.history;
    const conversationId = state.activeId;
    const workspaceId = state.workspaceId;
    // 只有当前视图自己的、未失效的游标才能继续向前读取；并发与重复点击在这里收敛。
    if (!conversationId || !history.hasMore || history.loadingOlder) return false;
    if (history.conversationId !== conversationId || history.workspaceId !== workspaceId)
      return false;
    if (history.snapshotStale || history.nextBeforeId == null) return false;
    const visibleOldest = useChatStore.getState().messages.at(0)?.id ?? null;
    if (history.oldestMessageId != null && visibleOldest !== history.oldestMessageId) {
      // 实时窗口裁剪/清理已改写可见前缀：此时合并会更早页面会造成缺页或错序。
      set({
        history: {
          ...history,
          loadingOlder: false,
          hasMore: false,
          nextBeforeId: null,
          oldestMessageId: null,
          olderError: '当前视图已不含已装载的最早页面，请重新打开会话后继续读取',
        },
      });
      return false;
    }
    if (historyWindowFull()) {
      set({
        history: {
          ...history,
          loadingOlder: false,
          hasMore: false,
          windowLimited: true,
          // 上限有专门的呈现行，不再叠加一条可重试错误。
          olderError: null,
        },
      });
      return false;
    }
    const generation = loadGeneration;
    const scope = productDataScope(useWorkspaceStore.getState().current);
    const snapshotId = history.snapshotId;
    const before = history.nextBeforeId;
    // 页级键把本页位置身份与首屏、其它页隔开。
    const pageKey = `page:${snapshotId ?? 'legacy'}:${before}`;
    const ownsRequest = () =>
      generation === loadGeneration &&
      get().workspaceId === workspaceId &&
      get().activeId === conversationId &&
      sameProductDataScope(scope, productDataScope(useWorkspaceStore.getState().current));
    set({ history: { ...history, loadingOlder: true, olderError: null } });
    try {
      const page: ConversationHistoryPage = await conversationApi.historyPage(
        scope,
        conversationId,
        {
          snapshotId: snapshotId ?? '',
          before,
          limit: HISTORY_PAGE_LIMIT,
          ...(history.dialogueOnly && { dialogue: true }),
        }
      );
      // 迟到的旧页（切换会话/工作区/A→B→A）不得改写当前视图。
      if (!ownsRequest()) return false;
      const current = get().history;
      if (
        page.conversation_id !== conversationId ||
        page.workspace_id !== workspaceId ||
        page.workspace_generation !== scope.workspaceGeneration ||
        (snapshotId != null && page.snapshot_id !== snapshotId)
      ) {
        set({
          history: {
            ...current,
            ...historyFailurePatch('历史快照已变化，请重新打开会话以继续读取', true),
          },
        });
        return false;
      }
      hydratePageToolSummaries(page.tool_summaries, scope, conversationId, page.database_id);
      const presentations = savedPresentationBySource(page.messages);
      const nativeBindings = nativeToolMessageBindings(
        page.messages,
        presentations,
        workspaceId,
        conversationId
      );
      for (const value of presentations.values()) {
        for (const entry of value?.records ?? []) {
          if (entry.payload.kind === 'subagent')
            ingestSubagentExecEvent(entry.payload.data.event, {
              event_id: entry.event_id,
              stream_id: entry.cursor.stream_id,
              sequence: entry.cursor.sequence,
              timestamp: entry.timestamp,
            });
        }
      }
      const older = projectSavedHistoryPage({
        saved: page.messages,
        workspaceId,
        conversationId,
        tools: useToolExecutionStore.getState().tools,
        presentations,
        nativeBindings,
        pageKey,
        snapshotId: page.snapshot_id,
        workspaceGeneration: page.workspace_generation,
        dialogueOnly: page.dialogue_only,
      });
      const { merged } = mergeOlderHistoryMessages(older);
      if (!page.dialogue_only) primeNativeHistory(older);
      const cursorMissing = page.has_more && page.next_before_id == null;
      const currentHistory = get().history;
      set({
        history: {
          ...currentHistory,
          conversationId,
          workspaceId,
          snapshotId: page.snapshot_id,
          pages: currentHistory.pages + 1,
          hasMore: Boolean(page.has_more && page.next_before_id != null),
          nextBeforeId: page.next_before_id ?? null,
          loadingOlder: false,
          olderError: cursorMissing ? '后端未返回分页游标，已停止继续读取' : null,
          snapshotStale: false,
          // 任一已装载页不完整，整个已装载历史就不能自称为完整。
          presentationComplete:
            currentHistory.presentationComplete && (page.presentation_complete ?? true),
          pendingDetailCount: currentHistory.pendingDetailCount + (page.pending_detail_count ?? 0),
          oldestMessageId: merged.at(0)?.id ?? currentHistory.oldestMessageId,
        },
      });
      return true;
    } catch (error) {
      if (!ownsRequest()) return false;
      const current = get().history;
      set({
        history: {
          ...current,
          ...historyFailurePatch(errorMessage(error), false),
        },
      });
      return false;
    }
  },

  retryEarlierHistory: async () => {
    const history = get().history;
    // 快照已失效时旧游标不可复用，必须重新打开会话。
    if (!history.olderError || history.snapshotStale) return false;
    set({ history: { ...history, olderError: null } });
    return get().loadEarlierHistory();
  },

  loadHistoryMessageContent: async (messageId) => {
    const state = get();
    const conversationId = state.activeId;
    const workspaceId = state.workspaceId;
    if (!conversationId) return false;
    const target = useChatStore.getState().messages.find((message) => message.id === messageId);
    const descriptor = target?.contentRef;
    const ref = descriptor?.ref;
    if (!target || !descriptor || !ref) return false;
    if (target.contentLoadState === 'loading' || target.contentLoadState === 'loaded') return false;
    const generation = loadGeneration;
    const scope = productDataScope(useWorkspaceStore.getState().current);
    const ownsRequest = () => {
      const current = useChatStore.getState().messages.find((message) => message.id === messageId);
      return Boolean(
        current &&
        !current.isStreaming &&
        current.historySnapshotId === target.historySnapshotId &&
        current.contentRef === descriptor &&
        current.content === target.content &&
        (target.dialogueHistory ||
          (current.assistantBlocks === target.assistantBlocks &&
            current.executionStatus === target.executionStatus &&
            current.finalAnswerSource === target.finalAnswerSource)) &&
        generation === loadGeneration &&
        get().workspaceId === workspaceId &&
        get().activeId === conversationId &&
        sameProductDataScope(scope, productDataScope(useWorkspaceStore.getState().current))
      );
    };
    if (target.isStreaming) return false;
    updateHistoryMessage(messageId, { contentLoadState: 'loading' });
    try {
      let content = '';
      let cursor: string | null = null;
      let complete = false;
      const seenCursors = new Set<string>();
      let receivedBytes = 0n;
      const expectedBytes = descriptor.bytes;
      if (!/^(0|[1-9]\d*)$/.test(expectedBytes))
        throw new Error('历史正文长度不是精确十进制字符串');
      while (!complete) {
        const page = await conversationApi.historyContent(scope, conversationId, ref, cursor);
        if (!ownsRequest()) return false;
        if (page.ref !== ref || page.bytes !== expectedBytes)
          throw new Error('历史正文引用或长度与请求不一致');
        receivedBytes += BigInt(new TextEncoder().encode(page.content).byteLength);
        if (receivedBytes > BigInt(expectedBytes)) throw new Error('历史正文超过原引用长度');
        content += page.content;
        complete = page.complete;
        cursor = page.next_cursor ?? null;
        if (!complete && (!cursor || seenCursors.has(cursor) || page.content.length === 0))
          throw new Error('历史正文分页没有前进');
        if (cursor) seenCursors.add(cursor);
      }
      if (receivedBytes !== BigInt(expectedBytes)) throw new Error('历史正文没有闭合原引用长度');
      if (descriptor.sha256) {
        // 本机数据库损坏也可能保留合法文本与长度；完整读取后再核对原摘要。
        const digest = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(content));
        const actual = Array.from(new Uint8Array(digest), (byte) =>
          byte.toString(16).padStart(2, '0')
        ).join('');
        if (actual !== descriptor.sha256) throw new Error('历史正文摘要与原引用不一致');
      }
      if (!ownsRequest()) return false;
      const current = useChatStore.getState().messages.find((message) => message.id === messageId);
      const resource = current?.nativeHistory?.resources?.find(
        (item) =>
          item.page.display_content_kind === 'authoritative' &&
          item.page.content_ref?.ref === descriptor.ref
      );
      if (current && resource) {
        const projected = mergeResourceHistoryPage(current, resource.page, content);
        updateHistoryMessage(messageId, {
          content,
          contentLoadState: 'loaded',
          nativeHistory: projected.nativeHistory,
        });
      } else updateHistoryMessage(messageId, { content, contentLoadState: 'loaded' });
      return true;
    } catch (error) {
      if (ownsRequest()) {
        updateHistoryMessage(messageId, { contentLoadState: 'failed' });
        useToastStore.getState().addToast('error', '读取完整正文失败，请重试');
        console.error('[conversationStore] 历史正文读取失败:', error);
      }
      return false;
    }
  },

  cancelNativeHistoryMessage: (messageId) => {
    nativeReadControllers.get(messageId)?.abort();
    const messages = useChatStore.getState().messages.map((message) =>
      message.id === messageId && message.nativeHistory
        ? {
            ...message,
            nativeHistory: {
              ...message.nativeHistory,
              state: message.nativeHistory.cursor ? ('partial' as const) : ('unloaded' as const),
            },
          }
        : message
    );
    useChatStore.setState({ messages });
  },

  loadNativeHistoryMessage: async (messageId, all = false) => {
    const target = useChatStore.getState().messages.find((message) => message.id === messageId);
    const history = target?.nativeHistory;
    const conversationId = get().activeId;
    const workspaceId = get().workspaceId;
    if (
      !target ||
      !history ||
      !conversationId ||
      !target.historyMessageId ||
      !target.historySnapshotId ||
      !target.historyWorkspaceGeneration ||
      history.state === 'loading' ||
      history.state === 'loaded' ||
      target.isStreaming
    )
      return false;
    const generation = loadGeneration;
    const scope = { workspaceId, workspaceGeneration: target.historyWorkspaceGeneration };
    const controller = new AbortController();
    nativeReadControllers.set(messageId, controller);
    let observedProjection = target;
    const ownsScope = () =>
      generation === loadGeneration &&
      get().activeId === conversationId &&
      get().workspaceId === workspaceId &&
      sameProductDataScope(scope, productDataScope(useWorkspaceStore.getState().current));
    const owns = () => {
      const current = useChatStore.getState().messages.find((message) => message.id === messageId);
      return Boolean(
        !controller.signal.aborted &&
        ownsScope() &&
        current &&
        !current.isStreaming &&
        current.historySnapshotId === target.historySnapshotId &&
        current.nativeHistory?.displayRef === history.displayRef &&
        (current.content === observedProjection.content ||
          (target.dialogueHistory &&
            current.contentRef === target.contentRef &&
            current.contentLoadState === 'loaded')) &&
        current.assistantBlocks === observedProjection.assistantBlocks &&
        current.executionStatus === observedProjection.executionStatus &&
        current.finalAnswerConfirmed === observedProjection.finalAnswerConfirmed &&
        current.finalAnswerSource === observedProjection.finalAnswerSource
      );
    };
    const sessionKey = JSON.stringify([
      generation,
      workspaceId,
      conversationId,
      target.historySnapshotId,
      messageId,
    ]);
    let session = nativeReadSessions.get(sessionKey) ?? {
      applied: new Set<string>(),
      cursors: new Set<string>(),
    };
    let requestCursor = history.cursor;
    if (requestCursor === null) session = { ...session, cursors: new Set<string>() };
    const publishState = (
      state: NonNullable<ChatMessage['nativeHistory']>['state'],
      error: string | null = null
    ) => {
      useChatStore.setState({
        messages: useChatStore
          .getState()
          .messages.map((message) =>
            message.id === messageId && message.nativeHistory
              ? { ...message, nativeHistory: { ...message.nativeHistory, state, error } }
              : message
          ),
      });
    };
    publishState('loading');
    try {
      do {
        const page = await conversationApi.nativeDisplayPage(
          scope,
          conversationId,
          {
            snapshotId: target.historySnapshotId,
            historyMessageId: target.historyMessageId,
            displayRef: history.displayRef,
            cursor: requestCursor,
          },
          controller.signal
        );
        if (!owns()) return false;
        if (
          page.workspace_id !== workspaceId ||
          page.workspace_generation !== scope.workspaceGeneration ||
          page.conversation_id !== conversationId ||
          page.snapshot_id !== target.historySnapshotId ||
          page.history_message_id !== target.historyMessageId ||
          page.native_display_ref !== history.displayRef ||
          !Array.isArray(page.fragments) ||
          !Array.isArray(page.tool_summaries)
        )
          throw new Error('原生展示页不属于原消息快照');
        const current = useChatStore
          .getState()
          .messages.find((message) => message.id === messageId);
        if (!current?.nativeHistory) return false;
        const operations: Array<{
          fragment: NativeHistoryDisplayFragment;
          body: string;
          resourceBody?: string;
        }> = [];
        const pending = {
          ...session,
          applied: new Set(session.applied),
          cursors: new Set(session.cursors),
          buffer: session.buffer
            ? { ...session.buffer, chunks: [...session.buffer.chunks] }
            : undefined,
        };
        const parts = [...current.nativeHistory.parts];
        for (let fragment of page.fragments) {
          const key = nativeFragmentKey(fragment);
          if (pending.applied.has(key)) continue;
          const info = fragment.display_fragment;
          let body = '';
          let resourceBody: string | undefined;
          if (
            fragment.resource_page?.content_ref &&
            fragment.resource_page.display_content_kind === 'parts'
          ) {
            const content = await readVerifiedHistoryBody(
              scope,
              conversationId,
              fragment.resource_page.content_ref,
              () => Boolean(owns())
            );
            if (!owns()) return false;
            resourceBody = content;
          }
          if (info.kind === 'approved_part' || info.kind === 'final_content') {
            if (!info.body_ref) throw new Error('批准正文缺少原物理引用');
            const text =
              info.kind === 'final_content'
                ? fragment.message.content
                : fragment.message.assistant_blocks?.at(0)?.content;
            if (typeof text !== 'string') throw new Error('批准片段缺少正文');
            if (pending.buffer && pending.buffer.key !== key)
              throw new Error('前一批准正文尚未闭合');
            const buffer =
              pending.buffer?.key === key
                ? pending.buffer
                : {
                    key,
                    reference: info.body_ref,
                    chunks: [],
                    bytes: 0n,
                    startCursor: requestCursor,
                    startCursors: new Set(pending.cursors),
                  };
            if (
              buffer.reference.ref !== info.body_ref.ref ||
              buffer.reference.bytes !== info.body_ref.bytes ||
              buffer.reference.sha256 !== info.body_ref.sha256
            )
              throw new Error('同一批准正文的原引用变化');
            buffer.chunks.push(text);
            buffer.bytes += BigInt(new TextEncoder().encode(text).byteLength);
            if (buffer.bytes > BigInt(info.body_ref.bytes)) throw new Error('批准正文超过原长度');
            pending.buffer = buffer;
            if (!info.body_complete) {
              continue;
            }
            const completedBody = buffer.chunks.join('');
            await verifyHistoryBody(completedBody, info.body_ref);
            if (!owns()) return false;
            body = completedBody;
            pending.buffer = undefined;
          }
          if (
            fragment.message.execution_status_ref &&
            fragment.display_fragment.kind === 'final_content' &&
            info.body_complete
          ) {
            const status = parseNativeHistoryJson(
              await readVerifiedHistoryBody(
                scope,
                conversationId,
                fragment.message.execution_status_ref,
                () => Boolean(owns())
              )
            ) as SavedMessage['execution_status'];
            if (!owns()) return false;
            fragment = { ...fragment, message: { ...fragment.message, execution_status: status } };
          }
          operations.push({ fragment, body, resourceBody });
          pending.applied.add(key);
          parts.push(...fragment.native_parts);
        }
        if (pending.buffer && !page.has_more) throw new Error('批准正文读取结束但原字节尚未闭合');
        const continueReading = page.has_more && (all || pending.buffer !== undefined);
        if (
          page.has_more &&
          (!page.next_cursor ||
            page.next_cursor === requestCursor ||
            pending.cursors.has(page.next_cursor))
        )
          throw new Error('原生展示页没有有效续读进度');
        if (page.next_cursor) pending.cursors.add(page.next_cursor);
        if (!owns()) return false;
        const latest = useChatStore.getState().messages.find((message) => message.id === messageId);
        if (!latest?.nativeHistory) return false;
        let projected = latest;
        for (const operation of operations) {
          if (operation.resourceBody !== undefined && operation.fragment.resource_page)
            projected = mergeResourceHistoryPage(
              projected,
              operation.fragment.resource_page,
              operation.resourceBody
            );
          projected = mergeApprovedNativeFragment(projected, operation.fragment, operation.body);
        }
        projected = {
          ...projected,
          nativeHistory: {
            ...projected.nativeHistory!,
            cursor: page.next_cursor,
            hasMore: page.has_more,
            state: continueReading
              ? 'loading'
              : page.has_more
                ? 'partial'
                : page.display_state === 'pending'
                  ? 'pending'
                  : 'loaded',
            pendingDetailCount: page.pending_detail_count,
            error: null,
            parts,
          },
        };
        hydratePageToolSummaries(page.tool_summaries, scope, conversationId, page.database_id);
        ingestHistoryActivities(projected.presentationRecords ?? []);
        nativeReadSessions.set(sessionKey, pending);
        session = pending;
        observedProjection = projected;
        useChatStore.setState({
          messages: useChatStore
            .getState()
            .messages.map((message) => (message.id === messageId ? projected : message)),
        });
        requestCursor = page.next_cursor;
        if (!continueReading) break;
        await new Promise<void>((resolve) => setTimeout(resolve, 0));
      } while (owns());
      return owns();
    } catch (error) {
      if (owns()) {
        if (session.buffer) {
          const restart = session.buffer.startCursor;
          nativeReadSessions.set(sessionKey, {
            ...session,
            buffer: undefined,
            cursors: new Set(session.buffer.startCursors),
          });
          useChatStore.setState({
            messages: useChatStore
              .getState()
              .messages.map((message) =>
                message.id === messageId && message.nativeHistory
                  ? { ...message, nativeHistory: { ...message.nativeHistory, cursor: restart } }
                  : message
              ),
          });
        }
        publishState('failed', error instanceof Error ? error.message : String(error));
      }
      return false;
    } finally {
      if (nativeReadControllers.get(messageId) === controller) {
        nativeReadControllers.delete(messageId);
        if (ownsScope()) {
          const current = useChatStore
            .getState()
            .messages.find((message) => message.id === messageId);
          if (current?.nativeHistory?.state === 'loading')
            publishState(current.nativeHistory.cursor ? 'partial' : 'unloaded');
        }
      }
    }
  },

  cancelNativeHistoryActivity: (messageId, reference) => {
    nativeReadControllers.get(JSON.stringify(['activity', messageId, reference]))?.abort();
    useChatStore.setState({
      messages: useChatStore.getState().messages.map((message) =>
        message.id === messageId && message.nativeHistory
          ? {
              ...message,
              nativeHistory: {
                ...message.nativeHistory,
                activities: message.nativeHistory.activities?.map((item) =>
                  item.body_ref.reference === reference
                    ? { ...item, state: 'unloaded' as const }
                    : item
                ),
              },
            }
          : message
      ),
    });
  },

  loadNativeHistoryActivity: async (messageId, reference) => {
    const target = useChatStore.getState().messages.find((message) => message.id === messageId);
    const history = target?.nativeHistory;
    const item = history?.activities?.find((value) => value.body_ref.reference === reference);
    const conversationId = get().activeId;
    if (
      !target ||
      !history ||
      !item ||
      !conversationId ||
      !target.historyMessageId ||
      !target.historySnapshotId ||
      !target.historyWorkspaceGeneration ||
      item.state === 'loading' ||
      item.state === 'loaded' ||
      target.isStreaming
    )
      return false;
    const generation = loadGeneration;
    const scope = {
      workspaceId: get().workspaceId,
      workspaceGeneration: target.historyWorkspaceGeneration,
    };
    const controller = new AbortController();
    const controllerKey = JSON.stringify(['activity', messageId, reference]);
    nativeReadControllers.set(controllerKey, controller);
    const owns = () => {
      const current = useChatStore.getState().messages.find((message) => message.id === messageId);
      return Boolean(
        !controller.signal.aborted &&
        generation === loadGeneration &&
        get().activeId === conversationId &&
        get().workspaceId === scope.workspaceId &&
        sameProductDataScope(scope, productDataScope(useWorkspaceStore.getState().current)) &&
        current &&
        current.historySnapshotId === target.historySnapshotId &&
        current.nativeHistory?.displayRef === history.displayRef &&
        !current.isStreaming &&
        current.content === target.content &&
        current.turnSource === target.turnSource &&
        current.executionStatus === target.executionStatus
      );
    };
    const updateState = (state: NativeHistoryActivityRead['state'], error: string | null = null) =>
      useChatStore.setState({
        messages: useChatStore.getState().messages.map((message) =>
          message.id === messageId && message.nativeHistory
            ? {
                ...message,
                nativeHistory: {
                  ...message.nativeHistory,
                  activities: message.nativeHistory.activities?.map((value) =>
                    value.body_ref.reference === reference ? { ...value, state, error } : value
                  ),
                },
              }
            : message
        ),
      });
    updateState('loading');
    try {
      const parts: string[] = [];
      let bytes = 0n;
      let cursor: string | null = null;
      let complete = false;
      const seen = new Set<string>();
      while (!complete) {
        const page = await conversationApi.nativeActivityBody(
          scope,
          conversationId,
          {
            snapshotId: target.historySnapshotId,
            historyMessageId: target.historyMessageId,
            displayRef: history.displayRef,
            reference,
            cursor,
          },
          controller.signal
        );
        if (!owns()) return false;
        if (
          page.workspace_id !== scope.workspaceId ||
          page.workspace_generation !== scope.workspaceGeneration ||
          page.conversation_id !== conversationId ||
          page.snapshot_id !== target.historySnapshotId ||
          page.history_message_id !== target.historyMessageId ||
          page.native_display_ref !== history.displayRef ||
          page.reference !== reference ||
          page.bytes !== item.body_ref.bytes ||
          page.format !== 'json' ||
          item.body_ref.codec !== 'json'
        )
          throw new Error('活动正文不属于原快照与引用');
        parts.push(page.content);
        bytes += BigInt(new TextEncoder().encode(page.content).byteLength);
        if (bytes > BigInt(item.body_ref.bytes)) throw new Error('活动正文超过原字节长度');
        complete = page.complete;
        if (!complete) {
          if (!page.next_cursor || seen.has(page.next_cursor) || !page.content)
            throw new Error('活动正文读取没有前进');
          cursor = page.next_cursor;
          seen.add(cursor);
          await new Promise<void>((resolve) => setTimeout(resolve, 0));
        }
      }
      const body = parts.join('');
      await verifyHistoryBody(body, {
        ref: reference,
        bytes: item.body_ref.bytes,
        sha256: item.body_ref.sha256,
      });
      if (!owns()) return false;
      const record = verifiedNativeActivityRecord(parseNativeHistoryJson(body), item);
      const current = useChatStore.getState().messages.find((message) => message.id === messageId);
      if (!current?.nativeHistory) return false;
      ingestHistoryActivities([record]);
      useChatStore.setState({
        messages: useChatStore.getState().messages.map((message) =>
          message.id === messageId
            ? {
                ...message,
                presentationRecords: [
                  ...(message.presentationRecords ?? []).filter(
                    (prior) =>
                      prior.event_id !== record.event_id ||
                      prior.content_hash !== record.content_hash
                  ),
                  record,
                ],
              }
            : message
        ),
      });
      updateState('loaded');
      return true;
    } catch (error) {
      if (owns()) updateState('failed', error instanceof Error ? error.message : String(error));
      return false;
    } finally {
      if (nativeReadControllers.get(controllerKey) === controller)
        nativeReadControllers.delete(controllerKey);
    }
  },

  readHistoryMetadataValue: async (messageId, reference) => {
    const target = useChatStore.getState().messages.find((message) => message.id === messageId);
    const conversationId = get().activeId;
    if (!target || !conversationId || !target.historyWorkspaceGeneration) return null;
    const generation = loadGeneration;
    const scope = {
      workspaceId: get().workspaceId,
      workspaceGeneration: target.historyWorkspaceGeneration,
    };
    const owns = () =>
      generation === loadGeneration &&
      get().activeId === conversationId &&
      get().workspaceId === scope.workspaceId &&
      sameProductDataScope(scope, productDataScope(useWorkspaceStore.getState().current));
    try {
      return await readVerifiedHistoryBody(scope, conversationId, reference, owns);
    } catch {
      return null;
    }
  },

  cancelHistoryResource: (messageId, key) => {
    nativeReadControllers.get(JSON.stringify(['resource', messageId, key]))?.abort();
    useChatStore.setState({
      messages: useChatStore.getState().messages.map((message) =>
        message.id === messageId && message.nativeHistory
          ? {
              ...message,
              nativeHistory: {
                ...message.nativeHistory,
                resources: message.nativeHistory.resources?.map((item) =>
                  item.key === key
                    ? {
                        ...item,
                        state:
                          item.body === undefined && item.page.content_ref
                            ? ('unloaded' as const)
                            : ('loaded' as const),
                      }
                    : item
                ),
              },
            }
          : message
      ),
    });
  },

  loadHistoryResource: async (messageId, key, field) => {
    const target = useChatStore.getState().messages.find((message) => message.id === messageId);
    const resource = target?.nativeHistory?.resources?.find((item) => item.key === key);
    const conversationId = get().activeId;
    if (
      !target?.nativeHistory ||
      !resource ||
      !conversationId ||
      !target.historyWorkspaceGeneration ||
      !target.historySnapshotId ||
      !target.historyMessageId ||
      resource.state === 'loading' ||
      target.isStreaming
    )
      return false;
    const selected =
      field &&
      resource.page[field.collection].find((item) => item.position === field.position)?.fields[
        field.name
      ];
    const reference = field
      ? selected?.state === 'deferred'
        ? selected.reference
        : undefined
      : resource.page.content_ref;
    if (!reference) return false;
    const generation = loadGeneration;
    const scope = {
      workspaceId: get().workspaceId,
      workspaceGeneration: target.historyWorkspaceGeneration,
    };
    const controller = new AbortController();
    const controllerKey = JSON.stringify(['resource', messageId, key]);
    nativeReadControllers.set(controllerKey, controller);
    const owns = () => {
      const current = useChatStore.getState().messages.find((message) => message.id === messageId);
      return Boolean(
        !controller.signal.aborted &&
        generation === loadGeneration &&
        get().activeId === conversationId &&
        get().workspaceId === scope.workspaceId &&
        sameProductDataScope(scope, productDataScope(useWorkspaceStore.getState().current)) &&
        current?.historySnapshotId === target.historySnapshotId &&
        !current?.isStreaming &&
        current?.content === target.content
      );
    };
    const updateState = (
      state: 'unloaded' | 'loading' | 'loaded' | 'failed',
      error: string | null = null
    ) =>
      useChatStore.setState({
        messages: useChatStore.getState().messages.map((message) =>
          message.id === messageId && message.nativeHistory
            ? {
                ...message,
                nativeHistory: {
                  ...message.nativeHistory,
                  resources: message.nativeHistory.resources?.map((item) =>
                    item.key === key ? { ...item, state, error } : item
                  ),
                },
              }
            : message
        ),
      });
    updateState('loading');
    try {
      const body = await readVerifiedHistoryBody(scope, conversationId, reference, owns);
      if (!owns()) return false;
      const current = useChatStore.getState().messages.find((message) => message.id === messageId);
      const latest = current?.nativeHistory?.resources?.find((item) => item.key === key);
      if (!current || !latest) return false;
      let page = latest.page;
      if (field) {
        if (reference.field !== 'metadata_json' && reference.field !== 'metadata_text')
          throw new Error('资源原字段缺少明确物理用途');
        const value =
          reference.field === 'metadata_json' ? parseNativeHistoryJson(body, true) : body;
        page = {
          ...page,
          [field.collection]: page[field.collection].map((item) =>
            item.position === field.position
              ? {
                  ...item,
                  fields: { ...item.fields, [field.name]: { state: 'loaded', value, reference } },
                }
              : item
          ),
        };
      }
      const projected = mergeResourceHistoryPage(current, page, field ? latest.body : body);
      useChatStore.setState({
        messages: useChatStore
          .getState()
          .messages.map((message) => (message.id === messageId ? projected : message)),
      });
      return true;
    } catch (error) {
      if (owns()) updateState('failed', error instanceof Error ? error.message : String(error));
      return false;
    } finally {
      if (nativeReadControllers.get(controllerKey) === controller)
        nativeReadControllers.delete(controllerKey);
    }
  },

  loadHistoryMetadataPage: async (messageId, selectedReference, more = false) => {
    const target = useChatStore.getState().messages.find((message) => message.id === messageId);
    const history = target?.nativeHistory;
    const conversationId = get().activeId;
    const reference = selectedReference ?? history?.info.metadata_extensions?.reference.view_ref;
    if (
      !target ||
      !history ||
      !conversationId ||
      !target.historyMessageId ||
      !target.historySnapshotId ||
      !target.historyWorkspaceGeneration ||
      !reference ||
      history.metadataView?.loading
    )
      return false;
    const previous = history.metadataView;
    const generation = loadGeneration;
    const scope = {
      workspaceId: get().workspaceId,
      workspaceGeneration: target.historyWorkspaceGeneration,
    };
    const owns = () =>
      generation === loadGeneration &&
      get().activeId === conversationId &&
      get().workspaceId === scope.workspaceId &&
      sameProductDataScope(scope, productDataScope(useWorkspaceStore.getState().current));
    const update = (metadataView: NonNullable<typeof history.metadataView>) =>
      useChatStore.setState({
        messages: useChatStore
          .getState()
          .messages.map((message) =>
            message.id === messageId && message.nativeHistory
              ? { ...message, nativeHistory: { ...message.nativeHistory, metadataView } }
              : message
          ),
      });
    update({
      reference,
      path: previous?.path ?? '',
      cursor: previous?.cursor ?? null,
      hasMore: previous?.hasMore ?? false,
      nodes: previous?.nodes ?? [],
      loading: true,
      error: null,
    });
    try {
      const page = await conversationApi.historyMetadataPage(scope, conversationId, {
        snapshotId: target.historySnapshotId,
        viewRef: reference,
        after: more && previous?.reference === reference ? previous.cursor : null,
        limit: 50,
      });
      if (!owns()) return false;
      if (
        page.workspace_id !== scope.workspaceId ||
        page.workspace_generation !== scope.workspaceGeneration ||
        page.conversation_id !== conversationId ||
        page.history_message_id !== target.historyMessageId ||
        page.snapshot_id !== target.historySnapshotId ||
        page.view_ref !== reference ||
        !page.node ||
        (page.has_more &&
          (!page.next_after ||
            (more && previous?.reference === reference && page.next_after === previous.cursor)))
      )
        throw new Error('来源详情页的原身份或续读位置不一致');
      const nodes = page.items as HistoryMetadataNode[];
      if (
        nodes.some(
          (node) =>
            !node ||
            typeof node.path !== 'string' ||
            !node.reference?.view_ref ||
            !/^(0|[1-9]\d*)$/.test(node.position)
        )
      )
        throw new Error('来源详情节点无效');
      update({
        reference,
        path: page.node.path,
        cursor: page.next_after,
        hasMore: page.has_more,
        nodes: more && previous?.reference === reference ? [...previous.nodes, ...nodes] : nodes,
        loading: false,
        error: null,
      });
      return true;
    } catch (error) {
      if (owns())
        update({
          reference,
          path: previous?.path ?? '',
          cursor: previous?.cursor ?? null,
          hasMore: previous?.hasMore ?? false,
          nodes: previous?.nodes ?? [],
          loading: false,
          error: error instanceof Error ? error.message : String(error),
        });
      return false;
    }
  },

  loadHistoryMessageDetails: async (messageId) => {
    const target = useChatStore.getState().messages.find((message) => message.id === messageId);
    const conversationId = get().activeId;
    if (!target || !conversationId || target.isStreaming || target.metadataLoadState === 'loading')
      return false;
    const generation = loadGeneration;
    const scope = {
      workspaceId: get().workspaceId,
      workspaceGeneration:
        target.historyWorkspaceGeneration ??
        productDataScope(useWorkspaceStore.getState().current).workspaceGeneration,
    };
    const owns = () => {
      const current = useChatStore.getState().messages.find((message) => message.id === messageId);
      return Boolean(
        current &&
        !current.isStreaming &&
        current.historySnapshotId === target.historySnapshotId &&
        current.content === target.content &&
        current.assistantBlocks === target.assistantBlocks &&
        current.executionStatus === target.executionStatus &&
        current.finalAnswerSource === target.finalAnswerSource &&
        current.turnSource === target.turnSource &&
        generation === loadGeneration &&
        get().activeId === conversationId &&
        get().workspaceId === scope.workspaceId &&
        sameProductDataScope(scope, productDataScope(useWorkspaceStore.getState().current))
      );
    };
    const update = (patch: Partial<ChatMessage>) =>
      useChatStore.setState({
        messages: useChatStore
          .getState()
          .messages.map((message) =>
            message.id === messageId ? { ...message, ...patch } : message
          ),
      });
    update({ metadataLoadState: 'loading' });
    try {
      let loadedAttachments: ChatMessage['attachments'];
      const reference = target.deferredHistoryFields?.attachments_json;
      if (reference) {
        const value: unknown = JSON.parse(
          await readVerifiedHistoryBody(scope, conversationId, reference, owns)
        );
        if (!value || typeof value !== 'object' || Array.isArray(value))
          throw new Error('附件元信息不是原对象');
        const list = (value as { attachments?: unknown }).attachments;
        if (list !== undefined) {
          if (
            !Array.isArray(list) ||
            list.some(
              (attachment) =>
                !attachment ||
                typeof attachment !== 'object' ||
                typeof attachment.name !== 'string' ||
                typeof attachment.mime_type !== 'string' ||
                typeof attachment.url !== 'string' ||
                !Number.isSafeInteger(attachment.size) ||
                attachment.size < 0
            )
          )
            throw new Error('附件元信息字段无效');
          loadedAttachments = list;
        }
      }
      const loadedArguments = new Map<string, string>();
      const tools = target.transcriptTools ?? [];
      for (let index = 0; index < tools.length; index += 1) {
        const tool = tools[index];
        if (tool?.requestedArgumentsRef && tool.requestedArguments === undefined) {
          loadedArguments.set(
            tool.id,
            await readVerifiedHistoryBody(scope, conversationId, tool.requestedArgumentsRef, owns)
          );
        }
      }
      let blocks = target.assistantBlocks;
      for (const raw of target.nativeHistory?.parts ?? []) {
        if (!raw || typeof raw !== 'object') continue;
        const part = raw as {
          request_id?: string;
          block_id?: string;
          reasoning?: ConversationHistoryMessageRef | null;
          sequence?: string;
        };
        if (!part.reasoning) continue;
        const value: unknown = JSON.parse(
          await readVerifiedHistoryBody(scope, conversationId, part.reasoning, owns)
        );
        for (let index = 0; index < (blocks?.length ?? 0); index += 1) {
          const view = blocks?.[index];
          if (
            view &&
            view.block.request_id === part.request_id &&
            view.block.block_id === part.block_id
          )
            blocks = blocks?.map((block, position) =>
              position === index ? { ...view, block: { ...view.block, reasoning: value } } : block
            );
        }
      }
      if (!owns()) return false;
      const current = useChatStore.getState().messages.find((message) => message.id === messageId);
      if (!current) return false;
      const patch: Partial<ChatMessage> = { metadataLoadState: 'loaded' };
      if (loadedAttachments !== undefined) {
        const originalAttachments = target.attachments ?? [];
        patch.attachments = [
          ...(current.attachments ?? []).filter(
            (attachment) => !originalAttachments.includes(attachment)
          ),
          ...loadedAttachments,
        ];
      }
      if (blocks !== target.assistantBlocks) patch.assistantBlocks = blocks;
      if (loadedArguments.size)
        patch.transcriptTools = current.transcriptTools?.map((tool) =>
          loadedArguments.has(tool.id) && tool.requestedArguments === undefined
            ? { ...tool, requestedArguments: loadedArguments.get(tool.id) }
            : tool
        );
      update(patch);
      return true;
    } catch {
      if (owns()) update({ metadataLoadState: 'failed' });
      return false;
    }
  },

  refreshBackgroundDialogue: async (scope, run) => {
    const id = run.conversation_id;
    const { history } = get();
    const ownsView = captureConversationView();
    const ownsPage = () =>
      ownsView() &&
      get().activeId === id &&
      get().workspaceId === scope.workspaceId &&
      get().history === history &&
      !get().isLoading &&
      !get().failedHistoryId &&
      !useWorkspaceStore.getState().isLoading &&
      sameProductDataScope(scope, productDataScope(useWorkspaceStore.getState().current));
    if (
      !ownsPage() ||
      run.workspace_id !== scope.workspaceId ||
      run.status !== 'completed' ||
      (!id.startsWith('channel:') && !id.startsWith('cron:')) ||
      !history.dialogueOnly ||
      history.workspaceGeneration !== scope.workspaceGeneration ||
      history.conversationId !== id ||
      history.workspaceId !== scope.workspaceId ||
      history.pages !== 1 ||
      history.loadingOlder ||
      history.snapshotStale ||
      history.restore === 'restoring'
    )
      return false;
    const messages = useChatStore.getState().messages;
    const hasReply = (message: ChatMessage) =>
      message.role === 'assistant' &&
      message.finalAnswerConfirmed &&
      message.turnSource?.workspace_id === scope.workspaceId &&
      message.turnSource.conversation_id === id &&
      (run.root_message_id
        ? message.turnSource.root_turn_id === run.root_message_id
        : id.startsWith('cron:'));
    if (messages.some(hasReply)) return true;
    // 不替换正在进行的页面输入、其他轮次或已经向前翻页的窗口。
    if (messages.some((m) => !m.historyMessageId && m.id !== run.root_message_id)) return false;
    try {
      const record = await conversationApi.get(scope.workspaceId, id, {
        limit: HISTORY_PAGE_LIMIT,
        workspaceGeneration: scope.workspaceGeneration,
        dialogue: true,
      });
      if (
        !ownsPage() ||
        useChatStore.getState().messages !== messages ||
        record.workspace_id !== scope.workspaceId ||
        record.workspace_generation !== scope.workspaceGeneration ||
        record.conversation_id !== id ||
        !record.dialogue_only ||
        !record.history?.snapshot_id ||
        record.history.snapshot_id === history.snapshotId
      )
        return false;
      const updated = projectSavedHistoryPage({
        saved: record.messages,
        workspaceId: scope.workspaceId,
        conversationId: id,
        tools: useToolExecutionStore.getState().tools,
        presentations: savedPresentationBySource(record.messages),
        nativeBindings: new Map(),
        pageKey: null,
        snapshotId: record.history.snapshot_id,
        workspaceGeneration: scope.workspaceGeneration,
        dialogueOnly: true,
      });
      if (!updated.some(hasReply)) return false;
      // 保留右侧已选运行和原 HITL。新快照在下次提交前按原合同恢复上下文。
      cancelNativeReads();
      loadGeneration += 1;
      useChatStore.getState().replaceMessages(updated, true);
      set({
        history: firstPageHistoryState(
          record,
          scope.workspaceId,
          id,
          'idle',
          null,
          updated.at(0)?.id ?? null
        ),
      });
      primeDialogueBodies(updated);
      return true;
    } catch (error) {
      if (ownsPage()) console.warn('后台会话刷新失败，保留当前记录', error);
      return false;
    }
  },

  loadConversation: async (
    id: string,
    canProject = allowProjection,
    deferProjectionUntilRestored = false,
    onProjected?: () => void,
    dialogue = true
  ) => {
    const workspaceId = get().workspaceId;
    const expectedScope = productDataScope(useWorkspaceStore.getState().current);
    const generation = loadGeneration + 1;
    loadGeneration = generation;
    cancelNativeReads();
    loadingConversationId = id;
    // Keep the current view and its live projection until the requested record
    // has loaded successfully. A parse error must not erase the prior view.
    set({
      isLoading: true,
      loadingId: id,
      failedHistoryId: null,
    });

    const ownsLoad = () =>
      generation === loadGeneration &&
      get().workspaceId === workspaceId &&
      canProject() &&
      sameProductDataScope(expectedScope, productDataScope(useWorkspaceStore.getState().current));
    try {
      if (expectedScope.workspaceId !== workspaceId) throw new Error('所选历史工作区已变化');
      const record = await conversationApi.get(workspaceId, id, {
        limit: HISTORY_PAGE_LIMIT,
        workspaceGeneration: expectedScope.workspaceGeneration,
        ...(dialogue &&
          !deferProjectionUntilRestored && {
            dialogue: true,
          }),
      });
      if (
        record.workspace_id !== workspaceId ||
        record.workspace_generation !== expectedScope.workspaceGeneration ||
        record.conversation_id !== id ||
        !record.history?.snapshot_id ||
        !Array.isArray(record.tool_summaries)
      ) {
        throw new Error('历史首屏缺少匹配的工作区、会话或冻结快照身份');
      }
      const tools = record.tool_summaries;
      if (!ownsLoad()) return false;
      // 普通历史读取先投影已验证正文；上下文恢复不再阻塞首屏。
      // Fork/支线接纳仍可显式要求恢复后才替换来源视图。
      // 恢复结果是独立事实：正文投影成功不代表模型上下文可用。
      const restoreContext = async (): Promise<{
        ready: boolean;
        error: string | null;
      }> => {
        try {
          const restored = await conversationApi.restore(
            expectedScope,
            id,
            record.history!.snapshot_id
          );
          if (
            restored.success !== true ||
            restored.workspace_id !== workspaceId ||
            restored.workspace_generation !== record.workspace_generation ||
            restored.conversation_id !== id ||
            restored.snapshot_id !== record.history!.snapshot_id ||
            !['ready', 'active'].includes(restored.readiness)
          ) {
            throw new Error('上下文恢复回执不属于已显示的历史快照');
          }
          return { ready: true, error: null };
        } catch (error) {
          if (ownsLoad()) {
            console.error('Failed to restore agent context:', error);
            useToastStore.getState().addToast('error', '会话上下文恢复失败，已切换为只读历史视图');
          }
          return {
            ready: false,
            error: error instanceof Error ? error.message : String(error),
          };
        }
      };
      let restoreReady = false;
      let restoreError: string | null = null;
      if (deferProjectionUntilRestored) {
        const restored = await restoreContext();
        restoreReady = restored.ready;
        restoreError = restored.error;
        if (!restoreReady) {
          if (ownsLoad()) {
            loadingConversationId = null;
            set({ isLoading: false, loadingId: null });
          }
          return false;
        }
      }
      if (!ownsLoad()) return false;
      // Keep the source projection until hydration and navigation admission
      // both finish; closing a fork observer must not erase the current chat.
      const hitlScope = useChatStore.getState().currentGuiHitl?.scope;
      const preserveHitl =
        hitlScope?.conversation_id === id &&
        hitlScope.workspace_id === expectedScope.workspaceId &&
        hitlScope.workspace_generation === expectedScope.workspaceGeneration;
      useChatStore.getState().clearMessages(preserveHitl);
      useTaskRuntimeStore.getState().reset();
      useToolExecutionStore.getState().clear();
      useSubagentRunStore.getState().clear();
      bindSubagentRead(id, 'loading');
      set({ activeId: null });
      hydratePageToolSummaries(tools, expectedScope, id, record.database_id);

      const presentations = savedPresentationBySource(record.messages);
      const nativeBindings = nativeToolMessageBindings(
        record.messages,
        presentations,
        workspaceId,
        id
      );
      for (const value of presentations.values()) {
        for (const entry of value?.records ?? []) {
          if (entry.payload.kind === 'subagent')
            ingestSubagentExecEvent(entry.payload.data.event, {
              event_id: entry.event_id,
              stream_id: entry.cursor.stream_id,
              sequence: entry.cursor.sequence,
              timestamp: entry.timestamp,
            });
        }
      }
      // 完整性只由这份冷读取决定；后续实时事件不覆盖已有缺口。
      const read = assessPresentationRead(record.messages, presentations);
      bindSubagentRead(id, read.status, read.reasons);
      // Convert user/assistant messages for display. Tool-role payloads stay in
      // the agent context; the GUI renders tools from lightweight summaries.
      const chatMessages = projectSavedHistoryPage({
        saved: record.messages,
        workspaceId,
        conversationId: id,
        tools: useToolExecutionStore.getState().tools,
        presentations,
        nativeBindings,
        pageKey: null,
        snapshotId: record.history?.snapshot_id ?? '',
        workspaceGeneration: record.workspace_generation,
        dialogueOnly: record.dialogue_only,
      });

      const chatStore = useChatStore.getState();
      chatStore.replaceMessages(chatMessages, preserveHitl);
      chatStore.setHistoryView(!restoreReady);

      set((state) => ({
        activeId: id,
        isLoading: false,
        loadingId: null,
        // 首页边界只由后端元数据决定；恢复阶段与正文呈现分开记录。
        history: firstPageHistoryState(
          record,
          workspaceId,
          id,
          restoreReady ? 'ready' : 'idle',
          restoreError,
          useChatStore.getState().messages.at(0)?.id ?? null
        ),
        sideConversations: state.sideConversations.map((entry) =>
          entry.conversation_id === id ? { ...entry, unread_count: 0 } : entry
        ),
      }));
      // 来源已经接纳时通知导航；原restore的耗时不能继续挡住工作台→聊天切换。
      try {
        if (!record.dialogue_only) primeNativeHistory(chatMessages);
        else primeDialogueBodies(chatMessages);
        onProjected?.();
      } catch (error) {
        console.warn('历史投影导航观察失败', error);
      }
      // Fork/Side admission may be tied to the source selection. Once projected,
      // the selected target and its original load generation own the result.
      const stillSelected =
        generation === loadGeneration &&
        get().activeId === id &&
        get().workspaceId === workspaceId &&
        sameProductDataScope(expectedScope, productDataScope(useWorkspaceStore.getState().current));
      if (stillSelected) loadingConversationId = null;
      return stillSelected;
    } catch (e) {
      console.error('Failed to load conversation:', e);
      if (ownsLoad()) {
        loadingConversationId = null;
        set({
          isLoading: false,
          loadingId: null,
          failedHistoryId: deferProjectionUntilRestored ? null : id,
        });
        useToastStore.getState().addToast('error', '无法加载会话或工具历史；原始记录保留，请重试');
      }
      return false;
    } finally {
      if (
        generation === loadGeneration &&
        get().workspaceId === workspaceId &&
        (!canProject() ||
          !sameProductDataScope(
            expectedScope,
            productDataScope(useWorkspaceStore.getState().current)
          ))
      ) {
        loadingConversationId = null;
        set({ isLoading: false, loadingId: null });
      }
    }
  },

  operationAnchor: (messageId: string) => {
    const message = useChatStore.getState().messages.find((item) => item.id === messageId);
    if (!message) throw new Error('所选消息已离开当前历史窗口');
    if (message.historyMessageId) {
      if (!message.historySnapshotId) throw new Error('历史消息缺少原快照，请重新打开会话');
      return {
        kind: 'history',
        history_message_id: message.historyMessageId,
        snapshot_id: message.historySnapshotId,
      };
    }
    if (message.id.startsWith('loaded-')) throw new Error('历史消息缺少稳定身份，请重新打开会话');
    return { kind: 'live', message_id: message.id };
  },

  branchCurrent: async (messageId: string) => {
    const activeId = get().activeId;
    const workspaceId = get().workspaceId;
    if (!activeId) throw new Error('No active conversation to branch');
    const scope = productDataScope(useWorkspaceStore.getState().current);
    const generation = loadGeneration;
    const epoch = get().newConversationEpoch;
    const ownsView = () =>
      get().activeId === activeId &&
      get().workspaceId === workspaceId &&
      get().newConversationEpoch === epoch &&
      sameProductDataScope(scope, productDataScope(useWorkspaceStore.getState().current));
    const ownsSource = () => generation === loadGeneration && ownsView();
    const anchor = get().operationAnchor(messageId);
    const result = await conversationApi.branch(scope, activeId, anchor);
    if (
      result.success !== true ||
      result.source_id !== activeId ||
      !result.id ||
      typeof result.target_content !== 'string'
    )
      throw new Error('分支回执不属于原会话');
    if (!ownsSource()) throw new Error('分支已创建，当前视图已变化；请从原会话列表打开');
    await get().init(workspaceId);
    if (!ownsSource()) throw new Error('分支已创建，当前视图已变化；请从原会话列表打开');
    const targetId = result.id;
    const targetLoadGeneration = loadGeneration + 1;
    const canSend = () =>
      loadGeneration === targetLoadGeneration &&
      get().activeId === targetId &&
      get().workspaceId === workspaceId &&
      get().newConversationEpoch === epoch &&
      !useWorkspaceStore.getState().isLoading &&
      sameProductDataScope(scope, productDataScope(useWorkspaceStore.getState().current)) &&
      conversationCanSend(get(), scope);
    const opened = await get().loadConversation(targetId, ownsView, true);
    if (!opened) throw new Error('分支已创建，上下文尚未恢复；原视图保留，请从会话列表重开');
    return { id: targetId, targetContent: result.target_content, canSend };
  },

  forkCurrent: async (fork, canOpen = () => true) => {
    const sourceId = get().activeId;
    const workspaceId = get().workspaceId;
    const scope = productDataScope(useWorkspaceStore.getState().current);
    const generation = loadGeneration;
    const epoch = get().newConversationEpoch;
    const preparation = fork.preparation;
    if (
      !sourceId ||
      preparation.source_id !== sourceId ||
      preparation.workspace_id !== workspaceId ||
      preparation.workspace_id !== scope.workspaceId ||
      preparation.workspace_generation !== scope.workspaceGeneration
    )
      throw new Error('分叉来源已变化，请从原回复重新打开');
    const ownsSource = () =>
      canOpen() &&
      get().workspaceId === workspaceId &&
      get().activeId === sourceId &&
      get().newConversationEpoch === epoch &&
      generation === loadGeneration &&
      !useWorkspaceStore.getState().isLoading &&
      sameProductDataScope(scope, productDataScope(useWorkspaceStore.getState().current));
    const result = await conversationApi.branch(scope, sourceId, preparation.anchor, true, fork);
    if (
      result.request_id !== preparation.request_id ||
      result.source_id !== sourceId ||
      result.source_workspace_id !== workspaceId ||
      result.destination !== fork.destination
    )
      throw new Error('分叉回执身份不匹配，请从工作空间或 Worktree 列表核对已创建资源');
    const receipt = result as ConversationForkReceipt;
    if (receipt.workspace) {
      const workspace = receipt.workspace;
      const targetState = useWorkspaceStore.getState();
      const known = targetState.workspaces.find((item) => item.id === workspace.id);
      if (
        workspace.id !== receipt.workspace_id ||
        workspace.product_data_generation !== receipt.workspace_generation ||
        (known && known.product_data_generation !== workspace.product_data_generation) ||
        (targetState.current?.id === workspace.id &&
          targetState.current.product_data_generation !== workspace.product_data_generation)
      )
        return {
          ...receipt,
          opened: false,
          open_error: '目标工作空间代际已变化，保留原资源回执；请从当前工作空间列表检查。',
        };
      try {
        await useWorkspaceStore.getState().refreshList();
      } catch (error) {
        return {
          ...receipt,
          opened: false,
          open_error: error instanceof Error ? error.message : '已创建资源的列表尚未核实',
        };
      }
      const actual = useWorkspaceStore
        .getState()
        .workspaces.find((item) => item.id === workspace.id);
      if (!actual || actual.product_data_generation !== receipt.workspace_generation)
        return {
          ...receipt,
          opened: false,
          open_error: '目标已删除或重开，原资源回执保留，请检查当前列表。',
        };
    }
    if (!receipt.success || !receipt.imported || !receipt.id || !ownsSource())
      return { ...receipt, opened: false };
    try {
      if (receipt.workspace_id === workspaceId) {
        if (receipt.workspace_generation !== scope.workspaceGeneration)
          throw new Error('目标工作空间代际已变化，请从最近任务重新打开');
        await get().init(workspaceId);
        if (!ownsSource()) return { ...receipt, opened: false };
      } else {
        const target = receipt.workspace;
        if (
          !target ||
          target.id !== receipt.workspace_id ||
          target.product_data_generation !== receipt.workspace_generation
        )
          throw new Error('目标工作空间回执不完整，请从工作空间列表打开');
        await useWorkspaceStore
          .getState()
          .switchTo(target.id, undefined, receipt.workspace_generation);
        if (
          !canOpen() ||
          get().newConversationEpoch !== epoch + 1 ||
          get().activeId !== null ||
          !sameProductDataScope(
            {
              workspaceId: target.id,
              workspaceGeneration: target.product_data_generation,
            },
            productDataScope(useWorkspaceStore.getState().current)
          )
        )
          return { ...receipt, opened: false };
      }
      const selectionGeneration = loadGeneration + 1;
      const canProject = () =>
        canOpen() &&
        sameProductDataScope(
          {
            workspaceId: receipt.workspace_id,
            workspaceGeneration: receipt.workspace_generation,
          },
          productDataScope(useWorkspaceStore.getState().current)
        );
      await get().loadConversation(receipt.id, canProject, true);
      const opened =
        canProject() && get().activeId === receipt.id && get().workspaceId === receipt.workspace_id;
      return {
        ...receipt,
        opened,
        ...(!opened && canProject() && selectionGeneration === loadGeneration
          ? { open_error: '会话已创建，但历史尚未打开；可从最近任务重试。' }
          : {}),
      };
    } catch (error) {
      return {
        ...receipt,
        opened: false,
        open_error: error instanceof Error ? error.message : '打开分叉失败',
      };
    }
  },

  createSideConversation: async ({
    requestId,
    prompt,
    title,
    modelId,
    source,
    onCreated,
    canProject = () => true,
  }) => {
    const parentConversationId = get().activeId;
    const workspaceId = get().workspaceId;
    const scope = source?.scope ?? productDataScope(useWorkspaceStore.getState().current);
    const epoch = source?.conversationEpoch ?? get().newConversationEpoch;
    const sourceLoadGeneration = loadGeneration;
    const ownsSource = () =>
      get().workspaceId === workspaceId &&
      get().activeId === parentConversationId &&
      get().newConversationEpoch === epoch &&
      !useWorkspaceStore.getState().isLoading &&
      sameProductDataScope(scope, productDataScope(useWorkspaceStore.getState().current)) &&
      canProject();
    if (!parentConversationId) throw new Error('A persisted primary conversation is required');
    if (
      get().isLoading ||
      !ownsSource() ||
      (source &&
        (source.conversationId !== parentConversationId || scope.workspaceId !== workspaceId))
    )
      throw new Error('支线所属的主对话或工作空间已变化，请重新打开');
    if (get().sideConversations.some((entry) => entry.conversation_id === parentConversationId)) {
      throw new Error('Side Conversations cannot create nested Side Conversations');
    }
    const receipt = await conversationApi.createSide({
      workspace_id: workspaceId,
      parent_conversation_id: parentConversationId,
      request_id: requestId,
      prompt,
      title: title?.trim() || null,
      model_id: modelId?.trim() || null,
    });
    // 创建事实仍返回调用者；迟到回执不能初始化另一 Workspace 或抢占新选择。
    if (!ownsSource() || loadGeneration !== sourceLoadGeneration) return receipt.creation.entry;
    try {
      void Promise.resolve(onCreated?.(ownsSource)).catch((error) =>
        console.warn('[conversationStore] 支线创建后的草稿同步失败:', error)
      );
    } catch (error) {
      console.warn('[conversationStore] 支线创建后的草稿同步失败:', error);
    }
    await get().init(workspaceId);
    if (!ownsSource() || loadGeneration !== sourceLoadGeneration) return receipt.creation.entry;
    const childId = receipt.creation.entry.conversation_id;
    const selectionGeneration = loadGeneration + 1;
    const opened = await get().loadConversation(
      childId,
      () => ownsSource() && loadGeneration === selectionGeneration,
      true
    );
    if (
      !opened ||
      get().activeId !== childId ||
      get().newConversationEpoch !== epoch ||
      get().workspaceId !== workspaceId ||
      !sameProductDataScope(scope, productDataScope(useWorkspaceStore.getState().current)) ||
      !canProject()
    )
      return receipt.creation.entry;
    projectSideInitialPrompt(
      childId,
      receipt.first_turn?.message_key ?? `side-start:${receipt.creation.entry.group_id}`,
      receipt.initial_prompt
    );
    if (receipt.launch_error) {
      useToastStore
        .getState()
        .addToast('error', `支线已创建，但首轮启动失败：${receipt.launch_error}`);
    }
    return receipt.creation.entry;
  },

  updateSideConversationModel: async (conversationId, modelId) => {
    const workspaceId = get().workspaceId;
    await conversationApi.updateSideModel(workspaceId, conversationId, modelId);
    if (get().workspaceId !== workspaceId) return;
    set((state) => ({
      sideConversations: state.sideConversations.map((item) =>
        item.conversation_id === conversationId ? { ...item, model_id: modelId } : item
      ),
    }));
    if (get().activeId === conversationId) {
      await get().loadConversation(conversationId, allowProjection, false, undefined, false);
    }
  },

  retrySideConversation: async (conversationId) => {
    const workspaceId = get().workspaceId;
    const receipt = await conversationApi.retrySide(workspaceId, conversationId);
    if (get().workspaceId !== workspaceId) return;
    await get().init(workspaceId);
    await get().loadConversation(conversationId, allowProjection, false, undefined, false);
    projectSideInitialPrompt(
      conversationId,
      receipt.first_turn?.message_key ?? `side-start:${receipt.creation.entry.group_id}`,
      receipt.initial_prompt
    );
    if (receipt.launch_error) {
      useToastStore.getState().addToast('error', `支线首轮仍未启动：${receipt.launch_error}`);
    }
  },

  noteSideConversationTurnStarted: (conversationId) => {
    set((state) => ({
      sideConversations: state.sideConversations.map((entry) =>
        entry.conversation_id === conversationId ? { ...entry, status: 'running' } : entry
      ),
    }));
  },

  archiveConversation: async (id: string) => {
    const workspaceId = get().workspaceId;
    await conversationApi.setArchived(workspaceId, id, true);
    const archivedIds = new Set(get().archivedConversationIds);
    archivedIds.add(id);
    set((state) => ({
      archivedConversationIds: [...archivedIds],
      conversations: state.conversations.map((conversation) =>
        conversation.id === id ? { ...conversation, archived: true } : conversation
      ),
    }));
  },

  restoreConversation: async (id: string) => {
    const workspaceId = get().workspaceId;
    await conversationApi.setArchived(workspaceId, id, false);
    const archivedIds = new Set(get().archivedConversationIds);
    archivedIds.delete(id);
    set((state) => ({
      archivedConversationIds: [...archivedIds],
      conversations: state.conversations.map((conversation) =>
        conversation.id === id ? { ...conversation, archived: false } : conversation
      ),
    }));
  },

  deleteConversation: async (id: string) => {
    // P1-12: 此前 catch 吞错后仍执行本地删除 → 后端还在但前端已移除,
    // 刷新后数据"恢复"又"丢失", 体验混乱。改为 API 失败则不更新本地 + 报错。
    const workspaceId = get().workspaceId;
    const scope = productDataScope(useWorkspaceStore.getState().current);
    const epoch = get().newConversationEpoch;
    const initialChildIds = new Set(
      get()
        .sideConversations.filter((entry) => entry.parent_conversation_id === id)
        .map((entry) => entry.conversation_id)
    );
    const removesConversation = (conversationId: string | null) =>
      conversationId === id || (conversationId != null && initialChildIds.has(conversationId));
    if (
      removesConversation(get().activeId) ||
      removesConversation(loadingConversationId) ||
      removesConversation(get().failedHistoryId)
    ) {
      loadGeneration += 1;
      cancelNativeReads();
      loadingConversationId = null;
      set({ isLoading: false, loadingId: null, failedHistoryId: null });
    }
    const generation = loadGeneration;
    const ownsProjection = () =>
      get().workspaceId === workspaceId &&
      get().newConversationEpoch === epoch &&
      generation === loadGeneration &&
      !useWorkspaceStore.getState().isLoading &&
      sameProductDataScope(scope, productDataScope(useWorkspaceStore.getState().current));
    try {
      const receipt = await conversationApi.delete(workspaceId, id);
      for (const deletedId of [id, ...initialChildIds]) {
        forgetChatEventStream(JSON.stringify([workspaceId, deletedId]));
      }
      if (!ownsProjection()) return;
      if (receipt.cleanup_pending) {
        useToastStore.getState().addToast('warning', '会话已删除，剩余本地清理将在下次启动时继续');
      }
    } catch (e) {
      console.error('Failed to delete conversation:', e);
      if (ownsProjection())
        useToastStore.getState().addToast('error', `删除会话失败：${errorMessage(e)}`);
      // Callers such as the archive-management page must be able to keep the
      // failed row and report the native failure instead of treating it as a
      // successful local-only operation.
      throw e;
    }

    const archivedIds = new Set(get().archivedConversationIds);
    archivedIds.delete(id);
    let clearedActive = false;
    set((s) => {
      const removedSideIds = new Set(
        s.sideConversations
          .filter((entry) => entry.conversation_id === id || entry.parent_conversation_id === id)
          .map((entry) => entry.conversation_id)
      );
      const conversations = s.conversations.filter(
        (conversation) => conversation.id !== id && !removedSideIds.has(conversation.id)
      );
      const activeRemoved =
        s.activeId === id || (s.activeId != null && removedSideIds.has(s.activeId));
      clearedActive = activeRemoved;
      return {
        conversations,
        sideConversations: s.sideConversations.filter(
          (entry) => entry.conversation_id !== id && entry.parent_conversation_id !== id
        ),
        archivedConversationIds: [...archivedIds],
        activeId: activeRemoved ? null : s.activeId,
      };
    });
    if (clearedActive) {
      useChatStore.getState().clearMessages();
      useTaskRuntimeStore.getState().reset();
      useToolExecutionStore.getState().clear();
      useSubagentRunStore.getState().clear();
      bindSubagentRead(null, 'complete');
      set({ history: initialHistoryReadState });
    }
  },

  renameConversation: async (id: string, title: string, scope) => {
    const target = scope ?? productDataScope(useWorkspaceStore.getState().current);
    try {
      await conversationApi.update(target.workspaceId, id, { title }, target.workspaceGeneration);
    } catch (e) {
      console.error('Failed to rename conversation:', e);
      useToastStore.getState().addToast('error', '重命名会话失败，请重试');
      throw e;
    }

    if (
      get().workspaceId !== target.workspaceId ||
      !sameProductDataScope(target, productDataScope(useWorkspaceStore.getState().current))
    )
      return;
    listGeneration += 1;
    set((s) => ({
      conversations: s.conversations.map((c) => (c.id === id ? { ...c, title } : c)),
      sideConversations: s.sideConversations.map((entry) =>
        entry.conversation_id === id ? { ...entry, title } : entry
      ),
    }));
  },

  startNew: async () => {
    loadGeneration += 1;
    cancelNativeReads();
    loadingConversationId = null;
    // The backend is the canonical transcript writer. Only refresh metadata for
    // an already-persisted conversation; a blank draft must not be materialized
    // merely because the user starts another chat.
    const activeId = get().activeId;
    const currentMessages = useChatStore.getState().messages;
    const pendingSave =
      activeId && currentMessages.length > 0 ? get().saveCurrent(currentMessages) : null;

    // Detach the UI immediately. Existing conversation agents are intentionally
    // left running in their own pool slots and can be resumed from the sidebar.
    useChatStore.getState().clearMessages();
    useTaskRuntimeStore.getState().reset();
    useToolExecutionStore.getState().clear();
    useSubagentRunStore.getState().clear();
    bindSubagentRead(null, 'complete');
    set((state) => ({
      activeId: null,
      taskDraftEpoch: state.newConversationEpoch + 1,
      newConversationEpoch: state.newConversationEpoch + 1,
      isLoading: false,
      loadingId: null,
      failedHistoryId: null,
      history: initialHistoryReadState,
    }));

    if (pendingSave) {
      try {
        await pendingSave;
      } catch (e) {
        console.error('Failed to save conversation before new chat:', e);
      }
    }
  },

  clearCurrent: async () => {
    loadGeneration += 1;
    cancelNativeReads();
    const generation = loadGeneration;
    const { workspaceId, activeId, newConversationEpoch } = get();
    loadingConversationId = null;
    set({ isLoading: false, loadingId: null, failedHistoryId: null });
    try {
      if (activeId) await sessionApi.reset(workspaceId, activeId);
    } catch (e) {
      console.error('Failed to reset session while clearing chat:', e);
    }

    // The original reset still settles, but its late result must not erase a
    // newer selection or a reopened instance of the same conversation.
    if (
      generation !== loadGeneration ||
      get().workspaceId !== workspaceId ||
      get().activeId !== activeId ||
      get().newConversationEpoch !== newConversationEpoch
    ) {
      return;
    }

    useChatStore.getState().clearMessages();
    useTaskRuntimeStore.getState().reset();
    useToolExecutionStore.getState().clear();
    useSubagentRunStore.getState().clear();
    bindSubagentRead(null, 'complete');
    set({ activeId: null, isLoading: false, history: initialHistoryReadState });
  },

  getGroupedConversations: () => {
    return groupByDate(get().conversations);
  },
}));

export function selectedHitlConversation(
  state: Pick<ConversationState, 'activeId' | 'isLoading' | 'loadingId' | 'failedHistoryId'>
): string | null {
  return (state.isLoading ? state.loadingId : state.failedHistoryId) ?? state.activeId;
}

/** Presentation details may remain deferred; only the original context restore grants send readiness. */
export function conversationCanSend(
  state: Pick<
    ConversationState,
    'activeId' | 'workspaceId' | 'history' | 'isLoading' | 'failedHistoryId'
  >,
  scope: ProductDataScope
): boolean {
  if (
    state.isLoading ||
    state.failedHistoryId ||
    (state.activeId && isSubagentSession(state.activeId)) ||
    state.workspaceId !== scope.workspaceId
  )
    return false;
  const history = state.history;
  if (
    !state.activeId ||
    history.pages === 0 ||
    history.conversationId !== state.activeId ||
    history.workspaceId !== state.workspaceId
  )
    return true;
  return (
    history.restore === 'ready' &&
    !history.snapshotStale &&
    (history.workspaceGeneration === undefined ||
      history.workspaceGeneration === scope.workspaceGeneration)
  );
}

export function conversationCanSubmit(
  state: Parameters<typeof conversationCanSend>[0],
  scope: ProductDataScope
): boolean {
  return (
    conversationCanSend(state, scope) ||
    (Boolean(state.activeId) &&
      !isSubagentSession(state.activeId ?? '') &&
      !state.isLoading &&
      !state.failedHistoryId &&
      state.workspaceId === scope.workspaceId &&
      state.history.workspaceId === scope.workspaceId &&
      state.history.workspaceGeneration === scope.workspaceGeneration &&
      state.history.conversationId === state.activeId &&
      state.history.snapshotId !== null &&
      !state.history.snapshotStale)
  );
}

let contextRestore: { generation: number; promise: Promise<boolean> } | undefined;

export async function ensureConversationReady(scope: ProductDataScope): Promise<boolean> {
  const state = useConversationStore.getState();
  if (conversationCanSend(state, scope)) return true;
  if (!conversationCanSubmit(state, scope)) return false;
  const id = state.activeId;
  const snapshot = state.history.snapshotId;
  if (!id || !snapshot) return false;
  const generation = loadGeneration;
  if (contextRestore?.generation === generation) return contextRestore.promise;
  const owns = () =>
    generation === loadGeneration &&
    useConversationStore.getState().activeId === id &&
    useConversationStore.getState().history.snapshotId === snapshot &&
    !useConversationStore.getState().history.snapshotStale &&
    sameProductDataScope(scope, productDataScope(useWorkspaceStore.getState().current));
  const status = (restore: ConversationRestorePhase, restoreError: string | null) => {
    useConversationStore.setState((current) => ({
      history: { ...current.history, restore, restoreError },
    }));
  };
  status('restoring', null);
  const promise = (async () => {
    try {
      const reply = await conversationApi.restore(scope, id, snapshot);
      if (!owns()) return false;
      if (
        reply.success !== true ||
        reply.workspace_id !== scope.workspaceId ||
        reply.workspace_generation !== scope.workspaceGeneration ||
        reply.conversation_id !== id ||
        reply.snapshot_id !== snapshot ||
        !['ready', 'active'].includes(reply.readiness)
      )
        throw new Error('上下文恢复回执不属于已显示的历史快照');
      status('ready', null);
      useChatStore.getState().setHistoryView(false);
      return true;
    } catch (error) {
      if (owns()) status('failed', errorMessage(error));
      return false;
    } finally {
      if (contextRestore?.generation === generation) contextRestore = undefined;
    }
  })();
  contextRestore = { generation, promise };
  return promise;
}

/** 复用既有加载/新会话epoch，为异步只读呈现补件保留原view身份。 */
export function captureConversationView(): () => boolean {
  const initial = useConversationStore.getState();
  const generation = loadGeneration;
  const epoch = initial.newConversationEpoch;
  const workspaceId = initial.workspaceId;
  const conversationId = initial.activeId;
  return () => {
    const current = useConversationStore.getState();
    return (
      generation === loadGeneration &&
      epoch === current.newConversationEpoch &&
      workspaceId === current.workspaceId &&
      conversationId === current.activeId
    );
  };
}

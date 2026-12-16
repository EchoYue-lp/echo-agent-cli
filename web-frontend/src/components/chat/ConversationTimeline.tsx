import { NativeHistoryDetails } from './NativeHistoryDetails';
import { ResourceHistoryDetails } from './ResourceHistoryDetails';
import {
  type ComponentProps,
  type ReactNode,
  type RefObject,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
} from 'react';
import {
  conversationTimeline,
  type ConversationTimelineItem,
} from '../../lib/conversationTimeline';
import {
  captureHistoryAnchor,
  findScrollableAncestor,
  isNearScrollTop,
  restoreHistoryAnchor,
  type HistoryScrollAnchor,
} from '../../lib/historyScrollAnchor';
import {
  useConversationStore,
  type ConversationHistoryReadState,
} from '../../stores/conversationStore';
import { useToolExecutionStore } from '../../stores/toolExecutionStore';
import { MessageBubble } from './MessageBubble';
import { AssistantPreview } from './AssistantPreview';
import { useChatPreviewStore } from '../../stores/chatPreviewStore';
import {
  NativeMessageTimeline,
  projectNativeTimeline,
  timelineActivityCount,
} from './NativeMessageTimeline';
import { ExecutionProcessGroup } from './ExecutionProcessGroup';
import { ChartCard } from './ChartCard';
import { SubagentStreamBlock } from './SubagentStreamBlock';
import { useSubagentRunStore } from '../../stores/subagentRunStore';
import { recordBelongsToTurn, uniquePresentationRecords } from '../../lib/nativePresentation';
import { toolExecutionGroupPresentation } from './ToolExecutionGroup';
import { RunActivityFeed } from './RunActivityFeed';
import type { ChatMessage } from '../../types/api';

/** 正文可读与模型恢复就绪分开呈现：恢复未完成时正文仍可读，但不可发送。 */
function HistoryRestoreNotice({ history }: { history: ConversationHistoryReadState }) {
  if (history.pages <= 0) return null;
  if (history.restore === 'failed') {
    return (
      <p role="status" className="py-1 text-xs text-[var(--color-error)]">
        会话上下文恢复失败：仅可阅读，暂时不能发送
        {history.restoreError ? `（${history.restoreError}）` : ''}
      </p>
    );
  }
  if (history.restore === 'restoring' && history.snapshotId !== null) {
    return (
      <p role="status" className="py-1 text-xs text-[var(--text-tertiary)]">
        会话上下文恢复中：正文可读，暂不能发送
      </p>
    );
  }
  return null;
}

function formatHistoryBytes(value: string): string {
  if (!/^(0|[1-9]\d*)$/.test(value)) return '未知大小';
  const exact = BigInt(value);
  if (exact > BigInt(Number.MAX_SAFE_INTEGER)) return `${value} B`;
  const bytes = Number(exact);
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KiB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`;
}

function hasDeferredHistoryDetails(message: ChatMessage) {
  return Boolean(
    message.transcriptTools?.some(
      (tool) => tool.requestedArgumentsRef && tool.requestedArguments === undefined
    ) ||
    Object.keys(message.deferredHistoryFields ?? {}).length ||
    message.nativeHistory?.parts.some(
      (part) => part && typeof part === 'object' && 'reasoning' in part && part.reasoning
    )
  );
}

function hasHistoryDetails(message: ChatMessage) {
  const native = message.nativeHistory;
  return Boolean(
    native?.info.metadata_extensions ||
    native?.metadataView ||
    native?.resources?.length ||
    native?.activities?.length ||
    (message.metadataLoadState !== 'loaded' && hasDeferredHistoryDetails(message))
  );
}

/** Deferred history retains its original references until the user opens the details. */
function NativeHistoryNotice({
  message,
  showPaging = true,
}: {
  message: ChatMessage;
  showPaging?: boolean;
}) {
  const native = message.nativeHistory;
  const hasDetails = hasDeferredHistoryDetails(message);
  const pending = showPaging && native && native.state !== 'loaded';
  if (!pending && !hasHistoryDetails(message)) return null;
  return (
    <div role="status" className="space-y-1 py-1 text-xs text-[var(--text-tertiary)]">
      {pending && (
        <p hidden={message.dialogueHistory && native.state === 'unloaded'}>
          {native.state === 'loading'
            ? '正在读取原批准正文与活动…'
            : native.state === 'failed'
              ? `读取未完成：${native.error ?? '请重试'}`
              : native.state === 'pending'
                ? '原页面仍有待核对详情；已读取的内容保留'
                : native.state === 'partial'
                  ? '仍有已批准正文或活动尚未读取'
                  : '原生历史详情尚未读取'}
        </p>
      )}
      {pending &&
        (native.state === 'loading' ? (
          <button
            type="button"
            onClick={() => useConversationStore.getState().cancelNativeHistoryMessage(message.id)}
          >
            取消读取
          </button>
        ) : (
          <button
            type="button"
            onClick={() =>
              void useConversationStore
                .getState()
                .loadNativeHistoryMessage(message.id, !message.dialogueHistory)
            }
          >
            {native.state === 'failed'
              ? '重试读取原生历史'
              : message.dialogueHistory && native.state === 'unloaded'
                ? message.role === 'user'
                  ? '读取原输入与附件'
                  : '执行过程'
                : '读取其余批准正文与活动'}
          </button>
        ))}
      <NativeHistoryDetails message={message} />
      <ResourceHistoryDetails message={message} />
      {Boolean(native?.activities?.length) && (
        <details>
          <summary>
            原生活动详情 · {native?.activities?.filter((item) => item.state !== 'loaded').length}{' '}
            项尚未读取
          </summary>
          {native?.activities?.map((item) => (
            <div key={item.body_ref.reference} className="flex flex-wrap gap-2 py-1">
              <span>
                {
                  {
                    tool_call: '工具来源',
                    chart: '图表',
                    subagent: '子代理',
                    question_request: '提问',
                    question_released: '提问处理',
                  }[item.header.payload_kind]
                }{' '}
                · {formatHistoryBytes(item.body_ref.bytes)}
              </span>
              {item.state === 'loaded' ? (
                <span>原记录已读取</span>
              ) : item.state === 'loading' ? (
                <button
                  type="button"
                  onClick={() =>
                    useConversationStore
                      .getState()
                      .cancelNativeHistoryActivity(message.id, item.body_ref.reference)
                  }
                >
                  取消活动读取
                </button>
              ) : (
                <button
                  type="button"
                  onClick={() =>
                    void useConversationStore
                      .getState()
                      .loadNativeHistoryActivity(message.id, item.body_ref.reference)
                  }
                >
                  {item.state === 'failed' ? '重试活动详情' : '读取活动详情'}
                </button>
              )}
              {item.error && <span>{item.error}</span>}
            </div>
          ))}
        </details>
      )}
      {hasDetails && message.metadataLoadState !== 'loaded' && (
        <button
          type="button"
          disabled={message.metadataLoadState === 'loading'}
          onClick={() => void useConversationStore.getState().loadHistoryMessageDetails(message.id)}
        >
          {message.metadataLoadState === 'loading'
            ? '正在读取附件、参数与推理补充…'
            : message.metadataLoadState === 'failed'
              ? '重试读取附件、参数与推理补充'
              : '读取附件、参数与推理补充'}
        </button>
      )}
    </div>
  );
}

function HistoryDetailsDisclosure({
  label,
  className,
  children,
}: {
  label: string;
  className?: string;
  children: ReactNode;
}) {
  const [open, setOpen] = useState(false);
  return (
    <details className={className} onToggle={(event) => setOpen(event.currentTarget.open)}>
      <summary className="cursor-pointer">{label}</summary>
      {open && children}
    </details>
  );
}

function TurnHistoryControls({ messages }: { messages: readonly ChatMessage[] }) {
  const loading = messages.some((message) => message.nativeHistory?.state === 'loading');
  const unread = messages.filter((message) => message.nativeHistory?.state !== 'loaded');
  const hasFailure = unread.some((message) => message.nativeHistory?.state === 'failed');
  const details = messages.filter(hasHistoryDetails);
  return (
    <>
      {loading ? (
        <p role="status" className="py-1 text-xs text-[var(--text-tertiary)]">
          正在加载执行过程…
        </p>
      ) : unread.length > 0 ? (
        <button
          type="button"
          className="py-1 text-xs text-[var(--text-secondary)] hover:underline"
          onClick={() => {
            const store = useConversationStore.getState();
            for (const message of unread) void store.loadNativeHistoryMessage(message.id, false);
          }}
        >
          {hasFailure ? '重试加载执行过程' : '加载更多执行过程'}
        </button>
      ) : null}
      {details.length > 0 && (
        <HistoryDetailsDisclosure
          label="执行详情"
          className="py-1 text-xs text-[var(--text-tertiary)]"
        >
          {details.map((message) => (
            <NativeHistoryNotice key={message.id} message={message} showPaging={false} />
          ))}
        </HistoryDetailsDisclosure>
      )}
    </>
  );
}

function HistoryContentNotice({
  message,
  showProcess = true,
}: {
  message: ChatMessage;
  showProcess?: boolean;
}) {
  const ref = message.contentRef;
  const state = message.contentLoadState;
  const process = showProcess ? <NativeHistoryNotice message={message} /> : null;
  if (!ref || state === 'loaded' || state === 'inline') return process;
  return (
    <div role="status" className="min-w-0 space-y-1 py-1 text-xs text-[var(--text-tertiary)]">
      {process}
      <p>
        正文未随历史页下发（{formatHistoryBytes(ref.bytes)}）
        {state === 'failed' ? '，读取失败' : state === 'loading' ? '，正在读取' : ''}
      </p>
      <button
        type="button"
        className="rounded border border-[var(--border-secondary)] px-2 py-1 text-xs text-[var(--text-secondary)]"
        disabled={state === 'loading'}
        onClick={() => void useConversationStore.getState().loadHistoryMessageContent(message.id)}
      >
        {state === 'loading'
          ? '正在读取完整正文…'
          : state === 'failed'
            ? '重试读取完整正文'
            : '读取完整正文'}
      </button>
    </div>
  );
}

/**
 * 分页控件与完整性声明。
 *
 * 只有后端确实给了分页边界（快照或已装载多页）时才显示，避免把旧版全量
 * 读取的会话误标成"已到最早"。局部页面明确标注工具/子代理详情未加载。
 */
function HistoryPageControls({ history }: { history: ConversationHistoryReadState }) {
  // 没有装载过页面（或只有一页且无更多）时不渲染分页区，保持旧视图干净。
  if (history.pages <= 0) return null;
  const partial =
    !history.dialogueOnly && (!history.presentationComplete || history.pendingDetailCount > 0);
  return (
    <div className="space-y-1 pb-2" data-history-page-controls>
      {history.loadingOlder && (
        <p role="status" className="text-xs text-[var(--text-tertiary)]">
          正在读取更早消息…
        </p>
      )}
      {!history.loadingOlder && history.olderError && (
        <div role="status" className="flex flex-wrap items-center gap-2 text-xs">
          <span className="text-[var(--color-error)]">
            {history.snapshotStale ? history.olderError : `读取更早消息失败：${history.olderError}`}
          </span>
          {/* 只有游标仍可用（后端确实还有更早页）时才提供重试；
              快照失效或游标缺失必须重新打开会话。 */}
          {!history.snapshotStale && history.hasMore && (
            <button
              type="button"
              className="rounded border border-[var(--border-secondary)] px-2 py-1 text-[var(--text-secondary)]"
              onClick={() => void useConversationStore.getState().retryEarlierHistory()}
            >
              重试加载更早消息
            </button>
          )}
        </div>
      )}
      {!history.loadingOlder && !history.olderError && history.hasMore && (
        <button
          type="button"
          className="rounded border border-[var(--border-secondary)] px-2 py-1 text-xs text-[var(--text-secondary)]"
          onClick={() => void useConversationStore.getState().loadEarlierHistory()}
        >
          加载更早消息
        </button>
      )}
      {history.pages > 1 &&
        !history.hasMore &&
        !history.loadingOlder &&
        !history.olderError &&
        !history.windowLimited && (
          <p className="text-xs text-[var(--text-tertiary)]">已到最早记录</p>
        )}
      {history.windowLimited && (
        <p role="status" className="text-xs text-[var(--text-tertiary)]">
          已达历史视图内存上限，更早记录未继续装载；已加载页面保留
        </p>
      )}
      {partial && (
        <p role="status" className="text-xs text-[var(--text-tertiary)]">
          部分工具或子代理详情尚未加载 · {history.pendingDetailCount} 项；不代表完整历史
        </p>
      )}
    </div>
  );
}

/** 插入更早页面后把同一消息保持在视口原位，避免用户视线被推走。 */
function useHistoryScrollAnchor(
  rootRef: RefObject<HTMLDivElement | null>,
  messages: readonly ChatMessage[]
): void {
  const anchorRef = useRef<HistoryScrollAnchor | null>(null);
  const firstMessageId = messages.at(0)?.id ?? null;
  useLayoutEffect(() => {
    const root = rootRef.current;
    if (!root) return;
    const previous = anchorRef.current;
    // 首条消息身份变化说明本次渲染在前面插入了内容（或换了会话）；
    // 只有原锚点仍在 DOM 中时才补偿滚动。
    if (previous && previous.messageId !== firstMessageId) restoreHistoryAnchor(root, previous);
    anchorRef.current = firstMessageId == null ? null : captureHistoryAnchor(root, firstMessageId);
  }, [firstMessageId, messages, rootRef]);
}

/** 滚到顶部即读取更早一页；并发与归属由 store 自己收敛。 */
function useEarlierHistoryAutoLoad(
  rootRef: RefObject<HTMLDivElement | null>,
  hasMore: boolean
): void {
  useEffect(() => {
    const container = findScrollableAncestor(rootRef.current);
    if (!container) return;
    const onScroll = () => {
      if (!isNearScrollTop(container)) return;
      const state = useConversationStore.getState();
      if (!state.history.hasMore || state.history.loadingOlder) return;
      if (state.history.conversationId !== state.activeId) return;
      void state.loadEarlierHistory();
    };
    container.addEventListener('scroll', onScroll, { passive: true });
    return () => container.removeEventListener('scroll', onScroll);
  }, [rootRef, hasMore]);
}

type MessageActions = Pick<
  ComponentProps<typeof MessageBubble>,
  'onRegenerate' | 'onEditAndResend' | 'onFork' | 'forkDisabled'
>;

interface ConversationTimelineProps extends MessageActions {
  messages: readonly ChatMessage[];
  containerKey: string;
  forkReplies?: ReadonlyMap<string, unknown>;
  targetScope?: { workspaceId: string; conversationId: string | null };
}

function turnFinalPresentation(item: Extract<ConversationTimelineItem, { kind: 'turn' }>) {
  const finals = item.messages.filter(
    (message) => message.finalAnswerConfirmed && (message.content.trim() || message.contentRef)
  );
  const final = finals.length === 1 ? finals.at(0) : undefined;
  const qualifiedFinal =
    final?.finalAnswerExecutionId === item.source.execution_id ? final : undefined;
  return { qualifiedFinal, conflicted: finals.length > 0 && !qualifiedFinal };
}

function TurnTimeline({
  item,
  actions,
  forkReplies,
  targetScope,
}: {
  item: Extract<ConversationTimelineItem, { kind: 'turn' }>;
  actions: MessageActions;
  forkReplies?: ReadonlyMap<string, unknown>;
  targetScope?: { workspaceId: string; conversationId: string | null };
}) {
  const tools = useToolExecutionStore((state) => state.tools);
  const runs = useSubagentRunStore((state) => state.runs);
  const projection = projectNativeTimeline(item.messages, Object.values(runs), tools);
  const charts = uniquePresentationRecords(
    item.messages.flatMap((message) => message.presentationRecords ?? [])
  ).flatMap((record) =>
    record.payload.kind === 'chart' && recordBelongsToTurn(record, item.source)
      ? [{ id: record.event_id, spec: record.payload.data.spec }]
      : []
  );
  const { qualifiedFinal, conflicted } = turnFinalPresentation(item);
  const dialogue = item.messages.filter(
    (message) => message.dialogueHistory && message.nativeHistory
  );
  const ids = [
    ...new Set(
      item.messages.flatMap(
        (message) =>
          message.executionSteps?.flatMap((step) => (step.type === 'tool' ? [step.callId] : [])) ??
          []
      )
    ),
  ];
  const presentation = toolExecutionGroupPresentation(
    ids,
    tools,
    item.messages.flatMap((message) => message.transcriptTools ?? [])
  );
  // 来源冲突不抑制正文，也不能凭“最后一条”替代精确最终发布关联。
  if (conflicted)
    return (
      <>
        <div role="status" className="py-1 text-xs text-[var(--text-tertiary)]">
          最终结果关联未恢复
        </div>
        {item.messages.map((message) => (
          <div key={message.id} data-history-message-id={message.id}>
            <HistoryContentNotice message={message} />
            <MessageBubble
              message={message}
              hideParallel
              {...actions}
              onFork={forkReplies?.has(message.id) ? actions.onFork : undefined}
            />
          </div>
        ))}
      </>
    );
  return (
    <section className="min-w-0 py-1" aria-label="助手轮次" data-turn-key={item.key}>
      <ExecutionProcessGroup
        completed={Boolean(qualifiedFinal) || dialogue.length > 0}
        onToggle={
          dialogue.length
            ? (expanded) => {
                const store = useConversationStore.getState();
                for (const message of dialogue) {
                  if (expanded && message.nativeHistory?.state === 'unloaded')
                    void store.loadNativeHistoryMessage(message.id, false);
                  else if (!expanded && message.nativeHistory?.state === 'loading')
                    store.cancelNativeHistoryMessage(message.id);
                }
              }
            : undefined
        }
        activityCount={timelineActivityCount(projection.items)}
        unrestored={
          presentation.missingCount > 0 ||
          presentation.uncertainCount > 0 ||
          projection.unplaced.length > 0 ||
          item.messages.some((message) => message.presentationUnavailable)
        }
        toolFailureCount={
          presentation.failedCount +
          projection.subagents.filter(
            (run) => run.status === 'failed' || run.status === 'timed_out'
          ).length
        }
      >
        <NativeMessageTimeline
          messages={item.messages}
          projection={projection}
          targetScope={targetScope}
        />
        {dialogue.length > 0 && <TurnHistoryControls messages={dialogue} />}
      </ExecutionProcessGroup>
      {item.messages.some((message) => message.presentationUnavailable) && (
        <p role="status" className="py-1 text-xs text-[var(--text-tertiary)]">
          部分图表或执行位置未恢复
        </p>
      )}
      {projection.subagents
        .filter((run) => (run.status === 'failed' || run.status === 'timed_out') && run.error)
        .map((run) => (
          <p
            key={`${run.runId}:${run.subagentRunId}:failure`}
            role="status"
            className="py-1 text-xs text-[var(--color-error)]"
          >
            子代理 {run.agent} 的失败记录：{run.error}
          </p>
        ))}
      {item.messages
        .filter((message) => message.id !== qualifiedFinal?.id)
        .map((message) => (
          <div key={message.id} data-history-message-id={message.id}>
            <HistoryContentNotice message={message} showProcess={!dialogue.includes(message)} />
            <MessageBubble
              message={message}
              hideParallel
              hideProcess
              hidePreview
              hideBody={!message.failureNotice && message.executionStatus?.status !== 'failed'}
            />
          </div>
        ))}
      {qualifiedFinal && (
        <div data-history-message-id={qualifiedFinal.id}>
          <HistoryContentNotice
            message={qualifiedFinal}
            showProcess={!dialogue.includes(qualifiedFinal)}
          />
          <MessageBubble
            message={qualifiedFinal}
            hideParallel
            hideProcess
            hidePreview
            {...actions}
            onFork={forkReplies?.has(qualifiedFinal.id) ? actions.onFork : undefined}
          />
        </div>
      )}
      <AssistantPreview messageIds={item.messages.map((message) => message.id)} />
      {charts.map((chart) => (
        <ChartCard key={chart.id} spec={chart.spec} />
      ))}
    </section>
  );
}

/** 实时和冷历史共享展示投影；不写canonical历史或运行状态。 */
export function ConversationTimeline({
  messages,
  containerKey,
  forkReplies,
  targetScope,
  ...actions
}: ConversationTimelineProps) {
  const items = conversationTimeline(messages, containerKey);
  const previewOwner = useChatPreviewStore((state) => state.owner);
  const history = useConversationStore((state) => state.history);
  const rootRef = useRef<HTMLDivElement>(null);
  useHistoryScrollAnchor(rootRef, messages);
  useEarlierHistoryAutoLoad(rootRef, history.hasMore);
  const runs = useSubagentRunStore((state) => state.runs);
  const sources = items.flatMap((item) =>
    item.kind === 'turn' && !turnFinalPresentation(item).conflicted ? [item.source] : []
  );
  const records = uniquePresentationRecords(
    messages.flatMap((message) => message.presentationRecords ?? [])
  );
  const unassociatedCharts = records.flatMap((record) =>
    record.payload.kind === 'chart' &&
    !sources.some((source) => recordBelongsToTurn(record, source))
      ? [{ id: record.event_id, spec: record.payload.data.spec }]
      : []
  );
  const unassociatedRunKeys = new Set(
    records.flatMap((record) =>
      record.payload.kind === 'subagent' &&
      !sources.some((source) => recordBelongsToTurn(record, source))
        ? [
            JSON.stringify([
              record.payload.data.event.run_id,
              record.payload.data.event.execution_id,
            ]),
          ]
        : []
    )
  );
  const unassociatedRuns = Object.values(runs).filter((run) => {
    const inTargetConversation =
      targetScope &&
      run.workspaceId === targetScope.workspaceId &&
      run.conversationId === targetScope.conversationId;
    const hasKnownParent = sources.some(
      (source) =>
        run.workspaceId === source.workspace_id &&
        run.conversationId === source.conversation_id &&
        run.events.some(
          (event) => event.framework_event?.parent_execution_id === source.execution_id
        )
    );
    return (
      !hasKnownParent &&
      (inTargetConversation ||
        unassociatedRunKeys.has(JSON.stringify([run.runId, run.subagentRunId])))
    );
  });
  return (
    <div ref={rootRef} className="min-w-0 space-y-1">
      <HistoryRestoreNotice history={history} />
      <HistoryPageControls history={history} />
      {items.map((item, index) => {
        const message = item.kind === 'turn' ? item.messages.at(0) : item.message;
        const previous = items.at(index - 1);
        const previousMessage =
          previous?.kind === 'turn' ? previous.messages.at(-1) : previous?.message;
        const separator =
          index > 0 &&
          message &&
          previousMessage &&
          message.timestamp - previousMessage.timestamp > 300000;
        return (
          <div key={item.key} data-history-message-id={message?.id ?? undefined}>
            {separator && (
              <div className="flex items-center gap-3 py-2">
                <div className="h-px flex-1 bg-[var(--border-secondary)]" />
                <span className="text-xs text-[var(--text-tertiary)]">
                  {new Date(message.timestamp).toLocaleTimeString([], {
                    hour: '2-digit',
                    minute: '2-digit',
                  })}
                </span>
                <div className="h-px flex-1 bg-[var(--border-secondary)]" />
              </div>
            )}
            {item.kind === 'turn' ? (
              <TurnTimeline
                item={item}
                actions={actions}
                forkReplies={forkReplies}
                targetScope={targetScope}
              />
            ) : (
              <>
                {(item.associationUnavailable ||
                  (item.message.dialogueHistory && item.message.presentationUnavailable)) && (
                  <div role="status" className="text-xs text-[var(--text-tertiary)]">
                    {item.message.dialogueHistory && item.message.role === 'assistant'
                      ? '回复来源未能确认'
                      : '轮次关联未恢复'}
                  </div>
                )}
                <HistoryContentNotice
                  message={item.message}
                  showProcess={!item.message.dialogueHistory || item.message.role !== 'user'}
                />
                <MessageBubble
                  message={item.message}
                  hideParallel
                  {...actions}
                  onFork={forkReplies?.has(item.message.id) ? actions.onFork : undefined}
                />
                {item.message.dialogueHistory &&
                  item.message.role === 'user' &&
                  ((item.message.nativeHistory && item.message.nativeHistory.state !== 'loaded') ||
                    hasHistoryDetails(item.message)) && (
                    <HistoryDetailsDisclosure
                      label="消息详情"
                      className="ml-auto w-fit max-w-full py-1 text-xs text-[var(--text-tertiary)]"
                    >
                      <NativeHistoryNotice message={item.message} />
                    </HistoryDetailsDisclosure>
                  )}
              </>
            )}
          </div>
        );
      })}
      {previewOwner && !messages.some((message) => message.id === previewOwner.message_id) && (
        <AssistantPreview messageIds={[previewOwner.message_id]} />
      )}
      {targetScope && <RunActivityFeed targetScope={targetScope} />}
      {unassociatedCharts.map((chart) => (
        <div key={chart.id}>
          <p role="status" className="text-xs text-[var(--text-tertiary)]">
            图表关联未恢复
          </p>
          <ChartCard spec={chart.spec} />
        </div>
      ))}
      {unassociatedRuns.length > 0 && (
        <details className="py-1 text-xs text-[var(--text-tertiary)]">
          <summary className="cursor-pointer">
            子代理归属未恢复 · {unassociatedRuns.length} 个
          </summary>
          {unassociatedRuns.map((run) => (
            <SubagentStreamBlock
              key={`${run.runId}:${run.subagentRunId}`}
              run={run}
              readOnlySource
            />
          ))}
        </details>
      )}
    </div>
  );
}

import { type ReactElement, useId, useState } from 'react';
import { ChevronDown, ChevronRight, ListTree } from 'lucide-react';
import {
  isNativeTurnSource,
  type AssistantBlockView,
  type ChatMessage,
  type HitlRequestIdentity,
  type NativeJournalCursor,
  type ToolExecution,
} from '../../types/api';
import {
  isNativeJournalCursor,
  recordBelongsToTurn,
  uniquePresentationRecords,
} from '../../lib/nativePresentation';
import { useSubagentRunStore, type SubagentRunState } from '../../stores/subagentRunStore';
import { useChatStore } from '../../stores/chatStore';
import { sameHitlIdentity, type HitlRequestOutcome } from '../../types/api';
import { SubagentStreamBlock } from './SubagentStreamBlock';
import { useToolExecutionStore } from '../../stores/toolExecutionStore';
import MarkdownContent from '../common/MarkdownContent';
import { ToolExecutionGroup, toolExecutionGroupPresentation } from './ToolExecutionGroup';
import { ThinkingSegment } from './ThinkingSegment';
import { ActivityRow } from './ActivityRow';
import { previewText, type ActivityStatusView } from '../../lib/activityPresentation';

/** 只读取原 native 块的公开文字；签名、redacted 和 opaque data 不作正文回退。 */
export function nativeAssistantBlockText(view: AssistantBlockView): string {
  if (view.content.trim() || view.block.phase !== 'reasoning') return view.content;
  const reasoning = view.block.reasoning;
  if (!reasoning || typeof reasoning !== 'object') return '';
  const value = reasoning as { type?: unknown; thinking?: unknown; summary?: unknown };
  if (value.type === 'signed' && typeof value.thinking === 'string') return value.thinking;
  if (
    value.type === 'opaque' &&
    Array.isArray(value.summary) &&
    value.summary.every((part) => typeof part === 'string')
  )
    return value.summary.join('\n\n');
  return '';
}

type ProcessEntry =
  | { type: 'reasoning'; key: string; content: string; cursor?: NativeJournalCursor | null }
  | {
      type: 'tool';
      key: string;
      callId: string;
      message: ChatMessage;
      cursor?: NativeJournalCursor | null;
    }
  | { type: 'subagent'; key: string; run: SubagentRunState; cursor: NativeJournalCursor }
  | {
      type: 'task';
      key: string;
      runId: string;
      revision: number | null;
      taskCount: number | null;
      cursor: NativeJournalCursor;
    }
  | {
      type: 'question';
      key: string;
      identity: HitlRequestIdentity;
      prompt: string;
      released: boolean;
      outcome?: HitlRequestOutcome | null;
      cursor: NativeJournalCursor;
    };

type TimelineItem =
  | { type: 'body'; key: string; content: string; cursor?: NativeJournalCursor | null }
  | { type: 'process'; key: string; entries: ProcessEntry[] };

/** 分组只影响呈现；保留原块身份、原工具顺序和既有最终发布去重边界。 */
function messageTimelineItems(message: ChatMessage): TimelineItem[] {
  const blocks = message.assistantBlocks ?? [];
  const steps =
    message.executionSteps ?? blocks.map((_, index) => ({ type: 'assistant' as const, index }));
  const status = message.executionStatus;
  const source = message.finalAnswerSource;
  const selected =
    message.finalAnswerConfirmed &&
    status?.status === 'settled' &&
    source &&
    message.finalAnswerExecutionId === source.execution_id &&
    status.execution_id === source.execution_id &&
    status.request_id === source.request_id &&
    status.sequence === source.sequence
      ? source
      : undefined;
  const renderedBlockIds = new Set<string>();
  const items: TimelineItem[] = [];
  const appendProcess = (entry: ProcessEntry) => {
    const previous = items.at(-1);
    if (previous?.type === 'process') previous.entries.push(entry);
    else items.push({ type: 'process', key: entry.key, entries: [entry] });
  };
  for (const step of steps) {
    if (step.type === 'tool') {
      appendProcess({ type: 'tool', key: `tool:${step.callId}`, callId: step.callId, message });
      continue;
    }
    if (step.type !== 'assistant') continue;
    const view = blocks[step.index];
    if (!view) continue;
    const { block } = view;
    const content = nativeAssistantBlockText(view);
    if (!content.trim() || block.phase === 'final_answer') continue;
    // 仅原 Settled 三元和 approved block 精确身份允许抑制重复的 Unknown 最终候选。
    if (
      block.phase === 'unknown' &&
      selected &&
      view.execution_id === selected.execution_id &&
      selected.blocks.some(
        (identity) =>
          identity.request_id === block.request_id &&
          identity.block_id === block.block_id &&
          identity.sequence === block.sequence &&
          identity.publication_event_id === view.publication_event_id
      )
    )
      continue;
    // 原块ID只在所属消息内唯一；整轮合并时保留消息容器，避免不同来源复用同一DOM节点。
    const identity = JSON.stringify([
      message.id,
      view.execution_id ?? null,
      block.request_id,
      block.block_id,
    ]);
    if (renderedBlockIds.has(identity)) continue;
    renderedBlockIds.add(identity);
    if (block.phase === 'reasoning')
      appendProcess({ type: 'reasoning', key: identity, content, cursor: view.journal_source });
    else items.push({ type: 'body', key: identity, content, cursor: view.journal_source });
  }
  return items;
}

export function nativeTimelineItems(input: ChatMessage | readonly ChatMessage[]): TimelineItem[] {
  const messages: readonly ChatMessage[] = Array.isArray(input) ? input : [input as ChatMessage];
  const items: TimelineItem[] = [];
  for (const message of messages) {
    const next = messageTimelineItems(message);
    if (!message.assistantBlocks?.length && message.content.trim() && !message.finalAnswerConfirmed)
      next.unshift({ type: 'body', key: `message:${message.id}`, content: message.content });
    for (const item of next) {
      const previous = items.at(-1);
      if (item.type === 'process' && previous?.type === 'process')
        previous.entries.push(...item.entries);
      else items.push(item);
    }
  }
  return items;
}

export interface NativeTimelineProjection {
  items: TimelineItem[];
  subagents: SubagentRunState[];
  unplaced: SubagentRunState[];
}

const QUESTION_KIND_ACTIONS: Record<HitlRequestIdentity['kind'], string> = {
  approval: '操作确认',
  input: '补充信息',
  selection: '选择下一步',
};

const QUESTION_OUTCOME_VIEWS: Record<HitlRequestOutcome, ActivityStatusView> = {
  approved: { text: '已批准', tone: 'success' },
  rejected: { text: '已拒绝', tone: 'neutral' },
  cancelled: { text: '已取消', tone: 'neutral' },
  timed_out: { text: '已超时', tone: 'warning' },
  answered: { text: '已回答', tone: 'success' },
  unavailable: { text: '请求未完成', tone: 'warning' },
};

/** 提问行只读原请求事实与本地提交回执；普通正文中的问句不会走到这里。 */
function QuestionActivityRow({ entry }: { entry: Extract<ProcessEntry, { type: 'question' }> }) {
  const pending = useChatStore((state) => state.pendingHitlRequests);
  const submitted = useChatStore((state) => state.submittedHitlIdentities);
  const isPending = pending.some((request) => sameHitlIdentity(request.identity, entry.identity));
  const isSubmitted = submitted.some((identity) => sameHitlIdentity(identity, entry.identity));
  const status: ActivityStatusView =
    entry.outcome === null
      ? { text: '请求结果冲突', tone: 'warning' }
      : entry.outcome
        ? QUESTION_OUTCOME_VIEWS[entry.outcome]
        : entry.released
          ? { text: '请求已结束 · 结果未记录', tone: 'neutral' }
          : isPending && !isSubmitted
            ? {
                text: entry.identity.kind === 'approval' ? '等待确认' : '等待你回答',
                tone: 'warning',
              }
            : isSubmitted
              ? { text: '回复已提交，等待确认', tone: 'neutral' }
              : { text: '请求已结束 · 结果未记录', tone: 'neutral' };
  const preview = previewText(entry.prompt, 96);
  return (
    <ActivityRow
      kind="question"
      summary={`${QUESTION_KIND_ACTIONS[entry.identity.kind]}${preview ? ` · ${preview}` : ''}`}
      status={status}
      title={entry.prompt}
      onActivate={
        isPending ? () => useChatStore.getState().focusHitlRequest(entry.identity) : undefined
      }
    />
  );
}

function safeCount(value: unknown): number | null {
  return typeof value === 'number' && Number.isSafeInteger(value) && value >= 0 ? value : null;
}

/** 只按同一原journal游标定位；缺cursor或中间有未定位atom时返回null，不猜位置。 */
function insertionPosition(
  atoms: readonly { cursor?: NativeJournalCursor | null }[],
  anchor: NativeJournalCursor
): number | null {
  let before = -1;
  let after = atoms.length;
  atoms.forEach((atom, index) => {
    if (!isNativeJournalCursor(atom.cursor) || atom.cursor.stream_id !== anchor.stream_id) return;
    if (atom.cursor.sequence <= anchor.sequence) before = index;
    else if (after === atoms.length) after = index;
  });
  if (
    (before === -1 && after === atoms.length) ||
    atoms.slice(before + 1, after).some((atom) => !isNativeJournalCursor(atom.cursor))
  )
    return null;
  return before + 1;
}

/** 合入实际parent关系和同一原journal游标；无游标不以时间或最后消息猜位置。 */
export function projectNativeTimeline(
  input: ChatMessage | readonly ChatMessage[],
  runs: readonly SubagentRunState[],
  tools: Readonly<Record<string, ToolExecution>>
): NativeTimelineProjection {
  const messages: readonly ChatMessage[] = Array.isArray(input) ? input : [input as ChatMessage];
  const original = nativeTimelineItems(messages);
  const source = messages.map((message) => message.turnSource).find(isNativeTurnSource);
  if (!source) return { items: original, subagents: [], unplaced: [] };
  const records = uniquePresentationRecords(
    messages.flatMap((message) => message.presentationRecords ?? [])
  ).filter((record) => recordBelongsToTurn(record, source));
  type Atom =
    | Extract<TimelineItem, { type: 'body' }>
    | { type: 'entry'; entry: ProcessEntry; cursor?: NativeJournalCursor | null };
  const atoms: Atom[] = original.flatMap<Atom>((item) =>
    item.type === 'body'
      ? [item]
      : item.entries.map((entry) => {
          let cursor = entry.cursor;
          if (entry.type === 'tool') {
            const transcript = entry.message.transcriptTools?.find(
              (record) => record.id === entry.callId && !record.identityAmbiguous
            );
            const callId = transcript?.callId ?? tools[entry.callId]?.call_id;
            const matches = records.filter(
              (record) =>
                record.payload.kind === 'tool_call' && record.payload.data.call_id === callId
            );
            if (matches.length === 1) cursor = matches.at(0)?.cursor;
          }
          return { type: 'entry' as const, entry, cursor };
        })
  );
  const subagents = runs.filter(
    (run) =>
      run.workspaceId === source.workspace_id &&
      run.conversationId === source.conversation_id &&
      run.events.some((event) => event.framework_event?.parent_execution_id === source.execution_id)
  );
  const insertions = new Map<
    number,
    Extract<ProcessEntry, { type: 'subagent' | 'task' | 'question' }>[]
  >();
  const unplaced: SubagentRunState[] = [];
  for (const run of subagents) {
    const starts = run.events
      .filter(
        (event) =>
          event.event === 'started' &&
          event.framework_event?.parent_execution_id === source.execution_id
      )
      .map((event) => ({
        stream_id: event.journal_stream_id ?? '',
        sequence: event.journal_sequence ?? 0,
      }))
      .filter(isNativeJournalCursor);
    const cursor = starts.at(0);
    if (!cursor || starts.some((value) => value.stream_id !== cursor.stream_id)) {
      unplaced.push(run);
      continue;
    }
    const parentIds = new Set(
      run.events.flatMap((event) => (event.parent_event_id ? [event.parent_event_id] : []))
    );
    const parentTools = records.filter(
      (record) =>
        record.payload.kind === 'tool_call' &&
        parentIds.has(record.payload.data.publication_event_id)
    );
    const anchor = parentTools.length === 1 ? (parentTools.at(0)?.cursor ?? cursor) : cursor;
    const position = insertionPosition(atoms, anchor);
    if (position === null) {
      unplaced.push(run);
      continue;
    }
    const entries = insertions.get(position) ?? [];
    entries.push({
      type: 'subagent',
      key: `subagent:${run.runId}:${run.subagentRunId}`,
      run,
      cursor,
    });
    insertions.set(position, entries);
  }
  // 人工请求按原 cursor 进入轮次；释放只是同一请求的状态更新，不新增一行。
  const releasedQuestions = new Map<string, HitlRequestOutcome | null | undefined>();
  for (const record of records) {
    if (record.payload.kind !== 'question_released') continue;
    const key = JSON.stringify(record.payload.data.identity);
    const outcome = record.payload.data.outcome;
    const previous = releasedQuestions.get(key);
    if (!releasedQuestions.has(key)) releasedQuestions.set(key, outcome);
    else if (previous !== null && outcome) {
      releasedQuestions.set(key, previous && previous !== outcome ? null : outcome);
    }
  }
  const seenQuestions = new Set<string>();
  const questions = records
    .filter((record) => record.payload.kind === 'question_request')
    .sort((left, right) => left.cursor.sequence - right.cursor.sequence);
  for (const record of questions) {
    if (record.payload.kind !== 'question_request') continue;
    // GUI and IM can both deliver the same original pair. They share one row.
    const questionKey = JSON.stringify([record.payload.data.identity, record.payload.data.prompt]);
    if (seenQuestions.has(questionKey)) continue;
    seenQuestions.add(questionKey);
    const position = insertionPosition(atoms, record.cursor);
    if (position === null) continue;
    const entries = insertions.get(position) ?? [];
    entries.push({
      type: 'question',
      key: `question:${questionKey}`,
      identity: record.payload.data.identity,
      prompt: record.payload.data.prompt,
      released: releasedQuestions.has(JSON.stringify(record.payload.data.identity)),
      outcome: releasedQuestions.get(JSON.stringify(record.payload.data.identity)),
      cursor: record.cursor,
    });
    insertions.set(position, entries);
  }
  // 计划提交是运行级事实，但有原journal cursor：按 cursor 插入对应轮次，
  // 不按名称或相邻时间并入 task_create 工具调用。
  for (const record of records) {
    if (record.payload.kind !== 'task_revision') continue;
    const event = record.payload.data.event;
    if (event.scope !== 'run' || event.event !== 'plan_revision_committed') continue;
    const position = insertionPosition(atoms, record.cursor);
    if (position === null) continue;
    const payload =
      event.payload && typeof event.payload === 'object'
        ? (event.payload as { revision?: unknown; task_count?: unknown })
        : {};
    const entries = insertions.get(position) ?? [];
    entries.push({
      type: 'task',
      key: `task-revision:${record.event_id}`,
      runId: event.run_id,
      revision: safeCount(payload.revision),
      taskCount: safeCount(payload.task_count),
      cursor: record.cursor,
    });
    insertions.set(position, entries);
  }
  const items: TimelineItem[] = [];
  const append = (entry: ProcessEntry) => {
    const previous = items.at(-1);
    if (previous?.type === 'process') previous.entries.push(entry);
    else items.push({ type: 'process', key: entry.key, entries: [entry] });
  };
  for (let index = 0; index <= atoms.length; index += 1) {
    for (const entry of (insertions.get(index) ?? []).sort(
      (a, b) => a.cursor.sequence - b.cursor.sequence
    ))
      append(entry);
    const atom = atoms.at(index);
    if (atom?.type === 'body') items.push(atom);
    else if (atom?.type === 'entry') append(atom.entry);
  }
  return { items, subagents, unplaced };
}

/**
 * 连续的过程条目展开成独立活动行。
 *
 * 行按原始事件身份做 key，直接平铺在同一列表里：补入更早的事件时，
 * 已存在的行不会因为段首变化而重挂载，展开状态、焦点和原顺序都保留。
 */
function processEntryRows(
  item: Extract<TimelineItem, { type: 'process' }>,
  targetScope?: { workspaceId: string; conversationId: string | null }
): ReactElement[] {
  const reasoningTotal = item.entries.filter((entry) => entry.type === 'reasoning').length;
  let reasoningIndex = 0;
  return item.entries.map((entry) => {
    if (entry.type === 'reasoning') {
      reasoningIndex += 1;
      return (
        <ThinkingSegment
          key={entry.key}
          index={reasoningIndex}
          total={reasoningTotal}
          content={entry.content}
          kind="reasoning"
        />
      );
    }
    if (entry.type === 'task') {
      const detail =
        entry.revision != null && entry.taskCount != null
          ? `计划已提交 · 第 ${entry.revision} 版，共 ${entry.taskCount} 项`
          : '计划已提交';
      return (
        <ActivityRow
          key={entry.key}
          kind="task"
          summary={detail}
          title={`运行 ${entry.runId} · ${detail}`}
        />
      );
    }
    if (entry.type === 'question') return <QuestionActivityRow key={entry.key} entry={entry} />;
    if (entry.type === 'tool')
      return (
        <ToolExecutionGroup
          key={entry.key}
          toolIds={[entry.callId]}
          transcriptTools={entry.message.transcriptTools}
          detailsOnly
        />
      );
    return (
      <SubagentStreamBlock
        key={entry.key}
        run={entry.run}
        readOnlySource={
          !targetScope ||
          entry.run.workspaceId !== targetScope.workspaceId ||
          entry.run.conversationId !== targetScope.conversationId
        }
      />
    );
  });
}

interface ProcessChoice {
  anchor: string;
  expanded: boolean;
  order: number;
  explicit: boolean;
}

function NativeProcessSegment({
  item,
  expanded,
  onChoose,
  onFocus,
  targetScope,
}: {
  item: Extract<TimelineItem, { type: 'process' }>;
  expanded: boolean;
  onChoose: (expanded: boolean) => void;
  onFocus: () => void;
  targetScope?: { workspaceId: string; conversationId: string | null };
}) {
  const detailId = useId();
  const tools = useToolExecutionStore((state) => state.tools);
  const ids = item.entries.flatMap((entry) => (entry.type === 'tool' ? [entry.callId] : []));
  const transcripts = item.entries.flatMap((entry) =>
    entry.type === 'tool' ? (entry.message.transcriptTools ?? []) : []
  );
  const presentation = toolExecutionGroupPresentation(ids, tools, transcripts);
  const failedSubagents = item.entries.filter(
    (entry) => entry.type === 'subagent' && ['failed', 'timed_out'].includes(entry.run.status)
  ).length;
  const pending = useChatStore((state) => state.pendingHitlRequests);
  // 等待人工处理的原请求保持在折叠层之外，仍使用同一请求/原回复入口。
  const pendingQuestions = item.entries.filter(
    (entry): entry is Extract<ProcessEntry, { type: 'question' }> =>
      entry.type === 'question' &&
      !entry.released &&
      pending.some((request) => sameHitlIdentity(request.identity, entry.identity))
  );
  return (
    <div className="min-w-0" onFocusCapture={onFocus}>
      <button
        type="button"
        onClick={() => onChoose(!expanded)}
        aria-expanded={expanded}
        aria-controls={detailId}
        aria-label={expanded ? '折叠中间过程' : '展开中间过程'}
        className="flex min-h-7 w-full min-w-0 items-center gap-1.5 py-0.5 text-left text-xs text-[var(--text-tertiary)]"
      >
        {expanded ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
        <ListTree size={12} />
        <span>执行过程 · {item.entries.length} 项活动</span>
        {presentation.runningCount > 0 && <span>· {presentation.runningCount} 个工具执行中</span>}
        {presentation.failedCount > 0 && (
          <span className="text-[var(--color-error)]">· {presentation.failedCount} 个工具失败</span>
        )}
        {failedSubagents > 0 && (
          <span className="text-[var(--color-error)]">· {failedSubagents} 个子智能体失败</span>
        )}
        {(presentation.missingCount > 0 || presentation.uncertainCount > 0) && (
          <span>· 部分状态未恢复</span>
        )}
      </button>
      {expanded && (
        <div id={detailId} className="min-w-0 space-y-1">
          {processEntryRows(item, targetScope)}
        </div>
      )}
      {!expanded &&
        pendingQuestions.map((entry) => <QuestionActivityRow key={entry.key} entry={entry} />)}
    </div>
  );
}

/** 折叠摘要只统计真实已恢复的活动行。 */
export function timelineActivityCount(items: readonly TimelineItem[]): number {
  return items.reduce(
    (total, item) => (item.type === 'process' ? total + item.entries.length : total),
    0
  );
}

export function messageActivityCount(message: ChatMessage): number {
  return timelineActivityCount(nativeTimelineItems([message]));
}

/** 只呈现显式消息块及原工具引用；执行终态始终来自运行时。 */
export function NativeMessageTimeline({
  message,
  messages,
  projection,
  targetScope,
  includeSubagents = true,
}: {
  message?: ChatMessage;
  messages?: readonly ChatMessage[];
  projection?: NativeTimelineProjection;
  includeSubagents?: boolean;
  targetScope?: { workspaceId: string; conversationId: string | null };
}) {
  const runs = useSubagentRunStore((state) => state.runs);
  const tools = useToolExecutionStore((state) => state.tools);
  const projected =
    projection ??
    projectNativeTimeline(
      messages ?? (message ? [message] : []),
      includeSubagents ? Object.values(runs) : [],
      tools
    );
  const items = projected.items;
  const [choices, setChoices] = useState<Record<string, ProcessChoice>>({});
  const [focusedAnchor, setFocusedAnchor] = useState<string | null>(null);
  const choose = (
    item: Extract<TimelineItem, { type: 'process' }>,
    anchor: string,
    expanded: boolean,
    explicit: boolean
  ) => {
    setChoices((current) => {
      if (!explicit && item.entries.some((entry) => current[entry.key])) return current;
      const order =
        Object.values(current).reduce((max, value) => Math.max(max, value.order), 0) + 1;
      const next = { ...current };
      for (const entry of item.entries) next[entry.key] = { anchor, expanded, explicit, order };
      return next;
    });
  };
  return (
    <div className="space-y-1" aria-label="消息与工具时间线">
      {items.map((item, index) => {
        if (item.type === 'body')
          return (
            <div key={item.key} className="text-sm leading-normal text-[var(--text-assistant-msg)]">
              <MarkdownContent className="break-words" content={item.content} />
            </div>
          );
        const known = item.entries.flatMap((entry) =>
          choices[entry.key] ? [choices[entry.key]] : []
        );
        const choice = known.reduce<ProcessChoice | undefined>(
          (latest, value) =>
            !latest ||
            (value.explicit && !latest.explicit) ||
            (value.explicit === latest.explicit && value.order > latest.order)
              ? value
              : latest,
          undefined
        );
        const anchor =
          known.find((value) => value.anchor === focusedAnchor)?.anchor ??
          choice?.anchor ??
          item.key;
        // 后继正文到达即默认收起已结束的过程；活动尾段可见，用户明确选择始终优先。
        const expanded = choice?.expanded ?? items[index + 1]?.type !== 'body';
        return (
          <NativeProcessSegment
            key={anchor}
            item={item}
            expanded={expanded}
            targetScope={targetScope}
            onChoose={(value) => choose(item, anchor, value, true)}
            onFocus={() => {
              setFocusedAnchor(anchor);
              choose(item, anchor, expanded, false);
            }}
          />
        );
      })}
      {projected.unplaced.length > 0 && (
        <details className="py-1 text-xs text-[var(--text-tertiary)]">
          <summary className="cursor-pointer">
            子代理位置未恢复 · {projected.unplaced.length} 个
          </summary>
          {projected.unplaced.map((run) => (
            <SubagentStreamBlock
              key={`${run.runId}:${run.subagentRunId}`}
              run={run}
              readOnlySource={
                !targetScope ||
                run.workspaceId !== targetScope.workspaceId ||
                run.conversationId !== targetScope.conversationId
              }
            />
          ))}
        </details>
      )}
    </div>
  );
}

import type {
  AssistantBlockView,
  ChatMessage,
  ConversationHistoryMessageRef,
  NativeHistoryDisplayFragment,
  NativeHistoryActivityRead,
  NativePresentationRecord,
} from '../types/api';
import { compareNativeSequence, sameNativeSequence } from './nativeSequence';
import {
  earliestNativeJournalCursor,
  nativeSourceKey,
  recordBelongsToTurn,
  uniquePresentationRecords,
} from './nativePresentation';
import { mergeResourceHistoryPage, resourcePageKey } from './resourceHistoryRead';

export async function verifyHistoryBody(
  text: string,
  reference: ConversationHistoryMessageRef
): Promise<void> {
  if (!/^(0|[1-9]\d*)$/.test(reference.bytes)) throw new Error('历史正文长度无效');
  const bytes = new TextEncoder().encode(text);
  if (BigInt(bytes.byteLength) !== BigInt(reference.bytes)) throw new Error('历史正文长度尚未闭合');
  if (reference.sha256) {
    const digest = await crypto.subtle.digest('SHA-256', bytes);
    const actual = Array.from(new Uint8Array(digest), (byte) =>
      byte.toString(16).padStart(2, '0')
    ).join('');
    if (actual !== reference.sha256) throw new Error('历史正文摘要与原引用不一致');
  }
}

export interface NativeDisplayBuffer {
  key: string;
  reference: ConversationHistoryMessageRef;
  chunks: string[];
  bytes: bigint;
  startCursor: string | null;
  startCursors: ReadonlySet<string>;
}

export interface NativeDisplaySession {
  buffer?: NativeDisplayBuffer;
  applied: Set<string>;
  cursors: Set<string>;
}

export function nativeFragmentKey(fragment: NativeHistoryDisplayFragment): string {
  const value = fragment.display_fragment;
  return JSON.stringify([
    value.kind,
    value.position ?? null,
    value.publication_event_id ?? null,
    value.body_ref?.ref ?? null,
    fragment.approved_tool_calls.map((call) => [
      call.position,
      call.call_id,
      call.publication_event_id,
    ]),
    fragment.message.native_presentation?.records.map((record) => [
      record.event_id,
      record.content_hash,
    ]) ?? null,
    fragment.activity_page?.items.map((item) =>
      item.state === 'inline' ? item.record.event_id : item.body_ref.reference
    ),
    fragment.resource_page && resourcePageKey(fragment.resource_page),
  ]);
}

export function verifiedNativeActivityRecord(
  value: unknown,
  item: NativeHistoryActivityRead
): NativePresentationRecord {
  if (!value || typeof value !== 'object' || Array.isArray(value))
    throw new Error('活动正文不是原记录');
  const record = value as NativePresentationRecord;
  const header = item.header;
  if (
    !record.cursor ||
    !record.scope ||
    !record.payload ||
    record.event_id !== header.event_id ||
    record.content_hash !== header.content_hash ||
    record.timestamp !== header.timestamp ||
    record.cursor.stream_id !== header.cursor.stream_id ||
    !sameNativeSequence(record.cursor.sequence, header.cursor.sequence) ||
    record.payload.kind !== header.payload_kind ||
    (Object.keys(header.scope) as Array<keyof typeof header.scope>).some(
      (key) => record.scope[key] !== header.scope[key]
    ) ||
    !recordBelongsToTurn(record, item.source)
  )
    throw new Error('活动正文与原批准身份头不一致');
  return record;
}

function mergeBlock(
  current: readonly AssistantBlockView[],
  incoming: AssistantBlockView
): AssistantBlockView[] {
  const values = [...current];
  const index = values.findIndex(
    (value) =>
      value.execution_id === incoming.execution_id &&
      value.block.request_id === incoming.block.request_id &&
      value.block.block_id === incoming.block.block_id
  );
  if (index < 0) return [...values, incoming];
  const previous = values[index];
  if (!previous) return values;
  if (sameNativeSequence(previous.block.sequence, incoming.block.sequence)) {
    if (
      previous.publication_event_id !== incoming.publication_event_id ||
      previous.block.delta !== incoming.block.delta
    )
      throw new Error('同一原生块序号出现不同批准内容');
    return values;
  }
  if (
    compareNativeSequence(incoming.block.sequence, previous.block.sequence) !== 1 ||
    previous.block.complete ||
    (previous.block.phase !== 'unknown' && previous.block.phase !== incoming.block.phase)
  ) {
    throw new Error('原生展示块的原顺序或阶段发生冲突');
  }
  values[index] = {
    ...incoming,
    content: previous.content + incoming.content,
    journal_source: earliestNativeJournalCursor(previous.journal_source, incoming.journal_source),
  };
  return values;
}

/** 只接收后端已批准且物理正文已闭合的片段，不用raw或阶段猜测发布。 */
export function mergeApprovedNativeFragment(
  message: ChatMessage,
  fragment: NativeHistoryDisplayFragment,
  body: string
): ChatMessage {
  const saved = fragment.message;
  let next: ChatMessage = {
    ...message,
    canonicalDetailAvailable:
      message.canonicalDetailAvailable === false || saved.canonical_detail_available === false
        ? false
        : (saved.canonical_detail_available ?? message.canonicalDetailAvailable),
  };
  if (fragment.resource_page) next = mergeResourceHistoryPage(next, fragment.resource_page);
  if (saved.turn_source) next.turnSource = saved.turn_source;
  if (saved.execution_status) next.executionStatus = saved.execution_status;
  if (fragment.display_fragment.kind === 'final_content') {
    next.content = body;
    next.finalAnswerConfirmed = saved.final_answer_confirmed === true;
    next.finalAnswerSource = saved.final_answer_source;
    next.finalAnswerExecutionId =
      saved.execution_status?.execution_id ?? saved.final_answer_source?.execution_id;
  } else if (fragment.display_fragment.kind === 'approved_part') {
    for (const view of saved.assistant_blocks ?? []) {
      next.assistantBlocks = mergeBlock(next.assistantBlocks ?? [], {
        ...view,
        content: body,
        block: { ...view.block, delta: body },
      });
    }
  } else if (saved.assistant_blocks && next.assistantBlocks === undefined) {
    // Some(empty)是原选择，不能以raw替代；None仍保持未观察到。
    next.assistantBlocks = saved.assistant_blocks;
  }
  if (saved.attachments) next.attachments = saved.attachments;
  if (fragment.approved_tool_calls.length > 0) {
    const tools = [...(next.transcriptTools ?? [])];
    for (const call of fragment.approved_tool_calls) {
      const transcriptRecords = tools
        .map((tool, index) => ({ tool, index }))
        .filter(
          ({ tool }) =>
            tool.workspaceId === call.source.workspace_id &&
            tool.conversationId === call.source.conversation_id &&
            tool.messageId === call.source.root_turn_id &&
            tool.callId === call.call_id
        );
      if (transcriptRecords.length === 1) {
        const match = transcriptRecords[0]!;
        tools[match.index] = {
          ...match.tool,
          sourceKind: call.source_kind,
          canonicalDetailAvailable:
            match.tool.canonicalDetailAvailable === false ||
            call.canonical_detail_available === false
              ? false
              : call.canonical_detail_available,
        };
      }
      const id = JSON.stringify([
        'approved-native-tool',
        call.source,
        call.call_id,
        call.publication_event_id,
      ]);
      const existing = tools.findIndex((tool) => tool.id === id);
      if (existing >= 0) {
        if (
          call.canonical_detail_available === false ||
          call.source_kind === 'imported_declaration'
        )
          tools[existing] = { ...tools[existing]!, canonicalDetailAvailable: false };
        continue;
      }
      tools.push({
        id,
        workspaceId: call.source.workspace_id,
        conversationId: call.source.conversation_id,
        messageId: call.source.root_turn_id,
        callId: call.call_id,
        callType: call.call_type,
        name: call.function_name,
        requestedArguments: call.arguments.state === 'loaded' ? call.arguments.value : undefined,
        requestedArgumentsRef:
          call.arguments.state === 'deferred' ? call.arguments.reference : undefined,
        sourceKind: call.source_kind,
        canonicalDetailAvailable:
          next.canonicalDetailAvailable === false ? false : call.canonical_detail_available,
        journalSource: call.journal_source,
      });
    }
    next.transcriptTools = tools;
    if (tools.some((tool) => tool.requestedArgumentsRef)) next.metadataLoadState = 'unloaded';
  }
  if (saved.native_presentation) {
    const previous = next.presentationRecords ?? [];
    const keys = new Set(
      previous.map((record) =>
        JSON.stringify([record.cursor.stream_id, record.event_id, record.content_hash])
      )
    );
    next.presentationRecords = [
      ...previous,
      ...saved.native_presentation.records.filter(
        (record) =>
          !keys.has(JSON.stringify([record.cursor.stream_id, record.event_id, record.content_hash]))
      ),
    ];
  }
  if (fragment.activity_page) {
    const page = fragment.activity_page;
    if (!next.turnSource || nativeSourceKey(page.source) !== nativeSourceKey(next.turnSource))
      throw new Error('活动页与原批准来源不一致');
    const records = page.items.flatMap((item) => (item.state === 'inline' ? [item.record] : []));
    if (records.some((record) => !recordBelongsToTurn(record, page.source)))
      throw new Error('活动记录与原批准来源不一致');
    next.presentationRecords = uniquePresentationRecords([
      ...(next.presentationRecords ?? []),
      ...records,
    ]);
    if (next.dialogueHistory) {
      const tools = [...(next.transcriptTools ?? [])];
      for (const record of records) {
        if (record.payload.kind !== 'tool_call') continue;
        const { call_id, name, publication_event_id } = record.payload.data;
        const id = JSON.stringify([
          'approved-native-tool',
          page.source,
          call_id,
          publication_event_id,
        ]);
        if (
          tools.some(
            (tool) =>
              tool.callId === call_id && tool.journalSource?.stream_id === record.cursor.stream_id
          )
        )
          continue;
        const summary = fragment.tool_summaries?.find(
          (tool) =>
            tool.owner.kind === 'chat' &&
            tool.owner.message_id === page.source.root_turn_id &&
            tool.call_id === call_id &&
            tool.workspace_id === page.source.workspace_id &&
            tool.conversation_id === page.source.conversation_id &&
            tool.name === name
        );
        tools.push({
          id,
          workspaceId: page.source.workspace_id,
          conversationId: page.source.conversation_id,
          messageId: page.source.root_turn_id,
          callId: call_id,
          name,
          sourceKind: summary ? 'invocation' : undefined,
          canonicalDetailAvailable: Boolean(summary) && next.canonicalDetailAvailable !== false,
          journalSource: record.cursor,
        });
      }
      next.transcriptTools = tools;
    }
    if (next.nativeHistory) {
      const deferred = [...(next.nativeHistory.activities ?? [])];
      for (const item of page.items)
        if (
          item.state === 'deferred' &&
          !deferred.some((prior) => prior.body_ref.reference === item.body_ref.reference)
        )
          deferred.push({ source: page.source, ...item, state: 'unloaded', error: null });
      next.nativeHistory = { ...next.nativeHistory, activities: deferred };
    }
  }
  if (next.transcriptTools?.length) {
    const steps = [
      ...(next.assistantBlocks ?? []).map((view, index) => ({
        step: { type: 'assistant' as const, index },
        cursor: view.journal_source,
      })),
      ...next.transcriptTools.map((tool) => ({
        step: { type: 'tool' as const, callId: tool.id },
        cursor: tool.journalSource,
      })),
    ];
    steps.sort((a, b) =>
      a.cursor && b.cursor && a.cursor.stream_id === b.cursor.stream_id
        ? (compareNativeSequence(a.cursor.sequence, b.cursor.sequence) ?? 0)
        : 0
    );
    next.executionSteps = steps.map((value) => value.step);
  }
  if (next.canonicalDetailAvailable === false && next.transcriptTools)
    next.transcriptTools = next.transcriptTools.map((record) => ({
      ...record,
      canonicalDetailAvailable: false,
    }));
  next.presentationUnavailable = saved.presentation_unavailable === true;
  return next;
}

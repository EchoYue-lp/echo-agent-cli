import { describe, expect, it } from 'vitest';
import { nativeSequence, compareNativeSequence, sameNativeSequence } from './nativeSequence';
import { parseNativeHistoryJson } from './nativeHistoryJson';
import {
  mergeApprovedNativeFragment,
  nativeFragmentKey,
  verifyHistoryBody,
} from './nativeHistoryRead';
import { transcriptToolExecution } from '../types/api';
import type { ChatMessage, NativeHistoryDisplayFragment, ToolExecution } from '../types/api';

const original: ChatMessage = { id: 'history-row', role: 'assistant', content: '', timestamp: 1 };
const fragment = (
  sequence: string,
  text: string,
  complete = false
): NativeHistoryDisplayFragment => ({
  message: {
    role: 'assistant',
    created_at: '2026-11-14T00:00:00Z',
    content: null,
    assistant_blocks: [
      {
        execution_id: 'execution',
        publication_event_id: `publication-${sequence}`,
        journal_source: { stream_id: 'journal', sequence },
        content: text,
        block: {
          block_id: 'block',
          request_id: 'request',
          sequence,
          phase: 'commentary',
          delta: text,
          complete,
          provider: null,
          reasoning: null,
        },
      },
    ],
  },
  native_parts: [],
  approved_tool_calls: [],
  activity_page: null,
  resource_page: null,
  display_fragment: {
    kind: 'approved_part',
    position: sequence,
    publication_event_id: `publication-${sequence}`,
    body_complete: true,
    body_ref: { ref: `body-${sequence}`, bytes: String(new TextEncoder().encode(text).byteLength) },
  },
});

describe('精确原生历史坐标与批准正文', () => {
  it.each(['empty', 'activity', 'tool_calls'] as const)(
    'preserves a message-level owner denial through the %s stage and later source fallback',
    (kind) => {
      const record = {
        id: 'retained-original-reference',
        workspaceId: 'original-workspace',
        conversationId: 'original-conversation',
        messageId: 'original-root',
        callId: 'original-call',
        name: 'original-tool',
        canonicalDetailAvailable: true,
        requestedArguments: '{"exact":18446744073709551615}',
      };
      const message: ChatMessage = {
        ...original,
        transcriptTools: [record],
        executionSteps: [{ type: 'tool', callId: record.id }],
      };
      // Deliberately synthetic preloaded collision; this is a unit control, never
      // an endpoint response in the actual Rust transport replay.
      const collision: ToolExecution = {
        id: record.id,
        call_id: record.callId,
        workspace_id: record.workspaceId,
        conversation_id: record.conversationId,
        database_id: 'target-db',
        workspace_generation: 'original-generation',
        owner: { kind: 'chat', message_id: record.messageId },
        name: record.name,
        args_preview: record.requestedArguments,
        status: 'succeeded',
        started_at: 1,
        detail_ref: 'target-detail',
      };
      expect(transcriptToolExecution(record, { [record.id]: collision })).toBe(collision);
      const stage: NativeHistoryDisplayFragment = {
        ...fragment('1', ''),
        message: {
          role: 'assistant',
          content: null,
          created_at: '2026-11-14T00:00:00Z',
          canonical_detail_available: false,
        },
        display_fragment: { kind, body_ref: null, body_complete: true },
      };
      const denied = mergeApprovedNativeFragment(message, stage, '');
      expect(denied.canonicalDetailAvailable).toBe(false);
      expect(denied.transcriptTools?.[0]).toEqual({ ...record, canonicalDetailAvailable: false });
      expect(
        transcriptToolExecution(denied.transcriptTools![0]!, { [record.id]: collision })
      ).toBeUndefined();
      const later = mergeApprovedNativeFragment(
        denied,
        {
          ...stage,
          message: {
            ...stage.message,
            canonical_detail_available: true,
          },
        },
        ''
      );
      expect(later.canonicalDetailAvailable).toBe(false);
      expect(later.transcriptTools?.[0]?.canonicalDetailAvailable).toBe(false);
      expect(later.transcriptTools?.[0]?.requestedArguments).toBe(record.requestedArguments);
      expect(later.executionSteps).toEqual(message.executionSteps);
    }
  );

  it('keeps u64 coordinates exact while matching safe live numbers to history strings', () => {
    expect(compareNativeSequence('9007199254740993', '9007199254740992')).toBe(1);
    expect(sameNativeSequence('18', 18)).toBe(true);
    for (const invalid of [Number.MAX_SAFE_INTEGER + 1, -1, '01', '1e3', '18446744073709551616'])
      expect(nativeSequence(invalid)).toBeUndefined();
    expect(nativeSequence('18446744073709551615')).toBe(18446744073709551615n);
  });

  it('normalizes deferred native coordinates before parsing and preserves opaque field meanings', () => {
    const value = parseNativeHistoryJson(
      '{"sequence":9007199254740993,"records":[{"through_sequence":18446744073709551615}],"args":{"sequence":12},"spec":{"sequence":4},"text":' +
        JSON.stringify('"sequence":123') +
        '}'
    );
    expect(value).toEqual({
      sequence: '9007199254740993',
      records: [{ through_sequence: '18446744073709551615' }],
      args: { sequence: 12 },
      spec: { sequence: 4 },
      text: '"sequence":123',
    });
    expect(() => parseNativeHistoryJson('{"sequence":1}garbage')).toThrow();
    expect(() => parseNativeHistoryJson('{"sequence":1,}')).toThrow();
  });

  it('checks original UTF-8 bytes and digest, including same-length corruption', async () => {
    const text = '中文🧭';
    const digest = new Uint8Array(
      await crypto.subtle.digest('SHA-256', new TextEncoder().encode(text))
    );
    const sha256 = [...digest].map((byte) => byte.toString(16).padStart(2, '0')).join('');
    const reference = {
      ref: 'original',
      bytes: String(new TextEncoder().encode(text).byteLength),
      sha256,
    };
    await expect(verifyHistoryBody(text, reference)).resolves.toBeUndefined();
    await expect(verifyHistoryBody('替换🧭', reference)).rejects.toThrow('摘要');
    await expect(verifyHistoryBody('短', reference)).rejects.toThrow('长度');
  });

  it('merges each complete physical body once and preserves first journal observation', () => {
    const a = fragment('9007199254740993', '首段');
    const first = mergeApprovedNativeFragment(original, a, '首段');
    const duplicate = mergeApprovedNativeFragment(first, a, '首段');
    expect(duplicate.assistantBlocks).toHaveLength(1);
    const last = mergeApprovedNativeFragment(
      duplicate,
      fragment('9007199254740994', '尾段', true),
      '尾段'
    );
    expect(last.assistantBlocks?.[0]?.content).toBe('首段尾段');
    expect(last.assistantBlocks?.[0]?.block.sequence).toBe('9007199254740994');
    expect(last.assistantBlocks?.[0]?.journal_source?.sequence).toBe('9007199254740993');
    expect(() =>
      mergeApprovedNativeFragment(last, fragment('9007199254740995', '不合法后继'), '不合法后继')
    ).toThrow();
    const conflict = fragment('9007199254740993', '变造同序号');
    expect(() => mergeApprovedNativeFragment(first, conflict, '变造同序号')).toThrow(
      '同一原生块序号'
    );
  });

  it.each(['invocation', 'imported_declaration'] as const)(
    'preserves original %s provenance and explicit canonical owner denial',
    (sourceKind) => {
      const tool: NativeHistoryDisplayFragment = {
        message: { role: 'assistant', content: null, created_at: '2026-11-14T00:00:00Z' },
        native_parts: [],
        activity_page: null,
        resource_page: null,
        display_fragment: { kind: 'empty', body_complete: true, body_ref: null },
        approved_tool_calls: [
          {
            position: '1',
            call_id: 'call',
            call_type: 'function',
            function_name: 'shell',
            arguments: { state: 'deferred', reference: { ref: 'args', bytes: '10000000' } },
            arguments_canonical_sha256: 'sha',
            provider_source: { state: 'absent' },
            provider_coordinates: { state: 'absent' },
            source: {
              workspace_id: 'original-workspace',
              conversation_id: 'original-conversation',
              root_turn_id: 'original-message',
              turn_id: 'original-turn',
              execution_id: 'original-execution',
            },
            source_kind: sourceKind,
            canonical_detail_available: false,
            publication_event_id: 'original-tool-pending',
            journal_source: { stream_id: 'journal', sequence: '9007199254740993' },
          },
        ],
      };
      const value = mergeApprovedNativeFragment(original, tool, '');
      expect(value.transcriptTools?.[0]).toMatchObject({
        workspaceId: 'original-workspace',
        conversationId: 'original-conversation',
        messageId: 'original-message',
        sourceKind,
        canonicalDetailAvailable: false,
        requestedArgumentsRef: { ref: 'args' },
      });
      expect(value.transcriptTools?.[0]?.requestedArguments).toBeUndefined();
      expect(value.executionStatus).toBeUndefined();
      expect(nativeFragmentKey(tool)).not.toBe(
        nativeFragmentKey({ ...tool, approved_tool_calls: [] })
      );
    }
  );
});

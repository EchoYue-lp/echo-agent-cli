import { describe, expect, it } from 'vitest';
import type { NativePresentationSupplement, NativeTurnSource, SavedMessage } from '../types/api';
import {
  assessPresentationRead,
  nativeToolMessageBindings,
  savedPresentationBySource,
} from './nativePresentation';

const source: NativeTurnSource = {
  workspace_id: 'ws',
  conversation_id: 'conv-1',
  root_turn_id: 'root-1',
  turn_id: 'turn-1',
  execution_id: 'exec-1',
};

function message(overrides: Partial<SavedMessage> = {}): SavedMessage {
  return {
    role: 'assistant',
    created_at: '2026-11-10T01:00:00Z',
    content: '回答',
    ...overrides,
  } as SavedMessage;
}

function supplement(
  overrides: Partial<NativePresentationSupplement> = {}
): NativePresentationSupplement {
  return {
    source,
    journal_identity: { stream_id: 's1', sequence: 1 },
    through_sequence: 10,
    first_observed_sequence: 1,
    prefix_complete: true,
    records: [],
    ...overrides,
  };
}

describe('展示读取完整性', () => {
  it('空白会话与无执行来源的普通用户消息不产生缺口', () => {
    expect(assessPresentationRead([], new Map()).status).toBe('complete');
    const messages = [message({ role: 'user' })];
    expect(assessPresentationRead(messages, savedPresentationBySource(messages))).toEqual({
      status: 'complete',
      reasons: [],
    });
  });

  it('历史 assistant 没有可信来源时不能宣称完整零记录', () => {
    const messages = [message()];
    expect(assessPresentationRead(messages, savedPresentationBySource(messages)).status).toBe(
      'incomplete'
    );
  });

  it('即使没有 turn_source 也保留后端明确标记的不可用事实', () => {
    const messages = [message({ role: 'user', presentation_unavailable: true })];
    expect(assessPresentationRead(messages, savedPresentationBySource(messages)).reasons).toContain(
      '展示补充不可用'
    );
  });

  it('补充完整时判为 complete', () => {
    const messages = [message({ turn_source: source, native_presentation: supplement() })];
    expect(assessPresentationRead(messages, savedPresentationBySource(messages)).status).toBe(
      'complete'
    );
  });

  it('有来源却没有补充时判为不完整，不当作从未启动子智能体', () => {
    const messages = [message({ turn_source: source })];
    const read = assessPresentationRead(messages, savedPresentationBySource(messages));
    expect(read.status).toBe('incomplete');
    expect(read.reasons).toContain('历史记录缺少展示补充');
  });

  it('补充不可用时判为不完整', () => {
    const messages = [message({ turn_source: source, presentation_unavailable: true })];
    const read = assessPresentationRead(messages, savedPresentationBySource(messages));
    expect(read.status).toBe('incomplete');
    expect(read.reasons).toContain('展示补充不可用');
  });

  it('只读到前缀时判为不完整', () => {
    const messages = [
      message({ turn_source: source, native_presentation: supplement({ prefix_complete: false }) }),
    ];
    const read = assessPresentationRead(messages, savedPresentationBySource(messages));
    expect(read.reasons).toContain('展示补充只包含事件前缀');
  });

  it('同一来源两份补充的 journal identity 冲突时判为不完整', () => {
    const messages = [
      message({ turn_source: source, native_presentation: supplement() }),
      message({
        turn_source: source,
        native_presentation: supplement({ journal_identity: { stream_id: 's2', sequence: 1 } }),
      }),
    ];
    const read = assessPresentationRead(messages, savedPresentationBySource(messages));
    expect(read.status).toBe('incomplete');
    expect(read.reasons).toContain('同一来源的展示补充存在冲突');
  });

  it('多个原因一起保留', () => {
    const other: NativeTurnSource = { ...source, turn_id: 'turn-2', execution_id: 'exec-2' };
    const messages = [
      message({ turn_source: source, presentation_unavailable: true }),
      message({ turn_source: other }),
    ];
    const read = assessPresentationRead(messages, savedPresentationBySource(messages));
    expect(read.reasons).toEqual(['展示补充不可用', '历史记录缺少展示补充']);
  });
});

describe('原生工具调用的历史归属', () => {
  function fixture() {
    const record = {
      cursor: { stream_id: 'journal-1', sequence: 1 },
      event_id: 'event-1',
      content_hash: 'hash-1',
      timestamp: '2026-11-12T02:24:00Z',
      scope: { ...source, message_id: source.root_turn_id },
      payload: {
        kind: 'tool_call' as const,
        data: {
          execution_id: source.execution_id,
          publication_event_id: 'publication-1',
          call_id: 'call-1',
          name: 'shell',
        },
      },
    };
    const value = supplement({ records: [record] });
    const requested = message({
      content: null,
      turn_source: source,
      tool_calls: [
        {
          id: 'call-1',
          type: 'function',
          function: { name: 'shell', arguments: '{}' },
        },
      ],
    });
    const messages = [message({ turn_source: source, native_presentation: value }), requested];
    return { record, value, requested, messages };
  }

  it('在后端确认的轮次中匹配原工具 owner，保持原消息标识不变', () => {
    const { messages, requested } = fixture();
    const bound = nativeToolMessageBindings(
      messages,
      savedPresentationBySource(messages),
      'ws',
      'conv-1'
    );
    expect(bound.get('call-1')).toBe('root-1');
    expect(requested.turn_source).toBe(source);
    expect(requested.message_id).toBeUndefined();
    expect(assessPresentationRead(messages, savedPresentationBySource(messages)).status).toBe(
      'complete'
    );
  });

  it.each([
    'missing',
    'missing-source',
    'incomplete',
    'foreign-workspace',
    'foreign-conversation',
    'foreign-owner',
    'foreign-execution',
    'wrong-name',
    'duplicate-publication',
    'duplicate-call',
    'conflicting-source',
    'unavailable',
    'internal-agent',
  ])('不通过 %s 的记录补造关联', (mode) => {
    const { record, value, requested, messages } = fixture();
    if (mode === 'missing') value.records = [];
    if (mode === 'missing-source') requested.turn_source = undefined;
    if (mode === 'incomplete') value.prefix_complete = false;
    if (mode === 'foreign-workspace') value.source = { ...source, workspace_id: 'foreign' };
    if (mode === 'foreign-conversation') value.source = { ...source, conversation_id: 'foreign' };
    if (mode === 'foreign-owner') record.scope.message_id = 'foreign';
    if (mode === 'foreign-execution') record.payload.data.execution_id = 'foreign';
    if (mode === 'wrong-name') record.payload.data.name = 'other-tool';
    if (mode === 'duplicate-publication')
      value.records.push({
        ...record,
        event_id: 'event-2',
        cursor: { stream_id: 'journal-1', sequence: 2 },
      });
    if (mode === 'duplicate-call') messages.push({ ...requested });
    if (mode === 'conflicting-source')
      requested.turn_source = { ...source, execution_id: 'foreign' };
    if (mode === 'unavailable') requested.presentation_unavailable = true;
    if (mode === 'internal-agent') requested.internal_agent = true;
    const bound = nativeToolMessageBindings(
      messages,
      savedPresentationBySource(messages),
      'ws',
      'conv-1'
    );
    expect(bound.size).toBe(0);
    expect(messages.at(1)).toBe(requested);
  });
});

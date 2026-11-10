import { describe, expect, it } from 'vitest';
import type { NativePresentationSupplement, NativeTurnSource, SavedMessage } from '../types/api';
import { assessPresentationRead, savedPresentationBySource } from './nativePresentation';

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
  it('没有 turn_source 的普通消息不参与评估', () => {
    const messages = [message()];
    expect(assessPresentationRead(messages, savedPresentationBySource(messages))).toEqual({
      status: 'complete',
      reasons: [],
    });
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

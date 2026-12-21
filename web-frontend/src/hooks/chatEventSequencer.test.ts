import { beforeEach, describe, expect, it } from 'vitest';
import type { ChatEventEnvelope } from '../types/api';
import {
  ChatEventSequencer,
  forgetChatEventStream,
  resetChatEventCursorsForTest,
} from './chatEventSequencer';

const envelope = (sequence: number): ChatEventEnvelope => ({
  schema_version: 2,
  workspace_id: 'workspace-1',
  event_id: `event-${sequence}`,
  content_hash: `hash-${sequence}`,
  sequence,
  stream_id: 'conversation:one',
  conversation_id: 'one',
  root_turn_id: 'turn-1',
  turn_id: 'turn-1',
  message_id: 'turn-1',
  timestamp: '2026-08-18T00:00:00Z',
  payload: { source: 'turn_status', event: { status: 'running' } },
});

const turnEnvelope = (sequence: number, turnId: string): ChatEventEnvelope => ({
  ...envelope(sequence),
  event_id: `event-${turnId}-${sequence}`,
  content_hash: `hash-${turnId}-${sequence}`,
  turn_id: turnId,
  root_turn_id: turnId,
  message_id: turnId,
});

const lifecycleEnvelope = (sequence: number, phase: 'persisted' | 'attempt_started') =>
  ({
    ...turnEnvelope(sequence, `input-${phase}`),
    payload: { source: 'input_lifecycle', event: { phase } },
  }) as ChatEventEnvelope;

describe('ChatEventSequencer', () => {
  beforeEach(resetChatEventCursorsForTest);

  it('保留处理失败的原事件，后续输入可以重试并继续处理真实终态', () => {
    const sequencer = new ChatEventSequencer();
    const applied: number[] = [];
    let fail = true;
    const apply = (event: ChatEventEnvelope) => {
      if (event.sequence === 2 && fail) throw new Error('投影暂时不可用');
      applied.push(event.sequence);
    };
    sequencer.ingest(envelope(1), apply);
    expect(() => sequencer.ingest(envelope(2), apply)).toThrow('投影暂时不可用');
    expect(sequencer.cursor('conversation:one')).toBe(1);

    fail = false;
    sequencer.ingest(
      { ...envelope(3), payload: { source: 'turn_status', event: { status: 'completed' } } },
      apply
    );
    expect(applied).toEqual([1, 2, 3]);
    expect(sequencer.cursor('conversation:one')).toBe(3);
  });

  it('orders a live event that races ahead of replay and deduplicates it', () => {
    const sequencer = new ChatEventSequencer();
    const applied: number[] = [];
    sequencer.ingest(envelope(3), (event) => applied.push(event.sequence));
    sequencer.ingestReplay(
      {
        events: [envelope(1), envelope(2), envelope(3)],
        retained_earliest_cursor: 1,
        returned_earliest_cursor: 1,
        latest_cursor: 3,
        truncated: false,
      },
      (event) => applied.push(event.sequence)
    );
    expect(applied).toEqual([1, 2, 3]);
  });

  it('rebases only when the backend explicitly reports a retention gap', () => {
    const sequencer = new ChatEventSequencer();
    const applied: number[] = [];
    sequencer.ingestReplay(
      {
        events: [envelope(8), envelope(9)],
        retained_earliest_cursor: 5,
        returned_earliest_cursor: 8,
        latest_cursor: 9,
        truncated: true,
      },
      (event) => applied.push(event.sequence)
    );
    expect(applied).toEqual([8, 9]);
    expect(sequencer.cursor('conversation:one')).toBe(9);
  });

  it('drops an old cursor and pending gap when a deleted stream ID is recreated', () => {
    const sequencer = new ChatEventSequencer();
    const applied: number[] = [];
    const apply = (event: ChatEventEnvelope) => applied.push(event.sequence);

    sequencer.ingest(envelope(1), apply);
    sequencer.ingest(envelope(3), apply);
    forgetChatEventStream('conversation:one');
    sequencer.ingest(envelope(1), apply);
    sequencer.ingest(envelope(2), apply);

    expect(applied).toEqual([1, 1, 2]);
    expect(sequencer.cursor('conversation:one')).toBe(2);
  });

  it('advances the cursor without projecting an observed older turn over the latest turn', () => {
    const sequencer = new ChatEventSequencer();
    const projected: string[] = [];
    const apply = (event: ChatEventEnvelope) => projected.push(event.turn_id);

    sequencer.ingest(turnEnvelope(1, 'turn-a'), apply);
    sequencer.ingest(turnEnvelope(2, 'turn-b'), apply);
    sequencer.ingest(turnEnvelope(3, 'turn-a'), apply);
    sequencer.ingest(turnEnvelope(4, 'turn-b'), apply);

    expect(projected).toEqual(['turn-a', 'turn-b', 'turn-b']);
    expect(sequencer.cursor('conversation:one')).toBe(4);
  });

  it('applies lifecycle facts continuously without changing latest-turn selection', () => {
    const sequencer = new ChatEventSequencer();
    const projected: Array<[number, string]> = [];
    const apply = (event: ChatEventEnvelope) => projected.push([event.sequence, event.turn_id]);

    sequencer.ingest(lifecycleEnvelope(1, 'persisted'), apply);
    sequencer.ingest(lifecycleEnvelope(2, 'attempt_started'), apply);
    sequencer.ingest(turnEnvelope(3, 'turn-live'), apply);
    sequencer.ingest(lifecycleEnvelope(4, 'attempt_started'), apply);
    sequencer.ingest(turnEnvelope(5, 'turn-live'), apply);

    expect(projected).toEqual([
      [1, 'input-persisted'],
      [2, 'input-attempt_started'],
      [3, 'turn-live'],
      [4, 'input-attempt_started'],
      [5, 'turn-live'],
    ]);
    expect(sequencer.cursor('conversation:one')).toBe(5);
  });

  it('旧轮保存观察持续投影，但旧轮正文仍不能覆盖当前轮', () => {
    const sequencer = new ChatEventSequencer();
    const applied: number[] = [];
    const apply = (event: ChatEventEnvelope) => applied.push(event.sequence);
    const oldSave = {
      ...turnEnvelope(3, 'turn-a'),
      payload: {
        source: 'agent',
        event: {
          payload: {
            type: 'transcript_projection_settlement',
            data: { status: 'blocked', operation_id: 'original-operation' },
          },
        },
      },
    } as ChatEventEnvelope;
    sequencer.ingest(turnEnvelope(1, 'turn-a'), apply);
    sequencer.ingest(turnEnvelope(2, 'turn-b'), apply);
    sequencer.ingest(oldSave, apply);
    sequencer.ingest(turnEnvelope(4, 'turn-a'), apply);
    sequencer.ingest(turnEnvelope(5, 'turn-b'), apply);
    expect(applied).toEqual([1, 2, 3, 5]);
    expect(sequencer.cursor('conversation:one')).toBe(5);
  });

  it('keeps continuation execution and its root terminal visible across turn ids', () => {
    const sequencer = new ChatEventSequencer();
    const projected: Array<[number, string]> = [];
    const apply = (event: ChatEventEnvelope) =>
      projected.push([event.sequence, event.payload.source]);
    const execution = {
      ...turnEnvelope(2, 'continuation-turn'),
      root_turn_id: 'root-turn',
      message_id: 'root-turn',
      payload: {
        source: 'execution',
        event: {
          workspace_id: 'workspace-1',
          conversation_id: 'one',
          run_id: '',
          scope: 'subagent',

          execution_id: 'execution-1',
          event: 'token_delta',
          agent: 'explorer',
          payload: { content: 'working' },
          framework_event: null,
        },
      },
    } as ChatEventEnvelope;
    const rootTerminal = {
      ...turnEnvelope(3, 'root-turn'),
      payload: { source: 'turn_status', event: { status: 'completed' } },
    } as ChatEventEnvelope;

    sequencer.ingest(turnEnvelope(1, 'root-turn'), apply);
    sequencer.ingest(execution, apply);
    sequencer.ingest(rootTerminal, apply);

    expect(projected).toEqual([
      [1, 'turn_status'],
      [2, 'execution'],
      [3, 'turn_status'],
    ]);
  });
});

describe('durable journal generations', () => {
  beforeEach(resetChatEventCursorsForTest);

  it('resets an old cursor and rejects delayed events and replay from the retired generation', () => {
    const sequencer = new ChatEventSequencer();
    const seen: string[] = [];
    const apply = (event: ChatEventEnvelope) =>
      seen.push(`${event.journal_generation}:${event.sequence}`);
    sequencer.ingest({ ...envelope(1), journal_generation: 'old' }, apply);
    sequencer.ingest({ ...envelope(2), journal_generation: 'old' }, apply);
    sequencer.ingestReplay(
      {
        stream_id: 'conversation:one',
        journal_generation: 'new',
        cursor_reset: true,
        events: [{ ...envelope(1), journal_generation: 'new' }],
        retained_earliest_cursor: 1,
        returned_earliest_cursor: 1,
        latest_cursor: 1,
        truncated: false,
      },
      apply
    );
    sequencer.ingest({ ...envelope(3), journal_generation: 'old' }, apply);
    sequencer.ingestReplay(
      {
        stream_id: 'conversation:one',
        journal_generation: 'old',
        cursor_reset: false,
        events: [{ ...envelope(3), journal_generation: 'old' }],
        retained_earliest_cursor: 1,
        returned_earliest_cursor: 3,
        latest_cursor: 3,
        truncated: false,
      },
      apply
    );
    expect(seen).toEqual(['old:1', 'old:2', 'new:1']);
    expect(sequencer.cursor('conversation:one')).toBe(1);
    expect(sequencer.generation('conversation:one')).toBe('new');
  });

  it('requests replay for an unseen generation whose live prefix is missing', () => {
    const sequencer = new ChatEventSequencer();
    const applied: number[] = [];
    const event = { ...envelope(5), journal_generation: 'new' };
    expect(sequencer.needsGenerationReplay(event)).toBe(true);
    sequencer.ingest(event, (item) => applied.push(item.sequence));
    expect(applied).toEqual([]);
  });
});

describe('deleted journal generation', () => {
  beforeEach(resetChatEventCursorsForTest);
  it('ignores a delayed first event after deletion', () => {
    const sequencer = new ChatEventSequencer();
    const applied: number[] = [];
    const event = { ...envelope(1), journal_generation: 'deleted' };
    sequencer.ingest(event, (item) => applied.push(item.sequence));
    forgetChatEventStream(event.stream_id);
    sequencer.ingest(event, (item) => applied.push(item.sequence));
    expect(applied).toEqual([1]);
    expect(sequencer.cursor(event.stream_id)).toBe(0);
  });
});

describe('重放请求的代次和流归属', () => {
  beforeEach(resetChatEventCursorsForTest);
  const streamId = 'conversation:one';
  const page = (generation: string | null) => ({
    stream_id: streamId,
    journal_generation: generation,
    cursor_reset: true,
    events: generation ? [envelope(1)] : [],
    retained_earliest_cursor: generation ? 1 : null,
    returned_earliest_cursor: generation ? 1 : null,
    latest_cursor: generation ? 1 : 0,
    truncated: false,
  });

  it('拒绝晚到的空重置、跨流页面及旧投影，换代实时首包等待权威读回', () => {
    const sequencer = new ChatEventSequencer();
    const applied: string[] = [];
    const apply = (evt: ChatEventEnvelope) => applied.push(evt.journal_generation ?? 'missing');
    sequencer.ingest({ ...envelope(1), journal_generation: 'current' }, apply);
    const before = sequencer.beginReplay(streamId);
    sequencer.ingest({ ...envelope(1), journal_generation: 'unseen-old' }, apply);
    expect(applied).toEqual(['current']);
    expect(sequencer.ingestReplay({ ...page('wrong'), stream_id: 'another' }, apply, before)).toBe(
      false
    );
    expect(
      sequencer.ingestReplay(
        { ...page('wrong'), events: [{ ...envelope(1), stream_id: 'another' }] },
        apply,
        before
      )
    ).toBe(false);
    expect(sequencer.ingestReplay(page('next'), apply, before)).toBe(true);
    expect(sequencer.ingestReplay(page(null), apply, before)).toBe(false);
    expect(sequencer.acceptsReplay(page('current'), before, true)).toBe(false);
    expect(sequencer.acceptsReplay(page('unseen-old'), sequencer.beginReplay(streamId), true)).toBe(
      false
    );
    expect(sequencer.generation(streamId)).toBe('next');
    expect(applied).toEqual(['current', 'next']);
  });

  it('删除前已发出的查询不能覆盖重建后的会话，也不能恢复未知首包', () => {
    const sequencer = new ChatEventSequencer();
    const before = sequencer.beginReplay(streamId);
    const applied: number[] = [];
    const apply = (evt: ChatEventEnvelope) => applied.push(evt.sequence);
    forgetChatEventStream(streamId);
    sequencer.ingest({ ...envelope(1), journal_generation: 'stale' }, apply);
    expect(sequencer.ingestReplay(page('stale'), apply, before)).toBe(false);
    expect(applied).toEqual([]);
    expect(sequencer.ingestReplay(page('rebuilt'), apply, sequencer.beginReplay(streamId))).toBe(
      true
    );
    expect(applied).toEqual([1]);
  });
});

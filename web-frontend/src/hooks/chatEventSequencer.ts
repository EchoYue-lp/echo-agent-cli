import type { ChatEventEnvelope, ChatEventReplay } from '../types/api';

// Zustand survives a hook remount in the same WebView, so the applied cursor
// must survive as well. Otherwise replay can apply the same material event twice.
const appliedCursorByStream = new Map<string, number>();
const generationByStream = new Map<string, number>();
const journalGenerationByStream = new Map<string, string>();
const lastRetiredByStream = new Map<string, string>();
type ReplayRequest = { streamId: string; epoch: number; journalGeneration?: string };
const MAX_OBSERVED_TURNS_PER_STREAM = 256;
const latestTurnByStream = new Map<string, string>();
const observedTurnsByStream = new Map<string, Map<string, true>>();

export class ChatEventSequencer {
  private pendingByStream = new Map<string, Map<number, ChatEventEnvelope>>();
  private observedGenerationByStream = new Map<string, number>();

  cursor(streamId: string): number {
    this.synchronizeGeneration(streamId);
    return appliedCursorByStream.get(streamId) ?? 0;
  }

  generation(streamId: string): string | undefined {
    return journalGenerationByStream.get(streamId);
  }

  needsGenerationReplay(envelope: ChatEventEnvelope): boolean {
    return (
      !!envelope.journal_generation &&
      envelope.journal_generation !== this.generation(envelope.stream_id) &&
      lastRetiredByStream.get(envelope.stream_id) !== envelope.journal_generation
    );
  }

  beginReplay(streamId: string): ReplayRequest {
    return {
      streamId,
      epoch: generationByStream.get(streamId) ?? 0,
      journalGeneration: this.generation(streamId),
    };
  }

  acceptsReplay(replay: ChatEventReplay, request: ReplayRequest, projectionOnly = false): boolean {
    const { streamId, epoch, journalGeneration } = request;
    if (
      (generationByStream.get(streamId) ?? 0) !== epoch ||
      this.generation(streamId) !== journalGeneration
    )
      return false;
    if (replay.stream_id !== undefined && replay.stream_id !== streamId) return false;
    const incoming = replay.journal_generation ?? undefined;
    if (projectionOnly && incoming !== journalGeneration) return false;
    if (incoming !== journalGeneration && journalGeneration && !replay.cursor_reset) return false;
    if (incoming && lastRetiredByStream.get(streamId) === incoming) return false;
    if (!incoming && replay.cursor_reset && replay.events.length > 0) return false;
    return replay.events.every(
      (event) =>
        event.stream_id === streamId &&
        (!event.journal_generation || event.journal_generation === incoming)
    );
  }

  ingest(envelope: ChatEventEnvelope, apply: (event: ChatEventEnvelope) => void): void {
    if (envelope.journal_generation) {
      if (this.generation(envelope.stream_id) !== envelope.journal_generation) {
        // 只有全新流的首包可直接建立身份。删除或换代后的实时包须由持久化重放确认。
        if (
          envelope.sequence !== 1 ||
          generationByStream.has(envelope.stream_id) ||
          this.cursor(envelope.stream_id) > 0
        )
          return;
        this.adoptJournalGeneration(envelope.stream_id, envelope.journal_generation);
      }
    } else if (this.generation(envelope.stream_id)) {
      return;
    }
    const cursor = this.cursor(envelope.stream_id);
    if (envelope.sequence <= cursor) return;
    const pending = this.pendingByStream.get(envelope.stream_id) ?? new Map();
    pending.set(envelope.sequence, envelope);
    this.pendingByStream.set(envelope.stream_id, pending);
    this.drain(envelope.stream_id, apply);
  }

  ingestReplay(
    replay: ChatEventReplay,
    apply: (event: ChatEventEnvelope) => void,
    request?: ReplayRequest
  ): boolean {
    const first = replay.events[0];
    const streamId = request?.streamId ?? replay.stream_id ?? first?.stream_id;
    if (streamId && !this.acceptsReplay(replay, request ?? this.beginReplay(streamId)))
      return false;
    if (streamId && replay.journal_generation) {
      this.adoptJournalGeneration(streamId, replay.journal_generation);
    } else if (streamId && replay.cursor_reset) {
      forgetChatEventStream(streamId);
      this.synchronizeGeneration(streamId);
    }
    if (
      replay.truncated &&
      first &&
      replay.returned_earliest_cursor === first.sequence &&
      first.sequence > this.cursor(first.stream_id) + 1
    ) {
      appliedCursorByStream.set(first.stream_id, first.sequence - 1);
    }
    for (const envelope of replay.events) {
      this.ingest(
        replay.journal_generation
          ? { ...envelope, journal_generation: replay.journal_generation }
          : envelope,
        apply
      );
    }
    return true;
  }

  private drain(streamId: string, apply: (event: ChatEventEnvelope) => void): void {
    const pending = this.pendingByStream.get(streamId);
    if (!pending) return;
    let next = this.cursor(streamId) + 1;
    while (pending.has(next)) {
      const envelope = pending.get(next);
      if (envelope) {
        const terminalTurnStatus =
          envelope.payload.source === 'turn_status' &&
          ['completed', 'failed', 'cancelled'].includes(envelope.payload.event.status);
        if (
          envelope.payload.source === 'input_lifecycle' ||
          envelope.payload.source === 'execution' ||
          (envelope.payload.source === 'agent' &&
            envelope.payload.event.payload.type === 'transcript_projection_settlement') ||
          terminalTurnStatus ||
          shouldProjectTurn(envelope.stream_id, envelope.turn_id)
        ) {
          apply(envelope);
        }
        // 投影成功后才消费。异常时保留原事件与游标，后续重放可以重试，
        // 避免提前删除导致真实终态永久堵在一个已丢失的序号之后。
        pending.delete(next);
        appliedCursorByStream.set(streamId, next);
      }
      next += 1;
    }
    if (pending.size === 0) this.pendingByStream.delete(streamId);
  }

  private adoptJournalGeneration(streamId: string, generation: string): void {
    const previous = journalGenerationByStream.get(streamId);
    if (previous === generation) return;
    forgetChatEventStream(streamId);
    journalGenerationByStream.set(streamId, generation);
    this.synchronizeGeneration(streamId);
  }

  private synchronizeGeneration(streamId: string): void {
    const generation = generationByStream.get(streamId) ?? 0;
    if (this.observedGenerationByStream.get(streamId) === generation) return;
    this.pendingByStream.delete(streamId);
    this.observedGenerationByStream.set(streamId, generation);
  }
}

function shouldProjectTurn(streamId: string, turnId: string): boolean {
  if (latestTurnByStream.get(streamId) === turnId) return true;
  const observed = observedTurnsByStream.get(streamId) ?? new Map<string, true>();
  if (observed.has(turnId)) return false;

  observed.set(turnId, true);
  while (observed.size > MAX_OBSERVED_TURNS_PER_STREAM) {
    const oldestTurnId = observed.keys().next().value;
    if (typeof oldestTurnId !== 'string') break;
    observed.delete(oldestTurnId);
  }
  observedTurnsByStream.set(streamId, observed);
  latestTurnByStream.set(streamId, turnId);
  return true;
}

/** Forget a deleted stream so a later conversation with the same ID starts at cursor zero. */
export function forgetChatEventStream(streamId: string): void {
  const previous = journalGenerationByStream.get(streamId);
  if (previous) {
    lastRetiredByStream.set(streamId, previous);
    journalGenerationByStream.delete(streamId);
  }
  appliedCursorByStream.delete(streamId);
  latestTurnByStream.delete(streamId);
  observedTurnsByStream.delete(streamId);
  generationByStream.set(streamId, (generationByStream.get(streamId) ?? 0) + 1);
}

export function resetChatEventCursorsForTest(): void {
  appliedCursorByStream.clear();
  generationByStream.clear();
  journalGenerationByStream.clear();
  lastRetiredByStream.clear();
  latestTurnByStream.clear();
  observedTurnsByStream.clear();
}

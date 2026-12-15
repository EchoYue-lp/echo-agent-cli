import { create } from 'zustand';
import { nativeSequence } from '../lib/nativeSequence';
import { isChatPreviewEnvelope, previewKey, PREVIEW_LIMITS } from '../types/chatPreview';
import type { AssistantPreviewRequest, ChatPreviewEnvelope } from '../types/chatPreview';
import type { ChatEventEnvelope } from '../types/api';

export interface PreviewOwner {
  workspace_id: string;
  workspace_generation: string;
  conversation_id: string;
  turn_id: string;
  message_id: string;
}
export interface PreviewBlock {
  key: string;
  sourceRequestId: string;
  blockId: string;
  text: string;
  lastPiece: bigint;
}
interface PreviewState {
  owner: PreviewOwner | null;
  /** Local admission epoch; closing also advances it to retire in-flight receipts. */
  activation: number;
  observation: Pick<ChatPreviewEnvelope, 'observation_id' | 'database_id' | 'identity'> | null;
  /** Undefined is unobserved; null is an explicitly observed, immutable identity. */
  executionId: string | null | undefined;
  boundIdentity: ChatPreviewEnvelope['identity'] | null;
  closed: boolean;
  request: AssistantPreviewRequest | null;
  highestRequest: bigint;
  blocks: PreviewBlock[];
  bytes: number;
  retiredBlocks: Set<string>;
  retiredObservations: Set<string>;
  saturated: boolean;
  /** Only a real dispatch/resume may arm; a preview Begin never arms itself. */
  arm: (owner: PreviewOwner) => number;
  close: (activation?: number) => void;
  accept: (envelope: unknown) => boolean;
  restore: (snapshot: unknown) => void;
  canonical: (envelope: ChatEventEnvelope) => void;
}

const blockKey = (sourceRequestId: string, blockId: string) =>
  JSON.stringify([sourceRequestId, blockId]);
const sameRequest = (a: AssistantPreviewRequest | null, b: AssistantPreviewRequest) =>
  a?.request_id === b.request_id &&
  nativeSequence(a.request_index) === nativeSequence(b.request_index);

const identityFields = [
  'stream_id',
  'conversation_id',
  'run_id',
  'turn_id',
  'message_id',
  'execution_id',
  'parent_event_id',
] as const;
const sameIdentity = (a: ChatPreviewEnvelope['identity'], b: ChatPreviewEnvelope['identity']) =>
  identityFields.every((field) => a[field] === b[field]);
const nullableIdentityFields = [
  'conversation_id',
  'run_id',
  'message_id',
  'execution_id',
  'parent_event_id',
] as const;
function exactIdentity(
  value: ChatPreviewEnvelope['identity']
): ChatPreviewEnvelope['identity'] | null {
  if (
    !previewKey(value.stream_id) ||
    !previewKey(value.turn_id) ||
    nullableIdentityFields.some((field) => {
      const item = value[field];
      return item !== null && !previewKey(item);
    })
  )
    return null;
  return {
    stream_id: value.stream_id,
    conversation_id: value.conversation_id,
    run_id: value.run_id,
    turn_id: value.turn_id,
    message_id: value.message_id,
    execution_id: value.execution_id,
    parent_event_id: value.parent_event_id,
  };
}

/** Deliberately no persist middleware, localStorage, history serializer or SQL path. */
export const useChatPreviewStore = create<PreviewState>((set, get) => ({
  owner: null,
  activation: 0,
  observation: null,
  closed: true,
  request: null,
  executionId: undefined,
  boundIdentity: null,
  highestRequest: -1n,
  blocks: [],
  bytes: 0,
  retiredBlocks: new Set(),
  retiredObservations: new Set(),
  saturated: false,
  arm: (owner) => {
    const state = get();
    const retired = new Set(state.retiredObservations);
    if (state.observation) retired.add(state.observation.observation_id);
    const saturated = retired.size >= PREVIEW_LIMITS.retiredObservations;
    const activation = state.activation + 1;
    set({
      owner,
      activation,
      observation: null,
      closed: saturated,
      request: null,
      executionId: undefined,
      boundIdentity: null,
      highestRequest: -1n,
      blocks: [],
      bytes: 0,
      retiredBlocks: new Set(),
      retiredObservations: retired,
      saturated,
    });
    return activation;
  },
  close: (activation) => {
    const state = get();
    if (activation !== undefined && activation !== state.activation) return;
    set({ activation: state.activation + 1, closed: true, request: null, blocks: [], bytes: 0 });
  },
  accept: (value) => {
    if (!isChatPreviewEnvelope(value)) return false;
    const state = get();
    const owner = state.owner;
    if (
      !owner ||
      state.closed ||
      state.saturated ||
      value.workspace_id !== owner.workspace_id ||
      value.workspace_generation !== owner.workspace_generation ||
      value.conversation_id !== owner.conversation_id ||
      value.identity.turn_id !== owner.turn_id ||
      value.identity.message_id !== owner.message_id ||
      (state.boundIdentity !== null && !sameIdentity(state.boundIdentity, value.identity)) ||
      state.retiredObservations.has(value.observation_id)
    )
      return false;
    const observed = state.observation;
    if (
      observed &&
      (observed.observation_id !== value.observation_id ||
        observed.database_id !== value.database_id ||
        !sameIdentity(observed.identity, value.identity))
    )
      return false;
    const event = value.preview;
    if (!observed && event.kind !== 'begin') return false;
    if (event.kind === 'reset') {
      if (!event.request) {
        get().close();
        return true;
      }
      if (!sameRequest(state.request, event.request)) return false;
      set({ request: null, blocks: [], bytes: 0 });
      return true;
    }
    const index = nativeSequence(event.request.request_index)!;
    if (event.kind === 'begin') {
      if (index <= state.highestRequest) return false;
      set({
        observation: observed ?? {
          observation_id: value.observation_id,
          database_id: value.database_id,
          identity: {
            stream_id: value.identity.stream_id,
            conversation_id: value.identity.conversation_id,
            run_id: value.identity.run_id,
            turn_id: value.identity.turn_id,
            message_id: value.identity.message_id,
            execution_id: value.identity.execution_id,
            parent_event_id: value.identity.parent_event_id,
          },
        },
        highestRequest: index,
        request: {
          request_id: event.request.request_id,
          request_index: event.request.request_index,
        },
        executionId: value.identity.execution_id,
        boundIdentity: state.boundIdentity ?? exactIdentity(value.identity),
        blocks: [],
        bytes: 0,
      });
      return true;
    }
    if (!sameRequest(state.request, event.request)) return false;
    const key = blockKey(event.source_request_id, event.block_id);
    if (state.retiredBlocks.has(key)) return false;
    const previous = state.blocks.find((block) => block.key === key);
    const piece = nativeSequence(event.piece_index)!;
    if (previous && piece <= previous.lastPiece) return false;
    if (previous && piece !== previous.lastPiece + 1n) {
      set({ request: null, blocks: [], bytes: 0 });
      return false;
    }
    const bytes = new TextEncoder().encode(event.delta).byteLength;
    if (
      state.bytes + bytes > PREVIEW_LIMITS.textBytes ||
      (!previous && state.blocks.length >= PREVIEW_LIMITS.blocks)
    ) {
      get().close();
      return false;
    }
    const block: PreviewBlock = {
      key,
      sourceRequestId: event.source_request_id,
      blockId: event.block_id,
      text: (previous?.text ?? '') + event.delta,
      lastPiece: piece,
    };
    set({
      bytes: state.bytes + bytes,
      blocks: previous
        ? state.blocks.map((item) => (item.key === key ? block : item))
        : [...state.blocks, block],
    });
    return true;
  },
  restore: (snapshot) => {
    if (
      !snapshot ||
      typeof snapshot !== 'object' ||
      !('begin' in snapshot) ||
      !('blocks' in snapshot)
    )
      return;
    const { begin, blocks } = snapshot;
    if (
      !isChatPreviewEnvelope(begin) ||
      begin.preview.kind !== 'begin' ||
      !Array.isArray(blocks) ||
      blocks.length > PREVIEW_LIMITS.blocks
    )
      return;
    const index = nativeSequence(begin.preview.request.request_index)!;
    const state = get();
    const owner = state.owner;
    if (
      !owner ||
      state.closed ||
      begin.workspace_id !== owner.workspace_id ||
      begin.workspace_generation !== owner.workspace_generation ||
      begin.conversation_id !== owner.conversation_id ||
      begin.identity.turn_id !== owner.turn_id ||
      begin.identity.message_id !== owner.message_id ||
      (state.boundIdentity !== null && !sameIdentity(state.boundIdentity, begin.identity)) ||
      index < state.highestRequest ||
      (state.observation &&
        (state.observation.observation_id !== begin.observation_id ||
          state.observation.database_id !== begin.database_id ||
          !sameIdentity(state.observation.identity, begin.identity)))
    )
      return;
    if (index > state.highestRequest) {
      // Only the exact owner read may reattach a previously displayed observation.
      if (state.retiredObservations.has(begin.observation_id)) {
        const retiredObservations = new Set(state.retiredObservations);
        retiredObservations.delete(begin.observation_id);
        set({ retiredObservations });
      }
      if (!get().accept(begin)) return;
    }
    const current = get();
    if (!sameRequest(current.request, begin.preview.request)) return;
    const merged = new Map(current.blocks.map((block) => [block.key, block]));
    for (const block of blocks) {
      if (
        !block ||
        !previewKey(block.source_request_id) ||
        !previewKey(block.block_id) ||
        typeof block.text !== 'string' ||
        block.text.length > PREVIEW_LIMITS.textBytes
      )
        return;
      const piece = nativeSequence(block.last_piece);
      if (piece === undefined) return;
      const key = blockKey(block.source_request_id, block.block_id);
      const prior = merged.get(key);
      if (current.retiredBlocks.has(key) || (prior && prior.lastPiece >= piece)) continue;
      merged.set(key, {
        key,
        sourceRequestId: block.source_request_id,
        blockId: block.block_id,
        text: block.text,
        lastPiece: piece,
      });
    }
    const encoder = new TextEncoder();
    const bytes = [...merged.values()].reduce(
      (total, block) => total + encoder.encode(block.text).byteLength,
      0
    );
    if (merged.size > PREVIEW_LIMITS.blocks || bytes > PREVIEW_LIMITS.textBytes) return;
    set({ blocks: [...merged.values()], bytes });
  },
  canonical: (envelope) => {
    const state = get();
    const owner = state.owner;
    if (
      !owner ||
      envelope.workspace_id !== owner.workspace_id ||
      envelope.conversation_id !== owner.conversation_id ||
      envelope.root_turn_id !== owner.message_id ||
      envelope.turn_id !== owner.turn_id
    )
      return;
    if (envelope.payload.source === 'turn_status') {
      if (['completed', 'failed', 'cancelled'].includes(envelope.payload.event.status))
        get().close();
      return;
    }
    if (envelope.payload.source !== 'agent') return;
    const agent = envelope.payload.event;
    const identity = exactIdentity(agent);
    if (
      !identity ||
      identity.turn_id !== owner.turn_id ||
      identity.message_id !== owner.message_id ||
      (identity.conversation_id !== null && identity.conversation_id !== owner.conversation_id) ||
      (state.boundIdentity !== null && !sameIdentity(state.boundIdentity, identity))
    )
      return;
    if (state.boundIdentity === null)
      set({ boundIdentity: identity, executionId: identity.execution_id });
    const event = agent.payload;
    if (['cancelled', 'error', 'final_answer'].includes(event.type)) {
      get().close();
      return;
    }
    if (event.type === 'execution_status' && ['failed', 'cancelled'].includes(event.data.status)) {
      get().close();
      return;
    }
    if (event.type !== 'assistant_message') return;
    const key = blockKey(event.data.block.request_id, event.data.block.block_id);
    const retired = new Set(state.retiredBlocks);
    retired.add(key);
    if (retired.size > PREVIEW_LIMITS.retiredBlocks) {
      get().close();
      return;
    }
    const blocks = state.blocks.filter((block) => block.key !== key);
    set({
      retiredBlocks: retired,
      blocks,
      bytes: blocks.reduce(
        (total, block) => total + new TextEncoder().encode(block.text).byteLength,
        0
      ),
    });
  },
}));

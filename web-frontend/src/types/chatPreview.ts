import { nativeSequence, type NativeSequence } from '../lib/nativeSequence';

export interface AssistantPreviewRequest {
  request_id: string;
  request_index: NativeSequence;
}
export type AssistantPreviewResetReason =
  | 'request_replaced'
  | 'critic_rejected'
  | 'cancelled'
  | 'failed'
  | 'finished'
  | 'consumer_closed'
  | 'over_budget';
export type AssistantPreviewEvent =
  | { kind: 'begin'; request: AssistantPreviewRequest }
  | {
      kind: 'text';
      request: AssistantPreviewRequest;
      source_request_id: string;
      block_id: string;
      piece_index: NativeSequence;
      delta: string;
    }
  | { kind: 'reset'; request: AssistantPreviewRequest | null; reason: AssistantPreviewResetReason };

export interface ChatPreviewEnvelope {
  schema_version: 1;
  observation_id: string;
  workspace_id: string;
  workspace_generation: string;
  database_id: string;
  conversation_id: string;
  identity: {
    stream_id: string;
    conversation_id: string | null;
    run_id: string | null;
    turn_id: string;
    message_id: string | null;
    execution_id: string | null;
    parent_event_id: string | null;
  };
  preview: AssistantPreviewEvent;
}

export const PREVIEW_LIMITS = {
  keyBytes: 512,
  packetBytes: 16 * 1024,
  textBytes: 256 * 1024,
  blocks: 16,
  retiredBlocks: 128,
  retiredObservations: 2048,
} as const;

const record = (value: unknown): value is Record<string, unknown> =>
  typeof value === 'object' && value !== null && !Array.isArray(value);
export const previewKey = (value: unknown): value is string =>
  typeof value === 'string' &&
  value.length > 0 &&
  value.length <= PREVIEW_LIMITS.keyBytes &&
  new TextEncoder().encode(value).byteLength <= PREVIEW_LIMITS.keyBytes;
const nullableKey = (value: unknown) => value === null || previewKey(value);
const request = (value: unknown): value is AssistantPreviewRequest =>
  record(value) &&
  previewKey(value.request_id) &&
  nativeSequence(value.request_index) !== undefined;

/** This channel only accepts its typed plaintext variant, never an opaque payload. */
export function isChatPreviewEnvelope(value: unknown): value is ChatPreviewEnvelope {
  if (
    !record(value) ||
    value.schema_version !== 1 ||
    !record(value.identity) ||
    !record(value.preview)
  )
    return false;
  if (
    ![
      'observation_id',
      'workspace_id',
      'workspace_generation',
      'database_id',
      'conversation_id',
    ].every((key) => previewKey(value[key]))
  )
    return false;
  const identity = value.identity;
  if (
    !previewKey(identity.stream_id) ||
    !previewKey(identity.turn_id) ||
    !['conversation_id', 'run_id', 'message_id', 'execution_id', 'parent_event_id'].every((key) =>
      nullableKey(identity[key])
    ) ||
    (identity.conversation_id !== null && identity.conversation_id !== value.conversation_id)
  )
    return false;
  const event = value.preview;
  if (event.kind === 'reset')
    return (
      (event.request === null || request(event.request)) &&
      typeof event.reason === 'string' &&
      [
        'request_replaced',
        'critic_rejected',
        'cancelled',
        'failed',
        'finished',
        'consumer_closed',
        'over_budget',
      ].includes(event.reason)
    );
  if (!request(event.request)) return false;
  if (event.kind === 'begin') return true;
  return (
    event.kind === 'text' &&
    previewKey(event.source_request_id) &&
    previewKey(event.block_id) &&
    nativeSequence(event.piece_index) !== undefined &&
    typeof event.delta === 'string' &&
    event.delta.length <= PREVIEW_LIMITS.packetBytes &&
    new TextEncoder().encode(event.delta).byteLength <= PREVIEW_LIMITS.packetBytes
  );
}

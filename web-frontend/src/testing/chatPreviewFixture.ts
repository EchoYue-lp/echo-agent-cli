import type { ChatPreviewEnvelope, AssistantPreviewEvent } from '../types/chatPreview';
import type { ChatEventEnvelope } from '../types/api';
import type { PreviewOwner } from '../stores/chatPreviewStore';

/** Synthetic unit-test data; never an actual Rust transport capture. */
export const previewOwner: PreviewOwner = {
  workspace_id: 'global',
  workspace_generation: 'global',
  conversation_id: 'preview-conversation',
  turn_id: 'preview-turn',
  message_id: 'preview-message',
};
export const previewRequest = { request_id: 'model-request', request_index: '1' };
export function previewEvent(
  preview: AssistantPreviewEvent,
  changes: Partial<ChatPreviewEnvelope> = {}
): ChatPreviewEnvelope {
  return {
    schema_version: 1,
    observation_id: 'observation-original',
    workspace_id: 'global',
    workspace_generation: 'global',
    database_id: 'db-original',
    conversation_id: 'preview-conversation',
    identity: {
      stream_id: 'framework-stream',
      conversation_id: 'preview-conversation',
      run_id: null,
      turn_id: 'preview-turn',
      message_id: 'preview-message',
      execution_id: 'execution-original',
      parent_event_id: null,
    },
    preview,
    ...changes,
  };
}
export const previewBegin = () => previewEvent({ kind: 'begin', request: previewRequest });
export const previewText = (delta = '临时中文🙂', piece_index: string | number = '0') =>
  previewEvent({
    kind: 'text',
    request: previewRequest,
    source_request_id: 'provider-request',
    block_id: 'block',
    piece_index,
    delta,
  });
export function previewCanonical(
  type: 'assistant_message' | 'final_answer' | 'terminal' = 'assistant_message'
): ChatEventEnvelope {
  const event = {
    schema_version: 5,
    event_id: 'canonical-event',
    content_hash: 'canonical-hash',
    sequence: 1,
    stream_id: 'framework-stream',
    conversation_id: 'preview-conversation',
    run_id: null,
    turn_id: 'preview-turn',
    message_id: 'preview-message',
    execution_id: 'execution-original',
    parent_event_id: null,
    timestamp: '2026-11-16T00:00:00Z',
  };
  return {
    schema_version: 2,
    workspace_id: 'global',
    event_id: 'chat-canonical',
    content_hash: 'chat-hash',
    sequence: 1,
    stream_id: 'chat-stream',
    conversation_id: 'preview-conversation',
    root_turn_id: 'preview-message',
    turn_id: 'preview-turn',
    message_id: 'preview-message',
    timestamp: '2026-11-16T00:00:00Z',
    payload:
      type === 'terminal'
        ? { source: 'turn_status', event: { status: 'completed' } }
        : {
            source: 'agent',
            event: {
              ...event,
              payload:
                type === 'final_answer'
                  ? { type: 'final_answer', data: '已批准的最终正文' }
                  : {
                      type: 'assistant_message',
                      data: {
                        block: {
                          request_id: 'provider-request',
                          block_id: 'block',
                          sequence: '100',
                          phase: 'partial_answer',
                          delta: '已批准正文',
                          complete: true,
                          provider: null,
                          reasoning: null,
                        },
                      },
                    },
            },
          },
  };
}

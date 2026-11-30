import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { ChatEventEnvelope, HitlRequestIdentity } from '../types/api';
import { useChatStore } from '../stores/chatStore';
import { handleChatEventEnvelope } from './chatEventHandler';
import fixtureText from '../fixtures/chat-event-envelope-v4.json?raw';

const identity: HitlRequestIdentity = {
  request_id: 'retained-request',
  response_target: 'original-gui-target',
  kind: 'input',
  scope: {
    workspace_id: 'workspace',
    host_generation: 'original-host',
    conversation_id: 'conversation',
    root_turn_id: 'root',
    turn_id: 'child-turn',
  },
};

function envelope(payload: ChatEventEnvelope['payload']): ChatEventEnvelope {
  const original = (JSON.parse(fixtureText) as ChatEventEnvelope[]).at(0);
  if (!original) throw new Error('missing original envelope fixture');
  return {
    ...original,
    workspace_id: 'workspace',
    conversation_id: 'conversation',
    root_turn_id: 'root',
    turn_id: 'child-turn',
    payload,
  };
}

function context() {
  return {
    assistantIdRef: { current: null as string | null },
    currentMessageKeyRef: { current: null as string | null },
    currentMessageIdRef: { current: null as string | null },
    isCancelledRef: { current: false },
    currentThinkingIdRef: { current: null as string | null },
    onHitlCurrentChanged: vi.fn(),
  };
}

beforeEach(() => {
  useChatStore.getState().clearMessages();
  useChatStore.setState({ isStreaming: false, runStatus: 'idle' });
});

describe('HITL current authority', () => {
  it('keeps a retained request without its pruned waiting-status event out of the reply queue', () => {
    const ctx = context();
    handleChatEventEnvelope(
      envelope({
        source: 'input_request',
        event: { identity, request_id: identity.request_id, prompt: '原问题仍是历史事实' },
      }),
      ctx
    );
    expect(useChatStore.getState().isStreaming).toBe(false);
    expect(useChatStore.getState().pendingHitlRequests).toEqual([]);
    expect(ctx.onHitlCurrentChanged).toHaveBeenCalledWith('workspace', 'conversation');
  });

  it('does not grant a live child request reply authority before its current eligibility is read', () => {
    const ctx = context();
    ctx.currentMessageKeyRef.current = 'root';
    useChatStore.getState().setRunStatus('running');
    handleChatEventEnvelope(
      envelope({
        source: 'input_request',
        event: { identity, request_id: identity.request_id, prompt: '有效子轮次待对账' },
      }),
      ctx
    );
    expect(useChatStore.getState().pendingHitlRequests).toEqual([]);
    expect(ctx.onHitlCurrentChanged).toHaveBeenCalledWith('workspace', 'conversation');
  });

  it('removes the lost GUI sender on outcome-less cleanup without claiming the business resumed', () => {
    useChatStore.getState().enqueueHitlRequest({
      kind: 'input',
      identity,
      requestId: identity.request_id,
      prompt: '另一路候选仍可能等待',
    });
    const ctx = context();
    handleChatEventEnvelope(
      envelope({ source: 'hitl_request_released', event: { identity } }),
      ctx
    );
    expect(useChatStore.getState().pendingHitlRequests).toEqual([]);
    expect(useChatStore.getState().runStatus).toBe('waiting_input');
    expect(ctx.onHitlCurrentChanged).toHaveBeenCalledWith('workspace', 'conversation');
  });
});

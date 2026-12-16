// @vitest-environment jsdom
import { act, cleanup, renderHook, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { useTauriChat } from './useTauriChat';
import { useChatStore } from '../stores/chatStore';
import { useChatPreviewStore } from '../stores/chatPreviewStore';
import { useConversationStore } from '../stores/conversationStore';
import { useWorkspaceStore } from '../stores/workspaceStore';
import { useTaskRuntimeStore } from '../stores/taskRuntimeStore';
import { resetChatEventCursorsForTest } from './chatEventSequencer';
import { previewEvent, previewRequest } from '../testing/chatPreviewFixture';
import type { ChatPreviewEnvelope } from '../types/chatPreview';

const transport = vi.hoisted(() => ({
  invoke: vi.fn(),
  listeners: new Map<string, (event: { payload: unknown }) => void>(),
}));
vi.mock('../lib/tauri-bridge', () => ({
  apiInvoke: transport.invoke,
  isTauri: () => true,
  errorMessage: String,
}));
vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(async (name, callback) => {
    transport.listeners.set(name, callback);
    return () => transport.listeners.delete(name);
  }),
}));

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((complete) => {
    resolve = complete;
  });
  return { promise, resolve };
}

beforeEach(() => {
  resetChatEventCursorsForTest();
  transport.invoke.mockReset();
  transport.listeners.clear();
  useChatStore.getState().clearMessages();
  useTaskRuntimeStore.getState().reset();
  useChatPreviewStore.setState(useChatPreviewStore.getInitialState(), true);
  useWorkspaceStore.setState({ current: null, isLoading: false });
  useConversationStore.setState({
    workspaceId: 'global',
    activeId: 'preview-conversation',
    isLoading: false,
    newConversationEpoch: 0,
  });
});
afterEach(cleanup);

async function pendingDispatch() {
  const ack = deferred<{ kind: 'started'; root_turn_id: string; active_turn_id: string }>();
  let messageKey: string | undefined;
  transport.invoke.mockImplementation(async (command, args) => {
    if (command === 'get_active_chat_turn') return null;
    if (command === 'replay_chat_events')
      return {
        events: [],
        retained_earliest_cursor: null,
        returned_earliest_cursor: null,
        latest_cursor: 0,
        truncated: false,
      };
    if (command === 'list_queued_chat_inputs') return { queue_revision: 0, items: [] };
    if (command === 'get_current_gui_hitl_requests')
      return {
        workspace_id: 'global',
        workspace_generation: 'global',
        conversation_id: 'preview-conversation',
        items: [],
        has_more: false,
        next_cursor: null,
      };
    if (command === 'send_chat_message') {
      messageKey = args.request.messageKey;
      return ack.promise;
    }
    return null;
  });
  const hook = renderHook(() => useTauriChat());
  await waitFor(() => expect(transport.listeners.has('chat://preview')).toBe(true));
  let operation!: Promise<boolean>;
  await act(async () => {
    operation = hook.result.current.sendMessage('原用户输入');
  });
  await waitFor(() => expect(messageKey).toBeTypeOf('string'));
  const begin = previewEvent({ kind: 'begin', request: previewRequest });
  const envelope = (event: ChatPreviewEnvelope['preview']) => ({
    ...begin,
    identity: { ...begin.identity, turn_id: messageKey!, message_id: messageKey! },
    preview: event,
  });
  const emit = (payload: ChatPreviewEnvelope) =>
    act(() => transport.listeners.get('chat://preview')?.({ payload }));
  return { hook, ack, operation, messageKey: messageKey!, envelope, emit };
}

describe('real preview listener ownership', () => {
  it('replays durable events before resuming the live draft and applies packets received during recovery', async () => {
    const recovery = deferred<unknown>();
    transport.invoke.mockImplementation(async (command) => {
      if (command === 'get_active_chat_turn')
        return {
          workspace_id: 'global',
          conversation_id: 'preview-conversation',
          surface: 'gui',
          root_turn_id: 'preview-message',
          active_turn_id: 'preview-turn',
          cancellation_requested: false,
        };
      if (command === 'replay_chat_events')
        return {
          events: [],
          retained_earliest_cursor: null,
          returned_earliest_cursor: null,
          latest_cursor: 0,
          truncated: false,
        };
      if (command === 'get_active_chat_preview') return recovery.promise;
      if (command === 'list_queued_chat_inputs') return { queue_revision: 0, items: [] };
      return null;
    });
    renderHook(() => useTauriChat());
    await waitFor(() =>
      expect(transport.invoke).toHaveBeenCalledWith('get_active_chat_preview', {
        workspaceId: 'global',
        workspaceGeneration: 'global',
        conversationId: 'preview-conversation',
        rootTurnId: 'preview-message',
        activeTurnId: 'preview-turn',
      })
    );
    const calls = transport.invoke.mock.calls.map(([command]) => command);
    expect(calls.indexOf('replay_chat_events')).toBeLessThan(
      calls.indexOf('get_active_chat_preview')
    );
    act(() =>
      transport.listeners.get('chat://preview')?.({
        payload: previewEvent({
          kind: 'text',
          request: previewRequest,
          source_request_id: 'provider',
          block_id: 'body',
          piece_index: '2',
          delta: '续片',
        }),
      })
    );
    const chat = useChatStore.getState();
    await act(async () => {
      recovery.resolve({
        begin: previewEvent({ kind: 'begin', request: previewRequest }),
        blocks: [
          { source_request_id: 'provider', block_id: 'body', last_piece: '1', text: '前缀🙂' },
        ],
      });
    });
    expect(useChatPreviewStore.getState().blocks[0]?.text).toBe('前缀🙂续片');
    expect(useChatStore.getState().messages).toBe(chat.messages);
  });

  it('accepts owned preview while the canonical dispatch receipt is paused without granting Ready or persisting text', async () => {
    const pending = await pendingDispatch();
    pending.emit(pending.envelope({ kind: 'begin', request: previewRequest }));
    pending.emit(
      pending.envelope({
        kind: 'text',
        request: previewRequest,
        source_request_id: 'provider',
        block_id: 'body',
        piece_index: '0',
        delta: '先到的临时正文',
      })
    );
    expect(useChatPreviewStore.getState().blocks[0]?.text).toBe('先到的临时正文');
    expect(useChatStore.getState().messages).toEqual([]);
    expect(useChatStore.getState().pendingHitlRequests).toEqual([]);
    await act(async () => {
      pending.ack.resolve({
        kind: 'started',
        root_turn_id: pending.messageKey,
        active_turn_id: pending.messageKey,
      });
      expect(await pending.operation).toBe(true);
    });
    expect(useChatStore.getState().messages.at(-1)?.content).toBe('');
    // The original started placeholder explicitly carries false; preview never confirms it.
    expect(useChatStore.getState().messages.at(-1)?.finalAnswerConfirmed).toBe(false);
    expect(useChatPreviewStore.getState().blocks[0]?.text).toBe('先到的临时正文');
  });

  it('ignores other scopes and a retired observation after explicit cancellation', async () => {
    const pending = await pendingDispatch();
    pending.emit(pending.envelope({ kind: 'begin', request: previewRequest }));
    const text = pending.envelope({
      kind: 'text',
      request: previewRequest,
      source_request_id: 'provider',
      block_id: 'body',
      piece_index: '0',
      delta: '不可串入',
    });
    pending.emit({ ...text, workspace_generation: 'old-generation' });
    pending.emit({ ...text, database_id: 'different-db' });
    expect(useChatPreviewStore.getState().blocks).toEqual([]);
    await act(async () => {
      await pending.hook.result.current.cancel();
    });
    pending.emit(
      pending.envelope({ kind: 'begin', request: { request_id: 'late', request_index: '2' } })
    );
    pending.emit(text);
    expect(useChatPreviewStore.getState().blocks).toEqual([]);
    expect(useChatPreviewStore.getState().closed).toBe(true);
    await act(async () => {
      pending.ack.resolve({
        kind: 'started',
        root_turn_id: pending.messageKey,
        active_turn_id: pending.messageKey,
      });
      await pending.operation;
    });
  });

  it('retires the consumer on unmount and a captured late callback cannot recreate its draft', async () => {
    const pending = await pendingDispatch();
    const late = transport.listeners.get('chat://preview')!;
    pending.emit(pending.envelope({ kind: 'begin', request: previewRequest }));
    pending.hook.unmount();
    act(() =>
      late({
        payload: pending.envelope({
          kind: 'text',
          request: previewRequest,
          source_request_id: 'provider',
          block_id: 'body',
          piece_index: '0',
          delta: '迟到正文',
        }),
      })
    );
    expect(useChatPreviewStore.getState().closed).toBe(true);
    expect(useChatPreviewStore.getState().blocks).toEqual([]);
    pending.ack.resolve({
      kind: 'started',
      root_turn_id: pending.messageKey,
      active_turn_id: pending.messageKey,
    });
    await pending.operation;
  });

  it('does not rearm a closed observation when a paused dispatch later returns different canonical root IDs', async () => {
    const pending = await pendingDispatch();
    pending.emit(pending.envelope({ kind: 'begin', request: previewRequest }));
    pending.emit(pending.envelope({ kind: 'reset', request: null, reason: 'finished' }));
    const closedEpoch = useChatPreviewStore.getState().activation;
    await act(async () => {
      pending.ack.resolve({
        kind: 'started',
        root_turn_id: 'returned-root',
        active_turn_id: 'returned-turn',
      });
      expect(await pending.operation).toBe(true);
    });
    expect(useChatPreviewStore.getState().closed).toBe(true);
    expect(useChatPreviewStore.getState().activation).toBe(closedEpoch);
    expect(useChatStore.getState().messages.at(-1)?.id).toBe('returned-root');
    expect(useChatStore.getState().messages.at(-1)?.finalAnswerConfirmed).toBe(false);
  });

  it('retires a same-ID view during reload and does not reopen merely because loading finished', async () => {
    const pending = await pendingDispatch();
    pending.emit(pending.envelope({ kind: 'begin', request: previewRequest }));
    pending.emit(
      pending.envelope({
        kind: 'text',
        request: previewRequest,
        source_request_id: 'provider',
        block_id: 'body',
        piece_index: '0',
        delta: '旧视图临时正文',
      })
    );
    expect(useChatPreviewStore.getState().blocks).toHaveLength(1);
    act(() => useConversationStore.setState({ isLoading: true }));
    expect(useChatPreviewStore.getState().closed).toBe(true);
    act(() => useConversationStore.setState({ isLoading: false }));
    pending.emit({
      ...pending.envelope({ kind: 'begin', request: previewRequest }),
      observation_id: 'unsolicited-new-id',
    });
    expect(useChatPreviewStore.getState().closed).toBe(true);
    expect(useChatPreviewStore.getState().blocks).toEqual([]);
    await act(async () => {
      pending.ack.resolve({
        kind: 'started',
        root_turn_id: pending.messageKey,
        active_turn_id: pending.messageKey,
      });
      await pending.operation;
    });
  });
});

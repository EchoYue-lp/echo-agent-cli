// @vitest-environment jsdom
import { act, cleanup, renderHook, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { useTauriChat } from './useTauriChat';
import { useChatStore } from '../stores/chatStore';
import {
  conversationCanSubmit,
  initialHistoryReadState,
  useConversationStore,
} from '../stores/conversationStore';
import { useWorkspaceStore } from '../stores/workspaceStore';
import { resetChatEventCursorsForTest } from './chatEventSequencer';
import type {
  ChatEventEnvelope,
  ChatEventReplay,
  CurrentGuiHitlPage,
  HitlRequestIdentity,
} from '../types/api';
import fixtureText from '../fixtures/chat-event-envelope-v4.json?raw';

const transport = vi.hoisted(() => ({
  invoke: vi.fn(),
  listeners: new Map<string, (event: { payload: ChatEventEnvelope }) => void>(),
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

const identity: HitlRequestIdentity = {
  request_id: 'original-request',
  response_target: 'original-target',
  kind: 'input',
  scope: {
    workspace_id: 'global',
    host_generation: 'old-host',
    conversation_id: 'conversation',
    root_turn_id: 'root',
    turn_id: 'child',
  },
};
const requestEnvelope = (): ChatEventEnvelope => {
  const base = (JSON.parse(fixtureText) as ChatEventEnvelope[]).at(0);
  if (!base) throw new Error('missing canonical envelope fixture');
  return {
    ...base,
    workspace_id: 'global',
    conversation_id: 'conversation',
    root_turn_id: 'root',
    turn_id: 'child',
    message_id: 'root',
    sequence: 1,
    stream_id: 'original-stream',
    payload: {
      source: 'input_request',
      event: { identity, request_id: identity.request_id, prompt: '保留的原问题' },
    },
  };
};
const currentPage = (
  eligible: boolean,
  status: 'pending' | 'unknown' = 'pending'
): CurrentGuiHitlPage => ({
  workspace_id: 'global',
  workspace_generation: 'global',
  conversation_id: 'conversation',
  next_cursor: null,
  has_more: false,
  items: [
    { identity, status, outcome: null, revision: 'original-revision', gui_eligible: eligible },
  ],
});
const emptyReplay: ChatEventReplay = {
  events: [],
  retained_earliest_cursor: null,
  returned_earliest_cursor: null,
  latest_cursor: 0,
  truncated: false,
};

beforeEach(() => {
  resetChatEventCursorsForTest();
  transport.invoke.mockReset();
  transport.listeners.clear();
  useWorkspaceStore.setState({ current: null, isLoading: false });
  useConversationStore.setState({
    workspaceId: 'global',
    activeId: 'conversation',
    isLoading: false,
    loadingId: null,
    failedHistoryId: null,
    history: initialHistoryReadState,
    newConversationEpoch: 0,
  });
  useChatStore.getState().clearMessages();
});
afterEach(cleanup);

function setup(current: CurrentGuiHitlPage, replay = emptyReplay) {
  transport.invoke.mockImplementation(async (command, args) => {
    if (command === 'get_active_chat_turn') return null;
    if (command === 'replay_chat_events') return replay;
    if (command === 'list_queued_chat_inputs') return { queue_revision: 0, items: [] };
    if (command === 'get_current_gui_hitl_requests') return structuredClone(current);
    if (command === 'get_current_gui_hitl_request')
      return {
        ...current,
        identity,
        revision: 'original-revision',
        event_id: 'original-source-event',
        content_hash: 'backend-verified-envelope-hash',
        payload_json: JSON.stringify(requestEnvelope().payload),
      };
    if (command === 'send_input_response')
      return { submitted: true, response_target: args.responseTarget };
    return null;
  });
}

describe('useTauriChat current HITL recovery', () => {
  it('loads and answers the selected conversation approvals before history finishes and after history fails', async () => {
    const selected = 'waiting-conversation';
    const makeApproval = (turn: string): HitlRequestIdentity => ({
      ...identity,
      kind: 'approval',
      request_id: `approval-${turn}`,
      response_target: `target-${turn}`,
      scope: { ...identity.scope, conversation_id: selected, turn_id: turn },
    });
    const parent = makeApproval('root');
    const child = makeApproval('child');
    const page = {
      ...currentPage(true),
      conversation_id: selected,
      items: [parent].map((request) => ({
        ...currentPage(true).items[0]!,
        identity: request,
      })),
    };
    let failHistory!: (error: Error) => void;
    const history = new Promise((_, reject) => {
      failHistory = reject;
    });
    let finishOld!: (page: CurrentGuiHitlPage) => void;
    const oldPage = new Promise<CurrentGuiHitlPage>((resolve) => {
      finishOld = resolve;
    });
    transport.invoke.mockImplementation(async (command, args) => {
      if (command === 'get_conversation') return history;
      if (command === 'get_current_gui_hitl_requests')
        return args.conversationId === selected ? page : oldPage;
      if (command === 'get_current_gui_hitl_request')
        return {
          ...page,
          identity: args.identity,
          revision: 'original-revision',
          event_id: args.identity.request_id,
          content_hash: 'original-hash',
          payload_json: JSON.stringify({
            source: 'approval_request',
            event: {
              identity: args.identity,
              request_id: args.identity.request_id,
              prompt: '同意操作？',
              tool_name: 'fixture',
              args: {},
            },
          }),
        };
      if (command === 'send_approval_response')
        return { submitted: true, response_target: args.responseTarget };
      if (command === 'replay_chat_events') return emptyReplay;
      if (command === 'list_queued_chat_inputs') return { queue_revision: 0, items: [] };
      return null;
    });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() =>
      expect(transport.invoke).toHaveBeenCalledWith(
        'get_current_gui_hitl_requests',
        expect.objectContaining({ conversationId: 'conversation' })
      )
    );
    let opening!: Promise<boolean>;
    act(() => {
      opening = useConversationStore.getState().loadConversation(selected);
    });
    await waitFor(() =>
      expect(useChatStore.getState().currentGuiHitl?.items.map((item) => item.identity)).toEqual([
        parent,
      ])
    );
    expect(useConversationStore.getState().isLoading).toBe(true);
    await waitFor(() => expect(transport.listeners.has('chat://event')).toBe(true));
    page.items.push({ ...page.items[0]!, identity: child });
    await act(async () =>
      transport.listeners.get('chat://event')?.({
        payload: {
          ...requestEnvelope(),
          conversation_id: selected,
          payload: {
            source: 'approval_request',
            event: {
              identity: child,
              request_id: child.request_id,
              prompt: '同意子智能体的操作？',
              tool_name: 'fixture',
              args: {},
            },
          },
        },
      })
    );
    await waitFor(() =>
      expect(useChatStore.getState().currentGuiHitl?.items.map((item) => item.identity)).toEqual([
        parent,
        child,
      ])
    );
    await act(async () => {
      finishOld(currentPage(true));
      expect(await hook.result.current.loadCurrentGuiHitlRequest(child)).toBe(true);
      await hook.result.current.sendApproval(child, true);
      failHistory(new Error('受控历史读取失败'));
      expect(await opening).toBe(false);
    });
    await waitFor(() => expect(useChatStore.getState().currentGuiHitl?.reading).toBe(false));
    expect(
      conversationCanSubmit(useConversationStore.getState(), {
        workspaceId: 'global',
        workspaceGeneration: 'global',
      })
    ).toBe(false);
    await act(async () => {
      expect(await hook.result.current.loadCurrentGuiHitlRequest(parent)).toBe(true);
      await hook.result.current.sendApproval(parent, false);
    });
    expect(
      transport.invoke.mock.calls
        .filter(([command]) => command === 'send_approval_response')
        .map(([, args]) => [
          args.conversationId,
          args.expectedActiveTurnId,
          args.responseTarget,
          args.approved,
        ])
    ).toEqual([
      [selected, 'child', child.response_target, true],
      [selected, 'root', parent.response_target, false],
    ]);
  });

  it('rechecks GUI eligibility for the paired raw duplicate while preserving one canonical history question', async () => {
    const current = currentPage(false);
    setup(current);
    renderHook(() => useTauriChat());
    await waitFor(() => expect(useChatStore.getState().currentGuiHitl?.reading).toBe(false));
    await waitFor(() => expect(transport.listeners.has('chat://event')).toBe(true));
    useChatStore.setState({
      messages: [
        {
          id: 'root',
          role: 'assistant',
          content: '',
          timestamp: 1,
          turnSource: {
            workspace_id: 'global',
            conversation_id: 'conversation',
            root_turn_id: 'root',
            turn_id: 'child',
            execution_id: 'original-execution',
          },
        },
      ],
    });
    const original = requestEnvelope();
    await act(async () => transport.listeners.get('chat://event')?.({ payload: original }));
    await waitFor(() => expect(useChatStore.getState().currentGuiHitl?.reading).toBe(false));
    await waitFor(() => expect(transport.listeners.has('chat://event')).toBe(true));
    expect(useChatStore.getState().currentGuiHitl?.items.at(0)?.gui_eligible).toBe(false);
    expect(useChatStore.getState().pendingHitlRequests).toEqual([]);
    const readsBeforeDuplicate = transport.invoke.mock.calls.filter(
      ([command]) => command === 'get_current_gui_hitl_requests'
    ).length;
    current.items[0]!.gui_eligible = true;
    await act(async () => transport.listeners.get('chat://event')?.({ payload: original }));
    await waitFor(() =>
      expect(
        transport.invoke.mock.calls.filter(
          ([command]) => command === 'get_current_gui_hitl_requests'
        ).length
      ).toBeGreaterThan(readsBeforeDuplicate)
    );
    await waitFor(() => expect(useChatStore.getState().currentGuiHitl?.reading).toBe(false));
    await waitFor(() => expect(transport.listeners.has('chat://event')).toBe(true));
    expect(useChatStore.getState().currentGuiHitl?.items.at(0)?.gui_eligible).toBe(true);
    expect(
      useChatStore
        .getState()
        .messages.at(0)
        ?.presentationRecords?.filter((record) => record.payload.kind === 'question_request')
    ).toHaveLength(1);
    await waitFor(() =>
      expect(useChatStore.getState().pendingHitlRequests.at(0)?.identity).toEqual(identity)
    );
    await act(async () => transport.listeners.get('chat://event')?.({ payload: original }));
    await waitFor(() => expect(useChatStore.getState().currentGuiHitl?.reading).toBe(false));
    expect(
      transport.invoke.mock.calls.filter(([command]) => command === 'get_current_gui_hitl_request')
    ).toHaveLength(1);
  });

  it.each(['foreign_scope', 'mismatched_identity'] as const)(
    'does not refresh current eligibility for an invalid paired raw duplicate: %s',
    async (mismatch) => {
      setup(currentPage(false));
      renderHook(() => useTauriChat());
      await waitFor(() => expect(useChatStore.getState().currentGuiHitl?.reading).toBe(false));
      await waitFor(() => expect(transport.listeners.has('chat://event')).toBe(true));
      const original = requestEnvelope();
      await act(async () => transport.listeners.get('chat://event')?.({ payload: original }));
      await waitFor(() => expect(useChatStore.getState().currentGuiHitl?.reading).toBe(false));
      await waitFor(() => expect(transport.listeners.has('chat://event')).toBe(true));
      const reads = transport.invoke.mock.calls.filter(
        ([command]) => command === 'get_current_gui_hitl_requests'
      ).length;
      const invalid: ChatEventEnvelope =
        mismatch === 'foreign_scope'
          ? { ...original, conversation_id: 'other-conversation' }
          : {
              ...original,
              payload: {
                source: 'input_request',
                event: {
                  identity: {
                    ...identity,
                    scope: { ...identity.scope, root_turn_id: 'foreign-root' },
                  },
                  request_id: identity.request_id,
                  prompt: '原问题',
                },
              },
            };
      await act(async () => transport.listeners.get('chat://event')?.({ payload: invalid }));
      expect(
        transport.invoke.mock.calls.filter(
          ([command]) => command === 'get_current_gui_hitl_requests'
        )
      ).toHaveLength(reads);
      expect(useChatStore.getState().pendingHitlRequests).toEqual([]);
    }
  );

  it.each(['terminal', 'cancel'] as const)(
    'retires an original detail promise after same-scope %s',
    async (transition) => {
      setup(currentPage(true));
      const previous = transport.invoke.getMockImplementation();
      let release!: (value: unknown) => void;
      const originalDetail = new Promise((resolve) => {
        release = resolve;
      });
      let detailResponse: unknown;
      transport.invoke.mockImplementation(async (command, args) => {
        if (command === 'get_current_gui_hitl_request') {
          detailResponse = await previous?.(command, args);
          return originalDetail;
        }
        return previous?.(command, args);
      });
      const hook = renderHook(() => useTauriChat());
      await waitFor(() => expect(useChatStore.getState().currentGuiHitl?.reading).toBe(false));
      await waitFor(() => expect(transport.listeners.has('chat://event')).toBe(true));
      let loading!: Promise<boolean>;
      await act(async () => {
        loading = hook.result.current.loadCurrentGuiHitlRequest(identity);
      });
      await waitFor(() => expect(detailResponse).toBeTruthy());
      const readsBeforeTransition = transport.invoke.mock.calls.filter(
        ([command]) => command === 'get_current_gui_hitl_requests'
      ).length;
      if (transition === 'terminal') {
        await act(async () =>
          transport.listeners.get('chat://event')?.({
            payload: {
              ...requestEnvelope(),
              payload: { source: 'turn_status', event: { status: 'completed' } },
            },
          })
        );
      } else
        await act(async () => {
          await hook.result.current.cancel();
        });
      await waitFor(() =>
        expect(
          transport.invoke.mock.calls.filter(
            ([command]) => command === 'get_current_gui_hitl_requests'
          ).length
        ).toBeGreaterThan(readsBeforeTransition)
      );
      await act(async () => {
        release(detailResponse);
        expect(await loading).toBe(false);
      });
      expect(useChatStore.getState().pendingHitlRequests).toEqual([]);
      expect(
        transport.invoke.mock.calls.filter(
          ([command]) => command === 'get_current_gui_hitl_requests'
        ).length
      ).toBeGreaterThan(1);
    }
  );

  it('does not revive a ColdBoot Unknown request from a truncated replay with no waiting-status event', async () => {
    setup(currentPage(false, 'unknown'), {
      ...emptyReplay,
      events: [{ ...requestEnvelope(), sequence: 5 }],
      latest_cursor: 5,
      retained_earliest_cursor: 5,
      returned_earliest_cursor: 5,
      truncated: true,
    });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() => expect(useChatStore.getState().currentGuiHitl?.reading).toBe(false));
    await waitFor(() => expect(transport.listeners.has('chat://event')).toBe(true));
    expect(useChatStore.getState().pendingHitlRequests).toEqual([]);
    expect(useChatStore.getState().isStreaming).toBe(false);
    await act(async () =>
      expect(await hook.result.current.sendInput(identity, '不可提交的旧答复')).toBe(false)
    );
    expect(transport.invoke.mock.calls.some(([command]) => command === 'send_input_response')).toBe(
      false
    );
    expect(
      transport.invoke.mock.calls.some(([command]) => command === 'get_current_gui_hitl_request')
    ).toBe(false);
  });

  it('recovers a real Pending child request whose original request is below the history replay floor', async () => {
    const current = currentPage(true);
    setup(current);
    const hook = renderHook(() => useTauriChat());
    await waitFor(() => expect(useChatStore.getState().currentGuiHitl?.reading).toBe(false));
    await waitFor(() => expect(transport.listeners.has('chat://event')).toBe(true));
    expect(useChatStore.getState().pendingHitlRequests).toEqual([]);
    await act(async () =>
      expect(await hook.result.current.loadCurrentGuiHitlRequest(identity)).toBe(true)
    );
    expect(useChatStore.getState().pendingHitlRequests.at(0)?.prompt).toBe('保留的原问题');
    await act(async () =>
      expect(await hook.result.current.sendInput(identity, '新的原答复')).toBe(true)
    );
    expect(transport.invoke).toHaveBeenCalledWith(
      'send_input_response',
      expect.objectContaining({
        responseTarget: 'original-target',
        expectedActiveTurnId: 'child',
        expectedRootTurnId: 'root',
      })
    );
  });

  it('handles outcome-less GUI cleanup as a current refresh while the business remains pending', async () => {
    const current = currentPage(true);
    setup(current);
    const hook = renderHook(() => useTauriChat());
    await waitFor(() => expect(useChatStore.getState().currentGuiHitl?.reading).toBe(false));
    await waitFor(() => expect(transport.listeners.has('chat://event')).toBe(true));
    await act(async () =>
      expect(await hook.result.current.loadCurrentGuiHitlRequest(identity)).toBe(true)
    );
    current.items[0]!.gui_eligible = false;
    const readsBeforeRelease = transport.invoke.mock.calls.filter(
      ([command]) => command === 'get_current_gui_hitl_requests'
    ).length;
    await act(async () =>
      transport.listeners.get('chat://event')?.({
        payload: {
          ...requestEnvelope(),
          payload: { source: 'hitl_request_released', event: { identity } },
        },
      })
    );
    await waitFor(() => expect(useChatStore.getState().currentGuiHitl?.reading).toBe(false));
    await waitFor(() => expect(transport.listeners.has('chat://event')).toBe(true));
    await waitFor(() =>
      expect(
        transport.invoke.mock.calls.filter(
          ([command]) => command === 'get_current_gui_hitl_requests'
        ).length
      ).toBeGreaterThan(readsBeforeRelease)
    );
    expect(useChatStore.getState().pendingHitlRequests).toEqual([]);
    expect(useChatStore.getState().currentGuiHitl?.items.at(0)?.status).toBe('pending');
    expect(useChatStore.getState().runStatus).toBe('waiting_input');
  });
});

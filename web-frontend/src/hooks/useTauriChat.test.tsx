import type { HitlRequestIdentity } from '../types/api';
// @vitest-environment jsdom
import { historyDomainFixture, historyDomainRestore } from '../testing/historyDomainFixture';
import { act, cleanup, renderHook, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { initialHistoryReadState, useConversationStore } from '../stores/conversationStore';
import { useChatStore } from '../stores/chatStore';
import { useChatPreviewStore } from '../stores/chatPreviewStore';
import { useToolExecutionStore } from '../stores/toolExecutionStore';
import { useToastStore } from '../stores/toastStore';
import { useTaskRuntimeStore } from '../stores/taskRuntimeStore';
import {
  ingestSubagentExecEvent,
  ingestOrdinaryInvocations,
  subagentRunStoreKey,
  useSubagentRunStore,
} from '../stores/subagentRunStore';
import type { ExecEvent, TaskRun, TaskRunResumeReceipt } from '../generated';
import type { TaskRunResumeResult, Workspace } from '../api/endpoints';
import type { AgentInvocation } from '../types/ordinaryWork';
import { useWorkspaceStore } from '../stores/workspaceStore';
import type {
  AgentEvent,
  ChatEventEnvelope,
  ChatEventReplay,
  ConversationInputFact,
  ConversationInputFrontier,
  ConversationInputProjection,
  ConversationInputReceipt,
  Attachment,
} from '../types/api';
import { resetChatEventCursorsForTest } from './chatEventSequencer';
import { useTauriChat, type ChatSendSubmission } from './useTauriChat';

const mocks = vi.hoisted(() => ({
  apiInvoke: vi.fn(),
  listen: vi.fn(),
  listeners: new Map<string, (event: { payload: unknown }) => void>(),
}));

const emptyReplay = (): ChatEventReplay => ({
  events: [],
  retained_earliest_cursor: null,
  returned_earliest_cursor: null,
  latest_cursor: 0,
  truncated: false,
});

function deferred<T>() {
  let resolve: (value: T) => void = () => undefined;
  let reject: (reason: Error) => void = () => undefined;
  const promise = new Promise<T>((resolvePromise, rejectPromise) => {
    resolve = resolvePromise;
    reject = rejectPromise;
  });
  return { promise, resolve, reject };
}

function draftSubmission(
  text: string,
  onPersisted?: ChatSendSubmission['onPersisted'],
  attachments?: Attachment[],
  domainPlugin?: string
): ChatSendSubmission {
  const workspace = useWorkspaceStore.getState().current;
  const conversation = useConversationStore.getState();
  return {
    externalId: 'fixed-draft-submission',
    workspaceId: workspace?.id ?? 'global',
    workspaceGeneration: workspace?.product_data_generation ?? 'global',
    conversationId: conversation.activeId,
    newConversationEpoch: conversation.newConversationEpoch,
    payload: { text, attachments, domainPlugin },
    onPersisted,
  };
}

const inputProjection = (
  inputId: string,
  conversationId: string,
  text: string,
  drained = false
): ConversationInputProjection => ({
  receipt: {
    identity: {
      address: { workspace_id: 'global', conversation_id: conversationId },
      input_id: inputId,
      revision: 1,
      payload_sha256: `sha-${inputId}`,
    },
    phase: drained ? 'drained' : 'persisted',
    attempt: null,
    attempt_id: null,
    turn_id: null,
    outcome: null,
    drained,
    reason: null,
    duplicate: false,
    queue_revision: 1,
  },
  payload: {
    text,
    attachments: [],
    submitted_at_ms: 1,
    payload_sha256: `sha-${inputId}`,
  },
});

let queuedFrontier: ConversationInputFrontier = { queue_revision: 0, items: [] };

const nativeCommentary = (text: string, sequence = 1): AgentEvent => ({
  type: 'assistant_message',
  data: {
    block: {
      block_id: 'native-body',
      request_id: 'native-request',
      sequence,
      phase: 'commentary',
      delta: text,
      complete: false,
      provider: null,
      reasoning: null,
    },
  },
});

const agentEnvelope = (
  turnId: string,
  sequence: number,
  payload: AgentEvent,
  conversationId: string | null,
  messageId: string
): ChatEventEnvelope => ({
  schema_version: 2,
  workspace_id: 'global',
  event_id: `chat-event-${sequence}`,
  content_hash: `content-hash-${sequence}`,
  sequence,
  stream_id: JSON.stringify(['global', conversationId ?? messageId]),
  conversation_id: conversationId,
  root_turn_id: messageId,
  turn_id: turnId,
  message_id: messageId,
  timestamp: '2026-08-18T00:00:00Z',
  payload: {
    source: 'agent',
    event: {
      schema_version: 5,
      event_id: `agent-event-${sequence}`,
      content_hash: `agent-hash-${sequence}`,
      sequence,
      stream_id: `chat:${turnId}`,
      conversation_id: conversationId,
      run_id: null,
      turn_id: turnId,
      message_id: messageId,
      execution_id: null,
      parent_event_id: null,
      timestamp: '2026-08-18T00:00:00Z',
      payload,
    },
  },
});

const turnStatusEnvelope = (
  turnId: string,
  messageId: string,
  sequence: number,
  status: 'running' | 'completed' | 'failed' | 'cancelled',
  conversationId: string
): ChatEventEnvelope => ({
  schema_version: 2,
  workspace_id: 'global',
  event_id: `chat-status-${sequence}`,
  content_hash: `status-hash-${sequence}`,
  sequence,
  stream_id: JSON.stringify(['global', conversationId]),
  conversation_id: conversationId,
  root_turn_id: messageId,
  turn_id: turnId,
  message_id: messageId,
  timestamp: '2026-08-18T00:00:00Z',
  payload: { source: 'turn_status', event: { status } },
});

const executionEnvelope = (
  messageId: string,
  sequence: number,
  conversationId: string,
  event: ExecEvent
): ChatEventEnvelope => ({
  schema_version: 2,
  workspace_id: event.workspace_id,
  event_id: `chat-execution-${sequence}`,
  content_hash: `execution-hash-${sequence}`,
  sequence,
  stream_id: JSON.stringify([event.workspace_id, conversationId]),
  conversation_id: conversationId,
  root_turn_id: messageId,
  turn_id: messageId,
  message_id: messageId,
  timestamp: '2026-08-18T00:00:00Z',
  payload: { source: 'execution', event },
});

const inputLifecycleEnvelope = (
  sequence: number,
  phase: 'persisted' | 'attempt_started',
  conversationId: string,
  inputId: string
): ChatEventEnvelope => {
  const identity = {
    address: { workspace_id: 'global', conversation_id: conversationId },
    input_id: inputId,
    revision: 1,
    payload_sha256: `sha-${inputId}`,
  };
  const event: ConversationInputFact =
    phase === 'persisted'
      ? {
          phase,
          identity,
          payload: {
            text: inputId,
            attachments: [],
            submitted_at_ms: 1,
            payload_sha256: `sha-${inputId}`,
          },
        }
      : {
          phase,
          attempt: {
            identity,
            attempt: 1,
            attempt_id: `attempt-${inputId}`,
            turn_id: inputId,
          },
          started_at_ms: 1,
        };
  return {
    schema_version: 2,
    workspace_id: 'global',
    event_id: `input-${phase}-${sequence}`,
    content_hash: `input-hash-${sequence}`,
    sequence,
    stream_id: JSON.stringify(['global', conversationId]),
    conversation_id: conversationId,
    root_turn_id: inputId,
    turn_id: inputId,
    message_id: inputId,
    timestamp: '2026-08-18T00:00:00Z',
    payload: { source: 'input_lifecycle', event },
  };
};

vi.mock('../lib/tauri-bridge', () => ({
  apiInvoke: mocks.apiInvoke,
  errorMessage: (error: unknown) => String(error),
  isTauri: () => true,
}));

vi.mock('@tauri-apps/api/event', () => ({
  listen: mocks.listen,
}));

const hitlIdentity = (request_id: string): HitlRequestIdentity => ({
  request_id,
  response_target: `target-${request_id}`,
  kind: 'approval',
  scope: {
    workspace_id: 'original-workspace',
    host_generation: 'original-generation',
    conversation_id: 'original-conversation',
    root_turn_id: 'original-root',
    turn_id: 'original-turn',
  },
});

/** Synthetic current/source transport for the existing reply lifecycle tests. */
async function renderCurrentReplyHook() {
  const originals = [...useChatStore.getState().pendingHitlRequests];
  const first = originals.at(0);
  if (!first) throw new Error('reply test needs an original request');
  const workspaceId = first.identity.scope.workspace_id!;
  const conversationId = first.identity.scope.conversation_id!;
  const generation = workspaceId === 'global' ? 'global' : 'original-data-generation';
  useWorkspaceStore.setState({
    current:
      workspaceId === 'global'
        ? null
        : {
            id: workspaceId,
            name: '原工作区',
            root: '/original',
            kind: { type: 'local' },
            metadata: { tags: [], project_location: { kind: 'local', path: '/original' } },
            product_data_generation: generation,
            created_at: '',
            last_active: '',
          },
    isLoading: false,
  });
  useConversationStore.setState({ workspaceId, activeId: conversationId, isLoading: false });
  const previous = mocks.apiInvoke.getMockImplementation();
  mocks.apiInvoke.mockImplementation((command, args) => {
    const scope = {
      workspace_id: workspaceId,
      workspace_generation: generation,
      conversation_id: conversationId,
    };
    if (command === 'get_current_gui_hitl_requests')
      return Promise.resolve({
        ...scope,
        items: originals.map((request) => ({
          identity: request.identity,
          status: 'pending',
          outcome: null,
          revision: 'original-revision',
          gui_eligible: !useChatStore
            .getState()
            .submittedHitlIdentities.some(
              (submitted) => submitted.response_target === request.identity.response_target
            ),
        })),
        next_cursor: null,
        has_more: false,
      });
    if (command === 'get_current_gui_hitl_request') {
      const request = originals.find(
        (value) => value.identity.response_target === args.identity.response_target
      );
      if (!request) return Promise.reject(new Error('original source missing'));
      const event = {
        identity: request.identity,
        request_id: request.requestId,
        prompt: request.prompt ?? '',
        ...(request.kind === 'approval' ? { tool_name: request.toolName, args: request.args } : {}),
        ...(request.kind === 'selection'
          ? {
              options: request.options,
              task_id: request.taskId,
              context: request.context,
              phase: request.phase,
            }
          : {}),
      };
      return Promise.resolve({
        ...scope,
        identity: request.identity,
        revision: 'original-revision',
        event_id: 'original-event',
        content_hash: 'original-source-hash',
        payload_json: JSON.stringify({ source: `${request.kind}_request`, event }),
      });
    }
    return previous?.(command, args);
  });
  const hook = renderHook(() => useTauriChat());
  await waitFor(() => expect(useChatStore.getState().currentGuiHitl?.reading).toBe(false));
  for (const request of originals)
    await act(async () => {
      expect(await hook.result.current.loadCurrentGuiHitlRequest(request.identity)).toBe(true);
    });
  return hook;
}

describe('useTauriChat foreground turn recovery', () => {
  afterEach(cleanup);
  const activeSnapshot = {
    workspace_id: 'global',
    surface: 'gui',
    conversation_id: 'conversation-before-remount',
    root_turn_id: 'root-turn-before-remount',
    active_turn_id: 'continuation-turn-before-remount',
    run_id: null,
    cancellation_requested: false,
  };

  beforeEach(() => {
    resetChatEventCursorsForTest();
    mocks.apiInvoke.mockReset();
    mocks.listen.mockReset();
    mocks.listeners.clear();
    mocks.listen.mockImplementation(
      async (eventName: string, callback: (event: { payload: unknown }) => void) => {
        mocks.listeners.set(eventName, callback);
        return () => mocks.listeners.delete(eventName);
      }
    );
    useWorkspaceStore.setState({ current: null, isLoading: false });
    useConversationStore.setState({
      workspaceId: 'global',
      activeId: null,
      newConversationEpoch: 0,
      history: initialHistoryReadState,
    });
    useChatStore.getState().clearMessages();
    useChatStore.setState({ pendingHitlRequests: [] });
    useChatStore.getState().setRunStatus('running');
    useToastStore.getState().clearAll();
    useTaskRuntimeStore.getState().reset();
    useSubagentRunStore.getState().clear();
    useToolExecutionStore.getState().clear();
    queuedFrontier = { queue_revision: 0, items: [] };
    mocks.apiInvoke.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
      if (command === 'get_active_chat_turn') {
        return activeSnapshot;
      }
      if (command === 'replay_chat_events') return emptyReplay();
      if (command === 'list_queued_chat_inputs') return queuedFrontier;
      if (command === 'queue_chat_input') {
        const projection = inputProjection(
          String(args?.externalId ?? 'queued-input'),
          String(args?.conversationId ?? ''),
          String(args?.text ?? '')
        );
        queuedFrontier = {
          queue_revision: queuedFrontier.queue_revision + 1,
          items: [...queuedFrontier.items, projection],
        };
        return projection.receipt;
      }
      return { success: true, turn_id: activeSnapshot.root_turn_id, status: 'cancelled' };
    });
  });

  it.each(['restoring', 'failed'] as const)(
    'does not admit a direct public send while current history is %s',
    async (restore) => {
      const previous = mocks.apiInvoke.getMockImplementation();
      mocks.apiInvoke.mockImplementation(async (command, args) =>
        command === 'get_active_chat_turn' ? null : previous?.(command, args)
      );
      useConversationStore.setState({
        workspaceId: 'global',
        activeId: 'unready-history',
        isLoading: false,
        history: {
          ...initialHistoryReadState,
          pages: 1,
          workspaceId: 'global',
          conversationId: 'unready-history',
          snapshotId: 'original-snapshot',
          restore,
        },
      });
      const hook = renderHook(() => useTauriChat());
      await waitFor(() => expect(mocks.listeners.has('chat://preview')).toBe(true));
      await act(async () =>
        expect(await hook.result.current.sendMessage('不要发送到未恢复历史')).toBe(false)
      );
      expect(
        mocks.apiInvoke.mock.calls.some(
          ([command]) => command === 'send_chat_message' || command === 'queue_chat_input'
        )
      ).toBe(false);
      expect(useChatStore.getState().messages).toEqual([]);
    }
  );

  it.each(['ready-with-deferred-details', 'new-conversation'] as const)(
    'admits %s without treating isHistoryView or unread presentation details as a restore failure',
    async (target) => {
      const previous = mocks.apiInvoke.getMockImplementation();
      mocks.apiInvoke.mockImplementation(async (command, args) => {
        if (command === 'get_active_chat_turn') return null;
        if (command === 'send_chat_message')
          return {
            kind: 'started',
            root_turn_id: args.request.messageKey,
            active_turn_id: args.request.messageKey,
          };
        if (command === 'create_conversation') return { kind: 'primary', id: args.request.id };
        if (command === 'list_conversations') return [];
        return previous?.(command, args);
      });
      useConversationStore.setState({
        workspaceId: 'global',
        activeId: target === 'new-conversation' ? null : 'ready-history',
        history:
          target === 'new-conversation'
            ? initialHistoryReadState
            : {
                ...initialHistoryReadState,
                pages: 1,
                workspaceId: 'global',
                conversationId: 'ready-history',
                snapshotId: 'original-S',
                restore: 'ready',
                presentationComplete: false,
                pendingDetailCount: 2,
              },
      });
      useChatStore.setState({ isHistoryView: true });
      const hook = renderHook(() => useTauriChat());
      await waitFor(() => expect(mocks.listeners.has('chat://preview')).toBe(true));
      await act(async () => expect(await hook.result.current.sendMessage('正常接纳')).toBe(true));
      expect(
        mocks.apiInvoke.mock.calls.filter(([command]) => command === 'send_chat_message')
      ).toHaveLength(1);
    }
  );

  it('does not reuse a same-ID history Ready receipt captured for an earlier workspace generation', async () => {
    const previous = mocks.apiInvoke.getMockImplementation();
    mocks.apiInvoke.mockImplementation(async (command, args) =>
      command === 'get_active_chat_turn' ? null : previous?.(command, args)
    );
    useConversationStore.setState({
      workspaceId: 'global',
      activeId: 'same-id-history',
      isLoading: false,
      history: {
        ...initialHistoryReadState,
        pages: 1,
        workspaceId: 'global',
        workspaceGeneration: 'retired-generation',
        conversationId: 'same-id-history',
        snapshotId: 'retired-S',
        restore: 'ready',
      },
    });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() => expect(mocks.listeners.has('chat://preview')).toBe(true));
    await act(async () =>
      expect(await hook.result.current.sendMessage('不能借旧Ready')).toBe(false)
    );
    expect(
      mocks.apiInvoke.mock.calls.some(
        ([command]) => command === 'send_chat_message' || command === 'queue_chat_input'
      )
    ).toBe(false);
  });

  it('restores the real message scope after remount and cancels that exact turn', async () => {
    useConversationStore.setState({ activeId: activeSnapshot.conversation_id });
    const first = renderHook(() => useTauriChat());
    await waitFor(() => {
      expect(mocks.apiInvoke).toHaveBeenCalledWith('get_active_chat_turn', {
        workspaceId: 'global',
        conversationId: activeSnapshot.conversation_id,
      });
    });
    first.unmount();

    mocks.apiInvoke.mockClear();
    const remounted = renderHook(() => useTauriChat());
    await waitFor(() => {
      expect(mocks.apiInvoke).toHaveBeenCalledWith('get_active_chat_turn', {
        workspaceId: 'global',
        conversationId: activeSnapshot.conversation_id,
      });
    });
    await act(async () => {
      await remounted.result.current.cancel();
    });
    expect(mocks.apiInvoke).toHaveBeenCalledWith('cancel_chat', {
      workspaceId: 'global',
      conversationId: activeSnapshot.conversation_id,
      expectedRootTurnId: activeSnapshot.root_turn_id,
      expectedActiveTurnId: activeSnapshot.active_turn_id,
    });
    remounted.unmount();
  });

  it('does not adopt another conversation turn from a blank new-chat view', async () => {
    mocks.apiInvoke.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
      if (command === 'get_active_chat_turn') {
        return args?.conversationId ? null : activeSnapshot;
      }
      if (command === 'create_conversation') return { kind: 'primary', id: 'conversation-new' };
      if (command === 'list_conversations') return [];
      if (command === 'send_chat_message') return { success: true };
      if (command === 'replay_chat_events') return emptyReplay();
      return null;
    });

    const hook = renderHook(() => useTauriChat());
    await waitFor(() => {
      expect(mocks.listeners.has('chat://event')).toBe(true);
    });
    await act(async () => {
      await hook.result.current.sendMessage('start an independent conversation');
    });

    expect(mocks.apiInvoke).not.toHaveBeenCalledWith('get_active_chat_turn', {
      workspaceId: 'global',
      conversationId: undefined,
    });
    expect(mocks.apiInvoke).toHaveBeenCalledWith('send_chat_message', {
      request: expect.objectContaining({ message: 'start an independent conversation' }),
    });
    expect(hook.result.current.queuedInputs).toEqual([]);
    hook.unmount();
  });

  it('does not create a streaming placeholder before backend admission', async () => {
    let resolveSend: (value: unknown) => void = () => undefined;
    const sendResult = new Promise((resolve) => {
      resolveSend = resolve;
    });
    useConversationStore.setState({ activeId: 'conversation-admission' });
    useChatStore.getState().setRunStatus('idle');
    mocks.apiInvoke.mockImplementation(async (command: string) => {
      if (command === 'get_active_chat_turn') return null;
      if (command === 'replay_chat_events') return emptyReplay();
      if (command === 'send_chat_message') return sendResult;
      if (command === 'list_conversations') return [];
      return { success: true };
    });

    const hook = renderHook(() => useTauriChat());
    await waitFor(() => {
      expect(mocks.apiInvoke).toHaveBeenCalledWith(
        'replay_chat_events',
        expect.objectContaining({ conversationId: 'conversation-admission' })
      );
    });
    let sending: Promise<boolean> = Promise.resolve(false);
    await act(async () => {
      sending = hook.result.current.sendMessage('new request');
      await Promise.resolve();
    });
    await waitFor(() => {
      expect(mocks.apiInvoke).toHaveBeenCalledWith('send_chat_message', {
        request: expect.objectContaining({
          workspaceId: 'global',
          conversationId: 'conversation-admission',
        }),
      });
    });
    expect(useChatStore.getState().messages).toEqual([]);
    expect(useChatStore.getState().isStreaming).toBe(false);

    await act(async () => {
      resolveSend({
        kind: 'task_run_conflict',
        run_id: 'run-existing',
        input_id: 'input-accepted',
      });
      await sending;
    });
    expect(useChatStore.getState().messages).toEqual([]);
    expect(useChatStore.getState().isStreaming).toBe(false);
    expect(hook.result.current.queuedInputs).toEqual([]);
    hook.unmount();
  });

  function conflictRun(
    id: string,
    status: TaskRun['status'] = 'paused',
    workspaceId = 'global'
  ): TaskRun {
    return {
      run_id: id,
      workspace_id: workspaceId,
      conversation_id: 'conversation-conflict',
      root_message_id: 'conflict-message',
      domain_profile: 'general',
      domain_binding: null,
      status,
      goal: id,
      goal_revision: 1,
      goal_sha256: 'goal',

      route: 'diagnostic-only',
      attended_mode: 'attended',
      created_at: '2026-10-25T00:00:00Z',
      updated_at: '2026-10-25T00:00:00Z',
    };
  }

  function conflictBackend(
    resume: () => Promise<TaskRunResumeResult>,
    workspace: Workspace | null = null
  ) {
    const workspaceId = workspace?.id ?? 'global';
    useWorkspaceStore.setState({ current: workspace });
    mocks.apiInvoke.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
      if (command === 'get_active_chat_turn') return null;
      if (command === 'replay_chat_events') return emptyReplay();
      if (command === 'list_queued_chat_inputs') return queuedFrontier;
      if (command === 'send_chat_message')
        return {
          kind: 'task_run_conflict',
          run_id: 'run-live',
          goal: 'current live goal',
          input_id: 'conflict-input',
        };
      if (command === 'resume_task_run') return resume();
      if (command === 'get_task_run')
        return conflictRun(
          String(args?.runId),
          args?.runId === 'run-old' ? 'failed' : 'paused',
          workspaceId
        );
      if (command === 'list_task_events')
        return {
          tool_database_id: 'conflict-tool-database',
          tool_product_data_generation: 'conflict-database-generation',
          events: [],
          next_after_sequence: args?.sinceSeq ?? '0',
          has_more: false,
        };
      if (command === 'get_task_continuation') return null;
      if (command === 'list_work_todos' || command === 'list_agent_invocations')
        return { items: [], next_after_id: null };
      if (
        command === 'list_task_artifacts' ||
        command === 'list_recovery_blockers' ||
        command === 'list_task_background_cells'
      )
        return [];
      return { success: true };
    });
    // This is the original live conversation, not a loaded history page. Its
    // view must belong to the same workspace as the task and admission route.
    useConversationStore.setState({
      workspaceId,
      activeId: 'conversation-conflict',
      history: initialHistoryReadState,
    });
    useTaskRuntimeStore.setState({
      activeRun: conflictRun('run-live', 'paused', workspaceId),
      taskScope: {
        workspaceId,
        workspaceGeneration: workspace?.product_data_generation ?? 'global',
      },
    });
  }

  it('continues the conflict run while the real task inspector selects a different historical run', async () => {
    conflictBackend(async () => ({ kind: 'resumed', run_id: 'run-live', turn_id: null }));
    const hook = renderHook(() => useTauriChat());
    await act(async () => {
      await hook.result.current.sendMessage('continue the live task');
    });
    const prompt = useTaskRuntimeStore.getState().interruptPrompt;
    expect(prompt?.runId).toBe('run-live');
    await act(async () => {
      await useTaskRuntimeStore
        .getState()
        .loadByRun({ workspaceId: 'global', workspaceGeneration: 'global' }, 'run-old');
    });
    await act(async () => {
      await prompt?.resolve('continue');
    });
    expect(mocks.apiInvoke).toHaveBeenCalledWith('resume_task_run', {
      workspaceGeneration: 'global',
      workspaceId: 'global',
      runId: 'run-live',
    });
    expect(mocks.apiInvoke).not.toHaveBeenCalledWith('resume_task_run', {
      workspaceGeneration: 'global',
      workspaceId: 'global',
      runId: 'run-old',
    });
    expect(useTaskRuntimeStore.getState().activeRun?.run_id).toBe('run-live');
    expect(useTaskRuntimeStore.getState().historySnapshot?.activeRun?.run_id).toBe('run-old');
    hook.unmount();
  });

  it('accepts an interrupted run follow-up receipt without resuming the old run', async () => {
    const delivery = {
      message_id: 'accepted-followup-message',
      target: { workspace_id: 'global', conversation_id: 'conversation-conflict' },
      phase: 'mailbox_accepted' as const,
      outcome: null,
      drained: false,
      reason: null,
      persisted_at: '2026-11-17T10:00:00Z',
      duplicate: false,
      durability: { status: 'confirmed' as const },
    };
    conflictBackend(async () => ({
      kind: 'followup_queued',
      previous_run_id: 'run-live',
      delivery,
    }));
    useTaskRuntimeStore.setState({
      activeRun: conflictRun('run-live', 'interrupted'),
    });
    const hook = renderHook(() => useTauriChat());
    await act(async () => {
      await hook.result.current.sendMessage('continue from saved results');
    });
    const prompt = useTaskRuntimeStore.getState().interruptPrompt;
    const previewBeforeFollowup = {
      owner: useChatPreviewStore.getState().owner,
      activation: useChatPreviewStore.getState().activation,
      closed: useChatPreviewStore.getState().closed,
      observation: useChatPreviewStore.getState().observation,
      request: useChatPreviewStore.getState().request,
    };
    await act(async () => prompt?.resolve('continue'));
    expect(mocks.apiInvoke).toHaveBeenCalledWith('resume_task_run', {
      workspaceGeneration: 'global',
      workspaceId: 'global',
      runId: 'run-live',
    });
    expect(useTaskRuntimeStore.getState().interruptPrompt).toBeNull();
    expect(useTaskRuntimeStore.getState().activeRun).toMatchObject({
      run_id: 'run-live',
      status: 'interrupted',
    });
    expect(useChatPreviewStore.getState()).toMatchObject(previewBeforeFollowup);
    expect(useChatPreviewStore.getState().closed).toBe(true);
    expect(useToastStore.getState().toasts).toEqual(
      expect.arrayContaining([
        expect.objectContaining({
          type: 'success',
          message: expect.stringContaining('accepted-followup-message'),
        }),
      ])
    );
    hook.unmount();
  });

  it('does not dismiss a successor prompt when the previous Continue receipt arrives late', async () => {
    const resumed = deferred<TaskRunResumeReceipt>();
    conflictBackend(() => resumed.promise);
    const hook = renderHook(() => useTauriChat());
    await act(async () => {
      await hook.result.current.sendMessage('continue the live task');
    });
    const original = useTaskRuntimeStore.getState().interruptPrompt;
    let continuing: Promise<void> | undefined;
    act(() => {
      continuing = original?.resolve('continue');
    });
    await waitFor(() =>
      expect(mocks.apiInvoke).toHaveBeenCalledWith('resume_task_run', {
        workspaceGeneration: 'global',
        workspaceId: 'global',
        runId: 'run-live',
      })
    );
    const successor = {
      runId: 'run-next',
      goal: 'new prompt',
      newMessage: 'new input',
      resolve: vi.fn(async () => {}),
    };
    act(() => useTaskRuntimeStore.getState().openInterruptPrompt(successor));
    await act(async () => {
      resumed.resolve({ kind: 'resumed', run_id: 'run-live', turn_id: null });
      await continuing;
    });
    expect(useTaskRuntimeStore.getState().interruptPrompt).toBe(successor);
    hook.unmount();
  });

  it.each(['conversation', 'workspace', 'generation'] as const)(
    'does not project a late Continue into a changed %s',
    async (change) => {
      const resumed = deferred<TaskRunResumeReceipt>();
      const workspace: Workspace = {
        id: 'workspace-1',
        name: 'original',
        root: '/original',
        kind: { type: 'coding' },
        metadata: { tags: [], project_location: { kind: 'local' as const, path: '/original' } },
        product_data_generation: 'generation-a',
        created_at: '2026-10-25T00:00:00Z',
        last_active: '2026-10-25T00:00:00Z',
      };
      conflictBackend(() => resumed.promise, workspace);
      const hook = renderHook(() => useTauriChat());
      await act(async () => {
        await hook.result.current.sendMessage('continue the live task');
      });
      const original = useTaskRuntimeStore.getState().interruptPrompt;
      let continuing: Promise<void> | undefined;
      act(() => {
        continuing = original?.resolve('continue');
      });
      await waitFor(() =>
        expect(mocks.apiInvoke).toHaveBeenCalledWith('resume_task_run', {
          workspaceGeneration: 'generation-a',
          workspaceId: 'workspace-1',
          runId: 'run-live',
        })
      );
      const successor = {
        runId: 'new-target',
        goal: 'new target',
        newMessage: 'new input',
        resolve: vi.fn(async () => {}),
      };
      act(() => {
        if (change === 'conversation')
          useConversationStore.setState({ activeId: 'new-conversation' });
        else
          useWorkspaceStore.setState({
            current: {
              id: change === 'workspace' ? 'new-workspace' : 'workspace-1',
              name: 'new',
              root: '/new',
              kind: { type: 'coding' },
              metadata: { tags: [], project_location: { kind: 'local' as const, path: '/new' } },
              product_data_generation: 'new-generation',
              created_at: '2026-10-25T00:00:00Z',
              last_active: '2026-10-25T00:00:00Z',
            },
          });
        useTaskRuntimeStore.getState().reset();
        useTaskRuntimeStore.setState({
          activeRun: {
            ...conflictRun(
              'new-target',
              'paused',
              change === 'workspace' ? 'new-workspace' : 'workspace-1'
            ),
            conversation_id: 'new-conversation',
          },
        });
        useTaskRuntimeStore.getState().openInterruptPrompt(successor);
      });
      await act(async () => {
        resumed.resolve({ kind: 'resumed', run_id: 'run-live', turn_id: null });
        await continuing;
      });
      expect(useTaskRuntimeStore.getState().interruptPrompt).toBe(successor);
      expect(useTaskRuntimeStore.getState().activeRun?.run_id).toBe('new-target');
      hook.unmount();
    }
  );

  it('cancels the exact conflicting run before starting the new input once', async () => {
    const conversationId = 'conversation-conflict';
    useConversationStore.setState({ activeId: conversationId });
    queuedFrontier = {
      queue_revision: 4,
      items: [inputProjection('conflicting-input', conversationId, 'replacement request')],
    };
    let sendCount = 0;
    mocks.apiInvoke.mockImplementation(async (command: string) => {
      if (command === 'get_active_chat_turn') return null;
      if (command === 'replay_chat_events') return emptyReplay();
      if (command === 'list_queued_chat_inputs') return queuedFrontier;
      if (command === 'send_chat_message') {
        sendCount += 1;
        return sendCount === 1
          ? {
              kind: 'task_run_conflict',
              run_id: 'run-existing',
              goal: 'old goal',
              new_message: 'replacement request',
              input_id: 'conflicting-input',
            }
          : {
              kind: 'started',
              success: true,
              root_turn_id: 'replacement-root',
              active_turn_id: 'replacement-root',
            };
      }
      if (command === 'cancel_task_run') return { success: true, run_id: 'run-existing' };
      return { success: true };
    });

    const hook = renderHook(() => useTauriChat());
    await act(async () => {
      await hook.result.current.sendMessage('replacement request');
    });
    const prompt = useTaskRuntimeStore.getState().interruptPrompt;
    expect(prompt?.runId).toBe('run-existing');

    await act(async () => {
      await prompt?.resolve('cancel_and_start');
    });

    expect(mocks.apiInvoke).toHaveBeenCalledWith('cancel_task_run', {
      workspaceGeneration: 'global',
      workspaceId: 'global',
      runId: 'run-existing',
    });
    expect(sendCount).toBe(2);
    expect(
      mocks.apiInvoke.mock.calls.filter(([command]) => command === 'send_chat_message').at(-1)
    ).toEqual([
      'send_chat_message',
      {
        request: expect.objectContaining({
          workspaceId: 'global',
          conversationId,
          inputIdentity: queuedFrontier.items[0]?.receipt.identity,
          expectedQueueRevision: 4,
        }),
      },
    ]);
    expect(
      useChatStore.getState().messages.filter((message) => message.role === 'user')
    ).toHaveLength(1);
    hook.unmount();
  });

  it('clears the previous conversation queue when starting another chat', async () => {
    useConversationStore.setState({ activeId: activeSnapshot.conversation_id });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() => {
      expect(mocks.apiInvoke).toHaveBeenCalledWith('get_active_chat_turn', {
        workspaceId: 'global',
        conversationId: activeSnapshot.conversation_id,
      });
      expect(mocks.apiInvoke).toHaveBeenCalledWith(
        'replay_chat_events',
        expect.objectContaining({ conversationId: activeSnapshot.conversation_id })
      );
    });

    await act(async () => {
      await hook.result.current.sendMessage('queued for the running conversation');
    });
    expect(hook.result.current.queuedInputs).toHaveLength(1);
    expect(mocks.apiInvoke).toHaveBeenCalledWith('steer_chat_message', {
      workspaceId: 'global',
      conversationId: activeSnapshot.conversation_id,
      expectedActiveTurnId: activeSnapshot.active_turn_id,
      identity: expect.objectContaining({
        address: {
          workspace_id: 'global',
          conversation_id: activeSnapshot.conversation_id,
        },
      }),
      expectedQueueRevision: 1,
    });

    await act(async () => {
      await useConversationStore.getState().startNew();
    });
    expect(useConversationStore.getState().activeId).toBeNull();
    expect(hook.result.current.queuedInputs).toEqual([]);
    expect(mocks.apiInvoke).not.toHaveBeenCalledWith('reset_session');
    hook.unmount();
  });

  it('rehydrates the exact durable Frontier projection', async () => {
    const conversationId = 'conversation-durable-queue';
    useConversationStore.setState({ activeId: conversationId });
    mocks.apiInvoke.mockImplementation(async (command: string) => {
      if (command === 'get_active_chat_turn') {
        return { ...activeSnapshot, conversation_id: conversationId };
      }
      if (command === 'replay_chat_events') return emptyReplay();
      if (command === 'list_queued_chat_inputs') {
        return {
          queue_revision: 7,
          items: [inputProjection('durable-input', conversationId, 'continue after restart')],
        };
      }
      return { success: true };
    });

    const hook = renderHook(() => useTauriChat());
    await waitFor(() => {
      expect(hook.result.current.queuedInputs).toEqual([
        expect.objectContaining({
          id: 'durable-input',
          workspaceId: 'global',
          conversationId,
          identity: expect.objectContaining({ revision: 1 }),
        }),
      ]);
    });
    hook.unmount();
  });

  it('restores a cold conversation before dispatching its saved GUI input', async () => {
    const id = 'cold-queued-conversation';
    const snapshotId = 'cold-queued-snapshot';
    const input = inputProjection('durable-input', id, 'continue after restart');
    const restoration = deferred<ReturnType<typeof historyDomainRestore>>();
    useConversationStore.setState({
      activeId: id,
      history: {
        ...initialHistoryReadState,
        conversationId: id,
        workspaceGeneration: 'global',
        snapshotId,
        pages: 1,
        dialogueOnly: true,
      },
    });
    mocks.apiInvoke.mockImplementation(async (command: string) => {
      if (command === 'get_active_chat_turn') return null;
      if (command === 'list_queued_chat_inputs') return { queue_revision: 7, items: [input] };
      if (command === 'restore_conversation') return restoration.promise;
      return { kind: 'queued' };
    });
    renderHook(() => useTauriChat());
    await waitFor(() =>
      expect(mocks.apiInvoke).toHaveBeenCalledWith('restore_conversation', {
        workspaceId: 'global',
        workspaceGeneration: 'global',
        id,
        snapshotId,
      })
    );
    expect(mocks.apiInvoke).not.toHaveBeenCalledWith('replay_chat_events', expect.anything());
    expect(mocks.apiInvoke).not.toHaveBeenCalledWith('send_chat_message', expect.anything());
    await act(async () =>
      restoration.resolve(historyDomainRestore('global', id, 'global', snapshotId))
    );
    await waitFor(() =>
      expect(mocks.apiInvoke).toHaveBeenCalledWith('send_chat_message', {
        request: expect.objectContaining({
          conversationId: id,
          inputIdentity: input.receipt.identity,
          expectedQueueRevision: 7,
        }),
      })
    );
    expect(
      mocks.apiInvoke.mock.calls.filter(([command]) => command === 'send_chat_message')
    ).toHaveLength(1);
  });

  it('abandons only an exact recovery-required channel input', async () => {
    const conversationId = 'conversation-channel-recovery';
    useConversationStore.setState({ activeId: conversationId });
    const binding = {
      version: 1,
      channel_id: 'weixin',
      account_id: 'account-a',
      credential_generation: 'generation-a',
      peer_id: 'peer-a',
      provider_message_id: 'provider-a',
      workspace_generation: 'global',
      context: { kind: 'absent' as const },
      execution: { kind: 'chat' as const },
    };
    const base = inputProjection('channel-recovery', conversationId, '旧的待恢复消息');
    const recovery: ConversationInputProjection = {
      ...base,
      receipt: {
        ...base.receipt,
        phase: 'recovery_required',
        reason: '原驱动中断，副作用未知',
        attempt: 1,
      },
      payload: { ...base.payload, channel_binding: binding },
    };
    const ordinaryBase = inputProjection('channel-ordinary', conversationId, '普通渠道消息');
    const ordinary: ConversationInputProjection = {
      ...ordinaryBase,
      payload: { ...ordinaryBase.payload, channel_binding: binding },
    };
    mocks.apiInvoke.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
      if (command === 'get_active_chat_turn')
        return { ...activeSnapshot, conversation_id: conversationId };
      if (command === 'replay_chat_events') return emptyReplay();
      if (command === 'list_queued_chat_inputs')
        return { queue_revision: 9, items: [recovery, ordinary] };
      if (command === 'abandon_channel_recovery_input') {
        // 原生命令使用 rename_all = "snake_case"，缺少该键时尚未进入恢复逻辑。
        if (typeof args?.expected_queue_revision !== 'number') {
          throw new Error('missing required key expected_queue_revision');
        }
        return { receipt: { ...recovery.receipt, phase: 'cancelled' }, queue_revision: 10 };
      }
      return { success: true };
    });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() => expect(hook.result.current.queuedInputs).toHaveLength(2));
    // 非恢复中的渠道项不提供该动作，也不发出 IPC。
    await act(async () => {
      hook.result.current.abandonChannelRecoveryInput('channel-ordinary');
    });
    expect(mocks.apiInvoke).not.toHaveBeenCalledWith(
      'abandon_channel_recovery_input',
      expect.anything()
    );
    await act(async () => {
      hook.result.current.abandonChannelRecoveryInput('channel-recovery');
    });
    expect(mocks.apiInvoke).toHaveBeenCalledWith('abandon_channel_recovery_input', {
      identity: recovery.receipt.identity,
      expected_queue_revision: 9,
    });
    hook.unmount();
  });

  it.each(['another conversation', 'another new draft'] as const)(
    'keeps a deferred first input on its original saved conversation after %s is selected',
    async (selection) => {
      useConversationStore.setState({ activeId: null, workspaceId: 'global' });
      const create = deferred<{ kind: string; id: string }>();
      const admit = deferred<{ kind: string; root_turn_id: string; active_turn_id: string }>();
      let requestedId = '';
      let requestedRoot = '';
      const onDirectAccepted = vi.fn();
      const onPersisted = vi.fn();
      mocks.apiInvoke.mockImplementation(
        async (command: string, args?: Record<string, unknown>) => {
          if (command === 'get_active_chat_turn') return null;
          if (command === 'replay_chat_events') return emptyReplay();
          if (command === 'create_conversation') {
            requestedId = String((args?.request as { id: string }).id);
            return create.promise;
          }
          if (command === 'list_conversations' || command === 'list_tool_executions') return [];
          if (command === 'get_conversation')
            return historyDomainFixture(
              [
                {
                  role: 'user',
                  content: 'other conversation contents',
                  created_at: '2026-10-28T00:00:00Z',
                },
              ],
              String(args?.workspaceId ?? 'global'),
              String(args?.id),
              String(args?.workspaceGeneration ?? 'global')
            );
          if (command === 'restore_conversation')
            return historyDomainRestore(
              String(args?.workspaceId ?? 'global'),
              String(args?.id),
              String(args?.workspaceGeneration ?? 'global'),
              String(args?.snapshotId)
            );
          if (command === 'list_queued_chat_inputs') return { queue_revision: 0, items: [] };
          if (command === 'send_chat_message') {
            requestedRoot = String((args?.request as { messageKey: string }).messageKey);
            return admit.promise;
          }
          return { success: true };
        }
      );
      const hook = renderHook(() => useTauriChat());
      await waitFor(() => expect(mocks.listeners.has('chat://event')).toBe(true));
      const submission = {
        ...draftSubmission('original first input', onPersisted),
        onDirectAccepted,
      };
      let sending: Promise<boolean> | undefined;
      act(() => {
        sending = hook.result.current.sendMessage(
          'original first input',
          undefined,
          undefined,
          submission
        );
      });
      await waitFor(() => expect(requestedId).not.toBe(''));
      await act(async () => {
        if (selection === 'another conversation')
          await useConversationStore.getState().loadConversation('other-conversation');
        else await useConversationStore.getState().startNew();
      });
      const expectedActive = selection === 'another conversation' ? 'other-conversation' : null;
      const messages = useChatStore.getState().messages;
      await act(async () => {
        create.resolve({ kind: 'primary', id: requestedId });
      });
      await waitFor(() =>
        expect(
          mocks.apiInvoke.mock.calls.some(([command]) => command === 'send_chat_message')
        ).toBe(true)
      );
      expect(
        mocks.apiInvoke.mock.calls.find(([command]) => command === 'send_chat_message')?.[1]
      ).toMatchObject({
        request: {
          workspaceId: 'global',
          conversationId: requestedId,
          message: 'original first input',
        },
      });
      expect(useConversationStore.getState().activeId).toBe(expectedActive);
      expect(useChatStore.getState().messages).toEqual(messages);
      await act(async () => {
        admit.resolve({
          kind: 'started',
          root_turn_id: requestedRoot,
          active_turn_id: requestedRoot,
        });
        expect(await sending).toBe(true);
      });
      expect(useConversationStore.getState().activeId).toBe(expectedActive);
      expect(useChatStore.getState().messages).toEqual(messages);
      expect(onDirectAccepted).toHaveBeenCalledExactlyOnceWith(expect.any(Function));
      expect(onDirectAccepted.mock.calls[0]?.[0]()).toBe(false);
      expect(onPersisted).not.toHaveBeenCalled();
    }
  );

  it('publishes direct acceptance for its own ordinary first conversation without inventing persistence', async () => {
    useConversationStore.setState({ activeId: null, workspaceId: 'global' });
    let requestedId = '';
    let directWasCurrent = false;
    const onDirectAccepted = vi.fn((canProject: () => boolean) => {
      directWasCurrent = canProject();
    });
    const onPersisted = vi.fn();
    mocks.apiInvoke.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
      if (command === 'get_active_chat_turn') return null;
      if (command === 'replay_chat_events') return emptyReplay();
      if (command === 'create_conversation') {
        requestedId = String((args?.request as { id: string }).id);
        return { kind: 'primary', id: requestedId };
      }
      if (command === 'list_conversations' || command === 'list_tool_executions') return [];
      if (command === 'list_queued_chat_inputs') return { queue_revision: 0, items: [] };
      if (command === 'send_chat_message') {
        const request = args?.request as { messageKey: string };
        return {
          kind: 'started',
          root_turn_id: request.messageKey,
          active_turn_id: request.messageKey,
        };
      }
      return { success: true };
    });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() => expect(mocks.listeners.has('chat://event')).toBe(true));
    await act(async () => {
      expect(
        await hook.result.current.sendMessage('normal first input', undefined, undefined, {
          ...draftSubmission('normal first input', onPersisted),
          onDirectAccepted,
        })
      ).toBe(true);
    });
    expect(useConversationStore.getState().activeId).toBe(requestedId);
    expect(
      useChatStore
        .getState()
        .messages.filter((message) => message.role === 'user')
        .map((message) => message.content)
    ).toEqual(['normal first input']);
    expect(onDirectAccepted).toHaveBeenCalledTimes(1);
    expect(directWasCurrent).toBe(true);
    expect(onPersisted).not.toHaveBeenCalled();
  });

  it('keeps a late ordinary admission from resetting the view after Stop', async () => {
    const conversationId = 'ordinary-admission-after-stop';
    useConversationStore.setState({ activeId: conversationId, workspaceId: 'global' });
    const admission = deferred<{ kind: string; root_turn_id: string; active_turn_id: string }>();
    const onDirectAccepted = vi.fn();
    mocks.apiInvoke.mockImplementation(async (command: string) => {
      if (command === 'get_active_chat_turn') return null;
      if (command === 'replay_chat_events') return emptyReplay();
      if (command === 'list_queued_chat_inputs') return { queue_revision: 0, items: [] };
      if (command === 'send_chat_message') return admission.promise;
      return { success: true };
    });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() =>
      expect(mocks.apiInvoke).toHaveBeenCalledWith('list_queued_chat_inputs', expect.anything())
    );
    let sending: Promise<boolean> | undefined;
    act(() => {
      sending = hook.result.current.sendMessage('ordinary input', undefined, undefined, {
        ...draftSubmission('ordinary input'),
        onDirectAccepted,
      });
    });
    await waitFor(() =>
      expect(mocks.apiInvoke.mock.calls.some(([command]) => command === 'send_chat_message')).toBe(
        true
      )
    );
    await act(async () => {
      await hook.result.current.cancel();
    });
    const messages = useChatStore.getState().messages;
    await act(async () => {
      admission.resolve({
        kind: 'started',
        root_turn_id: 'late-root',
        active_turn_id: 'late-root',
      });
      expect(await sending).toBe(true);
    });
    expect(onDirectAccepted).toHaveBeenCalledExactlyOnceWith(expect.any(Function));
    expect(onDirectAccepted.mock.calls[0]?.[0]()).toBe(false);
    expect(useChatStore.getState().messages).toEqual(messages);
  });

  it('reports only its exact created address before list refresh without treating it as message acceptance', async () => {
    useConversationStore.setState({ activeId: null, workspaceId: 'global' });
    const list = deferred<never[]>();
    const admission = deferred<{ kind: string }>();
    const bound: unknown[] = [];
    const accepted = vi.fn();
    mocks.apiInvoke.mockImplementation(async (command: string) => {
      if (command === 'get_active_chat_turn') return null;
      if (command === 'replay_chat_events') return emptyReplay();
      if (command === 'create_conversation') return { kind: 'primary', id: 'own-created' };
      if (command === 'list_conversations') return list.promise;
      if (command === 'list_queued_chat_inputs') return { queue_revision: 0, items: [] };
      if (command === 'send_chat_message') return admission.promise;
      return { success: true };
    });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() => expect(mocks.listeners.has('chat://event')).toBe(true));
    let sending: Promise<boolean> | undefined;
    act(() => {
      sending = hook.result.current.sendMessage('new Goal', undefined, undefined, {
        ...draftSubmission('new Goal'),
        onDirectAccepted: accepted,
        onConversationCreated: (address) =>
          bound.push({ address, activeId: useConversationStore.getState().activeId }),
      });
    });
    await waitFor(() => expect(bound).toHaveLength(1));
    expect(bound).toEqual([
      { address: { workspace_id: 'global', conversation_id: 'own-created' }, activeId: null },
    ]);
    expect(accepted).not.toHaveBeenCalled();
    await act(async () => {
      list.resolve([]);
    });
    await waitFor(() =>
      expect(mocks.apiInvoke.mock.calls.some(([name]) => name === 'send_chat_message')).toBe(true)
    );
    await act(async () => {
      admission.reject(new Error('admission failed'));
      expect(await sending).toBe(false);
    });
    expect(accepted).not.toHaveBeenCalled();
  });

  it.each([
    ['create', 'Stop'],
    ['create', 'unmount'],
    ['list', 'Stop'],
    ['list', 'unmount'],
  ] as const)(
    'does not reacquire a first-input projection when %s finishes after %s',
    async (stage, interruption) => {
      useConversationStore.setState({ activeId: null, workspaceId: 'global' });
      const create = deferred<{ kind: string; id: string }>();
      const list = deferred<never[]>();
      let requestedId = '';
      let listRequested = false;
      const onDirectAccepted = vi.fn();
      const onPersisted = vi.fn();
      mocks.apiInvoke.mockImplementation(
        async (command: string, args?: Record<string, unknown>) => {
          if (command === 'get_active_chat_turn') return null;
          if (command === 'replay_chat_events') return emptyReplay();
          if (command === 'create_conversation') {
            requestedId = String((args?.request as { id: string }).id);
            return stage === 'create' ? create.promise : { kind: 'primary', id: requestedId };
          }
          if (command === 'list_conversations') {
            listRequested = true;
            return stage === 'list' ? list.promise : [];
          }
          if (command === 'list_queued_chat_inputs') return { queue_revision: 0, items: [] };
          if (command === 'send_chat_message') {
            const request = args?.request as { messageKey: string };
            return {
              kind: 'started',
              root_turn_id: request.messageKey,
              active_turn_id: request.messageKey,
            };
          }
          return { success: true };
        }
      );
      const hook = renderHook(() => useTauriChat());
      await waitFor(() => expect(mocks.listeners.has('chat://event')).toBe(true));
      let sending: Promise<boolean> | undefined;
      act(() => {
        sending = hook.result.current.sendMessage('bootstrap input', undefined, undefined, {
          ...draftSubmission('bootstrap input', onPersisted),
          onDirectAccepted,
        });
      });
      await waitFor(() =>
        expect(stage === 'create' ? requestedId !== '' : listRequested).toBe(true)
      );
      if (interruption === 'Stop')
        await act(async () => {
          await hook.result.current.cancel();
        });
      else hook.unmount();
      const messages = useChatStore.getState().messages;
      const toasts = useToastStore.getState().toasts;

      await act(async () => {
        if (stage === 'create') create.resolve({ kind: 'primary', id: requestedId });
        else list.resolve([]);
        expect(await sending).toBe(true);
      });

      expect(
        mocks.apiInvoke.mock.calls.find(([command]) => command === 'send_chat_message')?.[1]
      ).toMatchObject({
        request: { conversationId: requestedId, message: 'bootstrap input' },
      });
      expect(useChatStore.getState().messages).toBe(messages);
      expect(useToastStore.getState().toasts).toBe(toasts);
      expect(onDirectAccepted).toHaveBeenCalledExactlyOnceWith(expect.any(Function));
      expect(onDirectAccepted.mock.calls[0]?.[0]()).toBe(false);
      expect(onPersisted).not.toHaveBeenCalled();
    }
  );

  it.each(
    (['before', 'after'] as const).flatMap((failureTiming) =>
      (['idle', 'already-starting'] as const).map(
        (snapshotKind) => [failureTiming, snapshotKind] as const
      )
    )
  )(
    '新会话首条启动回执未返回时，恢复队列不会抢占原提交或隐藏失败（错误在回执%s，快照%s）',
    async (failureTiming, snapshotKind) => {
      useConversationStore.setState({ activeId: null, workspaceId: 'global' });
      useChatStore.getState().clearMessages();
      const startup = deferred<{
        kind: string;
        root_turn_id: string;
        active_turn_id: string;
        input_id: string;
      }>();
      const recoverySnapshot = deferred<typeof activeSnapshot | null>();
      let conversationId = '';
      let rootTurnId = '';
      let sendCalls = 0;
      let recoveryReadPendingInput = false;
      const onDirectAccepted = vi.fn((canProject: () => boolean) =>
        expect(canProject()).toBe(true)
      );
      mocks.apiInvoke.mockImplementation(
        async (command: string, args?: Record<string, unknown>) => {
          if (command === 'create_conversation') {
            conversationId = String((args?.request as { id: string }).id);
            return { kind: 'primary', id: conversationId };
          }
          if (command === 'list_conversations') return [];
          if (command === 'get_active_chat_turn') return recoverySnapshot.promise;
          if (command === 'replay_chat_events') return emptyReplay();
          if (command === 'list_queued_chat_inputs') {
            if (rootTurnId) recoveryReadPendingInput = true;
            return queuedFrontier;
          }
          if (command === 'send_chat_message') {
            sendCalls += 1;
            const request = args?.request as { messageKey: string };
            if (sendCalls > 1) return { kind: 'queued', input_id: 'original-first-input' };
            rootTurnId = request.messageKey;
            queuedFrontier = {
              queue_revision: 1,
              items: [inputProjection('original-first-input', conversationId, '首条输入')],
            };
            return startup.promise;
          }
          return { success: true };
        }
      );
      const hook = renderHook(() => useTauriChat());
      await waitFor(() => expect(mocks.listeners.has('chat://event')).toBe(true));
      let sending: Promise<boolean> | undefined;
      act(() => {
        sending = hook.result.current.sendMessage('首条输入', undefined, undefined, {
          ...draftSubmission('首条输入'),
          onDirectAccepted,
        });
      });
      await waitFor(() => expect(rootTurnId).not.toBe(''));
      await act(async () =>
        recoverySnapshot.resolve(
          snapshotKind === 'idle'
            ? null
            : {
                ...activeSnapshot,
                conversation_id: conversationId,
                root_turn_id: rootTurnId,
                active_turn_id: rootTurnId,
              }
        )
      );
      await waitFor(() => expect(recoveryReadPendingInput).toBe(true));
      await act(async () => {
        await Promise.resolve();
      });
      expect(sendCalls).toBe(1);
      expect(hook.result.current.isSubmitting).toBe(true);
      expect(hook.result.current.queuedInputs).toEqual([]);
      const fail = () => {
        mocks.listeners.get('chat://event')?.({
          payload: agentEnvelope(
            rootTurnId,
            1,
            {
              type: 'error',
              data: {
                source: 'react_loop',
                message: '实际模型错误',
                failure: {
                  category: 'llm',
                  terminal_kind: 'failed',
                  retryable: false,
                  code: 'llm_invalid_response',
                  http_status: null,
                  message: '实际模型错误',
                },
              },
            },
            conversationId,
            rootTurnId
          ),
        });
        queuedFrontier = { queue_revision: 2, items: [] };
        mocks.listeners.get('chat://event')?.({
          payload: turnStatusEnvelope(rootTurnId, rootTurnId, 2, 'failed', conversationId),
        });
      };
      if (failureTiming === 'before') await act(async () => fail());
      await act(async () => {
        startup.resolve({
          kind: 'started',
          root_turn_id: rootTurnId,
          active_turn_id: rootTurnId,
          input_id: 'original-first-input',
        });
        expect(await sending).toBe(true);
      });
      expect(onDirectAccepted).toHaveBeenCalledTimes(1);
      expect(useChatStore.getState().messages.filter((m) => m.role === 'assistant')).toHaveLength(
        1
      );
      expect(hook.result.current.isSubmitting).toBe(false);
      expect(hook.result.current.queuedInputs).toEqual([]);
      if (failureTiming === 'after') await act(async () => fail());
      expect(useChatStore.getState().messages.filter((m) => m.role === 'user')).toHaveLength(1);
      expect(useChatStore.getState().messages.at(-1)?.content).toContain('实际模型错误');
      expect(useChatStore.getState().runStatus).toBe('failed');
      hook.unmount();
    }
  );

  it('keeps its original first-input owner across a delayed metadata list normally', async () => {
    useConversationStore.setState({ activeId: null, workspaceId: 'global' });
    const list = deferred<never[]>();
    let requestedId = '';
    let listRequested = false;
    let directWasCurrent = false;
    const onDirectAccepted = vi.fn((canProject: () => boolean) => {
      directWasCurrent = canProject();
    });
    mocks.apiInvoke.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
      if (command === 'get_active_chat_turn') return null;
      if (command === 'replay_chat_events') return emptyReplay();
      if (command === 'create_conversation') {
        requestedId = String((args?.request as { id: string }).id);
        return { kind: 'primary', id: requestedId };
      }
      if (command === 'list_conversations') {
        listRequested = true;
        return list.promise;
      }
      if (command === 'list_queued_chat_inputs') return { queue_revision: 0, items: [] };
      if (command === 'send_chat_message') {
        const request = args?.request as { messageKey: string };
        return {
          kind: 'started',
          root_turn_id: request.messageKey,
          active_turn_id: request.messageKey,
        };
      }
      return { success: true };
    });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() => expect(mocks.listeners.has('chat://event')).toBe(true));
    let sending: Promise<boolean> | undefined;
    act(() => {
      sending = hook.result.current.sendMessage('original delayed list', undefined, undefined, {
        ...draftSubmission('original delayed list'),
        onDirectAccepted,
      });
    });
    await waitFor(() => expect(listRequested).toBe(true));
    expect(useConversationStore.getState().activeId).toBe(requestedId);
    await act(async () => {
      list.resolve([]);
      expect(await sending).toBe(true);
    });
    expect(directWasCurrent).toBe(true);
    expect(onDirectAccepted).toHaveBeenCalledTimes(1);
    expect(
      useChatStore
        .getState()
        .messages.filter((message) => message.role === 'user')
        .map((message) => message.content)
    ).toEqual(['original delayed list']);
  });

  it('acknowledges the real durable input before Frontier and Steer can finish', async () => {
    const conversationId = 'durable-before-observation';
    useConversationStore.setState({ activeId: conversationId });
    const persisted = inputProjection('opaque-backend-input', conversationId, '追加约束');
    const queue = deferred<ConversationInputReceipt>();
    const frontier = deferred<ConversationInputFrontier>();
    const steer = deferred<ConversationInputReceipt>();
    const onPersisted = vi.fn();
    let queueStarted = false;
    let frontierReleased = false;
    let current: ConversationInputFrontier = { queue_revision: 0, items: [] };
    mocks.apiInvoke.mockImplementation(async (command: string) => {
      if (command === 'get_active_chat_turn')
        return { ...activeSnapshot, conversation_id: conversationId };
      if (command === 'replay_chat_events') return emptyReplay();
      if (command === 'queue_chat_input') {
        queueStarted = true;
        return queue.promise;
      }
      if (command === 'list_queued_chat_inputs') {
        return queueStarted && !frontierReleased ? frontier.promise : current;
      }
      if (command === 'steer_chat_message') return steer.promise;
      return { success: true };
    });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() =>
      expect(mocks.apiInvoke).toHaveBeenCalledWith('list_queued_chat_inputs', {
        workspaceId: 'global',
        conversationId,
      })
    );
    const submission = draftSubmission('追加约束', onPersisted);
    let sending: Promise<boolean> | undefined;
    let resolved = false;
    act(() => {
      sending = hook.result.current
        .sendMessage('追加约束', undefined, undefined, submission)
        .then((accepted) => {
          resolved = true;
          return accepted;
        });
    });
    expect(onPersisted).not.toHaveBeenCalled();
    await act(async () => {
      queue.resolve(persisted.receipt);
      await Promise.resolve();
    });
    expect(resolved).toBe(true);
    expect(onPersisted).toHaveBeenCalledExactlyOnceWith(persisted.receipt, expect.any(Function));
    expect(onPersisted.mock.calls[0]?.[1]()).toBe(true);
    expect(mocks.apiInvoke).not.toHaveBeenCalledWith('steer_chat_message', expect.anything());
    expect(await sending).toBe(true);
    await act(async () => {
      frontierReleased = true;
      current = { queue_revision: 3, items: [persisted] };
      frontier.resolve(current);
    });
    await waitFor(() =>
      expect(mocks.apiInvoke).toHaveBeenCalledWith(
        'steer_chat_message',
        expect.objectContaining({ identity: persisted.receipt.identity })
      )
    );
    expect(useChatStore.getState().messages.filter((message) => message.role === 'user')).toEqual(
      []
    );
    await act(async () => {
      current = { queue_revision: 5, items: [] };
      steer.resolve({ ...persisted.receipt, phase: 'drained', drained: true, queue_revision: 5 });
    });
    await waitFor(() =>
      expect(
        useChatStore
          .getState()
          .messages.filter((message) => message.role === 'user')
          .map((message) => message.content)
      ).toEqual(['追加约束'])
    );
    expect(onPersisted).toHaveBeenCalledTimes(1);
  });

  it('retries a lost durable acknowledgement with the same identity and frozen domain payload', async () => {
    const conversationId = 'durable-lost-ack';
    useConversationStore.setState({ activeId: conversationId });
    const receipt = {
      ...inputProjection('original-opaque-input', conversationId, '原始内容').receipt,
      duplicate: true,
    };
    const onPersisted = vi.fn();
    const attachment: Attachment = {
      name: '中文.txt',
      mime_type: 'text/plain',
      data: 'YWJj',
      size: 3,
      source: 'upload',
    };
    let calls = 0;
    mocks.apiInvoke.mockImplementation(async (command: string) => {
      if (command === 'get_active_chat_turn')
        return { ...activeSnapshot, conversation_id: conversationId };
      if (command === 'replay_chat_events') return emptyReplay();
      if (command === 'list_queued_chat_inputs') return { queue_revision: 0, items: [] };
      if (command === 'queue_chat_input') {
        calls += 1;
        if (calls === 1) throw new Error('response lost after admission');
        return receipt;
      }
      return { success: true };
    });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() =>
      expect(mocks.apiInvoke).toHaveBeenCalledWith('list_queued_chat_inputs', {
        workspaceId: 'global',
        conversationId,
      })
    );
    const submission = draftSubmission('原始内容', onPersisted, [attachment], 'evidence-method');
    await act(async () => {
      expect(
        await hook.result.current.sendMessage(
          '原始内容',
          [attachment],
          'evidence-method',
          submission
        )
      ).toBe(false);
    });
    expect(onPersisted).not.toHaveBeenCalled();
    await act(async () => {
      expect(
        await hook.result.current.sendMessage(
          '原始内容',
          [attachment],
          'evidence-method',
          submission
        )
      ).toBe(true);
    });
    const attempts = mocks.apiInvoke.mock.calls.filter(
      ([command]) => command === 'queue_chat_input'
    );
    expect(attempts).toHaveLength(2);
    expect(attempts[0]?.[1]).toEqual(attempts[1]?.[1]);
    expect(attempts[1]?.[1]).toMatchObject({
      externalId: submission.externalId,
      text: '原始内容',
      domainPlugin: 'evidence-method',
      attachments: [attachment],
    });
    expect(onPersisted).toHaveBeenCalledExactlyOnceWith(receipt, expect.any(Function));
    expect(mocks.apiInvoke).not.toHaveBeenCalledWith('steer_chat_message', expect.anything());
  });

  it.each(['text', 'attachment', 'domain'] as const)(
    'rejects reuse of a draft identity with changed %s before transport',
    async (changed) => {
      useConversationStore.setState({ activeId: activeSnapshot.conversation_id });
      const hook = renderHook(() => useTauriChat());
      await waitFor(() =>
        expect(mocks.apiInvoke).toHaveBeenCalledWith('list_queued_chat_inputs', expect.anything())
      );
      const original: Attachment = {
        name: 'original.txt',
        mime_type: 'text/plain',
        data: 'YWJj',
        size: 3,
      };
      const onPersisted = vi.fn();
      const submission = draftSubmission('original', onPersisted, [original], 'original-domain');
      await act(async () => {
        expect(
          await hook.result.current.sendMessage(
            changed === 'text' ? 'replacement' : 'original',
            [changed === 'attachment' ? { ...original, data: 'eHl6' } : original],
            changed === 'domain' ? 'replacement-domain' : 'original-domain',
            submission
          )
        ).toBe(false);
      });
      expect(mocks.apiInvoke).not.toHaveBeenCalledWith('queue_chat_input', expect.anything());
      expect(onPersisted).not.toHaveBeenCalled();
    }
  );

  it.each([
    'conversation',
    'workspace',
    'generation',
    'new conversation epoch',
    'workspace transition',
  ] as const)('does not retarget a prepared draft after a %s change', async (changed) => {
    useConversationStore.setState({ activeId: activeSnapshot.conversation_id });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() =>
      expect(mocks.apiInvoke).toHaveBeenCalledWith('list_queued_chat_inputs', expect.anything())
    );
    const submission = draftSubmission('original', vi.fn());
    await act(async () => {
      if (changed === 'conversation')
        useConversationStore.setState({ activeId: 'another-conversation' });
      if (changed === 'new conversation epoch')
        useConversationStore.setState({ newConversationEpoch: 1 });
      if (changed === 'workspace transition') useWorkspaceStore.setState({ isLoading: true });
      if (changed === 'workspace' || changed === 'generation')
        useWorkspaceStore.setState({
          current: {
            id: changed === 'workspace' ? 'another-workspace' : 'global',
            name: 'replacement',
            root: '/replacement',
            kind: { type: 'coding' },
            metadata: {
              tags: [],
              project_location: { kind: 'local' as const, path: '/replacement' },
            },
            product_data_generation: 'reopened',
            created_at: '',
            last_active: '',
          },
        });
      expect(
        await hook.result.current.sendMessage('original', undefined, undefined, submission)
      ).toBe(false);
    });
    expect(mocks.apiInvoke).not.toHaveBeenCalledWith('queue_chat_input', expect.anything());
    expect(mocks.apiInvoke).not.toHaveBeenCalledWith('send_chat_message', expect.anything());
  });

  it.each([
    'throwing callback',
    'rejected callback',
    'Frontier failure',
    'Steer rejection',
  ] as const)('keeps durable acceptance when the %s cannot finish', async (failure) => {
    const conversationId = 'durable-observation-failure';
    useConversationStore.setState({ activeId: conversationId });
    const receipt = inputProjection('persisted-input', conversationId, 'saved').receipt;
    let submitted = false;
    const onPersisted = vi.fn(() => {
      if (failure === 'throwing callback') throw new Error('view update failed');
      if (failure === 'rejected callback')
        return Promise.reject(new Error('async view update failed'));
    });
    mocks.apiInvoke.mockImplementation(async (command: string) => {
      if (command === 'get_active_chat_turn')
        return { ...activeSnapshot, conversation_id: conversationId };
      if (command === 'replay_chat_events') return emptyReplay();
      if (command === 'queue_chat_input') {
        submitted = true;
        return receipt;
      }
      if (command === 'list_queued_chat_inputs') {
        if (submitted && failure === 'Frontier failure') throw new Error('observation unavailable');
        if (submitted && failure === 'Steer rejection')
          return {
            queue_revision: 1,
            items: [inputProjection('persisted-input', conversationId, 'saved')],
          };
        return { queue_revision: 0, items: [] };
      }
      if (command === 'steer_chat_message')
        throw new Error('original turn no longer accepts Steer');
      return { success: true };
    });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() =>
      expect(mocks.apiInvoke).toHaveBeenCalledWith('list_queued_chat_inputs', expect.anything())
    );
    await act(async () => {
      expect(
        await hook.result.current.sendMessage(
          'saved',
          undefined,
          undefined,
          draftSubmission('saved', onPersisted)
        )
      ).toBe(true);
    });
    await waitFor(() =>
      expect(useToastStore.getState().toasts).toEqual([
        expect.objectContaining({
          type: failure === 'Steer rejection' ? 'error' : 'warning',
          message: expect.stringContaining(
            failure === 'Steer rejection' ? '补充当前任务失败' : '输入已保存'
          ),
        }),
      ])
    );
    if (failure === 'Steer rejection') {
      await waitFor(() =>
        expect(hook.result.current.queuedInputs.at(0)?.steerOutcome).toBe('rejected')
      );
    }
    expect(onPersisted).toHaveBeenCalledExactlyOnceWith(receipt, expect.any(Function));
    expect(
      mocks.apiInvoke.mock.calls.filter(([command]) => command === 'queue_chat_input')
    ).toHaveLength(1);
  });

  it('reports the original late durable fact while fencing a different conversation', async () => {
    const conversationId = 'late-persisted-original';
    useConversationStore.setState({ activeId: conversationId });
    const queue = deferred<ConversationInputReceipt>();
    const receipt = inputProjection(
      'late-original-input',
      conversationId,
      'saved original'
    ).receipt;
    const onPersisted = vi.fn();
    mocks.apiInvoke.mockImplementation(async (command: string) => {
      if (command === 'get_active_chat_turn')
        return { ...activeSnapshot, conversation_id: useConversationStore.getState().activeId };
      if (command === 'replay_chat_events') return emptyReplay();
      if (command === 'list_queued_chat_inputs') return { queue_revision: 0, items: [] };
      if (command === 'queue_chat_input') return queue.promise;
      return { success: true };
    });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() =>
      expect(mocks.apiInvoke).toHaveBeenCalledWith('list_queued_chat_inputs', expect.anything())
    );
    const submission = draftSubmission('saved original', onPersisted);
    let sending: Promise<boolean> | undefined;
    act(() => {
      sending = hook.result.current.sendMessage('saved original', undefined, undefined, submission);
    });
    await act(async () => {
      useConversationStore.setState({ activeId: 'new-visible-conversation' });
      useChatStore.getState().clearMessages();
      useChatStore.getState().addUserMessage('new draft belongs here');
    });
    const visible = useChatStore.getState().messages;
    await act(async () => {
      queue.resolve(receipt);
      expect(await sending).toBe(true);
    });
    expect(onPersisted).toHaveBeenCalledExactlyOnceWith(receipt, expect.any(Function));
    expect(onPersisted.mock.calls[0]?.[1]()).toBe(false);
    expect(useChatStore.getState().messages).toEqual(visible);
    expect(useToastStore.getState().toasts).toEqual([]);
    expect(mocks.apiInvoke).not.toHaveBeenCalledWith('steer_chat_message', expect.anything());
  });

  it('rechecks the live turn fence after early acknowledgement and a delayed Frontier', async () => {
    const conversationId = 'persisted-before-turn-settlement';
    useConversationStore.setState({ activeId: conversationId });
    const projection = inputProjection('settled-before-observation', conversationId, 'saved');
    const frontier = deferred<ConversationInputFrontier>();
    const onPersisted = vi.fn();
    let submitted = false;
    mocks.apiInvoke.mockImplementation(async (command: string) => {
      if (command === 'get_active_chat_turn')
        return { ...activeSnapshot, conversation_id: conversationId };
      if (command === 'replay_chat_events') return emptyReplay();
      if (command === 'queue_chat_input') {
        submitted = true;
        return projection.receipt;
      }
      if (command === 'list_queued_chat_inputs')
        return submitted ? frontier.promise : { queue_revision: 0, items: [] };
      return { success: true };
    });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() => expect(mocks.listeners.has('chat://event')).toBe(true));
    await waitFor(() =>
      expect(mocks.apiInvoke).toHaveBeenCalledWith('list_queued_chat_inputs', expect.anything())
    );
    await act(async () => {
      expect(
        await hook.result.current.sendMessage(
          'saved',
          undefined,
          undefined,
          draftSubmission('saved', onPersisted)
        )
      ).toBe(true);
    });
    const canProject = onPersisted.mock.calls[0]?.[1] as (() => boolean) | undefined;
    expect(canProject?.()).toBe(true);
    act(() => {
      mocks.listeners.get('chat://event')?.({
        payload: turnStatusEnvelope(
          activeSnapshot.active_turn_id,
          activeSnapshot.root_turn_id,
          1,
          'completed',
          conversationId
        ),
      });
    });
    expect(canProject?.()).toBe(false);
    await act(async () => {
      frontier.resolve({ queue_revision: 4, items: [] });
    });
    expect(mocks.apiInvoke).not.toHaveBeenCalledWith('steer_chat_message', expect.anything());
  });

  it('does not fabricate a persisted notification from a malformed admission response', async () => {
    useConversationStore.setState({ activeId: activeSnapshot.conversation_id });
    const previous = mocks.apiInvoke.getMockImplementation();
    mocks.apiInvoke.mockImplementation(async (command, args) =>
      command === 'queue_chat_input' ? { success: true } : previous?.(command, args)
    );
    const hook = renderHook(() => useTauriChat());
    await waitFor(() =>
      expect(mocks.apiInvoke).toHaveBeenCalledWith('list_queued_chat_inputs', expect.anything())
    );
    const onPersisted = vi.fn();
    await act(async () => {
      expect(
        await hook.result.current.sendMessage(
          'saved',
          undefined,
          undefined,
          draftSubmission('saved', onPersisted)
        )
      ).toBe(false);
    });
    expect(onPersisted).not.toHaveBeenCalled();
    expect(mocks.apiInvoke).not.toHaveBeenCalledWith('steer_chat_message', expect.anything());
  });

  it.each([true, false])('模式快照随原文发送，排队时不覆盖当前轮次 (active=%s)', async (active) => {
    const conversationId = activeSnapshot.conversation_id;
    useConversationStore.setState({ activeId: conversationId });
    const previous = mocks.apiInvoke.getMockImplementation();
    mocks.apiInvoke.mockImplementation(async (command, args) => {
      if (command === 'get_active_chat_turn') return active ? activeSnapshot : null;
      if (command === 'send_chat_message')
        return { kind: 'started', root_turn_id: 'start', active_turn_id: 'start' };
      return previous?.(command, args);
    });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() =>
      expect(mocks.apiInvoke).toHaveBeenCalledWith('list_queued_chat_inputs', expect.anything())
    );
    const text = '分析趋势';
    const taskMode = {
      builtin: 'data_analysis' as const,
      name: '数据分析模式',
      prompt: '',
      skills: [],
      mcp: [],
      plugins: [],
      hooks: [],
      tools: [],
    };
    await act(async () => {
      expect(
        await hook.result.current.sendMessage(text, undefined, undefined, {
          ...draftSubmission(text),
          payload: { text, taskMode },
        })
      ).toBe(true);
    });
    if (active) {
      expect(mocks.apiInvoke).toHaveBeenCalledWith(
        'queue_chat_input',
        expect.objectContaining({ text, taskMode, conversationId })
      );
      expect(mocks.apiInvoke).not.toHaveBeenCalledWith('steer_chat_message', expect.anything());
    } else {
      expect(mocks.apiInvoke).toHaveBeenCalledWith('send_chat_message', {
        request: expect.objectContaining({ message: text, taskMode, conversationId }),
      });
    }
  });

  it('forwards an explicit domain on the unchanged ordinary send without fabricating persistence', async () => {
    const conversationId = 'ordinary-explicit-domain';
    useConversationStore.setState({ activeId: conversationId, workspaceId: 'global' });
    const onPersisted = vi.fn();
    mocks.apiInvoke.mockImplementation(async (command: string) => {
      if (command === 'get_active_chat_turn') return null;
      if (command === 'replay_chat_events') return emptyReplay();
      if (command === 'list_queued_chat_inputs') return { queue_revision: 0, items: [] };
      if (command === 'send_chat_message')
        return { kind: 'started', root_turn_id: 'ordinary-root', active_turn_id: 'ordinary-root' };
      return { success: true };
    });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() =>
      expect(mocks.apiInvoke).toHaveBeenCalledWith('list_queued_chat_inputs', expect.anything())
    );
    await act(async () => {
      expect(
        await hook.result.current.sendMessage(
          'inspect evidence',
          undefined,
          'evidence-method',
          draftSubmission('inspect evidence', onPersisted, undefined, 'evidence-method')
        )
      ).toBe(true);
    });
    expect(mocks.apiInvoke).toHaveBeenCalledWith('send_chat_message', {
      request: expect.objectContaining({ domainPlugin: 'evidence-method' }),
    });
    expect(onPersisted).not.toHaveBeenCalled();
  });

  it('replaces a queued input with its stable identity and queue revision', async () => {
    const conversationId = 'conversation-edit';
    useConversationStore.setState({ activeId: conversationId });
    const pending = inputProjection('edited-input', conversationId, 'original');
    queuedFrontier = { queue_revision: 11, items: [pending] };
    const previous = mocks.apiInvoke.getMockImplementation();
    mocks.apiInvoke.mockImplementation(async (command, args) => {
      if (command === 'get_active_chat_turn') return null;
      if (command === 'replace_queued_chat_input') {
        const edited = {
          ...pending,
          receipt: {
            ...pending.receipt,
            identity: { ...pending.receipt.identity, revision: 2, payload_sha256: 'edited-sha' },
          },
          payload: { ...pending.payload, text: 'edited 中文🙂', payload_sha256: 'edited-sha' },
        };
        queuedFrontier = { queue_revision: 12, items: [edited] };
        return edited.receipt;
      }
      return previous?.(command, args);
    });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() => expect(hook.result.current.queuedInputs).toHaveLength(1));
    await act(async () => {
      expect(await hook.result.current.replaceQueuedMessage('edited-input', 'edited 中文🙂')).toBe(
        true
      );
    });
    expect(mocks.apiInvoke).toHaveBeenCalledWith('replace_queued_chat_input', {
      identity: pending.receipt.identity,
      expectedQueueRevision: 11,
      text: 'edited 中文🙂',
      attachments: [],
      domainPlugin: null,
    });
    expect(hook.result.current.queuedInputs.at(0)?.identity.revision).toBe(2);
    expect(hook.result.current.queuedInputs.at(0)?.text).toBe('edited 中文🙂');
    expect(mocks.apiInvoke).not.toHaveBeenCalledWith('remove_queued_chat_input', expect.anything());
    expect(mocks.apiInvoke).not.toHaveBeenCalledWith('queue_chat_input', expect.anything());
    hook.unmount();
  });

  it('retains the original queued projection when replacement CAS is rejected', async () => {
    const conversationId = 'conversation-stale-edit';
    useConversationStore.setState({ activeId: conversationId });
    const pending = inputProjection('stale-input', conversationId, 'original');
    queuedFrontier = { queue_revision: 11, items: [pending] };
    const previous = mocks.apiInvoke.getMockImplementation();
    mocks.apiInvoke.mockImplementation(async (command, args) => {
      if (command === 'get_active_chat_turn') return null;
      if (command === 'replace_queued_chat_input') throw new Error('queue revision changed');
      return previous?.(command, args);
    });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() => expect(hook.result.current.queuedInputs).toHaveLength(1));
    await act(async () => {
      expect(await hook.result.current.replaceQueuedMessage('stale-input', 'late edit')).toBe(
        false
      );
    });
    expect(hook.result.current.queuedInputs.at(0)?.text).toBe('original');
    expect(
      useToastStore
        .getState()
        .toasts.some((toast) => toast.message.includes('queue revision changed'))
    ).toBe(true);
    hook.unmount();
  });

  it('does not project a queued edit receipt into a successor conversation', async () => {
    const conversationId = 'conversation-late-edit';
    useConversationStore.setState({ activeId: conversationId });
    const pending = inputProjection('late-edit', conversationId, 'original');
    queuedFrontier = { queue_revision: 11, items: [pending] };
    const replacement = deferred<ConversationInputReceipt>();
    const previous = mocks.apiInvoke.getMockImplementation();
    mocks.apiInvoke.mockImplementation(async (command, args) => {
      if (command === 'get_active_chat_turn') return null;
      if (command === 'replace_queued_chat_input') return replacement.promise;
      return previous?.(command, args);
    });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() => expect(hook.result.current.queuedInputs).toHaveLength(1));
    let result: Promise<boolean> | undefined;
    act(() => {
      result = hook.result.current.replaceQueuedMessage('late-edit', 'edited');
    });
    await act(async () => {
      queuedFrontier = { queue_revision: 0, items: [] };
      useConversationStore.setState({ activeId: 'successor-conversation' });
    });
    await act(async () => {
      replacement.resolve({
        ...pending.receipt,
        identity: { ...pending.receipt.identity, revision: 2 },
      });
      expect(await result).toBe(false);
    });
    expect(hook.result.current.queuedInputs).toEqual([]);
    hook.unmount();
  });

  it('keeps channel-owned queue inputs with their original runtime', async () => {
    const conversationId = 'channel-original';
    useConversationStore.setState({ activeId: conversationId });
    const pending = inputProjection('channel-owned', conversationId, 'provider message');
    Object.assign(pending.payload, { channel_binding: { channel_id: 'weixin' } });
    queuedFrontier = { queue_revision: 11, items: [pending] };
    const previous = mocks.apiInvoke.getMockImplementation();
    mocks.apiInvoke.mockImplementation(async (command, args) =>
      command === 'get_active_chat_turn' ? null : previous?.(command, args)
    );
    const hook = renderHook(() => useTauriChat());
    await waitFor(() => expect(hook.result.current.queuedInputs.at(0)?.channelOwned).toBe(true));
    await act(async () => {
      expect(await hook.result.current.replaceQueuedMessage('channel-owned', 'edited')).toBe(false);
      expect(await hook.result.current.steerQueuedMessage('channel-owned')).toBe(false);
      hook.result.current.removeQueuedMessage('channel-owned');
      hook.result.current.clearQueuedMessages();
    });
    for (const command of [
      'replace_queued_chat_input',
      'steer_chat_message',
      'remove_queued_chat_input',
    ]) {
      expect(mocks.apiInvoke).not.toHaveBeenCalledWith(command, expect.anything());
    }
    hook.unmount();
  });

  it.each(['automatic admission', 'manual admission'] as const)(
    'shares the original pending Steer receipt after %s instead of rejecting the same input',
    async (origin) => {
      const conversationId = 'native-wait-steer-concurrent';
      useConversationStore.setState({ activeId: conversationId });
      const pending = inputProjection(
        'native-original-input',
        conversationId,
        'STEER_NATIVE_CONTROL'
      );
      const first = deferred<ConversationInputReceipt>();
      let invocations = 0;
      queuedFrontier = {
        queue_revision: origin === 'automatic admission' ? 0 : 1,
        items: origin === 'automatic admission' ? [] : [pending],
      };
      mocks.apiInvoke.mockImplementation(async (command: string) => {
        if (command === 'get_active_chat_turn')
          return { ...activeSnapshot, conversation_id: conversationId };
        if (command === 'replay_chat_events') return emptyReplay();
        if (command === 'list_queued_chat_inputs') return queuedFrontier;
        if (command === 'queue_chat_input') {
          queuedFrontier = { queue_revision: 1, items: [pending] };
          return pending.receipt;
        }
        if (command === 'steer_chat_message') {
          invocations += 1;
          if (invocations > 1) throw new Error('queued input is no longer pending');
          queuedFrontier = {
            queue_revision: 3,
            items: [{ ...pending, receipt: { ...pending.receipt, phase: 'mailbox_accepted' } }],
          };
          return first.promise;
        }
        return { success: true };
      });
      const hook = renderHook(() => useTauriChat());
      await waitFor(() =>
        expect(mocks.apiInvoke).toHaveBeenCalledWith('list_queued_chat_inputs', {
          workspaceId: 'global',
          conversationId,
        })
      );
      let original: Promise<boolean> | undefined;
      if (origin === 'automatic admission') {
        await act(async () => {
          expect(await hook.result.current.sendMessage('STEER_NATIVE_CONTROL')).toBe(true);
        });
      } else {
        act(() => {
          original = hook.result.current.steerQueuedMessage(pending.receipt.identity.input_id);
        });
      }
      await waitFor(() => expect(invocations).toBe(1));
      let immediate: Promise<boolean> | undefined;
      await act(async () => {
        immediate = hook.result.current.steerQueuedMessage(pending.receipt.identity.input_id);
        await Promise.resolve();
      });
      const callsBeforeDrain = invocations;
      const outcomeBeforeDrain = hook.result.current.queuedInputs.at(0)?.steerOutcome;
      let immediateResult = false;
      await act(async () => {
        queuedFrontier = { queue_revision: 5, items: [] };
        first.resolve({ ...pending.receipt, phase: 'drained', drained: true, queue_revision: 5 });
        immediateResult = (await immediate) ?? false;
        if (original) expect(await original).toBe(true);
      });
      await waitFor(() => expect(hook.result.current.queuedInputs).toEqual([]));
      expect(callsBeforeDrain).toBe(1);
      expect(outcomeBeforeDrain).toBeUndefined();
      expect(immediateResult).toBe(true);
      expect(useToastStore.getState().toasts.some((toast) => toast.type === 'error')).toBe(false);
      expect(
        useChatStore.getState().messages.filter((message) => message.role === 'user')
      ).toHaveLength(1);
      expect(mocks.apiInvoke).not.toHaveBeenCalledWith(
        'remove_queued_chat_input',
        expect.anything()
      );
      hook.unmount();
    }
  );

  it('keeps a real rejection retryable under the original identity after shared observation ends', async () => {
    const conversationId = 'native-steer-real-rejection';
    useConversationStore.setState({ activeId: conversationId });
    const pending = inputProjection('native-retained-input', conversationId, 'original input');
    const rejected = deferred<ConversationInputReceipt>();
    const retried = deferred<ConversationInputReceipt>();
    let invocations = 0;
    queuedFrontier = { queue_revision: 1, items: [pending] };
    mocks.apiInvoke.mockImplementation(async (command: string) => {
      if (command === 'get_active_chat_turn')
        return { ...activeSnapshot, conversation_id: conversationId };
      if (command === 'replay_chat_events') return emptyReplay();
      if (command === 'list_queued_chat_inputs') return queuedFrontier;
      if (command === 'steer_chat_message') {
        invocations += 1;
        return invocations === 1 ? rejected.promise : retried.promise;
      }
      return { success: true };
    });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() =>
      expect(hook.result.current.queuedInputs.at(0)?.id).toBe('native-retained-input')
    );
    let first: Promise<boolean> | undefined;
    let joined: Promise<boolean> | undefined;
    act(() => {
      first = hook.result.current.steerQueuedMessage('native-retained-input');
      joined = hook.result.current.steerQueuedMessage('native-retained-input');
    });
    await act(async () => {
      rejected.reject(new Error('queued input frontier changed; refresh and retry'));
      expect(await first).toBe(false);
      expect(await joined).toBe(false);
    });
    expect(invocations).toBe(1);
    expect(hook.result.current.queuedInputs.at(0)?.steerOutcome).toBe('rejected');
    expect(useToastStore.getState().toasts.filter((toast) => toast.type === 'error')).toHaveLength(
      1
    );
    let retry: Promise<boolean> | undefined;
    act(() => {
      retry = hook.result.current.steerQueuedMessage('native-retained-input');
    });
    expect(invocations).toBe(2);
    expect(hook.result.current.queuedInputs.at(0)?.steerOutcome).toBeUndefined();
    await act(async () => {
      queuedFrontier = { queue_revision: 5, items: [] };
      retried.resolve({ ...pending.receipt, phase: 'drained', drained: true, queue_revision: 5 });
      expect(await retry).toBe(true);
    });
    for (const [, args] of mocks.apiInvoke.mock.calls.filter(
      ([command]) => command === 'steer_chat_message'
    ))
      expect(args.identity).toEqual(pending.receipt.identity);
    expect(mocks.apiInvoke).not.toHaveBeenCalledWith('queue_chat_input', expect.anything());
    expect(mocks.apiInvoke).not.toHaveBeenCalledWith('remove_queued_chat_input', expect.anything());
    expect(
      useChatStore.getState().messages.filter((message) => message.role === 'user')
    ).toHaveLength(1);
    hook.unmount();
  });

  it.each(
    (['revision', 'payload hash'] as const).flatMap((change) =>
      (['rejected', 'drained', 'retained'] as const).map((outcome) => [change, outcome] as const)
    )
  )('isolates a changed %s while the earlier source receipt is %s', async (change, outcome) => {
    const conversationId = 'native-steer-source-version';
    useConversationStore.setState({ activeId: conversationId });
    const pending = inputProjection('same-input-version', conversationId, 'original input');
    const changed: ConversationInputProjection = {
      ...pending,
      receipt: {
        ...pending.receipt,
        identity: {
          ...pending.receipt.identity,
          revision: change === 'revision' ? 2 : 1,
          payload_sha256:
            change === 'payload hash' ? 'new-payload-sha' : pending.receipt.identity.payload_sha256,
        },
      },
    };
    const oldReceipt = deferred<ConversationInputReceipt>();
    const newReceipt = deferred<ConversationInputReceipt>();
    let invocations = 0;
    queuedFrontier = { queue_revision: 1, items: [pending] };
    mocks.apiInvoke.mockImplementation(async (command: string) => {
      if (command === 'get_active_chat_turn')
        return { ...activeSnapshot, conversation_id: conversationId };
      if (command === 'replay_chat_events') return emptyReplay();
      if (command === 'list_queued_chat_inputs') return queuedFrontier;
      if (command === 'steer_chat_message') {
        invocations += 1;
        return invocations === 1 ? oldReceipt.promise : newReceipt.promise;
      }
      return { success: true };
    });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() =>
      expect(hook.result.current.queuedInputs.at(0)?.id).toBe('same-input-version')
    );
    let first: Promise<boolean> | undefined;
    act(() => {
      first = hook.result.current.steerQueuedMessage('same-input-version');
    });
    await act(async () => {
      queuedFrontier = { queue_revision: 2, items: [changed] };
      mocks.listeners.get('chat://event')?.({
        payload: inputLifecycleEnvelope(1, 'persisted', conversationId, 'same-input-version'),
      });
    });
    await waitFor(() =>
      expect(hook.result.current.queuedInputs.at(0)?.identity).toEqual(changed.receipt.identity)
    );
    let second: Promise<boolean> | undefined;
    act(() => {
      second = hook.result.current.steerQueuedMessage('same-input-version');
    });
    const callsBeforeSettlement = invocations;
    const visibleMessages = useChatStore.getState().messages;
    await act(async () => {
      if (outcome === 'rejected')
        oldReceipt.reject(new Error('original source version was superseded'));
      else
        oldReceipt.resolve({
          ...pending.receipt,
          phase: outcome === 'drained' ? 'drained' : 'deferred',
          drained: outcome === 'drained',
          queue_revision: 2,
        });
      expect(await first).toBe(outcome === 'drained');
    });
    // 此时新版本还在等待自己的回执；不在同一act里结算而掩盖旧结果覆盖窗口。
    expect(hook.result.current.queuedInputs.at(0)?.identity).toEqual(changed.receipt.identity);
    expect(hook.result.current.queuedInputs.at(0)?.steerOutcome).toBeUndefined();
    expect(useChatStore.getState().messages).toEqual(visibleMessages);
    expect(useToastStore.getState().toasts).toEqual([]);
    await act(async () => {
      queuedFrontier = { queue_revision: 5, items: [] };
      newReceipt.resolve({
        ...changed.receipt,
        phase: 'drained',
        drained: true,
        queue_revision: 5,
      });
      expect(await second).toBe(true);
    });
    expect(callsBeforeSettlement).toBe(2);
    const args = mocks.apiInvoke.mock.calls
      .filter(([command]) => command === 'steer_chat_message')
      .map(([, args]) => args);
    expect(args.at(0)?.identity).toEqual(pending.receipt.identity);
    expect(args.at(1)?.identity).toEqual(changed.receipt.identity);
    expect(args.at(1)?.expectedQueueRevision).toBe(2);
    hook.unmount();
  });

  it.each(['turn', 'workspace generation'] as const)(
    'keeps an old shared promise from projecting into a new %s with the same input identity',
    async (change) => {
      const conversationId = 'native-steer-owner-change';
      const workspace: Workspace = {
        id: 'global',
        name: 'Controlled local workspace',
        root: '/controlled-local',
        kind: { type: 'coding' },
        metadata: {
          tags: [],
          project_location: { kind: 'local' as const, path: '/controlled-local' },
        },
        product_data_generation: 'generation-a',
        created_at: '2026-10-25T00:00:00Z',
        last_active: '2026-10-25T00:00:00Z',
      };
      useWorkspaceStore.setState({ current: workspace });
      useConversationStore.setState({ activeId: conversationId });
      let snapshot = { ...activeSnapshot, conversation_id: conversationId };
      const pending = inputProjection('same-original-input', conversationId, 'current guidance');
      const oldReceipt = deferred<ConversationInputReceipt>();
      const newReceipt = deferred<ConversationInputReceipt>();
      let invocations = 0;
      queuedFrontier = { queue_revision: 1, items: [pending] };
      mocks.apiInvoke.mockImplementation(async (command: string) => {
        if (command === 'get_active_chat_turn') return snapshot;
        if (command === 'replay_chat_events') return emptyReplay();
        if (command === 'list_queued_chat_inputs') return queuedFrontier;
        if (command === 'steer_chat_message') {
          invocations += 1;
          return invocations === 1 ? oldReceipt.promise : newReceipt.promise;
        }
        return { success: true };
      });
      const hook = renderHook(() => useTauriChat());
      await waitFor(() =>
        expect(hook.result.current.queuedInputs.at(0)?.id).toBe('same-original-input')
      );
      let oldResult: Promise<boolean> | undefined;
      let oldJoined: Promise<boolean> | undefined;
      act(() => {
        oldResult = hook.result.current.steerQueuedMessage('same-original-input');
        oldJoined = hook.result.current.steerQueuedMessage('same-original-input');
      });
      expect(invocations).toBe(1);
      await act(async () => {
        if (change === 'turn') {
          snapshot = { ...snapshot, active_turn_id: 'continued-original-run-turn' };
          mocks.listeners.get('chat://event')?.({
            payload: turnStatusEnvelope(
              snapshot.active_turn_id,
              snapshot.root_turn_id,
              1,
              'running',
              conversationId
            ),
          });
        } else {
          useWorkspaceStore.setState({
            current: { ...workspace, product_data_generation: 'generation-b' },
          });
        }
      });
      await waitFor(() =>
        expect(hook.result.current.queuedInputs.at(0)?.id).toBe('same-original-input')
      );
      let currentResult: Promise<boolean> | undefined;
      act(() => {
        currentResult = hook.result.current.steerQueuedMessage('same-original-input');
      });
      const callsBeforeSettlement = invocations;
      const visibleMessages = useChatStore.getState().messages;
      await act(async () => {
        oldReceipt.resolve({
          ...pending.receipt,
          phase: 'drained',
          drained: true,
          queue_revision: 3,
        });
        expect(await oldResult).toBe(true);
        expect(await oldJoined).toBe(true);
      });
      expect(useChatStore.getState().messages).toEqual(visibleMessages);
      expect(useToastStore.getState().toasts).toEqual([]);
      await act(async () => {
        queuedFrontier = { queue_revision: 5, items: [] };
        newReceipt.resolve({
          ...pending.receipt,
          phase: 'drained',
          drained: true,
          queue_revision: 5,
        });
        expect(await currentResult).toBe(true);
      });
      expect(callsBeforeSettlement).toBe(2);
      expect(
        useChatStore.getState().messages.filter((message) => message.role === 'user')
      ).toHaveLength(1);
      hook.unmount();
    }
  );

  it('没有活跃turn时保留排队输入，不向Steer接口传null', async () => {
    const conversationId = 'conversation-without-active-turn';
    useConversationStore.setState({ activeId: conversationId });
    const pending = inputProjection('retained-input', conversationId, '尚未发送的输入');
    queuedFrontier = { queue_revision: 11, items: [pending] };
    mocks.apiInvoke.mockImplementation(async (command: string) => {
      if (command === 'get_active_chat_turn') return null;
      if (command === 'replay_chat_events') return emptyReplay();
      if (command === 'list_queued_chat_inputs') return queuedFrontier;
      if (command === 'send_chat_message') throw new Error('对话尚未获准启动');
      return { success: true };
    });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() => expect(hook.result.current.queuedInputs.at(0)?.id).toBe('retained-input'));
    await waitFor(() => expect(useChatStore.getState().isStreaming).toBe(false));
    await act(async () => {
      expect(await hook.result.current.steerQueuedMessage('retained-input')).toBe(false);
    });
    expect(mocks.apiInvoke).not.toHaveBeenCalledWith('steer_chat_message', expect.anything());
    expect(mocks.apiInvoke).not.toHaveBeenCalledWith('remove_queued_chat_input', expect.anything());
    expect(hook.result.current.queuedInputs.at(0)?.identity).toEqual(pending.receipt.identity);
    expect(useToastStore.getState().toasts.at(-1)?.message).toContain('当前没有正在执行的对话');
    hook.unmount();
  });

  it('steers an exact selected identity and refreshes instead of removing locally', async () => {
    const conversationId = 'conversation-steer-accepted';
    useConversationStore.setState({ activeId: conversationId });
    const pending = inputProjection('selected-input', conversationId, 'inject this once');
    queuedFrontier = { queue_revision: 11, items: [pending] };
    mocks.apiInvoke.mockImplementation(async (command: string) => {
      if (command === 'get_active_chat_turn') {
        return { ...activeSnapshot, conversation_id: conversationId };
      }
      if (command === 'replay_chat_events') return emptyReplay();
      if (command === 'list_queued_chat_inputs') return queuedFrontier;
      if (command === 'steer_chat_message') {
        queuedFrontier = { queue_revision: 13, items: [] };
        return { ...pending.receipt, phase: 'drained', drained: true, queue_revision: 13 };
      }
      return { success: true };
    });

    const hook = renderHook(() => useTauriChat());
    await waitFor(() => {
      expect(mocks.apiInvoke).toHaveBeenCalledWith('list_queued_chat_inputs', {
        workspaceId: 'global',
        conversationId,
      });
    });
    const queuedId = hook.result.current.queuedInputs.at(0)?.id;
    expect(queuedId).toBeTruthy();

    let accepted = false;
    await act(async () => {
      accepted = await hook.result.current.steerQueuedMessage(String(queuedId));
    });

    expect(accepted).toBe(true);
    await waitFor(() => expect(hook.result.current.queuedInputs).toEqual([]));
    expect(mocks.apiInvoke).toHaveBeenCalledWith('steer_chat_message', {
      workspaceId: 'global',
      conversationId,
      expectedActiveTurnId: activeSnapshot.active_turn_id,
      identity: pending.receipt.identity,
      expectedQueueRevision: 11,
    });
    expect(
      mocks.apiInvoke.mock.calls.filter(([command]) => command === 'remove_queued_chat_input')
    ).toHaveLength(0);
    expect(useChatStore.getState().runStatus).toBe('running');
    hook.unmount();
  });

  it.each(
    (
      [
        'conversation',
        'workspace',
        'workspace generation',
        'conversation reopen',
        'hook remount',
      ] as const
    ).flatMap((change) =>
      (['Steer IPC', 'Frontier IPC'] as const).map((boundary) => [change, boundary] as const)
    )
  )('drops late Steer success after %s while awaiting %s', async (change, boundary) => {
    const workspace: Workspace = {
      id: 'steer-workspace-a',
      name: 'Steer workspace',
      root: '/steer-workspace',
      kind: { type: 'coding' },
      metadata: {
        tags: [],
        project_location: { kind: 'local' as const, path: '/steer-workspace' },
      },
      product_data_generation: 'generation-a',
      created_at: '2026-10-25T00:00:00Z',
      last_active: '2026-10-25T00:00:00Z',
    };
    let visibleSnapshot = {
      ...activeSnapshot,
      workspace_id: workspace.id,
      conversation_id: 'steer-conversation-a',
      root_turn_id: 'steer-root-a',
      active_turn_id: 'steer-turn-a',
    };
    const pending = inputProjection(
      'late-steer-a',
      visibleSnapshot.conversation_id,
      'original input'
    );
    pending.receipt.identity.address.workspace_id = workspace.id;
    const current = inputProjection(
      'current-steer-b',
      visibleSnapshot.conversation_id,
      'current input'
    );
    current.receipt.identity.address.workspace_id = workspace.id;
    let visibleFrontier: ConversationInputFrontier = { queue_revision: 11, items: [pending] };
    let resolveSteer: ((receipt: ConversationInputReceipt) => void) | undefined;
    let resolveFrontier: ((frontier: ConversationInputFrontier) => void) | undefined;
    let waitForFrontier = false;
    useWorkspaceStore.setState({ current: workspace });
    useConversationStore.setState({ activeId: visibleSnapshot.conversation_id });
    mocks.apiInvoke.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
      if (command === 'get_active_chat_turn') return visibleSnapshot;
      if (command === 'replay_chat_events') return emptyReplay();
      if (command === 'list_queued_chat_inputs') {
        if (waitForFrontier) {
          waitForFrontier = false;
          return new Promise<ConversationInputFrontier>((resolve) => {
            resolveFrontier = resolve;
          });
        }
        return visibleFrontier;
      }
      if (command === 'steer_chat_message') {
        if (
          (args?.identity as ConversationInputReceipt['identity']).input_id ===
          pending.receipt.identity.input_id
        ) {
          if (boundary === 'Steer IPC') {
            return new Promise<ConversationInputReceipt>((resolve) => {
              resolveSteer = resolve;
            });
          }
          waitForFrontier = true;
          return { ...pending.receipt, phase: 'drained', drained: true, queue_revision: 12 };
        }
        visibleFrontier = { queue_revision: 22, items: [] };
        return { ...current.receipt, phase: 'drained', drained: true, queue_revision: 22 };
      }
      return { success: true };
    });
    let hook = renderHook(() => useTauriChat());
    await waitFor(() => expect(hook.result.current.queuedInputs.at(0)?.id).toBe('late-steer-a'));
    let result: Promise<boolean> | undefined;
    act(() => {
      result = hook.result.current.steerQueuedMessage('late-steer-a');
    });
    await waitFor(() =>
      expect(boundary === 'Steer IPC' ? resolveSteer : resolveFrontier).toBeDefined()
    );

    visibleSnapshot = {
      ...visibleSnapshot,
      root_turn_id: 'steer-root-b',
      active_turn_id: 'steer-turn-b',
    };
    if (change === 'conversation') {
      visibleSnapshot = { ...visibleSnapshot, conversation_id: 'steer-conversation-b' };
      current.receipt.identity.address.conversation_id = visibleSnapshot.conversation_id;
    }
    if (change === 'workspace') {
      visibleSnapshot = { ...visibleSnapshot, workspace_id: 'steer-workspace-b' };
      current.receipt.identity.address.workspace_id = visibleSnapshot.workspace_id;
    }
    visibleFrontier = { queue_revision: 21, items: [current] };
    await act(async () => {
      useChatStore.getState().clearMessages();
      useChatStore.getState().startAssistantMessage('steer-root-b');
      useChatStore.getState().appendToken('steer-root-b', 'current reply');
      if (change === 'workspace' || change === 'workspace generation') {
        useWorkspaceStore.setState({
          current: {
            ...workspace,
            id: visibleSnapshot.workspace_id,
            product_data_generation: 'generation-b',
          },
        });
      }
      if (change === 'conversation')
        useConversationStore.setState({ activeId: visibleSnapshot.conversation_id });
      if (change === 'conversation reopen')
        useConversationStore.setState({ newConversationEpoch: 1 });
      if (change === 'hook remount') {
        hook.unmount();
        hook = renderHook(() => useTauriChat());
      }
    });
    const visibleMessages = useChatStore.getState().messages;
    await act(async () => {
      resolveSteer?.({ ...pending.receipt, phase: 'drained', drained: true, queue_revision: 12 });
      resolveFrontier?.({ queue_revision: 12, items: [] });
      expect(await result).toBe(true);
    });

    expect(useChatStore.getState().messages).toEqual(visibleMessages);
    expect(useToastStore.getState().toasts).toEqual([]);
    expect(
      mocks.apiInvoke.mock.calls.filter(([command]) => command === 'steer_chat_message')
    ).toHaveLength(1);
    expect(
      mocks.apiInvoke.mock.calls.filter(([command]) =>
        ['queue_chat_input', 'send_chat_message', 'remove_queued_chat_input'].includes(command)
      )
    ).toHaveLength(0);
    await waitFor(() => expect(hook.result.current.queuedInputs.at(0)?.id).toBe('current-steer-b'));
    await act(async () => {
      expect(await hook.result.current.steerQueuedMessage('current-steer-b')).toBe(true);
    });
    expect(
      useChatStore.getState().messages.find((message) => message.id === 'steer-root-b')
    ).toMatchObject({ content: 'current reply', isStreaming: false });
    expect(
      useChatStore
        .getState()
        .messages.filter((message) => message.role === 'user')
        .map((message) => message.content)
    ).toEqual(['current input']);
    hook.unmount();
  });

  it('does not show a late Steer rejection in another conversation', async () => {
    const conversationId = 'late-rejected-steer-a';
    useConversationStore.setState({ activeId: conversationId });
    const pending = inputProjection('late-rejection', conversationId, 'original input');
    let rejectSteer: ((reason: Error) => void) | undefined;
    mocks.apiInvoke.mockImplementation(async (command: string) => {
      if (command === 'get_active_chat_turn')
        return { ...activeSnapshot, conversation_id: useConversationStore.getState().activeId };
      if (command === 'replay_chat_events') return emptyReplay();
      if (command === 'list_queued_chat_inputs') return { queue_revision: 1, items: [pending] };
      if (command === 'steer_chat_message')
        return new Promise<ConversationInputReceipt>((_resolve, reject) => {
          rejectSteer = reject;
        });
      return { success: true };
    });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() => expect(hook.result.current.queuedInputs.at(0)?.id).toBe('late-rejection'));
    let result: Promise<boolean> | undefined;
    act(() => {
      result = hook.result.current.steerQueuedMessage('late-rejection');
    });
    await waitFor(() => expect(rejectSteer).toBeDefined());
    act(() => {
      useConversationStore.setState({ activeId: 'late-rejected-steer-b' });
    });
    await act(async () => {
      rejectSteer?.(new Error('old turn settled'));
      expect(await result).toBe(false);
    });
    expect(useToastStore.getState().toasts).toEqual([]);
    hook.unmount();
  });

  it('shows a retained outcome when the safe point keeps Steer queued', async () => {
    const conversationId = 'retained-steer';
    const pending = inputProjection('retained-input', conversationId, 'keep queued');
    useConversationStore.setState({ activeId: conversationId });
    mocks.apiInvoke.mockImplementation(async (command: string) => {
      if (command === 'get_active_chat_turn') return null;
      if (command === 'replay_chat_events') return emptyReplay();
      if (command === 'list_queued_chat_inputs') return { queue_revision: 1, items: [pending] };
      if (command === 'steer_chat_message') {
        return { ...pending.receipt, phase: 'persisted', drained: false, queue_revision: 2 };
      }
      return { success: true };
    });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() => expect(hook.result.current.queuedInputs.at(0)?.id).toBe('retained-input'));
    await act(async () => {
      expect(await hook.result.current.steerQueuedMessage('retained-input')).toBe(false);
    });
    await waitFor(() =>
      expect(hook.result.current.queuedInputs.at(0)?.steerOutcome).toBe('retained')
    );
    hook.unmount();
  });

  it('does not dispatch the next conversation input from a TaskRun terminal event', async () => {
    const conversationId = 'conversation-taskrun-terminal';
    useConversationStore.setState({ activeId: conversationId });
    queuedFrontier = {
      queue_revision: 4,
      items: [inputProjection('wait-for-turn-terminal', conversationId, 'next input')],
    };
    mocks.apiInvoke.mockImplementation(async (command: string) => {
      if (command === 'get_active_chat_turn') {
        return { ...activeSnapshot, conversation_id: conversationId };
      }
      if (command === 'replay_chat_events') return emptyReplay();
      if (command === 'list_queued_chat_inputs') return queuedFrontier;
      if (command === 'send_chat_message') {
        throw new Error('TaskRun terminal must not dispatch a conversation input');
      }
      return { success: true };
    });

    const hook = renderHook(() => useTauriChat());
    await waitFor(() => expect(mocks.listeners.has('execution://event')).toBe(true));
    mocks.apiInvoke.mockClear();

    act(() => {
      mocks.listeners.get('execution://event')?.({
        payload: {
          kind: 'run',
          event: 'run_completed',
          workspace_id: 'global',
          conversation_id: conversationId,
          run_id: 'task-run-finished-first',
        },
      });
    });
    await act(async () => Promise.resolve());

    expect(mocks.apiInvoke.mock.calls.some(([command]) => command === 'send_chat_message')).toBe(
      false
    );
    expect(hook.result.current.queuedInputs.map((item) => item.id)).toEqual([
      'wait-for-turn-terminal',
    ]);
    hook.unmount();
  });

  it('loads the task UI when an eager conversation run commits a plan', async () => {
    const conversationId = 'conversation-plan-committed';
    useConversationStore.setState({ activeId: conversationId });
    mocks.apiInvoke.mockImplementation(async (command: string) => {
      if (command === 'get_active_chat_turn') return null;
      if (command === 'replay_chat_events') return emptyReplay();
      if (command === 'list_queued_chat_inputs') return queuedFrontier;
      return { success: true };
    });
    const loadByConversation = vi
      .spyOn(useTaskRuntimeStore.getState(), 'loadByConversation')
      .mockResolvedValue();

    const hook = renderHook(() => useTauriChat());
    await waitFor(() => expect(mocks.listeners.has('chat://event')).toBe(true));

    act(() => {
      mocks.listeners.get('chat://event')?.({
        payload: executionEnvelope('plan-root', 1, conversationId, {
          scope: 'run',
          event: 'run_started',
          workspace_id: 'global',
          conversation_id: conversationId,
          run_id: 'taskrun:conversation-plan-committed',

          execution_id: null,
          agent: null,
          payload: {},
          framework_event: null,
        }),
      });
    });

    await waitFor(() => {
      expect(loadByConversation).toHaveBeenCalledWith('global', conversationId);
    });
    loadByConversation.mockRestore();
    hook.unmount();
  });

  it('delivers lifecycle and turn events continuously through the live sequencer', async () => {
    const conversationId = 'conversation-sequenced-input';
    const snapshot = {
      ...activeSnapshot,
      conversation_id: conversationId,
      root_turn_id: 'sequenced-root',
      active_turn_id: 'sequenced-turn',
    };
    useConversationStore.setState({ activeId: conversationId });
    mocks.apiInvoke.mockImplementation(async (command: string) => {
      if (command === 'get_active_chat_turn') return snapshot;
      if (command === 'replay_chat_events') return emptyReplay();
      if (command === 'list_queued_chat_inputs') return { queue_revision: 5, items: [] };
      return { success: true };
    });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() => expect(mocks.listeners.has('chat://event')).toBe(true));

    act(() => {
      const listener = mocks.listeners.get('chat://event');
      listener?.({
        payload: inputLifecycleEnvelope(1, 'persisted', conversationId, 'input-one'),
      });
      listener?.({
        payload: inputLifecycleEnvelope(2, 'attempt_started', conversationId, 'input-one'),
      });
      listener?.({
        payload: turnStatusEnvelope(
          snapshot.active_turn_id,
          snapshot.root_turn_id,
          3,
          'running',
          conversationId
        ),
      });
      listener?.({
        payload: agentEnvelope(
          snapshot.active_turn_id,
          4,
          nativeCommentary('ordered token', 4),
          conversationId,
          snapshot.root_turn_id
        ),
      });
      listener?.({
        payload: turnStatusEnvelope(
          snapshot.active_turn_id,
          snapshot.root_turn_id,
          5,
          'completed',
          conversationId
        ),
      });
    });

    await waitFor(() => expect(useChatStore.getState().runStatus).toBe('completed'));
    expect(
      useChatStore
        .getState()
        .messages.find((message) => message.id === snapshot.root_turn_id)
        ?.assistantBlocks?.map((block) => block.content)
        .join('')
    ).toContain('ordered token');
    hook.unmount();
  });

  it('原生 schema5 保存检查点不阻塞 completed，下一条输入正常启动新回合', async () => {
    const conversationId = 'native-schema5-conversation';
    const snapshot = {
      ...activeSnapshot,
      conversation_id: conversationId,
      root_turn_id: 'native-schema5-root',
      active_turn_id: 'native-schema5-turn',
    };
    useConversationStore.setState({ activeId: conversationId });
    let completed = false;
    mocks.apiInvoke.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
      if (command === 'get_active_chat_turn') return completed ? null : snapshot;
      if (command === 'replay_chat_events') return emptyReplay();
      if (command === 'list_queued_chat_inputs') return { queue_revision: 0, items: [] };
      if (command === 'send_chat_message') {
        const request = args?.request as { messageKey: string };
        return {
          kind: 'started',
          root_turn_id: request.messageKey,
          active_turn_id: request.messageKey,
        };
      }
      return { success: true };
    });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() =>
      expect(mocks.apiInvoke).toHaveBeenCalledWith('list_queued_chat_inputs', {
        workspaceId: 'global',
        conversationId,
      })
    );
    act(() => {
      const listener = mocks.listeners.get('chat://event');
      const agent = (sequence: number, event: AgentEvent) =>
        agentEnvelope(
          snapshot.active_turn_id,
          sequence,
          event,
          conversationId,
          snapshot.root_turn_id
        );
      listener?.({
        payload: turnStatusEnvelope(
          snapshot.active_turn_id,
          snapshot.root_turn_id,
          1,
          'running',
          conversationId
        ),
      });
      listener?.({
        payload: agent(2, {
          type: 'transcript_projection_settlement',
          data: {
            status: 'settled',
            operation_id: 'transcript-projection-v1:original',
            conversation_id: conversationId,
            generation_id: conversationId,
            attempt: 1,
            error_class: null,
            detail: null,
          },
        }),
      });
      listener?.({ payload: agent(3, nativeCommentary('本机原回复', 3)) });
      listener?.({ payload: agent(4, { type: 'final_answer', data: '本机原回复' }) });
      completed = true;
      listener?.({
        payload: turnStatusEnvelope(
          snapshot.active_turn_id,
          snapshot.root_turn_id,
          5,
          'completed',
          conversationId
        ),
      });
    });
    await waitFor(() => expect(useChatStore.getState().isStreaming).toBe(false));
    expect(useChatStore.getState().runStatus).toBe('completed');
    expect(useChatStore.getState().messages.at(-1)?.content).toBe('本机原回复');

    mocks.apiInvoke.mockClear();
    await act(async () => {
      expect(await hook.result.current.sendMessage('NATIVE_HITL')).toBe(true);
    });
    expect(mocks.apiInvoke).toHaveBeenCalledWith(
      'send_chat_message',
      expect.objectContaining({
        request: expect.objectContaining({ conversationId, message: 'NATIVE_HITL' }),
      })
    );
    expect(mocks.apiInvoke).not.toHaveBeenCalledWith('queue_chat_input', expect.anything());
    hook.unmount();
  });

  it('replays immediately when a live chat envelope exposes an outer sequence gap', async () => {
    const conversationId = 'conversation-live-gap';
    const snapshot = {
      ...activeSnapshot,
      conversation_id: conversationId,
      root_turn_id: 'gap-root',
      active_turn_id: 'gap-turn',
    };
    useConversationStore.setState({ activeId: conversationId });
    let replayCalls = 0;
    const first = agentEnvelope(
      snapshot.active_turn_id,
      1,
      nativeCommentary('first ', 1),
      conversationId,
      snapshot.root_turn_id
    );
    const second = agentEnvelope(
      snapshot.active_turn_id,
      2,
      nativeCommentary('second', 2),
      conversationId,
      snapshot.root_turn_id
    );
    mocks.apiInvoke.mockImplementation(async (command: string) => {
      if (command === 'get_active_chat_turn') return snapshot;
      if (command === 'list_queued_chat_inputs') return { queue_revision: 0, items: [] };
      if (command === 'replay_chat_events') {
        replayCalls += 1;
        return replayCalls === 1
          ? emptyReplay()
          : {
              events: [first, second],
              retained_earliest_cursor: 1,
              returned_earliest_cursor: 1,
              latest_cursor: 2,
              truncated: false,
            };
      }
      return { success: true };
    });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() => expect(mocks.listeners.has('chat://event')).toBe(true));

    act(() => {
      mocks.listeners.get('chat://event')?.({ payload: second });
    });

    await waitFor(() => {
      expect(
        useChatStore
          .getState()
          .messages.find((message) => message.id === snapshot.root_turn_id)
          ?.assistantBlocks?.map((block) => block.content)
          .join('')
      ).toContain('first second');
    });
    expect(mocks.apiInvoke).toHaveBeenCalledWith('replay_chat_events', {
      workspaceId: 'global',
      conversationId,
      messageKey: snapshot.root_turn_id,
      afterCursor: 0,
    });
    hook.unmount();
  });

  it('keeps a newer Frontier when list responses arrive in reverse order', async () => {
    const conversationId = 'conversation-frontier-race';
    useConversationStore.setState({ activeId: conversationId });
    const pending: Array<(frontier: ConversationInputFrontier) => void> = [];
    let deferLists = false;
    mocks.apiInvoke.mockImplementation(async (command: string) => {
      if (command === 'get_active_chat_turn') {
        return { ...activeSnapshot, conversation_id: conversationId };
      }
      if (command === 'replay_chat_events') return emptyReplay();
      if (command === 'list_queued_chat_inputs') {
        if (!deferLists) return { queue_revision: 9, items: [] };
        return new Promise<ConversationInputFrontier>((resolve) => pending.push(resolve));
      }
      return { success: true };
    });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() => expect(mocks.listeners.has('chat://event')).toBe(true));
    deferLists = true;

    act(() => {
      const listener = mocks.listeners.get('chat://event');
      listener?.({
        payload: inputLifecycleEnvelope(1, 'persisted', conversationId, 'input-race'),
      });
      listener?.({
        payload: inputLifecycleEnvelope(2, 'attempt_started', conversationId, 'input-race'),
      });
    });
    await waitFor(() => expect(pending).toHaveLength(2));
    const newer = inputProjection('revision-11', conversationId, 'newer');
    const older = inputProjection('revision-10', conversationId, 'older');
    await act(async () => {
      pending[1]?.({ queue_revision: 11, items: [newer] });
      await Promise.resolve();
      pending[0]?.({ queue_revision: 10, items: [older] });
      await Promise.resolve();
    });

    expect(hook.result.current.queuedInputs.map((item) => item.id)).toEqual(['revision-11']);
    hook.unmount();
  });

  it('drops a late Frontier response after the conversation generation changes', async () => {
    const oldConversation = 'conversation-generation-old';
    const newConversation = 'conversation-generation-new';
    useConversationStore.setState({ activeId: oldConversation });
    let resolveOld: ((frontier: ConversationInputFrontier) => void) | null = null;
    let deferOld = false;
    const newProjection = inputProjection('generation-new', newConversation, 'new generation');
    mocks.apiInvoke.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
      if (command === 'get_active_chat_turn') return null;
      if (command === 'replay_chat_events') return emptyReplay();
      if (command === 'list_queued_chat_inputs') {
        if (args?.conversationId === oldConversation && deferOld) {
          return new Promise<ConversationInputFrontier>((resolve) => {
            resolveOld = resolve;
          });
        }
        if (args?.conversationId === newConversation) {
          return { queue_revision: 2, items: [newProjection] };
        }
        return { queue_revision: 1, items: [] };
      }
      return { success: true };
    });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() => expect(mocks.listeners.has('chat://event')).toBe(true));
    deferOld = true;
    act(() => {
      mocks.listeners.get('chat://event')?.({
        payload: inputLifecycleEnvelope(1, 'persisted', oldConversation, 'old-input'),
      });
    });
    await waitFor(() => expect(resolveOld).not.toBeNull());

    act(() => {
      useConversationStore.setState({ activeId: newConversation });
    });
    await waitFor(() =>
      expect(hook.result.current.queuedInputs.map((item) => item.id)).toEqual(['generation-new'])
    );
    await act(async () => {
      resolveOld?.({
        queue_revision: 99,
        items: [inputProjection('generation-old', oldConversation, 'late old generation')],
      });
      await Promise.resolve();
    });

    expect(hook.result.current.queuedInputs.map((item) => item.id)).toEqual(['generation-new']);
    hook.unmount();
  });

  it('keeps a continuation turn separate from its root assistant message', async () => {
    const conversationId = 'conversation-continuation';
    const rootTurnId = 'root-message';
    const activeTurnId = 'continuation-turn';
    const snapshot = {
      workspace_id: 'global',
      surface: 'gui',
      conversation_id: conversationId,
      root_turn_id: rootTurnId,
      active_turn_id: activeTurnId,
      cancellation_requested: false,
    };
    useConversationStore.setState({ activeId: conversationId });
    useChatStore.getState().startAssistantMessage(rootTurnId);
    const replay: ChatEventReplay = {
      events: [
        agentEnvelope(
          activeTurnId,
          1,
          nativeCommentary('continued', 1),
          conversationId,
          rootTurnId
        ),
      ],
      retained_earliest_cursor: 1,
      returned_earliest_cursor: 1,
      latest_cursor: 1,
      truncated: false,
    };
    mocks.apiInvoke.mockImplementation(async (command: string) => {
      if (command === 'get_active_chat_turn') return snapshot;
      if (command === 'replay_chat_events') return replay;
      return { success: true, turn_id: rootTurnId, status: 'cancelled' };
    });

    const hook = renderHook(() => useTauriChat());
    await waitFor(() => {
      expect(
        useChatStore
          .getState()
          .messages.find((message) => message.id === rootTurnId)
          ?.assistantBlocks?.map((block) => block.content)
          .join('')
      ).toBe('continued');
    });
    await act(async () => {
      await hook.result.current.cancel();
    });
    expect(mocks.apiInvoke).toHaveBeenCalledWith('cancel_chat', {
      workspaceId: 'global',
      conversationId,
      expectedRootTurnId: rootTurnId,
      expectedActiveTurnId: activeTurnId,
    });
    hook.unmount();
  });

  it('replays a finished turn when the backend no longer has an active snapshot', async () => {
    const conversationId = 'conversation-rebind';
    const rootTurnId = 'turn-finished-while-unmounted';
    useConversationStore.setState({ activeId: conversationId });
    useChatStore.getState().startAssistantMessage(rootTurnId);
    const replay: ChatEventReplay = {
      events: [
        agentEnvelope(rootTurnId, 1, nativeCommentary('partial', 1), conversationId, rootTurnId),
        agentEnvelope(
          rootTurnId,
          2,
          { type: 'final_answer', data: 'replayed final' },
          conversationId,
          rootTurnId
        ),
        turnStatusEnvelope(rootTurnId, rootTurnId, 3, 'completed', conversationId),
      ],
      retained_earliest_cursor: 1,
      returned_earliest_cursor: 1,
      latest_cursor: 3,
      truncated: false,
    };
    mocks.apiInvoke.mockImplementation(async (command: string) => {
      if (command === 'get_active_chat_turn') return null;
      if (command === 'replay_chat_events') return replay;
      return null;
    });

    const hook = renderHook(() => useTauriChat());
    await waitFor(() => {
      const assistant = useChatStore
        .getState()
        .messages.find((message) => message.id === rootTurnId);
      expect(assistant?.content).toBe('replayed final');
      expect(assistant?.isStreaming).toBe(false);
      expect(useChatStore.getState().runStatus).toBe('completed');
    });
    hook.unmount();
  });

  it('rehydrates Subagent projection from zero after its store was cleared', async () => {
    const conversationId = 'conversation-subagent-rehydrate';
    const rootTurnId = 'subagent-root';
    const snapshot = {
      ...activeSnapshot,
      conversation_id: conversationId,
      root_turn_id: rootTurnId,
      active_turn_id: rootTurnId,
    };
    const event = executionEnvelope(rootTurnId, 1, conversationId, {
      workspace_id: 'global',
      conversation_id: conversationId,
      run_id: '',
      scope: 'subagent',

      execution_id: 'execution-rehydrate',
      event: 'started',
      agent: 'explorer',
      payload: { task: 'rehydrate' },
      framework_event: null,
    });
    const replay: ChatEventReplay = {
      events: [event],
      retained_earliest_cursor: 1,
      returned_earliest_cursor: 1,
      latest_cursor: 1,
      truncated: false,
    };
    useConversationStore.setState({ activeId: conversationId });
    mocks.apiInvoke.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
      if (command === 'get_active_chat_turn') return snapshot;
      if (command === 'list_queued_chat_inputs') return { queue_revision: 0, items: [] };
      if (command === 'replay_chat_events') {
        return args?.afterCursor === 0 ? replay : emptyReplay();
      }
      return { success: true };
    });

    const first = renderHook(() => useTauriChat());
    await waitFor(() =>
      expect(
        useSubagentRunStore.getState().runs[subagentRunStoreKey('', 'execution-rehydrate')]
      ).toBeDefined()
    );
    first.unmount();
    useSubagentRunStore.getState().clear();

    const second = renderHook(() => useTauriChat());
    await waitFor(() =>
      expect(
        useSubagentRunStore.getState().runs[subagentRunStoreKey('', 'execution-rehydrate')]
      ).toBeDefined()
    );
    expect(mocks.apiInvoke).toHaveBeenCalledWith('replay_chat_events', {
      workspaceId: 'global',
      conversationId,
      messageKey: rootTurnId,
      afterCursor: 0,
    });
    second.unmount();
  });

  it('非零游标重开先收新尾部，随后原前缀恢复确认与告警且不重复', async () => {
    const conversationId = 'conversation-save-rehydrate';
    const rootTurnId = 'original-save-root';
    const saving = (
      sequence: number,
      status: 'settled' | 'blocked',
      operation: string,
      detail: string | null
    ) =>
      agentEnvelope(
        rootTurnId,
        sequence,
        {
          type: 'transcript_projection_settlement',
          data: {
            status,
            operation_id: operation,
            conversation_id: conversationId,
            generation_id: 'original-generation',
            attempt: 1,
            error_class: status === 'settled' ? null : 'outcome_unknown',
            detail,
          },
        },
        conversationId,
        rootTurnId
      );
    const confirmed = saving(1, 'settled', 'confirmed-original', null);
    const original = saving(2, 'blocked', 'original-unconfirmed-operation', '原保存仍未确认');
    const tail = saving(3, 'blocked', 'new-tail-operation', '新尾部保存未确认');
    let reloading = false;
    useConversationStore.setState({ activeId: conversationId });
    mocks.apiInvoke.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
      if (command === 'get_active_chat_turn') return null;
      if (command === 'list_queued_chat_inputs') return { queue_revision: 0, items: [] };
      if (command === 'replay_chat_events') {
        const all = reloading ? [confirmed, original, tail] : [confirmed, original];
        const cursor = typeof args?.afterCursor === 'number' ? args.afterCursor : 0;
        const events = all.filter((event) => event.sequence > cursor);
        return {
          ...emptyReplay(),
          events,
          retained_earliest_cursor: 1,
          returned_earliest_cursor: events.at(0)?.sequence ?? null,
          latest_cursor: reloading ? 3 : 2,
        };
      }
      return { success: true };
    });
    const first = renderHook(() => useTauriChat());
    await waitFor(() =>
      expect(
        useChatStore.getState().messages.some((note) => note.content.includes('原保存仍未确认'))
      ).toBe(true)
    );
    first.unmount();
    useChatStore.getState().replaceMessages([]);
    reloading = true;
    const second = renderHook(() => useTauriChat());
    await waitFor(() => {
      const notes = useChatStore.getState().messages;
      expect(notes.filter((note) => note.content.includes('原保存仍未确认'))).toHaveLength(1);
      const latest = notes.filter((note) => note.content.includes('新尾部保存未确认'));
      expect(latest).toHaveLength(1);
      expect(latest.at(0)?.content).toContain('2026-08-18T00:00:00.000Z');
      expect(latest.at(0)?.content).not.toContain('暂无可核验');
    });
    expect(mocks.apiInvoke).toHaveBeenCalledWith('replay_chat_events', {
      workspaceId: 'global',
      conversationId,
      messageKey: undefined,
      afterCursor: 2,
    });
    act(() => {
      mocks.listeners.get('chat://event')?.({ payload: tail });
    });
    expect(
      useChatStore.getState().messages.filter((note) => note.content.includes('新尾部保存未确认'))
    ).toHaveLength(1);
    expect(useChatStore.getState().runStatus).toBe('idle');
    expect(useChatStore.getState().isStreaming).toBe(false);
    expect(mocks.apiInvoke).not.toHaveBeenCalledWith('send_chat', expect.anything());
    second.unmount();
  });

  it('跨轮live保存告警不丢失，也不把取消与正文重新绑定到旧轮', async () => {
    const conversationId = 'conversation-save-live';
    const original = 'original-turn-save';
    const current = 'current-turn-save';
    const snapshot = {
      ...activeSnapshot,
      conversation_id: conversationId,
      root_turn_id: original,
      active_turn_id: original,
    };
    useConversationStore.setState({ activeId: conversationId });
    mocks.apiInvoke.mockImplementation(async (command: string) => {
      if (command === 'get_active_chat_turn') return snapshot;
      if (command === 'list_queued_chat_inputs') return { queue_revision: 0, items: [] };
      if (command === 'replay_chat_events') return emptyReplay();
      return { success: true };
    });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() =>
      expect(useChatStore.getState().messages.some((message) => message.id === original)).toBe(true)
    );
    const emit = (event: ChatEventEnvelope) =>
      mocks.listeners.get('chat://event')?.({ payload: event });
    act(() => {
      emit(turnStatusEnvelope(original, original, 1, 'running', conversationId));
      emit(turnStatusEnvelope(original, original, 2, 'failed', conversationId));
      useChatStore.getState().startAssistantMessage(current);
      emit(turnStatusEnvelope(current, current, 3, 'running', conversationId));
      emit(
        agentEnvelope(
          original,
          4,
          {
            type: 'transcript_projection_settlement',
            data: {
              status: 'blocked',
              operation_id: 'old-save-operation',
              conversation_id: conversationId,
              generation_id: 'original-generation',
              attempt: 1,
              error_class: 'outcome_unknown',
              detail: '旧轮保存未确认',
            },
          },
          conversationId,
          original
        )
      );
      emit(agentEnvelope(current, 5, nativeCommentary('当前轮正文', 1), conversationId, current));
      emit(
        agentEnvelope(
          original,
          6,
          nativeCommentary('不能复活旧轮正文', 2),
          conversationId,
          original
        )
      );
    });
    expect(
      useChatStore.getState().messages.filter((note) => note.content.includes('旧轮保存未确认'))
    ).toHaveLength(1);
    expect(useChatStore.getState().runStatus).toBe('running');
    expect(
      useChatStore
        .getState()
        .messages.find((message) => message.id === current)
        ?.assistantBlocks?.map((block) => block.content)
        .join('')
    ).toBe('当前轮正文');
    expect(
      useChatStore
        .getState()
        .messages.some((message) =>
          message.assistantBlocks?.some((block) => block.content.includes('不能复活旧轮正文'))
        )
    ).toBe(false);
    await act(async () => {
      await hook.result.current.cancel();
    });
    expect(mocks.apiInvoke).toHaveBeenCalledWith('cancel_chat', {
      workspaceId: 'global',
      conversationId,
      expectedRootTurnId: current,
      expectedActiveTurnId: current,
    });
    hook.unmount();
  });

  it('does not cancel or fail a replay with no active snapshot and no terminal fact', async () => {
    const conversationId = 'conversation-inactive-partial-replay';
    const rootTurnId = 'inactive-partial-turn';
    useConversationStore.setState({ activeId: conversationId });
    useChatStore.getState().startAssistantMessage(rootTurnId);
    const replay: ChatEventReplay = {
      events: [
        agentEnvelope(
          rootTurnId,
          1,
          nativeCommentary('durable partial output', 1),
          conversationId,
          rootTurnId
        ),
      ],
      retained_earliest_cursor: 1,
      returned_earliest_cursor: 1,
      latest_cursor: 1,
      truncated: false,
    };
    mocks.apiInvoke.mockImplementation(async (command: string) => {
      if (command === 'get_active_chat_turn') return null;
      if (command === 'replay_chat_events') return replay;
      return null;
    });

    const hook = renderHook(() => useTauriChat());
    await waitFor(() => expect(useChatStore.getState().runStatus).toBe('idle'));
    expect(useChatStore.getState().isStreaming).toBe(false);
    expect(
      useChatStore
        .getState()
        .messages.at(-1)
        ?.assistantBlocks?.map((block) => block.content)
        .join('')
    ).toBe('durable partial output');
    expect(mocks.apiInvoke).not.toHaveBeenCalledWith('cancel_chat', expect.anything());
    hook.unmount();
  });

  it('keeps exact control refs until turn_status follows a final answer', async () => {
    const conversationId = 'conversation-final-before-status';
    const snapshot = { ...activeSnapshot, conversation_id: conversationId };
    useConversationStore.setState({ activeId: conversationId });
    mocks.apiInvoke.mockImplementation(async (command: string) => {
      if (command === 'get_active_chat_turn') return snapshot;
      if (command === 'replay_chat_events') return emptyReplay();
      if (command === 'cancel_chat') {
        return { success: true, turn_id: snapshot.root_turn_id, status: 'cancelled' };
      }
      return null;
    });

    const hook = renderHook(() => useTauriChat());
    await waitFor(() => expect(mocks.listeners.has('chat://event')).toBe(true));
    act(() => {
      mocks.listeners.get('chat://event')?.({
        payload: agentEnvelope(
          snapshot.active_turn_id,
          1,
          { type: 'final_answer', data: 'answer before settlement' },
          conversationId,
          snapshot.root_turn_id
        ),
      });
    });
    expect(useChatStore.getState().runStatus).toBe('running');
    expect(useChatStore.getState().isStreaming).toBe(true);

    await act(async () => {
      await hook.result.current.cancel();
    });
    expect(mocks.apiInvoke).toHaveBeenCalledWith('cancel_chat', {
      workspaceId: 'global',
      conversationId,
      expectedRootTurnId: snapshot.root_turn_id,
      expectedActiveTurnId: snapshot.active_turn_id,
    });
    hook.unmount();
  });

  it('ignores a late remount replay after a newer turn starts in the same conversation', async () => {
    const conversationId = 'conversation-replay-race';
    const oldRootTurnId = 'old-turn';
    let resolveReplay: (value: ChatEventReplay) => void = () => {};
    const pendingReplay = new Promise<ChatEventReplay>((resolve) => {
      resolveReplay = resolve;
    });
    useConversationStore.setState({ activeId: conversationId });
    useChatStore.getState().startAssistantMessage(oldRootTurnId);
    mocks.apiInvoke.mockImplementation(async (command: string) => {
      if (command === 'get_active_chat_turn') return null;
      if (command === 'replay_chat_events') return pendingReplay;
      if (command === 'send_chat_message') return { success: true };
      return null;
    });

    const hook = renderHook(() => useTauriChat());
    await waitFor(() => {
      expect(mocks.apiInvoke).toHaveBeenCalledWith(
        'replay_chat_events',
        expect.objectContaining({ conversationId })
      );
    });
    await act(async () => {
      await hook.result.current.sendMessage('new turn');
    });
    await act(async () => {
      resolveReplay({
        events: [
          agentEnvelope(
            oldRootTurnId,
            1,
            { type: 'final_answer', data: 'stale replay' },
            conversationId,
            oldRootTurnId
          ),
        ],
        retained_earliest_cursor: 1,
        returned_earliest_cursor: 1,
        latest_cursor: 1,
        truncated: false,
      });
      await pendingReplay;
    });

    const oldAssistant = useChatStore
      .getState()
      .messages.find((message) => message.id === oldRootTurnId);
    expect(oldAssistant?.content).toBe('');
    expect(oldAssistant?.isStreaming).toBe(true);
    hook.unmount();
  });

  it('已收到 completed 后，迟到的活跃快照不能把下一条普通输入改成 Steer', async () => {
    const conversationId = 'completed-before-recovery-snapshot';
    const snapshot = { ...activeSnapshot, conversation_id: conversationId };
    const lookup = deferred<typeof snapshot>();
    useConversationStore.setState({ activeId: conversationId });
    mocks.apiInvoke.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
      if (command === 'get_active_chat_turn') return lookup.promise;
      if (command === 'replay_chat_events') return emptyReplay();
      if (command === 'list_queued_chat_inputs') return { queue_revision: 0, items: [] };
      if (command === 'send_chat_message') {
        const request = args?.request as { messageKey: string };
        return {
          kind: 'started',
          root_turn_id: request.messageKey,
          active_turn_id: request.messageKey,
        };
      }
      return { success: true };
    });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() =>
      expect(mocks.apiInvoke).toHaveBeenCalledWith('get_active_chat_turn', {
        workspaceId: 'global',
        conversationId,
      })
    );
    act(() => {
      mocks.listeners.get('chat://event')?.({
        payload: turnStatusEnvelope(
          snapshot.active_turn_id,
          snapshot.root_turn_id,
          1,
          'completed',
          conversationId
        ),
      });
    });
    await act(async () => {
      lookup.resolve(snapshot);
      await lookup.promise;
    });
    mocks.apiInvoke.mockClear();
    await act(async () => {
      expect(await hook.result.current.sendMessage('完成后新要求')).toBe(true);
    });
    expect(mocks.apiInvoke).toHaveBeenCalledWith('send_chat_message', expect.anything());
    expect(mocks.apiInvoke).not.toHaveBeenCalledWith('queue_chat_input', expect.anything());
    hook.unmount();
  });

  it('resolves exact identity when Stop wins the mount-recovery race', async () => {
    useConversationStore.setState({ activeId: activeSnapshot.conversation_id });
    let resolveMountLookup: (value: typeof activeSnapshot) => void = () => {};
    const pendingMountLookup = new Promise<typeof activeSnapshot>((resolve) => {
      resolveMountLookup = resolve;
    });
    let lookupCount = 0;
    mocks.apiInvoke.mockImplementation(async (command: string) => {
      if (command === 'get_active_chat_turn') {
        lookupCount += 1;
        if (lookupCount === 1) {
          return pendingMountLookup;
        }
        return activeSnapshot;
      }
      if (command === 'replay_chat_events') return emptyReplay();
      return { success: true, turn_id: activeSnapshot.root_turn_id, status: 'cancelled' };
    });

    const hook = renderHook(() => useTauriChat());
    await waitFor(() => {
      expect(lookupCount).toBe(1);
      expect(mocks.listeners.has('chat://event')).toBe(true);
    });
    await act(async () => {
      await hook.result.current.cancel();
    });
    expect(mocks.apiInvoke).toHaveBeenCalledWith('cancel_chat', {
      workspaceId: 'global',
      conversationId: activeSnapshot.conversation_id,
      expectedRootTurnId: activeSnapshot.root_turn_id,
      expectedActiveTurnId: activeSnapshot.active_turn_id,
    });
    expect(useChatStore.getState().runStatus).toBe('running');
    await act(async () => {
      resolveMountLookup(activeSnapshot);
      await pendingMountLookup;
    });
    act(() => {
      mocks.listeners.get('chat://event')?.({
        payload: turnStatusEnvelope(
          activeSnapshot.active_turn_id,
          activeSnapshot.root_turn_id,
          1,
          'cancelled',
          activeSnapshot.conversation_id
        ),
      });
    });
    expect(useChatStore.getState().runStatus).toBe('cancelled');

    // The late mount response carried a now-settled snapshot. It must not
    // restore stale refs that could target a later turn.
    mocks.apiInvoke.mockClear();
    mocks.apiInvoke.mockResolvedValue(null);
    await act(async () => {
      await hook.result.current.cancel();
    });
    expect(mocks.apiInvoke).not.toHaveBeenCalledWith('cancel_chat', expect.anything());
    hook.unmount();
  });

  it('clears transient UI without fabricating failure when no active turn is recovered', async () => {
    mocks.apiInvoke.mockResolvedValue(null);
    const hook = renderHook(() => useTauriChat());
    await act(async () => {
      await hook.result.current.cancel();
    });
    expect(useToastStore.getState().toasts).toEqual([]);
    expect(mocks.apiInvoke).not.toHaveBeenCalledWith('cancel_chat', expect.anything());
    expect(useChatStore.getState().runStatus).toBe('idle');
    expect(useChatStore.getState().isStreaming).toBe(false);
    expect(useChatStore.getState().isCancelled).toBe(false);
    hook.unmount();
  });

  it('replays terminal state when Stop races with backend turn settlement', async () => {
    const conversationId = 'conversation-stop-settlement-race';
    const rootTurnId = 'root-stop-settlement-race';
    const snapshot = {
      workspace_id: 'global',
      surface: 'gui',
      conversation_id: conversationId,
      root_turn_id: rootTurnId,
      active_turn_id: rootTurnId,
      cancellation_requested: false,
    };
    const replay: ChatEventReplay = {
      events: [turnStatusEnvelope(rootTurnId, rootTurnId, 1, 'completed', conversationId)],
      retained_earliest_cursor: 1,
      returned_earliest_cursor: 1,
      latest_cursor: 1,
      truncated: false,
    };
    useConversationStore.setState({ activeId: conversationId });
    useChatStore.getState().startAssistantMessage(rootTurnId);
    let replayCount = 0;
    mocks.apiInvoke.mockImplementation(async (command: string) => {
      if (command === 'get_active_chat_turn') return snapshot;
      if (command === 'cancel_chat') {
        return { success: true, turn_id: rootTurnId, status: 'already_settled' };
      }
      if (command === 'replay_chat_events') {
        replayCount += 1;
        return replayCount === 1 ? emptyReplay() : replay;
      }
      return null;
    });

    const hook = renderHook(() => useTauriChat());
    await waitFor(() => {
      expect(replayCount).toBe(1);
    });
    expect(useChatStore.getState().runStatus).toBe('running');
    expect(useChatStore.getState().isStreaming).toBe(true);
    await act(async () => {
      await hook.result.current.cancel();
    });

    expect(mocks.apiInvoke).toHaveBeenCalledWith('cancel_chat', {
      workspaceId: 'global',
      conversationId,
      expectedRootTurnId: rootTurnId,
      expectedActiveTurnId: rootTurnId,
    });
    expect(mocks.apiInvoke).toHaveBeenCalledWith('replay_chat_events', {
      workspaceId: 'global',
      conversationId,
      messageKey: rootTurnId,
      afterCursor: expect.any(Number),
    });
    expect(useToastStore.getState().toasts).toEqual([]);
    expect(useChatStore.getState().runStatus).toBe('completed');
    expect(useChatStore.getState().isStreaming).toBe(false);
    hook.unmount();
  });

  it('clears transient UI without inventing an outcome when terminal replay is unavailable', async () => {
    const consoleWarn = vi.spyOn(console, 'warn').mockImplementation(() => {});
    const conversationId = 'conversation-stop-replay-failure';
    const rootTurnId = 'root-stop-replay-failure';
    const snapshot = {
      workspace_id: 'global',
      surface: 'gui',
      conversation_id: conversationId,
      root_turn_id: rootTurnId,
      active_turn_id: rootTurnId,
      cancellation_requested: false,
    };
    useConversationStore.setState({ activeId: conversationId });
    useChatStore.getState().startAssistantMessage(rootTurnId);
    let replayCount = 0;
    mocks.apiInvoke.mockImplementation(async (command: string) => {
      if (command === 'get_active_chat_turn') return snapshot;
      if (command === 'cancel_chat') {
        return { success: true, turn_id: rootTurnId, status: 'already_settled' };
      }
      if (command === 'replay_chat_events') {
        replayCount += 1;
        if (replayCount === 1) return emptyReplay();
        throw new Error('journal unavailable');
      }
      return null;
    });

    const hook = renderHook(() => useTauriChat());
    await waitFor(() => {
      expect(replayCount).toBe(1);
    });
    await act(async () => {
      await hook.result.current.cancel();
    });

    expect(useToastStore.getState().toasts).toEqual([]);
    expect(useChatStore.getState().runStatus).toBe('idle');
    expect(useChatStore.getState().isStreaming).toBe(false);
    expect(consoleWarn).toHaveBeenCalledWith(
      '[TauriChat] Failed to reconcile an already-settled turn:',
      expect.any(Error)
    );
    consoleWarn.mockRestore();
    hook.unmount();
  });

  it('keeps the running terminal projection when snapshot IPC fails', async () => {
    const consoleError = vi.spyOn(console, 'error').mockImplementation(() => {});
    useConversationStore.setState({ activeId: activeSnapshot.conversation_id });
    mocks.apiInvoke.mockRejectedValue(new Error('snapshot unavailable'));
    const hook = renderHook(() => useTauriChat());
    await act(async () => {
      await hook.result.current.cancel();
    });
    expect(useToastStore.getState().toasts).toEqual(
      expect.arrayContaining([
        expect.objectContaining({
          type: 'error',
          message: '停止任务失败：Error: snapshot unavailable',
        }),
      ])
    );
    expect(useChatStore.getState().runStatus).toBe('running');
    expect(useChatStore.getState().isCancelled).toBe(false);
    consoleError.mockRestore();
    hook.unmount();
  });

  it.each(['input', 'selection'] as const)(
    'passes original scope and kind through the real %s reply call',
    async (kind) => {
      const identity = { ...hitlIdentity(`request-${kind}`), kind };
      const previous = mocks.apiInvoke.getMockImplementation();
      mocks.apiInvoke.mockImplementation(async (command, args) =>
        command === `send_${kind}_response`
          ? { submitted: true, response_target: args.responseTarget }
          : previous?.(command, args)
      );
      if (kind === 'input')
        useChatStore
          .getState()
          .enqueueHitlRequest({ kind, requestId: identity.request_id, identity, prompt: 'input' });
      else
        useChatStore.getState().enqueueHitlRequest({
          kind,
          requestId: identity.request_id,
          identity,
          prompt: 'choose',
          options: ['Continue'],
        });
      const hook = await renderCurrentReplyHook();
      await act(async () => {
        if (kind === 'input') await hook.result.current.sendInput(identity, '中文\n🙂');
        else await hook.result.current.sendSelection(identity, 'Continue');
      });
      expect(mocks.apiInvoke).toHaveBeenCalledWith(
        `send_${kind}_response`,
        expect.objectContaining({
          workspaceId: 'original-workspace',
          conversationId: 'original-conversation',
          expectedRootTurnId: 'original-root',
          expectedActiveTurnId: 'original-turn',
          responseTarget: identity.response_target,
          requestScope: identity.scope,
          requestKind: kind,
        })
      );
      expect(useChatStore.getState().pendingHitlRequests).toEqual([]);
      // 提交回执只记录“已提交”，不表示已答复；活动行据此显示回复已提交等待确认。
      expect(
        useChatStore
          .getState()
          .submittedHitlIdentities.some(
            (value) =>
              value.request_id === identity.request_id &&
              value.response_target === identity.response_target
          )
      ).toBe(true);
      hook.unmount();
    }
  );

  it('keeps the draft request unsubmitted when the original reply call fails', async () => {
    const consoleError = vi.spyOn(console, 'error').mockImplementation(() => {});
    const identity = { ...hitlIdentity('request-failed'), kind: 'input' as const };
    const previous = mocks.apiInvoke.getMockImplementation();
    mocks.apiInvoke.mockImplementation(async (command) =>
      command === 'send_input_response'
        ? Promise.reject(new Error('reply rejected'))
        : previous?.(command, {})
    );
    useChatStore
      .getState()
      .enqueueHitlRequest({ kind: 'input', requestId: identity.request_id, identity, prompt: 'q' });
    const hook = await renderCurrentReplyHook();
    let accepted = true;
    await act(async () => {
      accepted = await hook.result.current.sendInput(identity, '保留草稿');
    });
    expect(accepted).toBe(false);
    expect(useChatStore.getState().pendingHitlRequests).toHaveLength(1);
    expect(useChatStore.getState().submittedHitlIdentities).toEqual([]);
    consoleError.mockRestore();
    hook.unmount();
  });

  it('does not let an earlier submission acknowledgement remove a reused-id successor', async () => {
    const original = {
      ...hitlIdentity('reusable'),
      kind: 'input' as const,
      response_target: 'old-target',
    };
    const successor = { ...original, response_target: 'new-target' };
    let finish: ((receipt: { submitted: boolean; response_target: string }) => void) | undefined;
    const previous = mocks.apiInvoke.getMockImplementation();
    mocks.apiInvoke.mockImplementation((command, args) =>
      command === 'send_input_response'
        ? new Promise((resolve) => {
            finish = resolve;
          })
        : previous?.(command, args)
    );
    useChatStore
      .getState()
      .enqueueHitlRequest({ kind: 'input', requestId: 'reusable', identity: original });
    const hook = await renderCurrentReplyHook();
    let pending: Promise<boolean> | undefined;
    await act(async () => {
      pending = hook.result.current.sendInput(original, 'answer');
    });
    expect(finish).toBeTypeOf('function');
    act(() => {
      useChatStore.getState().removeHitlRequest(original);
      useChatStore
        .getState()
        .enqueueHitlRequest({ kind: 'input', requestId: 'reusable', identity: successor });
    });
    await act(async () => {
      finish?.({ submitted: true, response_target: 'old-target' });
      await pending;
    });
    expect(useChatStore.getState().pendingHitlRequests).toEqual([
      expect.objectContaining({ identity: successor }),
    ]);
    hook.unmount();
  });

  it.each(['input', 'selection'] as const)(
    'keeps %s waiting when transport success is not a submission receipt',
    async (kind) => {
      const identity = { ...hitlIdentity('not-submitted'), kind };
      const previous = mocks.apiInvoke.getMockImplementation();
      mocks.apiInvoke.mockImplementation(async (command, args) =>
        command === `send_${kind}_response` ? { success: true } : previous?.(command, args)
      );
      if (kind === 'input')
        useChatStore
          .getState()
          .enqueueHitlRequest({ kind, requestId: identity.request_id, identity });
      else
        useChatStore.getState().enqueueHitlRequest({
          kind,
          requestId: identity.request_id,
          identity,
          prompt: 'choose',
          options: ['Continue'],
        });
      const hook = await renderCurrentReplyHook();
      await act(async () => {
        const submitted =
          kind === 'input'
            ? await hook.result.current.sendInput(identity, 'answer')
            : await hook.result.current.sendSelection(identity, 'Continue');
        expect(submitted).toBe(false);
      });
      expect(useChatStore.getState().pendingHitlRequests).toEqual([
        expect.objectContaining({ identity }),
      ]);
      hook.unmount();
    }
  );

  it('removes only the acknowledged HITL request and keeps the next one waiting', async () => {
    mocks.apiInvoke.mockImplementation(async (command, args) =>
      command === 'send_approval_response'
        ? { submitted: true, response_target: args.responseTarget }
        : undefined
    );
    useChatStore.getState().enqueueHitlRequest({
      kind: 'approval',
      requestId: 'approval-first',
      identity: hitlIdentity('approval-first'),
      toolName: 'write_file',
      args: { path: 'first.txt' },
    });
    useChatStore.getState().enqueueHitlRequest({
      kind: 'approval',
      requestId: 'approval-second',
      identity: hitlIdentity('approval-second'),
      toolName: 'write_file',
      args: { path: 'second.txt' },
    });
    const hook = await renderCurrentReplyHook();

    await act(async () => {
      await hook.result.current.sendApproval(hitlIdentity('approval-first'), true);
    });

    expect(mocks.apiInvoke).toHaveBeenCalledWith('send_approval_response', {
      workspaceId: 'original-workspace',
      conversationId: 'original-conversation',
      expectedRootTurnId: 'original-root',
      expectedActiveTurnId: 'original-turn',
      requestId: 'approval-first',
      responseTarget: 'target-approval-first',
      requestScope: hitlIdentity('approval-first').scope,
      requestKind: 'approval',
      approved: true,
      reason: undefined,
      scope: undefined,
    });
    expect(useChatStore.getState().pendingHitlRequests).toEqual([
      expect.objectContaining({ requestId: 'approval-second' }),
    ]);
    expect(useChatStore.getState().runStatus).toBe('waiting_approval');

    await act(async () => {
      await hook.result.current.sendApproval(hitlIdentity('approval-second'), false, 'not now');
    });
    expect(useChatStore.getState().pendingHitlRequests).toEqual([]);
    expect(useChatStore.getState().runStatus).toBe('waiting_approval');
    hook.unmount();
  });

  describe('HITL reply feedback stays with its original presentation', () => {
    async function pendingReply(kind: 'input' | 'selection') {
      const identity: HitlRequestIdentity = {
        ...hitlIdentity('reused-reply'),
        kind,
        scope: {
          workspace_id: activeSnapshot.workspace_id,
          host_generation: 'original-host',
          conversation_id: activeSnapshot.conversation_id,
          root_turn_id: activeSnapshot.root_turn_id,
          turn_id: activeSnapshot.active_turn_id,
        },
      };
      const reply = deferred<{ submitted: boolean; response_target: string }>();
      const previous = mocks.apiInvoke.getMockImplementation();
      mocks.apiInvoke.mockImplementation((command, args) => {
        if (command === `send_${kind}_response`) return reply.promise;
        if (command === 'get_conversation')
          return Promise.resolve(
            historyDomainFixture(
              [],
              String(args?.workspaceId ?? 'global'),
              String(args?.id),
              String(args?.workspaceGeneration ?? 'global')
            )
          );
        if (command === 'list_tool_executions') return Promise.resolve([]);
        if (command === 'restore_conversation')
          return Promise.resolve(
            historyDomainRestore(
              String(args?.workspaceId ?? 'global'),
              String(args?.id),
              String(args?.workspaceGeneration ?? 'global'),
              String(args?.snapshotId)
            )
          );
        return previous?.(command, args);
      });
      useConversationStore.setState({
        workspaceId: 'global',
        activeId: activeSnapshot.conversation_id,
      });
      const waitingHook = renderHook(() => useTauriChat());
      await waitFor(() =>
        expect(
          useChatStore
            .getState()
            .messages.some((message) => message.id === activeSnapshot.root_turn_id)
        ).toBe(true)
      );
      const enqueue = (next = identity) => {
        if (kind === 'input')
          useChatStore
            .getState()
            .enqueueHitlRequest({ kind, identity: next, requestId: next.request_id });
        else
          useChatStore.getState().enqueueHitlRequest({
            kind,
            identity: next,
            requestId: next.request_id,
            prompt: 'choose',
            options: ['Continue'],
          });
      };
      waitingHook.unmount();
      act(() => enqueue());
      const hook = await renderCurrentReplyHook();
      let operation: Promise<boolean> | undefined;
      await act(async () => {
        operation =
          kind === 'input'
            ? hook.result.current.sendInput(identity, 'original reply')
            : hook.result.current.sendSelection(identity, 'Continue');
      });
      expect(mocks.apiInvoke).toHaveBeenCalledWith(
        `send_${kind}_response`,
        expect.objectContaining({
          requestId: identity.request_id,
          responseTarget: identity.response_target,
          workspaceId: identity.scope.workspace_id,
          conversationId: identity.scope.conversation_id,
          requestScope: identity.scope,
          requestKind: kind,
        })
      );
      return { hook, identity, reply, operation, enqueue };
    }

    for (const kind of ['input', 'selection'] as const) {
      it.each(['conversation', 'successor', 'released', 'revisit'] as const)(
        `keeps a late ${kind} failure out of the current view after %s`,
        async (transition) => {
          const { hook, identity, reply, operation, enqueue } = await pendingReply(kind);
          if (transition === 'conversation' || transition === 'revisit') {
            await act(async () =>
              useConversationStore.getState().loadConversation('other-conversation')
            );
            if (transition === 'revisit') {
              await act(async () =>
                useConversationStore.getState().loadConversation(activeSnapshot.conversation_id)
              );
              act(() => enqueue());
            }
          } else {
            act(() => {
              useChatStore.getState().removeHitlRequest(identity);
              if (transition === 'successor')
                enqueue({ ...identity, response_target: 'successor-response-target' });
            });
          }
          const currentPending = useChatStore.getState().pendingHitlRequests;
          const consoleError = vi.spyOn(console, 'error').mockImplementation(() => {});
          try {
            await act(async () => {
              reply.reject(new Error('original response target expired'));
              expect(await operation).toBe(false);
            });
            expect(useToastStore.getState().toasts).toEqual([]);
            expect(useChatStore.getState().pendingHitlRequests).toBe(currentPending);
          } finally {
            consoleError.mockRestore();
            hook.unmount();
          }
        }
      );

      it(`keeps a current ${kind} rejection visible and the exact request retryable`, async () => {
        const { hook, identity, reply, operation } = await pendingReply(kind);
        const consoleError = vi.spyOn(console, 'error').mockImplementation(() => {});
        try {
          await act(async () => {
            reply.reject(new Error('current answer rejected'));
            expect(await operation).toBe(false);
          });
          expect(useToastStore.getState().toasts).toEqual([
            expect.objectContaining({ message: '回复提交失败：Error: current answer rejected' }),
          ]);
          expect(useChatStore.getState().pendingHitlRequests).toEqual([
            expect.objectContaining({ identity }),
          ]);
        } finally {
          consoleError.mockRestore();
          hook.unmount();
        }
      });
    }
  });
  it('binds an early committed tool summary to its original generation only after the matching GUI admission', async () => {
    useToolExecutionStore.getState().clear();
    useConversationStore.setState({ workspaceId: 'global', activeId: 'early-tool-conversation' });
    const admission = deferred<{ kind: string; root_turn_id: string; active_turn_id: string }>();
    let root = '';
    mocks.apiInvoke.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
      if (command === 'get_active_chat_turn') return null;
      if (command === 'replay_chat_events') return emptyReplay();
      if (command === 'list_queued_chat_inputs') return { queue_revision: 0, items: [] };
      if (command === 'send_chat_message') {
        root = String((args?.request as { messageKey: string }).messageKey);
        return admission.promise;
      }
      return { success: true };
    });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() => expect(mocks.listeners.has('execution://event')).toBe(true));
    let sending: Promise<boolean> | undefined;
    act(() => {
      sending = hook.result.current.sendMessage('original input');
    });
    await waitFor(() => expect(root).not.toBe(''));
    const tool = {
      kind: 'tool',
      event: 'started',
      id: 'original-early-tool',
      detail_ref: 'original-early-tool',
      database_id: 'original-tool-database',
      workspace_id: 'global',
      conversation_id: 'early-tool-conversation',
      owner: { kind: 'chat', message_id: root },
      call_id: 'original-call',
      name: 'shell',
      args_preview: '',
      status: 'running',
      started_at: 1,
    };
    act(() => mocks.listeners.get('execution://event')?.({ payload: tool }));
    expect(useToolExecutionStore.getState().tools[tool.id]?.workspace_generation).toBeUndefined();
    await act(async () => {
      admission.resolve({ kind: 'started', root_turn_id: root, active_turn_id: root });
      expect(await sending).toBe(true);
    });
    expect(useToolExecutionStore.getState().tools[tool.id]?.workspace_generation).toBe('global');
    act(() =>
      mocks.listeners.get('execution://event')?.({
        payload: { ...tool, event: 'completed', status: 'succeeded', finished_at: 2 },
      })
    );
    expect(useToolExecutionStore.getState().tools[tool.id]?.status).toBe('succeeded');
    expect(useToolExecutionStore.getState().tools[tool.id]?.workspace_generation).toBe('global');
    hook.unmount();
  });

  it('routes a child tool summary through parent event metadata and preserves its child address', async () => {
    const parentConversation = 'parent-tool-conversation';
    const childConversation = 'child-tool-conversation';
    const run = {
      ...conflictRun('parent-tool-run', 'running'),
      conversation_id: parentConversation,
    };
    useConversationStore.setState({ workspaceId: 'global', activeId: parentConversation });
    useTaskRuntimeStore.setState({
      activeRun: run,
      taskScope: { workspaceId: 'global', workspaceGeneration: 'global' },
      toolDatabaseOwner: {
        run_id: run.run_id,
        workspace_id: 'global',
        workspace_generation: 'global',
        database_id: 'child-tool-database',
        product_data_generation: 'actual-child-database-generation',
      },
    });
    ingestSubagentExecEvent({
      workspace_id: 'global',
      conversation_id: parentConversation,
      run_id: run.run_id,
      scope: 'subagent',
      execution_id: 'child-execution',
      event: 'started',
      agent: 'explorer',
      payload: { task: 'read original child output' },
      framework_event: {
        schema_version: 1,
        event_id: 'child-start-event',
        content_hash: 'child-start-hash',
        sequence: 1,
        stream_id: 'child-framework-stream',
        turn_id: 'child-turn',
        message_id: 'child-message',
        execution_id: 'child-execution',
        parent_event_id: 'parent-tool-event',
        timestamp: '2026-11-17T10:00:00Z',
        parent_agent: 'Echo',
        agent_name: 'explorer',
        parent_execution_id: null,
        agent_path: 'primary/explorer',
        agent_session_id: 'stable-child-session',
        child_conversation_id: childConversation,
        child_turn_id: 'child-turn',
        child_message_id: 'child-message',
      },
    });
    mocks.apiInvoke.mockImplementation(async (command: string) => {
      if (command === 'get_active_chat_turn') return null;
      if (command === 'replay_chat_events') return emptyReplay();
      if (command === 'list_queued_chat_inputs') return { queue_revision: 0, items: [] };
      return { success: true };
    });
    const hook = renderHook(() => useTauriChat());
    await waitFor(() => expect(mocks.listeners.has('execution://event')).toBe(true));
    const tool = {
      kind: 'tool',
      event: 'started',
      id: 'child-tool-detail',
      detail_ref: 'child-tool-detail',
      database_id: 'child-tool-database',
      workspace_id: 'global',
      conversation_id: childConversation,
      run_id: run.run_id,
      owner: { kind: 'subagent', subagent_run_id: 'child-execution' },
      call_id: 'child-call',
      name: 'read_file',
      args_preview: '',
      status: 'running',
      started_at: 1,
    };
    act(() => mocks.listeners.get('execution://event')?.({ payload: tool }));
    expect(useToolExecutionStore.getState().tools[tool.id]).toMatchObject({
      conversation_id: childConversation,
      run_id: run.run_id,
      owner: { kind: 'subagent', subagent_run_id: 'child-execution' },
      workspace_generation: 'global',
    });
    expect(
      useSubagentRunStore.getState().runs[subagentRunStoreKey(run.run_id, 'child-execution')]
    ).toMatchObject({
      conversationId: parentConversation,
      childConversationId: childConversation,
    });
    act(() =>
      mocks.listeners.get('execution://event')?.({
        payload: { ...tool, id: 'foreign-child-tool', conversation_id: 'foreign-child' },
      })
    );
    expect(useToolExecutionStore.getState().tools['foreign-child-tool']).toBeUndefined();
    hook.unmount();
  });

  it.each([
    'valid',
    'prior background',
    'database',
    'scope',
    'parent',
    'product generation',
    'scope generation',
  ] as const)(
    'validates the %s continued invocation independently of its stable owner and framework fallback',
    async (variant) => {
      // Source-congruent Rust JSON; global is the surface token, not this DB generation.
      const call = JSON.parse(`{
        "owner":{"database_id":"continued-tool-database","product_data_generation":"actual-global-product-generation",
          "scope_id":"global","scope_generation":"actual-global-product-generation",
          "owner_run_id":"first-parent","owner_conversation_id":"first-parent-conversation"},
        "revision":"3","producer_epoch":"original-producer","execution_id":"continued-execution",
        "session_id":"stable-child-session","agent_id":"reader","agent_role":"explorer",
        "conversation_id":"stable-child-conversation","parent_run_id":"later-parent",
        "parent_execution_id":null,"turn_id":"continued-child-turn","status":"running","outcome":null,"result":null
      }`) as AgentInvocation;
      const parent = {
        ...conflictRun('later-parent', 'running'),
        conversation_id: 'later-conversation',
      };
      const scope = { workspaceId: 'global', workspaceGeneration: 'global' };
      useConversationStore.setState({ workspaceId: 'global', activeId: parent.conversation_id });
      useTaskRuntimeStore.setState({
        activeRun: parent,
        taskScope: scope,
        toolDatabaseOwner: {
          run_id: parent.run_id,
          workspace_id: 'global',
          workspace_generation: 'global',
          database_id: 'continued-tool-database',
          product_data_generation: 'actual-global-product-generation',
        },
      });
      ingestSubagentExecEvent({
        workspace_id: 'global',
        conversation_id: parent.conversation_id,
        run_id: parent.run_id,
        scope: 'subagent',
        execution_id: call.execution_id,
        event: 'started',
        agent: 'explorer',
        payload: {},
        framework_event: {
          schema_version: 1,
          event_id: 'continued-start',
          content_hash: 'continued-hash',
          sequence: 1,
          stream_id: 'continued-stream',
          turn_id: call.turn_id,
          message_id: 'continued-message',
          execution_id: call.execution_id,
          parent_event_id: 'parent-tool-event',
          timestamp: '2026-11-18T00:00:00Z',
          parent_agent: 'Echo',
          agent_name: 'explorer',
          parent_execution_id: null,
          agent_path: 'primary/explorer',
          agent_session_id: call.session_id,
          child_conversation_id: call.conversation_id,
          child_turn_id: call.turn_id,
          child_message_id: 'continued-message',
        },
      });
      ingestOrdinaryInvocations([call], scope, parent);
      const key = subagentRunStoreKey(parent.run_id, call.execution_id);
      expect(useSubagentRunStore.getState().runs[key]).toMatchObject({
        conversationId: parent.conversation_id,
        childConversationId: call.conversation_id,
        invocation: {
          owner: {
            owner_run_id: 'first-parent',
            owner_conversation_id: 'first-parent-conversation',
          },
        },
      });
      if (variant === 'database') call.owner.database_id = 'foreign-database';
      if (variant === 'scope') call.owner.scope_id = 'foreign-scope';
      if (variant === 'parent') call.parent_run_id = 'foreign-parent';
      if (variant === 'product generation') call.owner.product_data_generation = 'foreign-product';
      if (variant === 'scope generation') call.owner.scope_generation = 'foreign-product';
      mocks.apiInvoke.mockImplementation(async (command: string) => {
        if (command === 'get_active_chat_turn') return null;
        if (command === 'replay_chat_events') return emptyReplay();
        if (command === 'list_queued_chat_inputs') return { queue_revision: 0, items: [] };
        return { success: true };
      });
      const hook = renderHook(() => useTauriChat());
      await waitFor(() => expect(mocks.listeners.has('execution://event')).toBe(true));
      const tool = {
        kind: 'tool',
        event: 'finished',
        id: 'continued-live-detail',
        detail_ref: 'continued-live-detail',
        database_id: 'continued-tool-database',
        workspace_id: 'global',
        conversation_id: call.conversation_id,
        run_id: parent.run_id,
        owner: { kind: 'subagent' as const, subagent_run_id: call.execution_id },
        call_id: 'continued-live-call',
        name: 'read_file',
        args_preview: '',
        status: 'failed' as const,
        started_at: 1,
        finished_at: 2,
      };
      if (variant === 'prior background') {
        useToolExecutionStore.getState().ingest({
          ...tool,
          workspace_generation: 'global',
          status: 'running',
          finished_at: null,
        });
        useTaskRuntimeStore.setState({
          activeRun: { ...parent, run_id: 'new-foreground-run' },
          toolDatabaseOwner: {
            ...useTaskRuntimeStore.getState().toolDatabaseOwner!,
            run_id: 'new-foreground-run',
          },
        });
      }
      act(() => mocks.listeners.get('execution://event')?.({ payload: tool }));
      if (variant === 'valid' || variant === 'prior background') {
        expect(useToolExecutionStore.getState().tools[tool.id]).toMatchObject({
          status: 'failed',
          conversation_id: 'stable-child-conversation',
          run_id: parent.run_id,
          workspace_generation: 'global',
        });
      } else {
        expect(useToolExecutionStore.getState().tools[tool.id]).toBeUndefined();
        // A formerly accepted detail cannot bypass a now invalid invocation either.
        useToolExecutionStore.getState().ingest({
          ...tool,
          workspace_generation: 'global',
          status: 'running',
          finished_at: null,
        });
        act(() => mocks.listeners.get('execution://event')?.({ payload: tool }));
        expect(useToolExecutionStore.getState().tools[tool.id]?.status).toBe('running');
      }
      hook.unmount();
    }
  );
});

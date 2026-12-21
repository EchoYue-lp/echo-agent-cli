// @vitest-environment jsdom
import { webcrypto, createHash } from 'node:crypto';
import { beforeEach, afterEach, describe, expect, it, vi } from 'vitest';

vi.hoisted(() => {
  Object.defineProperty(window, 'matchMedia', {
    configurable: true,
    value: () => ({ matches: false }),
  });
});
import { createElement } from 'react';
import { cleanup, fireEvent, render, screen, within, waitFor } from '@testing-library/react';
import { useToolExecutionStore } from './toolExecutionStore';
import { transcriptToolExecution } from '../types/api';
import { readInputForScope, useSubagentRunStore } from './subagentRunStore';
import { subagentHeaderLabel, summarizeSubagents } from '../lib/conversationRuntimePresentation';
import { useToastStore } from './toastStore';
import { MessageBubble } from '../components/chat/MessageBubble';

const mocks = vi.hoisted(() => ({
  getConversation: vi.fn(),
  listWorkspaces: vi.fn(),
  listToolExecutions: vi.fn(),
  pageToolSummaries: [] as Record<string, unknown>[],
  restoreConversation: vi.fn(),
  branchConversation: vi.fn(),
  listConversations: vi.fn(),
  listConversationPage: vi.fn(),
  createSideConversation: vi.fn(),
  updateSideConversationModel: vi.fn(),
  retrySideConversation: vi.fn(),
  markSideConversationViewed: vi.fn(),
  updateConversation: vi.fn(),
  deleteConversation: vi.fn(),
  setArchived: vi.fn(),
  resetSession: vi.fn(),
  saveConversation: vi.fn(),
  conversationHistoryPage: vi.fn(),
  readHistoryContent: vi.fn(),
  nativeDisplayPage: vi.fn(),
  nativeActivityBody: vi.fn(),
}));

vi.mock('../api/endpoints', () => ({
  sessionApi: { reset: mocks.resetSession },
  workspaceApi: { list: mocks.listWorkspaces },
  conversationApi: {
    list: mocks.listConversations,
    listPage: mocks.listConversationPage,
    createSide: mocks.createSideConversation,
    updateSideModel: mocks.updateSideConversationModel,
    retrySide: mocks.retrySideConversation,
    markSideViewed: mocks.markSideConversationViewed,
    get: (workspaceId: string, id: string, options?: { workspaceGeneration?: string }) =>
      mocks
        .getConversation(workspaceId, id, options)
        .then(
          (record: {
            messages: Record<string, unknown>[];
            history?: Record<string, unknown>;
            tool_summaries?: Record<string, unknown>[];
          }) => ({
            database_id: 'test-tool-db',
            workspace_id: workspaceId,
            workspace_generation: options?.workspaceGeneration ?? 'global',
            conversation_id: id,
            history: { snapshot_id: `snapshot-${id}`, has_more: false, next_before_id: null },
            tool_summaries: mocks.pageToolSummaries,
            ...record,
            messages: record.messages.map((message, index) => ({
              created_at: `2026-10-28T00:00:${String(index).padStart(2, '0')}Z`,
              ...message,
            })),
          })
        ),
    save: mocks.saveConversation,
    update: mocks.updateConversation,
    delete: mocks.deleteConversation,
    setArchived: mocks.setArchived,
    restore: mocks.restoreConversation,
    branch: mocks.branchConversation,
    historyPage: mocks.conversationHistoryPage,
    historyContent: mocks.readHistoryContent,
    nativeDisplayPage: mocks.nativeDisplayPage,
    nativeActivityBody: mocks.nativeActivityBody,
  },
  toolExecutionApi: { list: mocks.listToolExecutions },
}));

import type { ChatMessage, SavedMessage } from '../types/api';
import type { ConversationForkRequest } from '../api/endpoints';
import { useWorkspaceStore } from './workspaceStore';
import { useChatStore } from './chatStore';
import {
  chatMessagesToSaved,
  ensureConversationReady,
  initialHistoryReadState,
  restoredMessageId,
  useConversationStore,
} from './conversationStore';

function deferred<T>() {
  let resolve: (value: T) => void = () => undefined;
  const promise = new Promise<T>((next) => {
    resolve = next;
  });
  return { promise, resolve };
}

function readyReceipt(
  id: string,
  snapshotId = `snapshot-${id}`,
  workspaceId = 'global',
  workspaceGeneration = 'global'
) {
  return {
    success: true,
    conversation_id: id,
    workspace_id: workspaceId,
    workspace_generation: workspaceGeneration,
    snapshot_id: snapshotId,
    readiness: 'ready',
    message_count: 0,
  };
}

function selectWorkspaceOne() {
  useWorkspaceStore.setState({
    current: {
      id: 'workspace-1',
      name: '测试工作区',
      root: '/test/workspace',
      kind: { type: 'local' },
      metadata: { tags: [], project_location: { kind: 'local', path: '/test/workspace' } },
      created_at: '2026-11-14T00:00:00Z',
      last_active: '2026-11-14T00:00:00Z',
      product_data_generation: 'workspace-1',
    },
  });
}

function forkRequest(): ConversationForkRequest {
  return {
    destination: 'current_workspace',
    preparation: {
      request_id: 'fork-request-1',
      workspace_id: 'global',
      workspace_generation: 'global',
      source_id: 'conversation-1',
      anchor: { kind: 'live', message_id: 'source-user' },
      prefix_sha256: 'prefix-sha',
      message_count: 2,
      worktree: {
        available: false,
        reason: '非 Git 工作空间',
        repo_root: null,
        head: null,
        branch: 'eko/fork-test',
        path: null,
        project_location: { kind: 'local' as const, path: '/source' },
        ssh_target: null,
        source_connection_generation: null,
        draft_connection_id: null,
      },
    },
  };
}

function forkReceipt() {
  return {
    success: true,
    id: 'branch-1',
    source_id: 'conversation-1',
    source_workspace_id: 'global',
    message_count: 2,
    target_content: 'canonical user prompt',
    request_id: 'fork-request-1',
    destination: 'current_workspace' as const,
    workspace_id: 'global',
    workspace_generation: 'global',
    conversation_created: true,
    imported: true,
  };
}

function sideEntry() {
  return {
    group_id: 'side-group-1',
    workspace_id: 'workspace-1',
    parent_conversation_id: 'conversation-1',
    conversation_id: 'side-1',
    title: 'Explore tests',
    model_id: 'provider:model',
    snapshot_message_count: 2,
    snapshot_last_message_id: 2,
    created_at: '2026-09-15T00:00:00Z',
    updated_at: '2026-09-15T00:00:00Z',
    degraded: false,
    status: 'completed' as const,
    unread_count: 0,
    launch_error: null,
  };
}

beforeEach(() => {
  for (const value of Object.values(mocks)) if (vi.isMockFunction(value)) value.mockReset();
  mocks.getConversation.mockResolvedValue({ messages: [] });
  useToastStore.getState().clearAll();
  useWorkspaceStore.setState({
    current: null,
    isLoading: false,
    workspaces: [],
  });
  mocks.pageToolSummaries = [];
  mocks.listToolExecutions.mockRejectedValue(new Error('首屏不允许调用无页坐标的工具全量接口'));
  mocks.restoreConversation.mockImplementation(
    async (
      scope: { workspaceId: string; workspaceGeneration: string },
      id: string,
      snapshotId: string
    ) => ({
      success: true,
      conversation_id: id,
      workspace_id: scope.workspaceId,
      workspace_generation: scope.workspaceGeneration,
      snapshot_id: snapshotId,
      readiness: 'ready',
      message_count: 0,
    })
  );
  mocks.listConversations.mockResolvedValue([]);
  mocks.listConversationPage.mockImplementation(
    async (workspace: string, offset = 0, limit = 50) => {
      const items = await mocks.listConversations(workspace);
      const sideConversations = items.flatMap((item: Record<string, unknown>) =>
        item.side_conversation ? [item.side_conversation] : []
      );
      return {
        items: items.slice(offset, offset + limit),
        sideConversations,
        nextOffset: items.length > offset + limit ? offset + limit : null,
      };
    }
  );
  mocks.listWorkspaces.mockResolvedValue({ workspaces: [], count: 0 });
  mocks.updateConversation.mockResolvedValue(undefined);
  mocks.retrySideConversation.mockResolvedValue({
    creation: { duplicate: true, entry: { group_id: 'side-group-1' } },
    first_turn: { kind: 'started', message_key: 'side-start-1', root_turn_id: 'side-start-1' },
    initial_prompt: 'Retry the original prompt',
    launch_error: null,
  });
  mocks.markSideConversationViewed.mockResolvedValue({ success: true });
  mocks.setArchived.mockResolvedValue({
    success: true,
    conversation_id: 'conversation-1',
    archived: false,
  });
  mocks.branchConversation.mockResolvedValue(forkReceipt());
  mocks.resetSession.mockResolvedValue(undefined);
  mocks.saveConversation.mockImplementation(async (_workspaceId, data) => ({
    kind: 'primary',
    id: data.id,
  }));
  useChatStore.getState().clearMessages();
  useSubagentRunStore.getState().clear();
  useConversationStore.setState({
    workspaceId: 'global',
    activeId: null,
    newConversationEpoch: 0,
    isLoading: false,
    conversations: [],
    sideConversations: [],
    archivedConversationIds: [],
    history: initialHistoryReadState,
  });
});

describe('conversation clear identity', () => {
  it.each(['other-conversation', 'conversation-a'])(
    'keeps the newly loaded %s when an older reset completes',
    async (nextConversationId) => {
      const reset = deferred<undefined>();
      mocks.resetSession.mockReturnValueOnce(reset.promise);
      useConversationStore.setState({ activeId: 'conversation-a' });
      useChatStore.getState().addUserMessage('old conversation');

      const clearing = useConversationStore.getState().clearCurrent();
      expect(mocks.resetSession).toHaveBeenCalledWith('global', 'conversation-a');
      mocks.getConversation.mockResolvedValueOnce({
        messages: [{ role: 'user', content: 'newly selected conversation' }],
      });
      await useConversationStore.getState().loadConversation(nextConversationId);
      const messages = useChatStore.getState().messages;

      reset.resolve(undefined);
      await clearing;

      expect(useConversationStore.getState().activeId).toBe(nextConversationId);
      expect(useChatStore.getState().messages).toBe(messages);
      expect(messages.map((message) => message.content)).toEqual(['newly selected conversation']);
    }
  );

  it('keeps the newer blank draft and its text when an older reset completes', async () => {
    const reset = deferred<undefined>();
    mocks.resetSession.mockReturnValueOnce(reset.promise);
    useConversationStore.setState({ activeId: 'conversation-a' });
    useChatStore.getState().addUserMessage('old conversation');

    const clearing = useConversationStore.getState().clearCurrent();
    await useConversationStore.getState().startNew();
    useChatStore.getState().addUserMessage('new blank draft');
    const messages = useChatStore.getState().messages;

    reset.resolve(undefined);
    await clearing;

    expect(useConversationStore.getState()).toMatchObject({
      activeId: null,
      newConversationEpoch: 1,
      isLoading: false,
    });
    expect(useChatStore.getState().messages).toBe(messages);
    expect(messages.map((message) => message.content)).toEqual(['new blank draft']);
  });

  it('keeps the new conversation when the older reset fails', async () => {
    const reset = deferred<undefined>();
    mocks.resetSession.mockReturnValueOnce(
      reset.promise.then(() => {
        throw new Error('old reset failed');
      })
    );
    useConversationStore.setState({ activeId: 'conversation-a' });
    const clearing = useConversationStore.getState().clearCurrent();
    mocks.getConversation.mockResolvedValueOnce({
      messages: [{ role: 'user', content: 'new conversation survives failed old reset' }],
    });
    await useConversationStore.getState().loadConversation('other-conversation');
    const messages = useChatStore.getState().messages;

    reset.resolve(undefined);
    await clearing;

    expect(useConversationStore.getState().activeId).toBe('other-conversation');
    expect(useChatStore.getState().messages).toBe(messages);
  });

  it.each([false, true])(
    'clears the original current conversation normally when reset failure is %s',
    async (fails) => {
      if (fails) mocks.resetSession.mockRejectedValueOnce(new Error('reset failed'));
      useConversationStore.setState({ activeId: 'conversation-a' });
      useChatStore.getState().addUserMessage('clear the original conversation');

      await useConversationStore.getState().clearCurrent();

      expect(mocks.resetSession).toHaveBeenCalledWith('global', 'conversation-a');
      expect(useConversationStore.getState()).toMatchObject({ activeId: null, isLoading: false });
      expect(useChatStore.getState().messages).toEqual([]);
    }
  );
});

describe('conversation message identity', () => {
  it('binds the first saved identity before live Subagent events and resets it for a new draft', async () => {
    await useConversationStore.getState().startNew();
    const address = await useConversationStore
      .getState()
      .saveCurrent([{ id: 'first', role: 'user', content: 'delegate work', timestamp: 1 }]);
    const scope = {
      workspaceId: 'global',
      workspaceGeneration: 'global',
      conversationId: address?.conversation_id ?? null,
    };
    expect(scope.conversationId).toBeTruthy();
    useSubagentRunStore.getState().ingest({
      kind: 'subagent',
      event: 'started',
      workspace_id: 'global',
      conversation_id: scope.conversationId ?? '',
      run_id: 'first-run',
      subagent_run_id: 'first-child',
      agent: 'explorer',
    });
    const children = useSubagentRunStore.getState();
    const summary = summarizeSubagents(
      Object.values(children.runs),
      scope,
      readInputForScope(children.readBinding, scope)
    );
    expect(subagentHeaderLabel(summary)).toBe('子智能体：1 运行中');
    await useConversationStore.getState().startNew();
    expect(useSubagentRunStore.getState().readBinding).toMatchObject({
      conversationId: null,
      status: 'complete',
    });
    expect(useSubagentRunStore.getState().runs).toEqual({});
  });

  it('returns the original saved address without selecting it after another conversation opens', async () => {
    const created = deferred<{ kind: string; id: string }>();
    mocks.saveConversation.mockReturnValueOnce(created.promise);
    mocks.getConversation.mockResolvedValueOnce({
      messages: [{ role: 'user', content: 'other conversation' }],
    });
    const saving = useConversationStore
      .getState()
      .saveCurrent([{ id: 'original', role: 'user', content: 'first task', timestamp: 1 }]);
    const requestedId = String(mocks.saveConversation.mock.calls[0]?.[1].id);
    expect(requestedId).not.toBe('undefined');
    await useConversationStore.getState().loadConversation('other-conversation');
    expect(useConversationStore.getState().activeId).toBe('other-conversation');
    created.resolve({ kind: 'primary', id: requestedId });
    expect(await saving).toEqual({ workspace_id: 'global', conversation_id: requestedId });
    expect(useConversationStore.getState().activeId).toBe('other-conversation');
    expect(useSubagentRunStore.getState().readBinding?.conversationId).toBe('other-conversation');
    expect(useChatStore.getState().messages.map((message) => message.content)).toEqual([
      'other conversation',
    ]);
  });

  it('retains a newer blank draft when an old first-conversation save completes', async () => {
    const created = deferred<{ kind: string; id: string }>();
    mocks.saveConversation.mockReturnValueOnce(created.promise);
    const saving = useConversationStore
      .getState()
      .saveCurrent([{ id: 'original', role: 'user', content: 'old draft', timestamp: 1 }]);
    const requestedId = String(mocks.saveConversation.mock.calls[0]?.[1].id);
    await useConversationStore.getState().startNew();
    created.resolve({ kind: 'primary', id: requestedId });
    expect(await saving).toEqual({ workspace_id: 'global', conversation_id: requestedId });
    expect(useConversationStore.getState()).toMatchObject({
      activeId: null,
      newConversationEpoch: 1,
    });
    expect(useChatStore.getState().messages).toEqual([]);
    expect(useSubagentRunStore.getState().readBinding).toMatchObject({
      conversationId: null,
      status: 'complete',
    });
  });

  it('does not adopt or bind an old creation if its identity observer opens a new draft', async () => {
    const address = await useConversationStore
      .getState()
      .saveCurrent(
        [{ id: 'first', role: 'user', content: 'old draft', timestamp: 1 }],
        () => void useConversationStore.getState().startNew()
      );
    expect(address?.conversation_id).toBeTruthy();
    expect(useConversationStore.getState().activeId).toBeNull();
    expect(useSubagentRunStore.getState().readBinding).toMatchObject({
      conversationId: null,
      status: 'complete',
    });
  });

  it('selects its own first conversation and returns its confirmed address normally', async () => {
    const address = await useConversationStore
      .getState()
      .saveCurrent([{ id: 'normal', role: 'user', content: 'normal first draft', timestamp: 1 }]);
    const requestedId = String(mocks.saveConversation.mock.calls[0]?.[1].id);
    expect(address).toEqual({ workspace_id: 'global', conversation_id: requestedId });
    expect(useConversationStore.getState().activeId).toBe(requestedId);
  });

  it('notifies its original sender of the canonical address before selecting the first conversation', async () => {
    const onCreated = vi.fn(() => {
      expect(useConversationStore.getState().activeId).toBeNull();
    });
    const address = await useConversationStore
      .getState()
      .saveCurrent(
        [{ id: 'normal', role: 'user', content: 'normal first draft', timestamp: 1 }],
        onCreated
      );

    expect(onCreated).toHaveBeenCalledExactlyOnceWith(address);
    expect(useConversationStore.getState().activeId).toBe(address?.conversation_id);
  });

  it('returns the successful canonical save even if the identity observer throws', async () => {
    const onCreated = vi.fn(() => {
      throw new Error('view observer failed');
    });
    const address = await useConversationStore
      .getState()
      .saveCurrent(
        [{ id: 'normal', role: 'user', content: 'normal first draft', timestamp: 1 }],
        onCreated
      );
    const requestedId = String(mocks.saveConversation.mock.calls[0]?.[1].id);

    expect(address).toEqual({ workspace_id: 'global', conversation_id: requestedId });
    expect(useConversationStore.getState().activeId).toBe(requestedId);
    expect(mocks.saveConversation).toHaveBeenCalledTimes(1);
  });

  it('persists the assistant message id used by TaskRuntime root_message_id', () => {
    const messages: ChatMessage[] = [
      {
        id: 'assistant-turn-1',
        role: 'assistant',
        content: 'result',
        timestamp: 1,
      },
    ];

    expect(chatMessagesToSaved(messages)[0]?.message_id).toBe('assistant-turn-1');
  });

  it('restores the current canonical persisted message identity', () => {
    const persisted = {
      created_at: '2026-10-28T00:00:00Z',
      message_id: 'assistant-turn-1',
      role: 'assistant',
      content: '',
    };

    expect(restoredMessageId('conversation-1', 2, persisted)).toBe('assistant-turn-1');
  });

  it('does not duplicate pasted or oversized attachment bodies in UI persistence', () => {
    const largeUrl = `data:text/plain;base64,${'A'.repeat(70 * 1024)}`;
    const messages: ChatMessage[] = [
      {
        id: 'user-turn-1',
        role: 'user',
        content: '(附件)',
        timestamp: 1,
        attachments: [
          {
            name: 'pasted-text-1.txt',
            mime_type: 'text/plain',
            url: 'data:text/plain;base64,cGFzdGU=',
            size: 5,
            source: 'paste',
          },
          {
            name: 'large.log',
            mime_type: 'text/plain',
            url: largeUrl,
            size: 70 * 1024,
            source: 'upload',
          },
          {
            name: 'small.txt',
            mime_type: 'text/plain',
            url: 'data:text/plain;base64,c21hbGw=',
            size: 5,
            source: 'upload',
          },
          {
            name: 'screenshot.png',
            mime_type: 'image/png',
            url: 'data:image/png;base64,aW1hZ2U=',
            size: 5,
            source: 'paste',
          },
        ],
      },
    ];

    const attachments = chatMessagesToSaved(messages)[0]?.attachments;
    expect(attachments?.map((attachment) => attachment.url)).toEqual([
      '',
      '',
      'data:text/plain;base64,c21hbGw=',
      'data:image/png;base64,aW1hZ2U=',
    ]);
    expect(attachments?.map((attachment) => attachment.source)).toEqual([
      'paste',
      'upload',
      'upload',
      'paste',
    ]);
  });

  it('clears loading state when a pending conversation load is interrupted by a new chat', async () => {
    const pendingRecord = deferred<{ messages: SavedMessage[] }>();
    mocks.getConversation.mockReturnValueOnce(pendingRecord.promise);

    const load = useConversationStore.getState().loadConversation('conversation-1');
    expect(useConversationStore.getState().isLoading).toBe(true);

    await useConversationStore.getState().startNew();
    pendingRecord.resolve({ messages: [] });
    expect(await load).toBe(false);

    expect(useConversationStore.getState()).toMatchObject({ activeId: null, isLoading: false });
    expect(mocks.restoreConversation).not.toHaveBeenCalled();
  });

  it('keeps an in-flight conversation load alive while the Side status list refreshes', async () => {
    selectWorkspaceOne();
    const pendingRecord = deferred<{ messages: SavedMessage[] }>();
    const pendingList = deferred<never[]>();
    mocks.getConversation.mockReturnValueOnce(pendingRecord.promise);
    mocks.listConversations.mockReturnValueOnce(pendingList.promise);
    useConversationStore.setState({ workspaceId: 'workspace-1' });

    const load = useConversationStore.getState().loadConversation('side-1');
    const refresh = useConversationStore.getState().init('workspace-1');
    pendingRecord.resolve({ messages: [] });
    expect(await load).toBe(true);

    expect(useConversationStore.getState()).toMatchObject({
      activeId: 'side-1',
      isLoading: false,
    });
    pendingList.resolve([]);
    await refresh;
  });

  it('loads conversation metadata in bounded pages and appends without duplicate rows', async () => {
    selectWorkspaceOne();
    const items = Array.from({ length: 75 }, (_, index) => ({
      conversation_id: `conversation-${index}`,
      title: `Conversation ${index}`,
      created_at: '2026-10-08T00:00:00Z',
      updated_at: new Date(75 - index).toISOString(),
      archived: false,
    }));
    mocks.listConversations.mockResolvedValue(items);

    await useConversationStore.getState().init('workspace-1');
    expect(useConversationStore.getState().conversations).toHaveLength(50);
    expect(useConversationStore.getState().conversationListNextOffset).toBe(50);

    await useConversationStore.getState().loadMoreConversations();
    expect(useConversationStore.getState().conversations).toHaveLength(75);
    expect(useConversationStore.getState().conversationListNextOffset).toBeNull();
    expect(
      useConversationStore.getState().conversations.map((conversation) => conversation.id)
    ).toHaveLength(new Set(items.map((item) => item.conversation_id)).size);
    expect(mocks.listConversationPage).toHaveBeenNthCalledWith(1, 'workspace-1', 0, 50);
    expect(mocks.listConversationPage).toHaveBeenNthCalledWith(2, 'workspace-1', 50, 50);
  });

  it('opens a blank conversation immediately without resetting a running conversation agent', async () => {
    const pendingUpdate = deferred<undefined>();
    mocks.updateConversation.mockReturnValueOnce(pendingUpdate.promise);
    useConversationStore.setState({ activeId: 'conversation-running' });
    useChatStore.getState().addUserMessage('keep this conversation running');

    const startNew = useConversationStore.getState().startNew();

    expect(useConversationStore.getState()).toMatchObject({
      activeId: null,
      newConversationEpoch: 1,
      isLoading: false,
    });
    expect(useChatStore.getState().messages).toEqual([]);
    expect(mocks.resetSession).not.toHaveBeenCalled();

    pendingUpdate.resolve(undefined);
    await startNew;
  });

  it('activates only the canonical branch returned by the backend', async () => {
    useConversationStore.setState({
      activeId: 'conversation-1',
      conversations: [],
      isLoading: false,
    });

    useChatStore.setState({
      messages: [
        { id: 'source-user', role: 'user', content: 'canonical user prompt', timestamp: 1 },
      ],
    });
    mocks.getConversation.mockResolvedValueOnce({ messages: [] });
    const result = await useConversationStore.getState().branchCurrent('source-user');

    expect(mocks.branchConversation).toHaveBeenCalledWith(
      { workspaceId: 'global', workspaceGeneration: 'global' },
      'conversation-1',
      { kind: 'live', message_id: 'source-user' }
    );
    expect(result).toEqual({
      id: 'branch-1',
      targetContent: 'canonical user prompt',
      canSend: expect.any(Function),
    });
    expect(useConversationStore.getState().activeId).toBe('branch-1');
    expect(result.canSend()).toBe(true);
    useConversationStore.setState({
      newConversationEpoch: useConversationStore.getState().newConversationEpoch + 1,
    });
    expect(result.canSend()).toBe(false);
  });

  it('lists an ordinary fork beside its source and opens its committed reply', async () => {
    useConversationStore.setState({ activeId: 'conversation-1' });
    mocks.listConversations.mockResolvedValueOnce(
      ['conversation-1', 'branch-1'].map((id) => ({
        conversation_id: id,
        title: id === 'branch-1' ? 'Original (branch)' : 'Original',
        message_count: 2,
        created_at: '2026-10-08T00:00:00Z',
        updated_at: '2026-10-08T00:00:00Z',
        archived: false,
        side_conversation: null,
      }))
    );
    mocks.getConversation.mockResolvedValueOnce({
      messages: [
        { role: 'user', content: 'original question' },
        { role: 'assistant', content: 'selected reply' },
      ],
    });

    const id = await useConversationStore.getState().forkCurrent(forkRequest());

    expect(id).toMatchObject({ id: 'branch-1', opened: true });
    expect(mocks.branchConversation).toHaveBeenCalledWith(
      { workspaceId: 'global', workspaceGeneration: 'global' },
      'conversation-1',
      forkRequest().preparation.anchor,
      true,
      forkRequest()
    );
    expect(useConversationStore.getState().conversations.map((item) => item.id)).toEqual([
      'conversation-1',
      'branch-1',
    ]);
    expect(useConversationStore.getState().sideConversations).toEqual([]);
    expect(useConversationStore.getState().activeId).toBe('branch-1');
    expect(useChatStore.getState().messages.map((item) => item.content)).toEqual([
      'original question',
      'selected reply',
    ]);
    expect(mocks.restoreConversation).toHaveBeenCalledWith(
      { workspaceId: 'global', workspaceGeneration: 'global' },
      'branch-1',
      'snapshot-branch-1'
    );
  });

  it('does not replace a newer conversation selection when Fork completes late', async () => {
    const response = deferred<ReturnType<typeof forkReceipt>>();
    mocks.branchConversation.mockReturnValueOnce(response.promise);
    useConversationStore.setState({ activeId: 'conversation-1' });
    const forking = useConversationStore.getState().forkCurrent(forkRequest());
    useConversationStore.setState({ activeId: 'conversation-2' });
    response.resolve(forkReceipt());
    await forking;
    expect(useConversationStore.getState().activeId).toBe('conversation-2');
    expect(mocks.getConversation).not.toHaveBeenCalled();
  });

  it('keeps a cancelled observer or newer page from opening a completed Fork', async () => {
    useConversationStore.setState({ activeId: 'conversation-1' });
    const response = deferred<ReturnType<typeof forkReceipt>>();
    mocks.branchConversation.mockReturnValueOnce(response.promise);
    let currentPage = true;
    const forking = useConversationStore.getState().forkCurrent(forkRequest(), () => currentPage);
    currentPage = false;
    response.resolve(forkReceipt());
    expect(await forking).toMatchObject({ id: 'branch-1', opened: false });
    expect(mocks.getConversation).not.toHaveBeenCalled();
    expect(useConversationStore.getState().activeId).toBe('conversation-1');
    await expect(
      useConversationStore.getState().forkCurrent(forkRequest(), () => false)
    ).resolves.toMatchObject({ opened: false });
    expect(mocks.getConversation).not.toHaveBeenCalled();
  });

  it('retains partial workspace facts without opening or deleting them', async () => {
    useConversationStore.setState({ activeId: 'conversation-1' });
    const workspace = {
      id: 'new-workspace',
      name: '保留的空间',
      root: '/product/new',
      created_at: '2026-10-27T00:00:00Z',
      last_active: '2026-10-27T00:00:00Z',
      kind: { type: 'code' },
      metadata: { tags: [], project_location: { kind: 'local' as const, path: '/product/new' } },
      product_data_generation: 'new-generation',
    };
    mocks.listWorkspaces.mockResolvedValueOnce({ workspaces: [workspace], count: 1 });
    mocks.branchConversation.mockResolvedValueOnce({
      ...forkReceipt(),
      success: false,
      imported: false,
      id: null,
      workspace,
      workspace_id: workspace.id,
      workspace_generation: workspace.product_data_generation,
      error: '原文迁移失败',
    });
    const result = await useConversationStore.getState().forkCurrent(forkRequest());
    expect(result).toMatchObject({
      opened: false,
      workspace,
      error: '原文迁移失败',
    });
    expect(useWorkspaceStore.getState().workspaces).toContainEqual(workspace);
    expect(useConversationStore.getState().activeId).toBe('conversation-1');
    expect(mocks.getConversation).not.toHaveBeenCalled();
  });

  it('does not replace a reopened target generation with a late fork resource receipt', async () => {
    useConversationStore.setState({ activeId: 'conversation-1' });
    const workspace = {
      id: 'reopened-target',
      name: '当前新代际',
      root: '/product/current',
      created_at: '2026-10-27T00:00:00Z',
      last_active: '2026-10-27T00:00:00Z',
      kind: { type: 'code' },
      metadata: {
        tags: [],
        project_location: { kind: 'local' as const, path: '/product/current' },
      },
      product_data_generation: 'current-generation',
    };
    useWorkspaceStore.setState({ workspaces: [workspace] });
    const stale = {
      ...workspace,
      name: '旧回执',
      product_data_generation: 'retired-generation',
    };
    mocks.branchConversation.mockResolvedValueOnce({
      ...forkReceipt(),
      success: false,
      imported: false,
      id: null,
      workspace: stale,
      workspace_id: stale.id,
      workspace_generation: stale.product_data_generation,
      error: '历史复制未完成',
    });
    const receipt = await useConversationStore.getState().forkCurrent(forkRequest());
    expect(receipt).toMatchObject({ opened: false, workspace: stale });
    expect(useWorkspaceStore.getState().workspaces).toEqual([workspace]);
    expect(mocks.getConversation).not.toHaveBeenCalled();
  });

  it('does not switch to a successor target generation after a successful old fork receipt', async () => {
    const switchTo = useWorkspaceStore.getState().switchTo;
    const switching = vi.fn();
    const workspace = {
      id: 'reopened-success',
      name: '真实新目标',
      root: '/product/current',
      created_at: '2026-10-27T00:00:00Z',
      last_active: '2026-10-27T00:00:00Z',
      kind: { type: 'code' },
      metadata: {
        tags: [],
        project_location: { kind: 'local' as const, path: '/product/current' },
      },
      product_data_generation: 'current-generation',
    };
    const stale = { ...workspace, product_data_generation: 'old-generation' };
    useConversationStore.setState({ activeId: 'conversation-1' });
    useWorkspaceStore.setState({ workspaces: [workspace], switchTo: switching });
    const request = forkRequest();
    request.destination = 'new_worktree';
    mocks.branchConversation.mockResolvedValueOnce({
      ...forkReceipt(),
      destination: 'new_worktree',
      workspace: stale,
      workspace_id: stale.id,
      workspace_generation: stale.product_data_generation,
    });
    try {
      const receipt = await useConversationStore.getState().forkCurrent(request);
      expect(receipt).toMatchObject({ success: true, opened: false });
      expect(switching).not.toHaveBeenCalled();
      expect(useWorkspaceStore.getState().workspaces).toEqual([workspace]);
      expect(mocks.getConversation).not.toHaveBeenCalled();
    } finally {
      useWorkspaceStore.setState({ switchTo });
    }
  });

  it('does not resurrect a target deleted from the canonical registry after a fork receipt', async () => {
    useConversationStore.setState({ activeId: 'conversation-1' });
    const workspace = {
      id: 'deleted-target',
      name: '旧资源',
      root: '/product/deleted',
      created_at: '',
      last_active: '',
      kind: { type: 'code' },
      metadata: {
        tags: [],
        project_location: { kind: 'local' as const, path: '/product/deleted' },
      },
      product_data_generation: 'old-generation',
    };
    mocks.branchConversation.mockResolvedValueOnce({
      ...forkReceipt(),
      workspace,
      workspace_id: workspace.id,
      workspace_generation: workspace.product_data_generation,
    });
    mocks.listWorkspaces.mockResolvedValueOnce({ workspaces: [], count: 0 });
    expect(await useConversationStore.getState().forkCurrent(forkRequest())).toMatchObject({
      opened: false,
      workspace,
    });
    expect(useWorkspaceStore.getState().workspaces).toEqual([]);
    expect(mocks.getConversation).not.toHaveBeenCalled();
  });

  it('rejects a mismatched source generation before any creation', async () => {
    useConversationStore.setState({ activeId: 'conversation-1' });
    const request = forkRequest();
    request.preparation.workspace_generation = 'stale-generation';
    await expect(useConversationStore.getState().forkCurrent(request)).rejects.toThrow(
      '来源已变化'
    );
    expect(mocks.branchConversation).not.toHaveBeenCalled();
  });

  it('opens the exact new workspace and imported idle conversation through the original switch', async () => {
    const switchTo = useWorkspaceStore.getState().switchTo;
    const workspace = {
      id: 'new-workspace',
      name: '独立空间',
      root: '/product/new',
      created_at: '2026-10-27T00:00:00Z',
      last_active: '2026-10-27T00:00:00Z',
      kind: { type: 'code' },
      metadata: { tags: [], project_location: { kind: 'local' as const, path: '/product/new' } },
      product_data_generation: 'target-generation',
    };
    const request = forkRequest();
    request.destination = 'new_worktree';
    useConversationStore.setState({ activeId: 'conversation-1' });
    mocks.listWorkspaces.mockResolvedValueOnce({ workspaces: [workspace], count: 1 });
    mocks.branchConversation.mockResolvedValueOnce({
      ...forkReceipt(),
      destination: 'new_worktree',
      workspace,
      workspace_id: workspace.id,
      workspace_generation: workspace.product_data_generation,
    });
    mocks.getConversation.mockResolvedValueOnce({
      messages: [
        { role: 'user', content: '源问题' },
        { role: 'assistant', content: '完整回复' },
      ],
    });
    const switching = vi.fn(async (id: string) => {
      useConversationStore.getState().detachForWorkspace('global');
      useWorkspaceStore.setState({ current: workspace });
      await useConversationStore.getState().init(id);
    });
    useWorkspaceStore.setState({ switchTo: switching });
    try {
      const receipt = await useConversationStore.getState().forkCurrent(request);
      expect(receipt).toMatchObject({
        opened: true,
        workspace_id: workspace.id,
        id: 'branch-1',
      });
      expect(switching).toHaveBeenCalledExactlyOnceWith(
        workspace.id,
        undefined,
        workspace.product_data_generation
      );
      expect(mocks.getConversation).toHaveBeenCalledWith(workspace.id, 'branch-1', {
        limit: 50,
        workspaceGeneration: workspace.product_data_generation,
      });
      expect(mocks.restoreConversation).toHaveBeenCalledWith(
        { workspaceId: workspace.id, workspaceGeneration: workspace.product_data_generation },
        'branch-1',
        'snapshot-branch-1'
      );
      expect(useConversationStore.getState().activeId).toBe('branch-1');
    } finally {
      useWorkspaceStore.setState({ switchTo });
    }
  });

  it('keeps a created target when switching fails and never reports it as uncreated', async () => {
    const switchTo = useWorkspaceStore.getState().switchTo;
    const workspace = {
      id: 'new-workspace',
      name: '尚未打开',
      root: '/product/new',
      created_at: '2026-10-27T00:00:00Z',
      last_active: '2026-10-27T00:00:00Z',
      kind: { type: 'code' },
      metadata: { tags: [], project_location: { kind: 'local' as const, path: '/product/new' } },
      product_data_generation: 'target-generation',
    };
    const request = forkRequest();
    request.destination = 'new_worktree';
    useConversationStore.setState({ activeId: 'conversation-1' });
    mocks.listWorkspaces.mockResolvedValueOnce({ workspaces: [workspace], count: 1 });
    mocks.branchConversation.mockResolvedValueOnce({
      ...forkReceipt(),
      destination: 'new_worktree',
      workspace,
      workspace_id: workspace.id,
      workspace_generation: workspace.product_data_generation,
    });
    useWorkspaceStore.setState({
      switchTo: vi.fn().mockRejectedValue(new Error('真实目标连接已断开')),
    });
    try {
      expect(await useConversationStore.getState().forkCurrent(request)).toMatchObject({
        success: true,
        imported: true,
        opened: false,
        workspace,
        open_error: '真实目标连接已断开',
      });
      expect(useWorkspaceStore.getState().workspaces).toContainEqual(workspace);
      expect(mocks.getConversation).not.toHaveBeenCalled();
    } finally {
      useWorkspaceStore.setState({ switchTo });
    }
  });

  it('does not publish a fork whose observer closes during history hydration', async () => {
    useConversationStore.setState({ activeId: 'conversation-1' });
    const sourceMessages: ChatMessage[] = [
      {
        id: 'original',
        role: 'assistant',
        content: '保留原历史',
        timestamp: 1,
      },
    ];
    useChatStore.getState().replaceMessages(sourceMessages);
    mocks.getConversation.mockResolvedValueOnce({
      messages: [
        { role: 'user', content: '源问题' },
        { role: 'assistant', content: '复制回复' },
      ],
    });
    const restoration = deferred<void>();
    mocks.restoreConversation.mockReturnValueOnce(restoration.promise);
    let observing = true;
    const forking = useConversationStore.getState().forkCurrent(forkRequest(), () => observing);
    await waitFor(() =>
      expect(mocks.restoreConversation).toHaveBeenCalledWith(
        { workspaceId: 'global', workspaceGeneration: 'global' },
        'branch-1',
        'snapshot-branch-1'
      )
    );
    observing = false;
    restoration.resolve(undefined);
    expect(await forking).toMatchObject({ opened: false });
    expect(useConversationStore.getState().activeId).toBe('conversation-1');
    expect(useConversationStore.getState().isLoading).toBe(false);
    expect(useChatStore.getState().messages).toEqual(sourceMessages);
  });

  it('preserves the source selection and transcript when Fork fails', async () => {
    mocks.branchConversation.mockRejectedValueOnce(new Error('source turn is active'));
    useConversationStore.setState({ activeId: 'conversation-1' });
    useChatStore
      .getState()
      .replaceMessages([{ id: 'reply', role: 'assistant', content: 'original', timestamp: 1 }]);
    await expect(useConversationStore.getState().forkCurrent(forkRequest())).rejects.toThrow(
      'source turn is active'
    );
    expect(useConversationStore.getState().activeId).toBe('conversation-1');
    expect(useChatStore.getState().messages.at(0)?.content).toBe('original');
  });

  it('creates a Side Conversation under the active primary and opens the canonical child', async () => {
    selectWorkspaceOne();
    mocks.createSideConversation.mockResolvedValueOnce({
      creation: {
        duplicate: false,
        entry: {
          group_id: 'side-group-1',
          workspace_id: 'workspace-1',
          parent_conversation_id: 'conversation-1',
          conversation_id: 'side-1',
          title: 'Explore tests',
          model_id: 'provider:model',
          snapshot_message_count: 2,
          snapshot_last_message_id: 2,
          created_at: '2026-09-15T00:00:00Z',
          updated_at: '2026-09-15T00:00:00Z',
          degraded: false,
          status: 'queued',
          unread_count: 0,
          launch_error: null,
        },
      },
      first_turn: { kind: 'started', message_key: 'side-start-1', root_turn_id: 'side-start-1' },
      initial_prompt: 'Explore the test strategy',
      launch_error: null,
    });
    mocks.getConversation.mockResolvedValueOnce({ messages: [] });
    useConversationStore.setState({
      workspaceId: 'workspace-1',
      activeId: 'conversation-1',
      conversations: [],
      sideConversations: [],
    });

    let acknowledgement: unknown;
    const onCreated = vi.fn((canProject: () => boolean) => {
      acknowledgement = {
        canProject: canProject(),
        activeId: useConversationStore.getState().activeId,
      };
    });
    const created = await useConversationStore.getState().createSideConversation({
      requestId: 'request-1',
      prompt: 'Explore the test strategy',
      title: 'Explore tests',
      modelId: 'provider:model',
      onCreated,
    });

    expect(onCreated).toHaveBeenCalledOnce();
    expect(acknowledgement).toEqual({ canProject: true, activeId: 'conversation-1' });
    expect(mocks.createSideConversation).toHaveBeenCalledWith(
      expect.objectContaining({
        workspace_id: 'workspace-1',
        parent_conversation_id: 'conversation-1',
        request_id: 'request-1',
        prompt: 'Explore the test strategy',
        title: 'Explore tests',
        model_id: 'provider:model',
      })
    );
    expect(created.conversation_id).toBe('side-1');
    expect(useConversationStore.getState().activeId).toBe('side-1');
    expect(useChatStore.getState().messages).toEqual([
      expect.objectContaining({
        id: 'side-start-1',
        role: 'user',
        content: 'Explore the test strategy',
      }),
    ]);
  });

  it('does not duplicate a fast completed initial prompt restored with its stable identity', async () => {
    selectWorkspaceOne();
    mocks.createSideConversation.mockResolvedValueOnce({
      creation: { duplicate: false, entry: sideEntry() },
      first_turn: {
        kind: 'completed',
        message_key: 'side-start:side-group-1',
        root_turn_id: 'side-start:side-group-1',
      },
      initial_prompt: 'Explore the test strategy',
      launch_error: null,
    });
    mocks.getConversation.mockResolvedValueOnce({
      messages: [
        {
          message_id: 'side-start:side-group-1',
          role: 'user',
          content: 'Explore the test strategy',
        },
        { role: 'assistant', content: 'Finished quickly' },
      ],
    });
    useConversationStore.setState({
      workspaceId: 'workspace-1',
      activeId: 'conversation-1',
      conversations: [],
      sideConversations: [],
    });

    await useConversationStore.getState().createSideConversation({
      requestId: 'request-fast',
      prompt: 'Explore the test strategy',
    });

    expect(
      useChatStore
        .getState()
        .messages.filter((message) => message.content === 'Explore the test strategy')
    ).toHaveLength(1);
  });

  it('does not duplicate the canonical prompt when a lost create response is retried', async () => {
    selectWorkspaceOne();
    mocks.createSideConversation.mockResolvedValueOnce({
      creation: { duplicate: true, entry: sideEntry() },
      first_turn: {
        kind: 'completed',
        message_key: 'side-start:side-group-1',
        root_turn_id: 'side-start:side-group-1',
      },
      initial_prompt: 'Explore the test strategy',
      launch_error: null,
    });
    mocks.getConversation.mockResolvedValueOnce({
      messages: [
        {
          message_id: 'side-start:side-group-1',
          role: 'user',
          content: 'Explore the test strategy',
        },
        { role: 'assistant', content: 'Recovered result' },
      ],
    });
    useConversationStore.setState({
      workspaceId: 'workspace-1',
      activeId: 'conversation-1',
      conversations: [],
      sideConversations: [],
    });

    await useConversationStore.getState().createSideConversation({
      requestId: 'request-lost-response',
      prompt: 'Explore the test strategy',
    });

    expect(mocks.createSideConversation).toHaveBeenCalledTimes(1);
    expect(
      useChatStore
        .getState()
        .messages.filter((message) => message.content === 'Explore the test strategy')
    ).toHaveLength(1);
  });

  it('rejects nested Side Conversation creation before calling the backend', async () => {
    useConversationStore.setState({
      workspaceId: 'workspace-1',
      activeId: 'side-1',
      sideConversations: [
        {
          group_id: 'side-group-1',
          workspace_id: 'workspace-1',
          parent_conversation_id: 'conversation-1',
          conversation_id: 'side-1',
          title: 'Existing side',
          model_id: null,
          snapshot_message_count: 0,
          snapshot_last_message_id: null,
          created_at: '2026-09-15T00:00:00Z',
          updated_at: '2026-09-15T00:00:00Z',
          degraded: false,
          status: 'idle',
          unread_count: 0,
          launch_error: null,
        },
      ],
    });

    await expect(
      useConversationStore
        .getState()
        .createSideConversation({ requestId: 'nested-request', prompt: 'nested' })
    ).rejects.toThrow('cannot create nested');
    expect(mocks.createSideConversation).not.toHaveBeenCalled();
  });

  it('keeps a late Side creation receipt from opening over a different selected conversation', async () => {
    const onCreated = vi.fn();
    const response = deferred<{
      creation: { duplicate: boolean; entry: ReturnType<typeof sideEntry> };
      first_turn: null;
      initial_prompt: string;
      launch_error: null;
    }>();
    mocks.createSideConversation.mockReturnValueOnce(response.promise);
    useConversationStore.setState({ workspaceId: 'workspace-1', activeId: 'conversation-1' });
    const creating = useConversationStore.getState().createSideConversation({
      requestId: 'request-late-side',
      prompt: '保留原支线意图',
      onCreated,
    });
    useConversationStore.setState({ activeId: 'another-conversation' });
    useChatStore.getState().addUserMessage('新页面内容');
    response.resolve({
      creation: { duplicate: false, entry: sideEntry() },
      first_turn: null,
      initial_prompt: '保留原支线意图',
      launch_error: null,
    });
    await expect(creating).resolves.toMatchObject({ conversation_id: 'side-1' });
    expect(useConversationStore.getState().activeId).toBe('another-conversation');
    expect(useChatStore.getState().messages.at(-1)?.content).toBe('新页面内容');
    expect(mocks.getConversation).not.toHaveBeenCalled();
    expect(onCreated).not.toHaveBeenCalled();
  });

  it('reloads the active Side Conversation after changing its model', async () => {
    selectWorkspaceOne();
    mocks.updateSideConversationModel.mockResolvedValueOnce({ success: true });
    mocks.getConversation.mockResolvedValueOnce({ messages: [] });
    useConversationStore.setState({
      workspaceId: 'workspace-1',
      activeId: 'side-1',
      sideConversations: [
        {
          group_id: 'side-group-1',
          workspace_id: 'workspace-1',
          parent_conversation_id: 'conversation-1',
          conversation_id: 'side-1',
          title: 'Existing side',
          model_id: 'provider:old',
          snapshot_message_count: 0,
          snapshot_last_message_id: null,
          created_at: '2026-09-15T00:00:00Z',
          updated_at: '2026-09-15T00:00:00Z',
          degraded: false,
          status: 'idle',
          unread_count: 0,
          launch_error: null,
        },
      ],
    });

    await useConversationStore.getState().updateSideConversationModel('side-1', 'provider:new');

    expect(mocks.updateSideConversationModel).toHaveBeenCalledWith(
      'workspace-1',
      'side-1',
      'provider:new'
    );
    expect(mocks.getConversation).toHaveBeenCalledWith('workspace-1', 'side-1', {
      limit: 50,
      workspaceGeneration: 'workspace-1',
    });
    expect(mocks.restoreConversation).not.toHaveBeenCalled();
    expect(
      await ensureConversationReady({
        workspaceId: 'workspace-1',
        workspaceGeneration: 'workspace-1',
      })
    ).toBe(true);
    expect(mocks.restoreConversation).toHaveBeenCalledWith(
      { workspaceId: 'workspace-1', workspaceGeneration: 'workspace-1' },
      'side-1',
      'snapshot-side-1'
    );
    expect(useConversationStore.getState().sideConversations[0]?.model_id).toBe('provider:new');
  });

  it('renames a Side Conversation through the shared conversation update contract', async () => {
    selectWorkspaceOne();
    useConversationStore.setState({
      workspaceId: 'workspace-1',
      activeId: 'side-1',
      conversations: [
        {
          id: 'side-1',
          title: 'Old title',
          lastMessage: '',

          createdAt: 1,
          updatedAt: 2,
          workspaceId: 'workspace-1',
        },
      ],
      sideConversations: [
        {
          group_id: 'side-group-1',
          workspace_id: 'workspace-1',
          parent_conversation_id: 'conversation-1',
          conversation_id: 'side-1',
          title: 'Old title',
          model_id: null,
          snapshot_message_count: 1,
          snapshot_last_message_id: 1,
          created_at: '2026-09-15T00:00:00Z',
          updated_at: '2026-09-15T00:00:00Z',
          degraded: false,
          status: 'idle',
          unread_count: 0,
          launch_error: null,
        },
      ],
    });

    await useConversationStore.getState().renameConversation('side-1', 'New title');

    expect(mocks.updateConversation).toHaveBeenCalledWith(
      'workspace-1',
      'side-1',
      { title: 'New title' },
      useWorkspaceStore.getState().current?.product_data_generation
    );
    expect(useConversationStore.getState().conversations[0]?.title).toBe('New title');
    expect(useConversationStore.getState().sideConversations[0]?.title).toBe('New title');
    mocks.listConversations.mockResolvedValueOnce([]);
    await useConversationStore
      .getState()
      .saveCurrent([{ id: 'input', role: 'user', content: '原始输入', timestamp: 1 }]);
    expect(mocks.updateConversation).toHaveBeenCalledTimes(1);
  });

  it('retries a failed initial prompt and reopens the Side Conversation', async () => {
    selectWorkspaceOne();
    mocks.getConversation.mockResolvedValueOnce({ messages: [] });
    useConversationStore.setState({
      workspaceId: 'workspace-1',
      activeId: 'conversation-1',
      sideConversations: [
        {
          group_id: 'side-group-1',
          workspace_id: 'workspace-1',
          parent_conversation_id: 'conversation-1',
          conversation_id: 'side-1',
          title: 'Failed side',
          model_id: null,
          snapshot_message_count: 1,
          snapshot_last_message_id: 1,
          created_at: '2026-09-15T00:00:00Z',
          updated_at: '2026-09-15T00:00:00Z',
          degraded: false,
          status: 'failed',
          unread_count: 0,
          launch_error: 'model unavailable',
        },
      ],
    });

    await useConversationStore.getState().retrySideConversation('side-1');

    expect(mocks.retrySideConversation).toHaveBeenCalledWith('workspace-1', 'side-1');
    expect(mocks.getConversation).toHaveBeenCalledWith('workspace-1', 'side-1', {
      limit: 50,
      workspaceGeneration: 'workspace-1',
    });
    expect(useConversationStore.getState().activeId).toBe('side-1');
  });

  it('publishes a running hint so lifecycle polling starts for a later Side turn', () => {
    useConversationStore.setState({
      sideConversations: [
        {
          group_id: 'side-group-1',
          workspace_id: 'workspace-1',
          parent_conversation_id: 'conversation-1',
          conversation_id: 'side-1',
          title: 'Side',
          model_id: null,
          snapshot_message_count: 1,
          snapshot_last_message_id: 1,
          created_at: '2026-09-15T00:00:00Z',
          updated_at: '2026-09-15T00:00:00Z',
          degraded: false,
          status: 'completed',
          unread_count: 0,
          launch_error: null,
        },
      ],
    });

    useConversationStore.getState().noteSideConversationTurnStarted('side-1');

    expect(useConversationStore.getState().sideConversations[0]?.status).toBe('running');
  });

  it('persists the viewed marker when the active Side receives a newer unread projection', async () => {
    useConversationStore.setState({ workspaceId: 'workspace-1', activeId: 'side-1' });
    mocks.listConversations.mockResolvedValueOnce([
      {
        id: 1,
        conversation_id: 'side-1',
        title: 'Visible side',
        message_count: 2,
        created_at: '2026-09-15T00:00:00Z',
        updated_at: '2026-09-15T00:01:00Z',
        side_conversation: {
          group_id: 'side-group-1',
          workspace_id: 'workspace-1',
          parent_conversation_id: 'conversation-1',
          conversation_id: 'side-1',
          title: 'Visible side',
          model_id: null,
          snapshot_message_count: 1,
          snapshot_last_message_id: 1,
          created_at: '2026-09-15T00:00:00Z',
          updated_at: '2026-09-15T00:01:00Z',
          degraded: false,
          status: 'completed' as const,
          unread_count: 1,
          launch_error: null,
        },
      },
    ]);

    await useConversationStore.getState().init('workspace-1');

    expect(useConversationStore.getState().sideConversations[0]?.unread_count).toBe(0);
    expect(mocks.markSideConversationViewed).toHaveBeenCalledWith('workspace-1', 'side-1');
  });

  it('archives and restores conversations through the workspace-scoped application API', async () => {
    useConversationStore.setState({
      workspaceId: 'workspace-1',
      conversations: [
        {
          id: 'conversation-1',
          title: 'First',
          lastMessage: '',

          createdAt: 1,
          updatedAt: 2,
          workspaceId: 'workspace-1',
        },
      ],
    });

    await useConversationStore.getState().archiveConversation('conversation-1');
    expect(useConversationStore.getState().conversations[0]?.archived).toBe(true);
    expect(mocks.setArchived).toHaveBeenCalledWith('workspace-1', 'conversation-1', true);

    await useConversationStore.getState().restoreConversation('conversation-1');
    expect(useConversationStore.getState().conversations[0]?.archived).toBe(false);
    expect(mocks.setArchived).toHaveBeenLastCalledWith('workspace-1', 'conversation-1', false);
  });

  it('deletes through the backend before removing the local conversation projection', async () => {
    mocks.deleteConversation.mockResolvedValueOnce({ cleanup_pending: false });
    useConversationStore.setState({
      workspaceId: 'workspace-1',
      activeId: null,
      conversations: [
        {
          id: 'conversation-1',
          title: 'First',
          lastMessage: '',

          createdAt: 1,
          updatedAt: 2,
          workspaceId: 'workspace-1',
        },
      ],
    });

    await useConversationStore.getState().deleteConversation('conversation-1');

    expect(mocks.deleteConversation).toHaveBeenCalledWith('workspace-1', 'conversation-1');
    expect(useConversationStore.getState().conversations).toEqual([]);
  });

  it('keeps the failed row and rethrows the native delete error', async () => {
    selectWorkspaceOne();
    const failure = new Error('conversation deletion database failed');
    mocks.deleteConversation.mockRejectedValueOnce(failure);
    useConversationStore.setState({
      workspaceId: 'workspace-1',
      activeId: null,
      conversations: [
        {
          id: 'conversation-1',
          title: 'First',
          lastMessage: '',
          createdAt: 1,
          updatedAt: 2,
          workspaceId: 'workspace-1',
        },
      ],
    });

    await expect(useConversationStore.getState().deleteConversation('conversation-1')).rejects.toBe(
      failure
    );
    expect(useConversationStore.getState().conversations).toHaveLength(1);
    expect(useToastStore.getState().toasts.at(-1)?.message).toContain(
      'conversation deletion database failed'
    );
  });

  it.each(['workspace', 'same-id-generation', 'same-view-epoch'] as const)(
    'keeps a new same-ID conversation projection when the original delete returns after %s changes',
    async (transition) => {
      selectWorkspaceOne();
      const originalWorkspace = useWorkspaceStore.getState().current;
      if (!originalWorkspace) throw new Error('original workspace fixture missing');
      useConversationStore.setState({
        workspaceId: 'workspace-1',
        activeId: 'conversation-1',
        newConversationEpoch: 1,
        conversations: [
          {
            id: 'conversation-1',
            title: '原待删除会话',
            lastMessage: '',

            createdAt: 1,
            updatedAt: 1,
            workspaceId: 'workspace-1',
          },
        ],
      });
      const deleting = deferred<{ cleanup_pending: boolean }>();
      mocks.deleteConversation.mockReturnValueOnce(deleting.promise);
      const action = useConversationStore.getState().deleteConversation('conversation-1');
      expect(mocks.deleteConversation).toHaveBeenCalledWith('workspace-1', 'conversation-1');
      const targetWorkspace = transition === 'workspace' ? 'workspace-2' : 'workspace-1';
      useWorkspaceStore.setState({
        current: {
          ...originalWorkspace,
          id: targetWorkspace,
          product_data_generation:
            transition === 'same-id-generation'
              ? 'replacement-generation'
              : originalWorkspace.product_data_generation,
        },
      });
      const retainedMessages: ChatMessage[] = [
        { id: 'new-current-message', role: 'user', content: '新视图不可清除', timestamp: 2 },
      ];
      useChatStore.setState({ messages: retainedMessages });
      useConversationStore.setState({
        workspaceId: targetWorkspace,
        activeId: 'conversation-1',
        newConversationEpoch: 2,
        conversations: [
          {
            id: 'conversation-1',
            title: '后继同名会话',
            lastMessage: '',

            createdAt: 2,
            updatedAt: 2,
            workspaceId: targetWorkspace,
          },
        ],
      });
      deleting.resolve({ cleanup_pending: false });
      await action;
      expect(useConversationStore.getState().activeId).toBe('conversation-1');
      expect(useConversationStore.getState().conversations[0]?.title).toBe('后继同名会话');
      expect(useChatStore.getState().messages).toBe(retainedMessages);
    }
  );

  it('clears an active child when deleting its primary conversation', async () => {
    mocks.deleteConversation.mockResolvedValueOnce({ cleanup_pending: false });
    useConversationStore.setState({
      workspaceId: 'workspace-1',
      activeId: 'side-1',
      conversations: [
        {
          id: 'conversation-1',
          title: 'Primary',
          lastMessage: '',

          createdAt: 1,
          updatedAt: 2,
          workspaceId: 'workspace-1',
        },
        {
          id: 'side-1',
          title: 'Side',
          lastMessage: '',

          createdAt: 1,
          updatedAt: 2,
          workspaceId: 'workspace-1',
        },
      ],
      sideConversations: [
        {
          group_id: 'side-group-1',
          workspace_id: 'workspace-1',
          parent_conversation_id: 'conversation-1',
          conversation_id: 'side-1',
          title: 'Side',
          model_id: null,
          snapshot_message_count: 1,
          snapshot_last_message_id: 1,
          created_at: '2026-09-15T00:00:00Z',
          updated_at: '2026-09-15T00:00:00Z',
          degraded: false,
          status: 'idle',
          unread_count: 0,
          launch_error: null,
        },
      ],
    });

    await useConversationStore.getState().deleteConversation('conversation-1');

    expect(useConversationStore.getState()).toMatchObject({
      activeId: null,
      conversations: [],
      sideConversations: [],
    });
  });
});

afterEach(cleanup);

function canonicalHistoryCall(overrides: Record<string, unknown> = {}) {
  return {
    message_id: 'canonical-assistant',
    role: 'assistant',
    content: null,
    tool_calls: [
      {
        id: 'canonical-call',
        type: 'function',
        function: { name: 'shell', arguments: '{"command":"echo 中文 🧭"}' },
      },
    ],
    ...overrides,
  };
}
function canonicalHistoryResult(content = '[Error] 原记录正文') {
  return {
    role: 'tool',
    content,
    tool_result: JSON.stringify({ tool_call_id: 'canonical-call', name: 'shell' }),
  };
}
function canonicalHistorySummary(overrides: Record<string, unknown> = {}) {
  return {
    id: 'known-detail',
    database_id: 'test-tool-db',
    workspace_id: 'global',
    conversation_id: 'canonical-history',
    run_id: 'known-run',
    owner: { kind: 'chat', message_id: 'canonical-assistant' },
    call_id: 'canonical-call',
    name: 'shell',
    args_preview: 'echo',
    status: 'failed',
    started_at: 100,
    finished_at: 200,
    duration_ms: 100,
    detail_ref: 'known-detail',
    ...overrides,
  };
}

describe('canonical tool transcript recovery', () => {
  it.each([false, true])(
    'preserves the ordinary page canonical owner policy %s when exact canonical coordinates already exist',
    async (available) => {
      mocks.pageToolSummaries = [canonicalHistorySummary()];
      mocks.getConversation.mockResolvedValueOnce({
        messages: [canonicalHistoryCall({ canonical_detail_available: available })],
      });
      expect(await useConversationStore.getState().loadConversation('canonical-history')).toBe(
        true
      );
      const record = useChatStore.getState().messages[0]?.transcriptTools?.[0];
      expect(record?.canonicalDetailAvailable).toBe(available);
      expect(record?.requestedArguments).toBe('{"command":"echo 中文 🧭"}');
      if (!record) throw new Error('missing original tool record');
      expect(Boolean(transcriptToolExecution(record, useToolExecutionStore.getState().tools))).toBe(
        available
      );
    }
  );
  it.each([
    ['display-row-a', 'display-row-b'],
    [undefined, undefined],
  ])(
    'restores native owners while keeping distinct message keys: %s / %s',
    async (firstId, secondId) => {
      const { conversationTimeline } = await import('../lib/conversationTimeline');
      const source = {
        workspace_id: 'global',
        conversation_id: 'canonical-history',
        root_turn_id: 'canonical-assistant',
        turn_id: 'turn-1',
        execution_id: 'exec-1',
      };
      const records = ['canonical-call', 'tool-only-call'].map((callId, index) => ({
        cursor: { stream_id: 'journal-1', sequence: index + 1 },
        event_id: `event-${index}`,
        content_hash: `hash-${index}`,
        timestamp: '2026-11-12T02:24:00Z',
        scope: { ...source, message_id: source.root_turn_id },
        payload: {
          kind: 'tool_call',
          data: {
            execution_id: source.execution_id,
            publication_event_id: `publication-${index}`,
            call_id: callId,
            name: 'shell',
          },
        },
      }));
      mocks.getConversation.mockResolvedValue({
        messages: [
          canonicalHistoryCall({
            message_id: firstId,
            turn_source: source,
            native_presentation: {
              source,
              journal_identity: 'journal-1',
              through_sequence: 2,
              first_observed_sequence: 1,
              prefix_complete: true,
              records,
            },
          }),
          canonicalHistoryCall({
            message_id: secondId,
            turn_source: source,
            tool_calls: [
              {
                id: 'tool-only-call',
                type: 'function',
                function: { name: 'shell', arguments: '{"command":"echo second"}' },
              },
            ],
          }),
          { role: 'assistant', content: '后续思考', turn_source: source },
        ],
      });
      mocks.pageToolSummaries = [
        canonicalHistorySummary({ status: 'succeeded' }),
        canonicalHistorySummary({
          id: 'second-detail',
          detail_ref: 'second-detail',
          call_id: 'tool-only-call',
        }),
      ];

      expect(await useConversationStore.getState().loadConversation('canonical-history')).toBe(
        true
      );
      const messages = useChatStore.getState().messages;
      expect(messages.at(0)?.transcriptTools?.at(0)).toMatchObject({
        id: 'known-detail',
        messageId: source.root_turn_id,
      });
      expect(messages.at(1)?.transcriptTools?.at(0)).toMatchObject({
        id: 'second-detail',
        messageId: source.root_turn_id,
      });
      expect(messages.at(1)?.turnSource).toEqual(source);
      expect(new Set(messages.map((message) => message.id)).size).toBe(3);
      expect(messages.at(0)?.id).toBe(firstId ?? 'loaded-canonical-history-0');
      expect(messages.at(1)?.id).toBe(secondId ?? 'loaded-canonical-history-1');
      const timeline = conversationTimeline(messages, 'canonical-history');
      expect(timeline).toHaveLength(1);
      expect(timeline.at(0)).toMatchObject({ kind: 'turn', source, messages });
      render(createElement(MessageBubble, { message: messages.at(0) as ChatMessage }));
      fireEvent.click(screen.getByRole('button', { name: '展开执行过程' }));
      expect(screen.getByText('已完成', { exact: true })).toBeDefined();
      expect(screen.queryByText('状态未恢复', { exact: true })).toBeNull();
    }
  );

  it('reuses an exact existing display reference across duplicate call ids without granting status or output ownership', async () => {
    mocks.getConversation.mockResolvedValue({
      messages: [
        canonicalHistoryCall({ execution_steps: [{ type: 'tool', call_id: 'known-detail' }] }),
        canonicalHistoryCall({ message_id: 'other-canonical-message' }),
        canonicalHistoryResult('重复call不能借给任何一条原文'),
      ],
    });
    mocks.pageToolSummaries = [canonicalHistorySummary({ status: 'succeeded' })];
    await useConversationStore.getState().loadConversation('canonical-history');
    const first = useChatStore.getState().messages[0];
    expect(first?.executionSteps).toEqual([{ type: 'tool', callId: 'known-detail' }]);
    expect(first?.transcriptTools).toHaveLength(1);
    expect(first?.transcriptTools?.[0]).toMatchObject({
      id: 'known-detail',
      identityAmbiguous: true,
    });
    expect(first?.transcriptTools?.[0]?.recordedOutput).toBeUndefined();
    if (!first) throw new Error('missing first canonical message');
    render(createElement(MessageBubble, { message: first }));
    fireEvent.click(screen.getByRole('button', { name: '展开执行过程' }));
    expect(screen.getByRole('button', { name: /状态未恢复/ })).toBeDefined();
    expect(screen.queryByRole('button', { name: '展开工具执行过程' })).toBeNull();
    expect(screen.getByRole('button', { name: /运行命令.*状态未恢复/ })).toBeDefined();
    expect(screen.queryByText('success', { exact: true })).toBeNull();
    expect(useToolExecutionStore.getState().tools['known-detail']?.status).toBe('succeeded');
  });

  it('preserves a legacy opaque execution reference only with its exact persisted message owner', async () => {
    mocks.getConversation.mockResolvedValue({
      messages: [
        {
          message_id: 'canonical-assistant',
          role: 'assistant',
          content: '',
          execution_steps: [{ type: 'tool', call_id: 'known-detail' }],
        },
      ],
    });
    mocks.pageToolSummaries = [canonicalHistorySummary()];
    await useConversationStore.getState().loadConversation('canonical-history');
    const message = useChatStore.getState().messages[0];
    expect(message?.executionSteps).toEqual([{ type: 'tool', callId: 'known-detail' }]);
    if (!message) throw new Error('missing history');
    render(createElement(MessageBubble, { message }));
    fireEvent.click(screen.getByRole('button', { name: '展开执行过程' }));
    expect(screen.getByText('失败', { exact: true })).toBeDefined();
    expect(screen.queryByText('历史执行状态未恢复')).toBeNull();
  });

  it('reports a send-time restore failure and keeps the loaded transcript read-only', async () => {
    mocks.getConversation.mockResolvedValue({
      messages: [{ role: 'assistant', content: '可读历史' }],
    });
    mocks.restoreConversation.mockRejectedValueOnce(new Error('current context restore failed'));
    expect(await useConversationStore.getState().loadConversation('current-failed-restore')).toBe(
      true
    );
    expect(mocks.restoreConversation).not.toHaveBeenCalled();
    expect(
      await ensureConversationReady({ workspaceId: 'global', workspaceGeneration: 'global' })
    ).toBe(false);
    expect(useConversationStore.getState().activeId).toBe('current-failed-restore');
    expect(useChatStore.getState().isHistoryView).toBe(true);
    expect(useChatStore.getState().messages.map((message) => message.content)).toEqual([
      '可读历史',
    ]);
    expect(useConversationStore.getState().history).toMatchObject({
      restore: 'failed',
      restoreError: 'current context restore failed',
    });
  });

  it('keeps an ownerless canonical call with an existing detail reference to one unknown row', async () => {
    mocks.getConversation.mockResolvedValue({
      messages: [
        canonicalHistoryCall({
          message_id: undefined,
          execution_steps: [{ type: 'tool', call_id: 'known-detail' }],
        }),
        canonicalHistoryResult(),
      ],
    });
    mocks.pageToolSummaries = [canonicalHistorySummary({ status: 'succeeded' })];
    await useConversationStore.getState().loadConversation('canonical-history');
    const message = useChatStore.getState().messages[0];
    expect(message?.executionSteps).toEqual([{ type: 'tool', callId: 'known-detail' }]);
    if (!message) throw new Error('missing history');
    render(createElement(MessageBubble, { message }));
    fireEvent.click(screen.getByRole('button', { name: '展开执行过程' }));
    expect(screen.getByRole('button', { name: /状态未恢复/ })).toBeDefined();
    expect(screen.queryByRole('button', { name: '展开工具执行过程' })).toBeNull();
    expect(screen.getByRole('button', { name: /运行命令.*状态未恢复/ })).toBeDefined();
    expect(screen.queryByText('success', { exact: true })).toBeNull();
  });

  it('does not borrow a terminal status through a bare legacy execution key without an owner', async () => {
    mocks.getConversation.mockResolvedValue({
      messages: [
        {
          role: 'assistant',
          content: '',
          execution_steps: [{ type: 'tool', call_id: 'known-detail' }],
        },
      ],
    });
    mocks.pageToolSummaries = [canonicalHistorySummary({ status: 'succeeded' })];
    await useConversationStore.getState().loadConversation('canonical-history');
    const message = useChatStore.getState().messages[0];
    if (!message) throw new Error('missing history');
    render(createElement(MessageBubble, { message }));
    fireEvent.click(screen.getByRole('button', { name: '展开执行过程' }));
    expect(screen.getByRole('button', { name: /状态未恢复/ })).toBeDefined();
  });

  it('does not let a failed old inner restore turn a newer loaded conversation into history-only mode', async () => {
    let rejectRestore: (error: Error) => void = () => undefined;
    const restoreA = new Promise<never>((_resolve, reject) => {
      rejectRestore = reject;
    });
    mocks.getConversation
      .mockResolvedValueOnce({ messages: [{ role: 'assistant', content: 'A正文' }] })
      .mockResolvedValueOnce({ messages: [{ role: 'assistant', content: 'B正文' }] });
    mocks.restoreConversation
      .mockReturnValueOnce(restoreA)
      .mockResolvedValueOnce(readyReceipt('conversation-B'));
    expect(await useConversationStore.getState().loadConversation('conversation-A')).toBe(true);
    const scope = { workspaceId: 'global', workspaceGeneration: 'global' };
    const restoringA = ensureConversationReady(scope);
    await waitFor(() =>
      expect(mocks.restoreConversation).toHaveBeenCalledWith(
        { workspaceId: 'global', workspaceGeneration: 'global' },
        'conversation-A',
        'snapshot-conversation-A'
      )
    );
    await useConversationStore.getState().loadConversation('conversation-B');
    expect(await ensureConversationReady(scope)).toBe(true);
    expect(useChatStore.getState().isHistoryView).toBe(false);
    rejectRestore(new Error('late inner A restore error'));
    expect(await restoringA).toBe(false);
    expect(useConversationStore.getState().activeId).toBe('conversation-B');
    expect(useChatStore.getState().messages.map((message) => message.content)).toEqual(['B正文']);
    expect(useChatStore.getState().isHistoryView).toBe(false);
    expect(useToastStore.getState().toasts).toEqual([]);
  });

  it('preserves an internal tool record marker without presenting it as an assistant reply', async () => {
    mocks.getConversation.mockResolvedValue({
      messages: [{ ...canonicalHistoryResult('内部原记录'), internal_agent: true }],
    });
    await useConversationStore.getState().loadConversation('canonical-history');
    const record = useChatStore.getState().messages[0];
    expect(record).toMatchObject({ role: 'tool', internalAgent: true, content: '内部原记录' });
    if (!record) throw new Error('missing tool record');
    render(
      createElement(MessageBubble, { message: record, onFork: vi.fn(), onRegenerate: vi.fn() })
    );
    expect(screen.getByText('Agent 内部工具记录')).toBeDefined();
    expect(screen.queryByRole('button', { name: '分拆对话' })).toBeNull();
  });

  it('keeps orphan records as tool rows without stealing assistant actions or Subagent ownership', async () => {
    mocks.getConversation.mockResolvedValue({
      messages: [
        { message_id: 'assistant-before', role: 'assistant', content: '前一条正文' },
        canonicalHistoryResult('未关联结果正文'),
        {
          message_id: 'assistant-after',
          role: 'assistant',
          content: '后一条真实回复',
          final_answer_confirmed: true,
        },
      ],
    });
    await useConversationStore.getState().loadConversation('canonical-history');
    const messages = useChatStore.getState().messages;
    const tool = messages.find((message) => message.role === 'tool');
    expect(tool?.content).toBe('未关联结果正文');
    useSubagentRunStore.getState().ingest({
      kind: 'subagent',
      workspace_id: 'global',
      conversation_id: 'canonical-history',
      subagent_run_id: 'legacy-subagent',
      run_id: 'legacy-run',
      task_id: 'legacy-task',
      agent: 'reviewer',
      event: 'completed',
      summary: '真实 Subagent 结果',
    });
    render(
      createElement(
        'div',
        {},
        messages.map((message) =>
          createElement(
            'div',
            { key: message.id, 'data-testid': message.id },
            createElement(MessageBubble, { message, onFork: vi.fn(), onRegenerate: vi.fn() })
          )
        )
      )
    );
    if (!tool) throw new Error('missing original tool record');
    const recordRow = within(screen.getByTestId(tool.id));
    expect(recordRow.queryByRole('button', { name: '分拆对话' })).toBeNull();
    expect(recordRow.queryByRole('button', { name: '重新生成' })).toBeNull();
    expect(recordRow.queryByRole('button', { name: /Subagent/ })).toBeNull();
    expect(recordRow.getByRole('button', { name: '复制原记录' })).toBeDefined();
    const finalRow = within(screen.getByTestId('assistant-after'));
    expect(finalRow.getByRole('button', { name: '分拆对话' })).toBeDefined();
    expect(finalRow.getByRole('button', { name: '重新生成' })).toBeDefined();
    fireEvent.click(finalRow.getByRole('button', { name: '展开执行过程' }));
    expect(finalRow.getByRole('button', { name: /子智能体.*reviewer/ })).toBeDefined();
    expect(
      within(screen.getByTestId('assistant-before')).queryByRole('button', { name: /Subagent/ })
    ).toBeNull();
  });

  it('retains the selected conversation when malformed history fails and reports a retryable error', async () => {
    useConversationStore.setState({ activeId: 'old-selection' });
    const messages: ChatMessage[] = [
      { id: 'old-message', role: 'assistant', content: '原对话内容', timestamp: 1 },
    ];
    useChatStore.setState({ messages });
    mocks.getConversation.mockRejectedValueOnce(new Error('tool history parse failed'));
    expect(await useConversationStore.getState().loadConversation('bad-history')).toBe(false);
    expect(useConversationStore.getState().activeId).toBe('old-selection');
    expect(useChatStore.getState().messages).toBe(messages);
    expect(useConversationStore.getState().isLoading).toBe(false);
    expect(useToastStore.getState().toasts).toEqual([
      expect.objectContaining({
        type: 'error',
        message: '无法加载会话或工具历史；原始记录保留，请重试',
      }),
    ]);
  });

  it.each(['before-restore', 'after-restore'])(
    'returns false and preserves the old view when projection is refused %s',
    async (phase) => {
      useConversationStore.setState({ activeId: 'retained-view' });
      const messages: ChatMessage[] = [
        { id: 'retained-message', role: 'assistant', content: '保留旧视图', timestamp: 1 },
      ];
      useChatStore.setState({ messages });
      mocks.getConversation.mockResolvedValueOnce({ messages: [] });
      let canProject = phase !== 'before-restore';
      if (phase === 'after-restore')
        mocks.restoreConversation.mockImplementationOnce(async () => {
          canProject = false;
        });
      expect(
        await useConversationStore
          .getState()
          .loadConversation('refused-view', () => canProject, true)
      ).toBe(false);
      expect(useConversationStore.getState()).toMatchObject({
        activeId: 'retained-view',
        isLoading: false,
      });
      expect(useChatStore.getState().messages).toBe(messages);
      expect(useToastStore.getState().toasts).toEqual([]);
      if (phase === 'before-restore') expect(mocks.restoreConversation).not.toHaveBeenCalled();
      else
        expect(mocks.restoreConversation).toHaveBeenCalledExactlyOnceWith(
          { workspaceId: 'global', workspaceGeneration: 'global' },
          'refused-view',
          'snapshot-refused-view'
        );
    }
  );

  it('does not send a failed old request toast into a newer selected conversation', async () => {
    let rejectOld: (error: Error) => void = () => undefined;
    const old = new Promise<never>((_resolve, reject) => {
      rejectOld = reject;
    });
    mocks.getConversation
      .mockReturnValueOnce(old)
      .mockResolvedValueOnce({ messages: [{ role: 'assistant', content: '新会话正文' }] });
    const pending = useConversationStore.getState().loadConversation('bad-history');
    await useConversationStore.getState().loadConversation('new-selection');
    rejectOld(new Error('late old parse error'));
    await pending;
    expect(useConversationStore.getState().activeId).toBe('new-selection');
    expect(useChatStore.getState().messages.map((message) => message.content)).toEqual([
      '新会话正文',
    ]);
    expect(useToastStore.getState().toasts).toEqual([]);
  });

  it.each([
    { workspace_id: 'foreign-workspace' },
    { conversation_id: 'foreign-conversation' },
    { owner: { kind: 'chat', message_id: 'foreign-owner' } },
    { owner: { kind: 'subagent', subagent_run_id: 'foreign-subagent' } },
    { name: 'other-tool' },
  ])('does not borrow a status across an identity boundary: %j', async (foreign) => {
    mocks.getConversation.mockResolvedValue({ messages: [canonicalHistoryCall()] });
    mocks.pageToolSummaries = [canonicalHistorySummary(foreign)];
    await useConversationStore.getState().loadConversation('canonical-history');
    const message = useChatStore.getState().messages[0];
    expect(
      message?.executionSteps?.some(
        (step) => step.type === 'tool' && step.callId === 'known-detail'
      )
    ).toBe(false);
    if (!message) throw new Error('missing history');
    render(createElement(MessageBubble, { message }));
    fireEvent.click(screen.getByRole('button', { name: '展开执行过程' }));
    expect(screen.getByText('已恢复 1 项 · 部分记录未恢复')).toBeDefined();
  });

  it('does not infer the original owner from a unique call id in an older message', async () => {
    mocks.getConversation.mockResolvedValue({
      messages: [canonicalHistoryCall({ message_id: undefined })],
    });
    mocks.pageToolSummaries = [canonicalHistorySummary()];
    await useConversationStore.getState().loadConversation('canonical-history');
    expect(
      useChatStore
        .getState()
        .messages[0]?.executionSteps?.some(
          (step) => step.type === 'tool' && step.callId === 'known-detail'
        )
    ).toBe(false);
  });

  it('preserves duplicate calls and an unpaired result as separate unknown records', async () => {
    mocks.getConversation.mockResolvedValue({
      messages: [
        canonicalHistoryCall(),
        canonicalHistoryCall({ message_id: 'second-owner' }),
        canonicalHistoryResult('重复身份的原始记录'),
      ],
    });
    mocks.pageToolSummaries = [canonicalHistorySummary()];
    await useConversationStore.getState().loadConversation('canonical-history');
    const messages = useChatStore.getState().messages;
    expect(messages).toHaveLength(3);
    expect(
      messages
        .flatMap((message) => message.transcriptTools ?? [])
        .every((record) => record.identityAmbiguous)
    ).toBe(true);
    expect(messages[0]?.transcriptTools?.[0]?.recordedOutput).toBeUndefined();
    expect(messages[1]?.transcriptTools?.[0]?.recordedOutput).toBeUndefined();
    expect(messages[2]?.transcriptTools?.[0]?.recordedOutput).toBe('重复身份的原始记录');
    expect(
      new Set(
        messages.flatMap((message) => message.transcriptTools?.map((record) => record.id) ?? [])
      ).size
    ).toBe(3);
  });

  it('does not fabricate a request or status for an orphan result', async () => {
    mocks.getConversation.mockResolvedValue({ messages: [canonicalHistoryResult('孤立工具正文')] });
    await useConversationStore.getState().loadConversation('canonical-history');
    expect(useChatStore.getState().messages[0]).toMatchObject({
      role: 'tool',
      content: '孤立工具正文',
      transcriptTools: [
        expect.objectContaining({ recordedOutput: '孤立工具正文', identityAmbiguous: true }),
      ],
    });
    expect(
      useChatStore.getState().messages[0]?.transcriptTools?.[0]?.requestedArguments
    ).toBeUndefined();
    expect(Object.values(useToolExecutionStore.getState().tools)).toEqual([]);
  });

  it('does not duplicate existing execution references when canonical calls are present', async () => {
    mocks.getConversation.mockResolvedValue({
      messages: [
        canonicalHistoryCall({ execution_steps: [{ type: 'tool', call_id: 'known-detail' }] }),
        canonicalHistoryResult(),
      ],
    });
    mocks.pageToolSummaries = [canonicalHistorySummary()];
    await useConversationStore.getState().loadConversation('canonical-history');
    expect(useChatStore.getState().messages[0]?.executionSteps).toEqual([
      { type: 'tool', callId: 'known-detail' },
    ]);
  });

  it('keeps a real running execution live and adopts only its real later terminal event', async () => {
    const running = canonicalHistorySummary({
      status: 'running',
      finished_at: null,
      duration_ms: null,
    });
    mocks.getConversation.mockResolvedValue({
      messages: [canonicalHistoryCall(), canonicalHistoryResult('[Error] is not proof of failure')],
    });
    mocks.pageToolSummaries = [running];
    await useConversationStore.getState().loadConversation('canonical-history');
    expect(useToolExecutionStore.getState().tools['known-detail']).toEqual({
      ...running,
      workspace_generation: 'global',
    });
    const message = useChatStore.getState().messages[0];
    if (!message) throw new Error('missing history');
    render(createElement(MessageBubble, { message }));
    expect(screen.queryByText('已完成', { exact: true })).toBeNull();
    expect(screen.queryByRole('button', { name: '展开执行过程' })).toBeNull();
    expect(screen.getByText('执行中', { exact: true })).toBeDefined();
    expect(screen.queryByText(/1 个失败/)).toBeNull();
  });

  it('keeps a new active stream when an old history request returns late', async () => {
    const old = deferred<{
      messages: ReturnType<typeof canonicalHistoryCall>[];
    }>();
    mocks.getConversation.mockReturnValueOnce(old.promise);
    const pending = useConversationStore.getState().loadConversation('canonical-history');
    await useConversationStore.getState().startNew();
    const id = useChatStore.getState().startAssistantMessage('new-stream');
    useChatStore.getState().appendToken(id, '新流式正文');
    old.resolve({ messages: [canonicalHistoryCall()] });
    await pending;
    expect(useChatStore.getState().messages.map((message) => message.content)).toEqual([
      '新流式正文',
    ]);
    expect(useChatStore.getState().isStreaming).toBe(true);
  });

  it('recovers call steps against an exact workspace/conversation/owner summary', async () => {
    mocks.getConversation.mockResolvedValue({
      messages: [canonicalHistoryCall(), canonicalHistoryResult()],
    });
    mocks.pageToolSummaries = [canonicalHistorySummary()];
    await useConversationStore.getState().loadConversation('canonical-history');
    const message = useChatStore.getState().messages[0];
    expect(message?.executionSteps).toEqual([{ type: 'tool', callId: 'known-detail' }]);
    expect(useToolExecutionStore.getState().tools['known-detail']?.status).toBe('failed');
  });

  it('keeps unknown call details on the message without adding synthetic status to the live store', async () => {
    mocks.getConversation.mockResolvedValue({
      messages: [
        canonicalHistoryCall(),
        canonicalHistoryResult('{"success":true,"output":"原记录"}'),
      ],
    });
    await useConversationStore.getState().loadConversation('canonical-history');
    const message = useChatStore.getState().messages[0];
    expect(message).toMatchObject({
      transcriptTools: [
        expect.objectContaining({
          callId: 'canonical-call',
          name: 'shell',
          requestedArguments: '{"command":"echo 中文 🧭"}',
          recordedOutput: '{"success":true,"output":"原记录"}',
        }),
      ],
    });
    expect(Object.values(useToolExecutionStore.getState().tools)).toEqual([]);
    if (!message) throw new Error('missing historical message');
    render(createElement(MessageBubble, { message }));
    expect(screen.getByText('已恢复 1 项 · 部分记录未恢复')).toBeDefined();
    fireEvent.click(screen.getByRole('button', { name: '展开执行过程' }));
    expect(screen.queryByRole('button', { name: '展开工具执行过程' })).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: /运行命令.*状态未恢复/ }));
    expect(screen.getByText('原始请求参数')).toBeDefined();
    expect(screen.getByText('{"command":"echo 中文 🧭"}')).toBeDefined();
    expect(screen.getByText('{"success":true,"output":"原记录"}')).toBeDefined();
    expect(screen.queryByText('success', { exact: true })).toBeNull();
    expect(screen.queryByText(/\d+\.\d+s/)).toBeNull();
  });
});

it('places a newly persisted Agent input after real cold human/assistant history, not before load-time timestamps', async () => {
  const { agentInputMessages, withAgentInputs } = await import('../lib/agentCommunication');
  useConversationStore.setState({ workspaceId: 'global', activeId: null, newConversationEpoch: 1 });
  mocks.getConversation.mockResolvedValueOnce({
    messages: [
      {
        message_id: 'human',
        role: 'user',
        content: 'earlier human',
        created_at: '2026-10-28T00:00:00Z',
      },
      {
        message_id: 'reply',
        role: 'assistant',
        content: 'earlier assistant',
        created_at: '2026-10-28T00:00:01Z',
      },
    ],
  });
  await useConversationStore.getState().loadConversation('cold-target');
  const messages = useChatStore.getState().messages;
  expect(messages.map((message) => message.timestamp)).toEqual([
    Date.parse('2026-10-28T00:00:00Z'),
    Date.parse('2026-10-28T00:00:01Z'),
  ]);
  const record = {
    message_id: 'pending-agent',
    route: { workspace_id: 'global', conversation_id: 'cold-target' },
    payload: {
      message_id: 'pending-agent',
      from: { workspace_id: 'source', conversation_id: 'sender' },
      to: { workspace_id: 'global', conversation_id: 'cold-target' },
      origin: 'agent' as const,
      payload: { kind: 'text' as const, text: 'persisted after old history' },
      created_at: '2026-10-28T00:00:02Z',
    },
    persisted_at: '2026-10-28T00:00:02Z',
    phase: 'persisted',
    outcome: null,
    drained: false,
    reason: null,
    turn_id: null,
    attempt: 0,
  };
  const timeline = withAgentInputs(messages, agentInputMessages([record], 'global', 'cold-target'));
  expect(timeline.map((message) => message.content)).toEqual([
    'earlier human',
    'earlier assistant',
    'persisted after old history',
  ]);
  expect(useChatStore.getState().messages).toHaveLength(2);
});

it.each(['original', 'fork-copy'] as const)(
  'keeps canonical target chronology and original Agent identity through %s cold/live merging',
  async (mode) => {
    const { agentInputMessages, withAgentInputs } = await import('../lib/agentCommunication');
    const conversationId = mode === 'original' ? 'original-target' : 'fork-target';
    const canonicalAt = '2026-10-28T00:00:30Z';
    const source = {
      message_id: 'accepted-agent',
      from: { workspace_id: 'sender-workspace', conversation_id: 'sender-chat' },
      to:
        mode === 'original'
          ? { workspace_id: 'global', conversation_id: conversationId }
          : { workspace_id: 'source-workspace', conversation_id: 'source-chat' },
      origin: 'agent' as const,
      payload: { kind: 'text' as const, text: '原始 Agent 正文 🧪' },
      created_at: '2026-10-28T00:00:01Z',
    };
    mocks.getConversation.mockResolvedValueOnce({
      messages: [
        {
          message_id: 'human',
          role: 'user',
          content: 'human before acceptance',
          created_at: '2026-10-28T00:00:10Z',
        },
        {
          message_id: 'canonical-agent',
          role: 'user',
          content: 'runtime guidance',
          created_at: canonicalAt,
          agent_input: source,
          attachments: [
            {
              name: 'context.txt',
              mime_type: 'text/plain',
              url: 'data:text/plain;base64,Y29udGV4dA==',
              size: 7,
            },
          ],
        },
        {
          message_id: 'answer',
          role: 'assistant',
          content: 'assistant after acceptance',
          created_at: '2026-10-28T00:00:40Z',
        },
      ],
    });
    await useConversationStore.getState().loadConversation(conversationId);
    const cold = useChatStore.getState().messages;
    const accepted = cold.find((message) => message.agentInput);
    expect(accepted?.timestamp).toBe(Date.parse(canonicalAt));
    expect(accepted?.agentInput?.payload).toEqual(source);
    expect(accepted?.internalAgent).toBe(true);
    expect(accepted?.attachments?.[0]?.name).toBe('context.txt');
    const pending = {
      message_id: 'pending-agent',
      route: { workspace_id: 'global', conversation_id: conversationId },
      payload: {
        ...source,
        message_id: 'pending-agent',
        to: { workspace_id: 'global', conversation_id: conversationId },
        payload: { kind: 'text' as const, text: 'pending between canonical rows' },
      },
      persisted_at: '2026-10-28T00:00:20Z',
      phase: 'persisted',
      outcome: null,
      drained: false,
      reason: null,
      turn_id: null,
      attempt: 0,
    };
    const timeline = withAgentInputs(cold, agentInputMessages([pending], 'global', conversationId));
    expect(timeline.map((message) => message.content)).toEqual([
      'human before acceptance',
      'pending between canonical rows',
      source.payload.text,
      'assistant after acceptance',
    ]);
    expect(useChatStore.getState().messages).toBe(cold);
    if (!accepted) throw new Error('canonical Agent input fixture was not restored');
    render(
      createElement(MessageBubble, { message: accepted, onEditAndResend: vi.fn(), onFork: vi.fn() })
    );
    expect(screen.getByText('来自 Agent · sender-workspace/sender-chat')).toBeDefined();
    expect(screen.queryByRole('button', { name: '编辑' })).toBeNull();
    expect(screen.queryByRole('button', { name: '分拆对话' })).toBeNull();
    expect(mocks.createSideConversation).not.toHaveBeenCalled();
  }
);

it('does not create or rename a conversation from an Agent observation alone', async () => {
  const { restoredAgentInput } = await import('../lib/agentCommunication');
  const payload = {
    message_id: 'agent-only',
    from: { workspace_id: 'source', conversation_id: 'sender' },
    to: { workspace_id: 'global', conversation_id: 'existing' },
    origin: 'agent' as const,
    payload: { kind: 'text' as const, text: 'not a human title' },
    created_at: '2026-10-28T00:00:00Z',
  };
  useConversationStore.setState({ activeId: 'existing', workspaceId: 'global' });
  const record: ChatMessage = {
    role: 'user',
    ...restoredAgentInput(payload, 'global', 'existing'),
    timestamp: Date.parse('2026-10-28T00:00:10Z'),
  };
  expect(await useConversationStore.getState().saveCurrent([record])).toEqual({
    workspace_id: 'global',
    conversation_id: 'existing',
  });
  expect(mocks.updateConversation).not.toHaveBeenCalled();
  expect(mocks.saveConversation).not.toHaveBeenCalled();
});

it('shows canonical history while original Agent context restoration is still pending', async () => {
  const restore = deferred<ReturnType<typeof readyReceipt>>();
  mocks.getConversation.mockResolvedValue({
    messages: [{ role: 'assistant', content: '目标历史正文' }],
  });
  mocks.restoreConversation.mockReturnValueOnce(restore.promise);
  expect(await useConversationStore.getState().loadConversation('slow-restore')).toBe(true);
  expect(mocks.restoreConversation).not.toHaveBeenCalled();
  const scope = { workspaceId: 'global', workspaceGeneration: 'global' };
  const pending = ensureConversationReady(scope);
  const concurrent = ensureConversationReady(scope);
  try {
    await waitFor(() => expect(mocks.restoreConversation).toHaveBeenCalled());
    expect(
      useChatStore.getState().messages.some((message) => message.content === '目标历史正文')
    ).toBe(true);
    expect(useChatStore.getState().isHistoryView).toBe(true);
    expect(mocks.restoreConversation).toHaveBeenCalledTimes(1);
  } finally {
    restore.resolve(readyReceipt('slow-restore'));
    expect(await Promise.all([pending, concurrent])).toEqual([true, true]);
  }
  expect(useChatStore.getState().isHistoryView).toBe(false);
});

it('retains the displayed conversation and rejects a stale selection without clearing a newer load', async () => {
  mocks.getConversation.mockReset();
  const second = deferred<{ messages: SavedMessage[] }>();
  const third = deferred<{ messages: SavedMessage[] }>();
  useConversationStore.setState({ activeId: 'first', loadingId: null });
  useChatStore.getState().addUserMessage('当前会话与草稿保持');
  const original = useChatStore.getState().messages;
  mocks.getConversation.mockReturnValueOnce(second.promise).mockReturnValueOnce(third.promise);
  const selectingSecond = useConversationStore.getState().loadConversation('second');
  expect(useConversationStore.getState().retainCurrentSelection('first')).toBe(true);
  expect(useConversationStore.getState().isLoading).toBe(false);
  const selectingThird = useConversationStore.getState().loadConversation('third');
  second.resolve({ messages: [{ role: 'assistant', content: '迟到的第二会话' } as SavedMessage] });
  expect(await selectingSecond).toBe(false);
  expect(useConversationStore.getState()).toMatchObject({
    activeId: 'first',
    loadingId: 'third',
    isLoading: true,
  });
  expect(useChatStore.getState().messages).toBe(original);
  third.resolve({ messages: [{ role: 'assistant', content: '第三会话' } as SavedMessage] });
  expect(await selectingThird).toBe(true);
  expect(useConversationStore.getState().activeId).toBe('third');
  expect(mocks.restoreConversation).not.toHaveBeenCalled();
  expect(
    await ensureConversationReady({ workspaceId: 'global', workspaceGeneration: 'global' })
  ).toBe(true);
  expect(mocks.restoreConversation).toHaveBeenCalledExactlyOnceWith(
    { workspaceId: 'global', workspaceGeneration: 'global' },
    'third',
    'snapshot-third'
  );
});

it('retains the displayed conversation while its own restore remains pending', async () => {
  mocks.getConversation.mockReset();
  const restore = deferred<ReturnType<typeof readyReceipt>>();
  mocks.getConversation.mockResolvedValueOnce({
    messages: [{ role: 'assistant', content: '当前历史正文' }],
  });
  mocks.restoreConversation.mockReturnValueOnce(restore.promise);
  expect(await useConversationStore.getState().loadConversation('current')).toBe(true);
  const selecting = ensureConversationReady({
    workspaceId: 'global',
    workspaceGeneration: 'global',
  });
  try {
    await waitFor(() => expect(mocks.restoreConversation).toHaveBeenCalled());
    expect(useConversationStore.getState().retainCurrentSelection('current')).toBe(true);
    expect(useConversationStore.getState()).toMatchObject({
      activeId: 'current',
      loadingId: null,
      isLoading: false,
    });
    expect(useChatStore.getState().isHistoryView).toBe(true);
  } finally {
    restore.resolve(readyReceipt('current'));
    await selecting;
  }
  expect(useConversationStore.getState().isLoading).toBe(false);
  expect(useChatStore.getState().isHistoryView).toBe(false);
});

it('retries the selected readonly context after another selection interrupted its restore', async () => {
  mocks.getConversation.mockReset();
  const olderRestore = deferred<void>();
  const otherRecord = deferred<{ messages: SavedMessage[] }>();
  mocks.getConversation
    .mockResolvedValueOnce({ messages: [{ role: 'assistant', content: '原恢复中的正文' }] })
    .mockReturnValueOnce(otherRecord.promise)
    .mockResolvedValueOnce({ messages: [{ role: 'assistant', content: '重新接纳的当前正文' }] });
  mocks.restoreConversation.mockReturnValueOnce(olderRestore.promise);
  expect(await useConversationStore.getState().loadConversation('current')).toBe(true);
  const scope = { workspaceId: 'global', workspaceGeneration: 'global' };
  const original = ensureConversationReady(scope);
  await waitFor(() => expect(mocks.restoreConversation).toHaveBeenCalledTimes(1));
  const other = useConversationStore.getState().loadConversation('other');
  expect(useConversationStore.getState().retainCurrentSelection('current')).toBe(true);
  expect(useChatStore.getState().isHistoryView).toBe(true);
  const retry = ensureConversationReady(scope);
  olderRestore.resolve();
  expect(await original).toBe(false);
  otherRecord.resolve({
    messages: [{ role: 'assistant', content: '迟到的其它正文' } as SavedMessage],
  });
  expect(await other).toBe(false);
  expect(await retry).toBe(true);
  expect(useConversationStore.getState()).toMatchObject({
    activeId: 'current',
    isLoading: false,
    loadingId: null,
  });
  expect(useChatStore.getState().isHistoryView).toBe(false);
  expect(useChatStore.getState().messages.map((message) => message.content)).toEqual([
    '原恢复中的正文',
  ]);
});

// ── 历史分页读取 ──

const HISTORY_PAGE_LIMIT = 50;

function historyMessage(
  historyMessageId: string,
  content: string,
  role: 'user' | 'assistant' = 'user',
  extra: Record<string, unknown> = {}
): SavedMessage {
  return {
    history_message_id: historyMessageId,
    role,
    content,
    created_at: '2026-11-13T00:00:00Z',
    ...extra,
  } as SavedMessage;
}

function firstPage(
  messages: SavedMessage[],
  overrides: Record<string, unknown> = {}
): Record<string, unknown> {
  return {
    id: 'conversation-1',
    conversation_id: 'conversation-1',
    title: '分页会话',
    messages,
    created_at: '2026-11-13T00:00:00Z',
    updated_at: '2026-11-13T00:00:00Z',
    history: {
      snapshot_id: 'snapshot-1',
      has_more: false,
      next_before_id: null,
      presentation_complete: true,
      pending_detail_count: 0,
    },
    ...overrides,
  };
}

function olderPage(overrides: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    database_id: 'test-tool-db',
    workspace_id: 'global',
    workspace_generation: 'global',
    tool_summaries: [],
    conversation_id: 'conversation-1',
    snapshot_id: 'snapshot-1',
    messages: [],
    has_more: false,
    next_before_id: null,
    presentation_complete: true,
    pending_detail_count: 0,
    ...overrides,
  };
}

function contents(): (string | null)[] {
  return useChatStore.getState().messages.map((message) => message.content);
}

async function openFirstPage(messages: SavedMessage[], overrides: Record<string, unknown> = {}) {
  mocks.getConversation.mockResolvedValueOnce(firstPage(messages, overrides));
  expect(await useConversationStore.getState().loadConversation('conversation-1')).toBe(true);
}

describe('冻结身份与原生批准正文的真实消费边界', () => {
  beforeEach(() => vi.stubGlobal('crypto', webcrypto));
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });
  const nativeMessage = () =>
    historyMessage('9007199254740993', '', 'assistant', {
      content: null,
      native_display_ref: 'original-display',
      native_message_info: {
        native: true,
        canonical_ordinal: '0',
        metadata_complete: false,
        raw_blocks: '1',
        approved_blocks: '1',
        execution_status: { state: 'absent' },
        publication_pending: false,
        provenance_pending: false,
      },
    });
  const reference = (text: string) => ({
    ref: 'approved-final',
    bytes: String(new TextEncoder().encode(text).byteLength),
    sha256: createHash('sha256').update(text).digest('hex'),
  });
  const nativePage = (
    text: string,
    body: string,
    complete = true,
    cursor: string | null = null
  ) => {
    const fragment = {
      message: {
        role: 'assistant',
        created_at: '2026-11-14T00:00:00Z',
        content: text,
        final_answer_confirmed: false,
      },
      native_parts: [],
      approved_tool_calls: [],
      activity_page: null,
      resource_page: null,
      display_fragment: {
        kind: 'final_content',
        body_complete: complete,
        body_ref: reference(body),
      },
    };
    return {
      ...fragment,
      workspace_id: 'global',
      workspace_generation: 'global',
      conversation_id: 'conversation-1',
      snapshot_id: 'snapshot-1',
      history_message_id: '9007199254740993',
      native_display_ref: 'original-display',
      fragments: [fragment],
      tool_summaries: [],
      has_more: cursor !== null,
      next_cursor: cursor,
      pending_detail_count: 0,
      display_state: 'ready',
    };
  };

  it('refuses a successful restore receipt for a successor incarnation and stays read-only', async () => {
    mocks.restoreConversation.mockResolvedValueOnce(
      readyReceipt('conversation-1', 'successor-snapshot')
    );
    await openFirstPage([historyMessage('9007199254740993', '首屏原快照')]);
    expect(
      await ensureConversationReady({ workspaceId: 'global', workspaceGeneration: 'global' })
    ).toBe(false);
    expect(useConversationStore.getState().history.restore).toBe('failed');
    expect(useChatStore.getState().isHistoryView).toBe(true);
    expect(contents()).toEqual(['首屏原快照']);
    expect(
      useConversationStore.getState().operationAnchor(useChatStore.getState().messages[0]!.id)
    ).toEqual({
      kind: 'history',
      history_message_id: '9007199254740993',
      snapshot_id: 'snapshot-1',
    });
    expect(mocks.listToolExecutions).not.toHaveBeenCalled();
  });

  it('refuses an old restore after the workspace is replaced under the same ID', async () => {
    const restore = deferred<ReturnType<typeof readyReceipt>>();
    mocks.restoreConversation.mockReturnValueOnce(restore.promise);
    mocks.getConversation.mockResolvedValueOnce(firstPage([historyMessage('9', '原工作区正文')]));
    expect(await useConversationStore.getState().loadConversation('conversation-1')).toBe(true);
    const opening = ensureConversationReady({
      workspaceId: 'global',
      workspaceGeneration: 'global',
    });
    await waitFor(() => expect(mocks.restoreConversation).toHaveBeenCalled());
    useWorkspaceStore.setState({
      current: {
        id: 'global',
        name: '后继工作区',
        root: '/replacement',
        kind: { type: 'local' },
        metadata: { tags: [], project_location: { kind: 'local', path: '/replacement' } },
        product_data_generation: 'successor-generation',
        created_at: '',
        last_active: '',
      },
    });
    restore.resolve(readyReceipt('conversation-1', 'snapshot-1'));
    expect(await opening).toBe(false);
    expect(useChatStore.getState().isHistoryView).toBe(true);
    expect(useConversationStore.getState().history.restore).not.toBe('ready');
  });

  it('retains a new selection when an earlier edit or regenerate branch receipt arrives late', async () => {
    useConversationStore.setState({ activeId: 'conversation-1' });
    useChatStore.setState({
      messages: [{ id: 'source-user', role: 'user', content: '原问题', timestamp: 1 }],
    });
    const response = deferred<ReturnType<typeof forkReceipt>>();
    mocks.branchConversation.mockReturnValueOnce(response.promise);
    const branching = useConversationStore.getState().branchCurrent('source-user');
    useConversationStore.setState({ activeId: 'other-conversation' });
    response.resolve(forkReceipt());
    await expect(branching).rejects.toThrow('当前视图已变化');
    expect(useConversationStore.getState().activeId).toBe('other-conversation');
    expect(mocks.getConversation).not.toHaveBeenCalled();
    expect(mocks.listConversations).not.toHaveBeenCalled();
  });

  it('retrieves more than 256 body pages and verifies original byte length and digest', async () => {
    const body = '汉'.repeat(269);
    const descriptor = { ...reference(body), ref: 'long-body' };
    await openFirstPage([
      historyMessage('9', '', 'assistant', { content: null, content_ref: descriptor }),
    ]);
    mocks.readHistoryContent.mockImplementation(
      async (_scope, _id, _ref, cursor: string | null) => {
        const position = cursor === null ? 0 : Number(cursor.slice(2));
        return {
          ref: descriptor.ref,
          bytes: descriptor.bytes,
          content: '汉',
          complete: position === 268,
          next_cursor: position === 268 ? null : `p-${position + 1}`,
        };
      }
    );
    const id = useChatStore.getState().messages[0]!.id;
    expect(await useConversationStore.getState().loadHistoryMessageContent(id)).toBe(true);
    expect(mocks.readHistoryContent).toHaveBeenCalledTimes(269);
    expect(contents()).toEqual([body]);
  });

  it('drains only the current physical body, verifies it before display, and leaves activity on demand', async () => {
    const second = deferred<ReturnType<typeof nativePage>>();
    mocks.nativeDisplayPage
      .mockResolvedValueOnce(nativePage('原', '原文', false, 'body-2'))
      .mockReturnValueOnce(second.promise);
    await openFirstPage([nativeMessage()]);
    await waitFor(() => expect(mocks.nativeDisplayPage).toHaveBeenCalledTimes(2));
    expect(contents()).toEqual(['']);
    second.resolve(nativePage('文', '原文', true, 'activity-1'));
    await waitFor(() => expect(contents()).toEqual(['原文']));
    expect(useChatStore.getState().messages[0]?.nativeHistory).toMatchObject({
      state: 'partial',
      cursor: 'activity-1',
    });
    expect(mocks.nativeDisplayPage).toHaveBeenCalledTimes(2);
  });

  function approvedPartPage(
    text: string,
    body: string,
    complete: boolean,
    cursor: string | null,
    blockId = 'retry-body'
  ) {
    const page = nativePage(text, body, complete, cursor);
    const fragment = {
      ...page.fragments[0]!,
      message: {
        role: 'assistant',
        created_at: '2026-11-14T00:00:00Z',
        content: null,
        assistant_blocks: [
          {
            execution_id: 'original-execution',
            publication_event_id: `original-${blockId}`,
            content: text,
            block: {
              block_id: blockId,
              request_id: 'original-request',
              sequence: '9007199254740993',
              phase: 'commentary',
              delta: text,
              complete: true,
              provider: null,
              reasoning: null,
            },
          },
        ],
      },
      display_fragment: {
        ...page.display_fragment,
        kind: 'approved_part',
        body_ref: { ...reference(body), ref: `original-body-${blockId}` },
      },
    };
    return { ...page, ...fragment, fragments: [fragment] };
  }

  it('retries a buffered approved body from a non-null cursor after temporary IO failure without rejecting its replayed next cursor', async () => {
    mocks.nativeDisplayPage
      .mockResolvedValueOnce(approvedPartPage('已批准前缀', '已批准前缀', true, 'C0', 'prefix'))
      .mockResolvedValueOnce(approvedPartPage('原', '原文', false, 'C1'))
      .mockRejectedValueOnce(new Error('temporary original body read failure'))
      .mockResolvedValueOnce(approvedPartPage('原', '原文', false, 'C1'))
      .mockResolvedValueOnce(approvedPartPage('文', '原文', true, null));
    await openFirstPage([nativeMessage()]);
    const id = useChatStore.getState().messages[0]!.id;
    await waitFor(() =>
      expect(useChatStore.getState().messages[0]?.nativeHistory).toMatchObject({
        state: 'partial',
        cursor: 'C0',
      })
    );
    expect(await useConversationStore.getState().loadNativeHistoryMessage(id, true)).toBe(false);
    expect(useChatStore.getState().messages[0]?.nativeHistory).toMatchObject({
      state: 'failed',
      cursor: 'C0',
    });
    expect(
      useChatStore.getState().messages[0]?.assistantBlocks?.map((view) => view.content)
    ).toEqual(['已批准前缀']);
    expect(await useConversationStore.getState().loadNativeHistoryMessage(id, true)).toBe(true);
    expect(
      useChatStore.getState().messages[0]?.assistantBlocks?.map((view) => view.content)
    ).toEqual(['已批准前缀', '原文']);
    expect(mocks.nativeDisplayPage.mock.calls.map((call) => call[2].cursor)).toEqual([
      null,
      'C0',
      'C1',
      'C0',
      'C1',
    ]);
  });

  it('still rejects a real cursor cycle across an unclosed approved body and keeps its already approved prefix', async () => {
    mocks.nativeDisplayPage
      .mockResolvedValueOnce(approvedPartPage('已批准前缀', '已批准前缀', true, 'C0', 'prefix'))
      .mockResolvedValueOnce(approvedPartPage('原', '原文', false, 'C1'))
      .mockResolvedValueOnce(approvedPartPage('文', '原文', false, 'C0'));
    await openFirstPage([nativeMessage()]);
    const id = useChatStore.getState().messages[0]!.id;
    await waitFor(() =>
      expect(useChatStore.getState().messages[0]?.nativeHistory?.state).toBe('partial')
    );
    expect(await useConversationStore.getState().loadNativeHistoryMessage(id, true)).toBe(false);
    expect(useChatStore.getState().messages[0]?.nativeHistory).toMatchObject({
      state: 'failed',
      cursor: 'C0',
      error: '原生展示页没有有效续读进度',
    });
    expect(
      useChatStore.getState().messages[0]?.assistantBlocks?.map((view) => view.content)
    ).toEqual(['已批准前缀']);
    expect(mocks.nativeDisplayPage).toHaveBeenCalledTimes(3);
  });

  it('rejects same-length corruption instead of showing unverified approved body', async () => {
    mocks.nativeDisplayPage.mockResolvedValueOnce(nativePage('变造', '原文'));
    await openFirstPage([nativeMessage()]);
    await waitFor(() =>
      expect(useChatStore.getState().messages[0]?.nativeHistory?.state).toBe('failed')
    );
    expect(contents()).toEqual(['']);
    expect(useChatStore.getState().messages[0]?.nativeHistory?.error).toContain('摘要');
  });

  it('ignores late native history after a live message has taken over the same view row', async () => {
    const response = deferred<ReturnType<typeof nativePage>>();
    mocks.nativeDisplayPage.mockReturnValueOnce(response.promise);
    await openFirstPage([nativeMessage()]);
    useChatStore.setState({
      messages: useChatStore
        .getState()
        .messages.map((message) => ({ ...message, content: '当前实时正文', isStreaming: true })),
    });
    response.resolve(nativePage('原文', '原文'));
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(contents()).toEqual(['当前实时正文']);
  });

  it.each([true, false])(
    'keeps dialogue body and activity in either completion order (%s)',
    async (bodyFirst) => {
      const text = '最终正文';
      const descriptor = reference(text);
      const body = deferred<Record<string, unknown>>();
      const activity = deferred<ReturnType<typeof approvedPartPage>>();
      mocks.readHistoryContent.mockReturnValueOnce(body.promise);
      mocks.nativeDisplayPage.mockReturnValueOnce(activity.promise);
      await openFirstPage(
        [{ ...nativeMessage(), final_answer_confirmed: true, content_ref: descriptor }],
        { dialogue_only: true }
      );
      const id = useChatStore.getState().messages[0]!.id;
      const process = useConversationStore.getState().loadNativeHistoryMessage(id);
      const finishBody = () =>
        body.resolve({
          ref: descriptor.ref,
          bytes: descriptor.bytes,
          content: text,
          complete: true,
          next_cursor: null,
        });
      const finishActivity = () => activity.resolve(approvedPartPage('过程', '过程', true, null));
      const bodyLoaded = () => expect(contents()).toEqual([text]);
      if (bodyFirst) {
        finishBody();
        await waitFor(bodyLoaded);
        finishActivity();
      } else {
        finishActivity();
        expect(await process).toBe(true);
        finishBody();
      }
      expect(await process).toBe(true);
      await waitFor(bodyLoaded);
      expect(useChatStore.getState().messages[0]?.assistantBlocks?.[0]?.content).toBe('过程');
    }
  );

  it('rebases a verified native body on metadata loaded while its digest is paused', async () => {
    const digest = webcrypto.subtle.digest.bind(webcrypto.subtle);
    const barrier = deferred<ArrayBuffer>();
    const paused = vi
      .spyOn(webcrypto.subtle, 'digest')
      .mockImplementationOnce(() => barrier.promise);
    const attachment = {
      name: '原附件.txt',
      mime_type: 'text/plain',
      size: 6,
      url: 'data:text/plain;base64,5Y6f5paH',
    };
    const originalMetadata = JSON.stringify({ attachments: [attachment] });
    mocks.nativeDisplayPage.mockResolvedValueOnce(nativePage('原文', '原文'));
    await openFirstPage([
      {
        ...nativeMessage(),
        assistant_blocks: [],
        deferred_fields: {
          attachments_json: {
            ref: 'original-attachments',
            bytes: String(new TextEncoder().encode(originalMetadata).byteLength),
          },
        },
      },
    ]);
    await waitFor(() => expect(paused).toHaveBeenCalledTimes(1));
    mocks.readHistoryContent.mockResolvedValueOnce({
      ref: 'original-attachments',
      bytes: String(new TextEncoder().encode(originalMetadata).byteLength),
      content: originalMetadata,
      complete: true,
      next_cursor: null,
    });
    const id = useChatStore.getState().messages[0]!.id;
    expect(await useConversationStore.getState().loadHistoryMessageDetails(id)).toBe(true);
    expect(useChatStore.getState().messages[0]?.attachments).toEqual([attachment]);
    barrier.resolve(await digest('SHA-256', new TextEncoder().encode('原文')));
    await waitFor(() => expect(contents()).toEqual(['原文']));
    expect(useChatStore.getState().messages[0]?.attachments).toEqual([attachment]);
    expect(useChatStore.getState().messages[0]?.metadataLoadState).toBe('loaded');
  });

  it('does not let deferred ordinary content overwrite a live takeover during an original body read', async () => {
    await openFirstPage([
      historyMessage('9', '', 'assistant', {
        content: null,
        content_ref: { ref: 'original-body', bytes: '6' },
      }),
    ]);
    const response = deferred<Record<string, unknown>>();
    mocks.readHistoryContent.mockReturnValueOnce(response.promise);
    const id = useChatStore.getState().messages[0]!.id;
    const reading = useConversationStore.getState().loadHistoryMessageContent(id);
    useChatStore.setState({
      messages: useChatStore
        .getState()
        .messages.map((message) => ({ ...message, content: '当前实时正文', isStreaming: true })),
    });
    response.resolve({
      ref: 'original-body',
      bytes: '6',
      content: '原文',
      complete: true,
      next_cursor: null,
    });
    expect(await reading).toBe(false);
    expect(contents()).toEqual(['当前实时正文']);
  });

  it('does not let late attachment details replace a live message or its native blocks', async () => {
    const attachment = {
      name: '旧附件.txt',
      mime_type: 'text/plain',
      size: 6,
      url: 'data:text/plain;base64,5Y6f5paH',
    };
    const text = JSON.stringify({ attachments: [attachment] });
    await openFirstPage([
      historyMessage('9', '原正文', 'assistant', {
        deferred_fields: {
          attachments_json: {
            ref: 'original-attachments',
            bytes: String(new TextEncoder().encode(text).byteLength),
          },
        },
      }),
    ]);
    const response = deferred<Record<string, unknown>>();
    mocks.readHistoryContent.mockReturnValueOnce(response.promise);
    const id = useChatStore.getState().messages[0]!.id;
    const reading = useConversationStore.getState().loadHistoryMessageDetails(id);
    const liveBlocks = [
      {
        execution_id: 'new-live-execution',
        content: '实时块',
        block: {
          block_id: 'live',
          request_id: 'live',
          sequence: 1,
          phase: 'commentary' as const,
          delta: '实时块',
          complete: false,
          provider: null,
          reasoning: null,
        },
      },
    ];
    useChatStore.setState({
      messages: useChatStore.getState().messages.map((message) => ({
        ...message,
        content: '实时正文',
        isStreaming: true,
        assistantBlocks: liveBlocks,
      })),
    });
    response.resolve({
      ref: 'original-attachments',
      bytes: String(new TextEncoder().encode(text).byteLength),
      content: text,
      complete: true,
      next_cursor: null,
    });
    expect(await reading).toBe(false);
    expect(useChatStore.getState().messages[0]?.assistantBlocks).toBe(liveBlocks);
    expect(useChatStore.getState().messages[0]?.attachments).toBeUndefined();
  });

  it('cancels stale native interest and allows a fresh request to succeed without duplicate display', async () => {
    const old = deferred<ReturnType<typeof nativePage>>();
    mocks.nativeDisplayPage
      .mockReturnValueOnce(old.promise)
      .mockResolvedValueOnce(nativePage('原文', '原文'));
    await openFirstPage([nativeMessage()]);
    const id = useChatStore.getState().messages[0]!.id;
    useConversationStore.getState().cancelNativeHistoryMessage(id);
    expect(await useConversationStore.getState().loadNativeHistoryMessage(id)).toBe(true);
    old.resolve(nativePage('迟到', '迟到'));
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(contents()).toEqual(['原文']);
  });

  it('loads a deferred original activity only after its bytes, digest and exact identity header close', async () => {
    const source = {
      workspace_id: 'global',
      conversation_id: 'conversation-1',
      root_turn_id: 'turn',
      turn_id: 'turn',
      execution_id: 'execution',
    };
    const record = {
      cursor: { stream_id: 'journal', sequence: '9007199254740993' },
      event_id: 'original-activity',
      content_hash: 'original-content-hash',
      timestamp: '2026-11-14T00:00:00Z',
      scope: {
        workspace_id: 'global',
        conversation_id: 'conversation-1',
        root_turn_id: 'turn',
        turn_id: 'turn',
        message_id: 'turn',
      },
      payload: {
        kind: 'chart',
        data: {
          execution_id: 'execution',
          publication_event_id: 'original-chart',
          spec: { mark: 'bar' },
        },
      },
    };
    const json = JSON.stringify(record).replace(
      '"sequence":"9007199254740993"',
      '"sequence":9007199254740993'
    );
    const bodyRef = {
      reference: 'activity-original-body',
      bytes: String(new TextEncoder().encode(json).byteLength),
      sha256: createHash('sha256').update(json).digest('hex'),
      codec: 'json',
    };
    const activityPage = {
      source,
      journal_identity: { database_id: 'original' },
      through_sequence: '9007199254740993',
      first_observed_sequence: '1',
      prefix_complete: true,
      has_more: false,
      next_after: null,
      complete: false,
      pending_detail_count: 1,
      items: [
        {
          state: 'deferred',
          header: {
            cursor: record.cursor,
            event_id: record.event_id,
            content_hash: record.content_hash,
            timestamp: record.timestamp,
            scope: record.scope,
            payload_kind: 'chart',
          },
          body_ref: bodyRef,
        },
      ],
    };
    const page = nativePage('原文', '原文');
    mocks.nativeDisplayPage.mockResolvedValueOnce({
      ...page,
      fragments: page.fragments.map((fragment) => ({
        ...fragment,
        message: { ...fragment.message, turn_source: source },
        activity_page: activityPage,
      })),
    });
    await openFirstPage([nativeMessage()]);
    await waitFor(() =>
      expect(useChatStore.getState().messages[0]?.nativeHistory?.activities).toHaveLength(1)
    );
    expect(mocks.nativeActivityBody).not.toHaveBeenCalled();
    const second = deferred<Record<string, unknown>>();
    const bodyPage = {
      workspace_id: 'global',
      workspace_generation: 'global',
      conversation_id: 'conversation-1',
      snapshot_id: 'snapshot-1',
      history_message_id: '9007199254740993',
      native_display_ref: 'original-display',
      reference: bodyRef.reference,
      format: 'json',
      bytes: bodyRef.bytes,
    };
    mocks.nativeActivityBody
      .mockResolvedValueOnce({
        ...bodyPage,
        content: json.slice(0, 20),
        complete: false,
        next_cursor: 'activity-body-2',
      })
      .mockReturnValueOnce(second.promise);
    const id = useChatStore.getState().messages[0]!.id;
    const reading = useConversationStore
      .getState()
      .loadNativeHistoryActivity(id, bodyRef.reference);
    await waitFor(() => expect(mocks.nativeActivityBody).toHaveBeenCalledTimes(2));
    expect(useChatStore.getState().messages[0]?.presentationRecords ?? []).toEqual([]);
    second.resolve({ ...bodyPage, content: json.slice(20), complete: true, next_cursor: null });
    expect(await reading).toBe(true);
    expect(useChatStore.getState().messages[0]?.presentationRecords?.[0]).toEqual(record);
    expect(useChatStore.getState().messages[0]?.nativeHistory?.activities?.[0]?.state).toBe(
      'loaded'
    );
  });
});

describe('历史分页读取', () => {
  it('leaves older oversized dialogue bodies for the explicit body reader', async () => {
    const body = '历史完整正文';
    const descriptor = {
      ref: 'older-body',
      bytes: String(new TextEncoder().encode(body).byteLength),
    };
    await openFirstPage([historyMessage('2', '最新正文')], {
      dialogue_only: true,
      history: { snapshot_id: 'snapshot-1', has_more: true, next_before_id: '2' },
    });
    mocks.conversationHistoryPage.mockResolvedValueOnce(
      olderPage({
        dialogue_only: true,
        messages: [
          historyMessage('1', '', 'assistant', {
            content: null,
            content_ref: descriptor,
            final_answer_confirmed: true,
          }),
        ],
      })
    );
    expect(await useConversationStore.getState().loadEarlierHistory()).toBe(true);
    expect(mocks.conversationHistoryPage).toHaveBeenCalledTimes(1);
    expect(mocks.readHistoryContent).not.toHaveBeenCalled();
    expect(mocks.nativeDisplayPage).not.toHaveBeenCalled();
    const older = useChatStore.getState().messages[0]!;
    expect(older.contentLoadState).toBe('unloaded');
    mocks.readHistoryContent.mockResolvedValueOnce({
      ...descriptor,
      content: body,
      complete: true,
      next_cursor: null,
    });
    expect(await useConversationStore.getState().loadHistoryMessageContent(older.id)).toBe(true);
    expect(contents()).toEqual([body, '最新正文']);
  });

  it('shows cold dialogue without activity requests until expanded or a send requires restore', async () => {
    mocks.getConversation.mockResolvedValueOnce(
      firstPage([historyMessage('1', '已保存的用户问题')], {
        dialogue_only: true,
      })
    );
    expect(await useConversationStore.getState().loadConversation('conversation-1')).toBe(true);
    expect(contents()).toEqual(['已保存的用户问题']);
    expect(mocks.nativeDisplayPage).not.toHaveBeenCalled();
    expect(mocks.listToolExecutions).not.toHaveBeenCalled();
    expect(mocks.restoreConversation).not.toHaveBeenCalled();
    const scope = { workspaceId: 'global', workspaceGeneration: 'global' };
    expect(await ensureConversationReady(scope)).toBe(true);
    expect(mocks.restoreConversation).toHaveBeenCalledTimes(1);
    expect(useConversationStore.getState().history.restore).toBe('ready');
  });

  it('首屏按最近一页读取并绑定后端快照、游标与部分页状态', async () => {
    await openFirstPage([historyMessage('8', '最近一页')], {
      history: {
        snapshot_id: 'snapshot-9',
        has_more: true,
        next_before_id: '8',
        presentation_complete: false,
        pending_detail_count: 3,
      },
    });

    expect(mocks.getConversation).toHaveBeenCalledWith('global', 'conversation-1', {
      limit: HISTORY_PAGE_LIMIT,
      workspaceGeneration: 'global',
      dialogue: true,
    });
    expect(mocks.conversationHistoryPage).not.toHaveBeenCalled();
    expect(contents()).toEqual(['最近一页']);
    expect(useConversationStore.getState().history).toMatchObject({
      conversationId: 'conversation-1',
      workspaceId: 'global',
      snapshotId: 'snapshot-9',
      hasMore: true,
      nextBeforeId: '8',
      pages: 1,
      loadingOlder: false,
      olderError: null,
      presentationComplete: false,
      pendingDetailCount: 3,
    });
  });

  it('连续深页按稳定后端身份向前合并、去重并保持时间顺序', async () => {
    await openFirstPage(
      [historyMessage('5', '第五条'), historyMessage('6', '第六条', 'assistant')],
      {
        history: {
          snapshot_id: 'snapshot-1',
          has_more: true,
          next_before_id: '5',
        },
      }
    );
    // 翻页期间到达的实时消息必须留在尾部，不被旧页覆盖。
    useChatStore.getState().addUserMessage('实时新增');
    const live = contents();

    mocks.conversationHistoryPage.mockResolvedValueOnce(
      olderPage({
        messages: [
          historyMessage('3', '第三条'),
          historyMessage('4', '第四条'),
          // 与已装载页面重复的身份：不得重复渲染。
          historyMessage('5', '第五条'),
        ],
        has_more: true,
        next_before_id: '3',
      })
    );
    expect(await useConversationStore.getState().loadEarlierHistory()).toBe(true);
    expect(mocks.conversationHistoryPage).toHaveBeenCalledWith(
      { workspaceId: 'global', workspaceGeneration: 'global' },
      'conversation-1',
      { snapshotId: 'snapshot-1', before: '5', limit: HISTORY_PAGE_LIMIT }
    );
    expect(contents()).toEqual(['第三条', '第四条', '第五条', '第六条', '实时新增']);
    expect(useConversationStore.getState().history).toMatchObject({
      pages: 2,
      hasMore: true,
      nextBeforeId: '3',
      olderError: null,
    });
    expect(contents().at(-1)).toBe(live.at(-1));

    mocks.conversationHistoryPage.mockResolvedValueOnce(
      olderPage({
        messages: [historyMessage('1', '第一条'), historyMessage('2', '第二条')],
        has_more: false,
        next_before_id: null,
      })
    );
    expect(await useConversationStore.getState().loadEarlierHistory()).toBe(true);
    expect(contents()).toEqual([
      '第一条',
      '第二条',
      '第三条',
      '第四条',
      '第五条',
      '第六条',
      '实时新增',
    ]);
    expect(useConversationStore.getState().history).toMatchObject({
      pages: 3,
      hasMore: false,
      nextBeforeId: null,
    });
    // 最后一页不再请求。
    expect(await useConversationStore.getState().loadEarlierHistory()).toBe(false);
    expect(mocks.conversationHistoryPage).toHaveBeenCalledTimes(2);
  });

  it('空页把历史标记为已到最早且不清空已加载消息', async () => {
    await openFirstPage([historyMessage('2', '仅有一页')], {
      history: { snapshot_id: 'snapshot-1', has_more: true, next_before_id: '2' },
    });
    mocks.conversationHistoryPage.mockResolvedValueOnce(
      olderPage({ messages: [], has_more: false, next_before_id: null })
    );
    expect(await useConversationStore.getState().loadEarlierHistory()).toBe(true);
    expect(contents()).toEqual(['仅有一页']);
    expect(useConversationStore.getState().history).toMatchObject({
      pages: 2,
      hasMore: false,
      olderError: null,
    });
  });

  it('并发触发只发一次请求，重复页面不会重复合并', async () => {
    await openFirstPage([historyMessage('4', '第四条')], {
      history: { snapshot_id: 'snapshot-1', has_more: true, next_before_id: '4' },
    });
    const pending = deferred<Record<string, unknown>>();
    mocks.conversationHistoryPage.mockReturnValueOnce(pending.promise);
    const first = useConversationStore.getState().loadEarlierHistory();
    expect(await useConversationStore.getState().loadEarlierHistory()).toBe(false);
    pending.resolve(
      olderPage({
        messages: [historyMessage('2', '第二条'), historyMessage('3', '第三条')],
        has_more: true,
        next_before_id: '2',
      })
    );
    expect(await first).toBe(true);
    expect(mocks.conversationHistoryPage).toHaveBeenCalledTimes(1);
    expect(contents()).toEqual(['第二条', '第三条', '第四条']);
  });

  it('分页失败保留已装载页面、游标与可重试状态', async () => {
    await openFirstPage([historyMessage('4', '第四条')], {
      history: { snapshot_id: 'snapshot-1', has_more: true, next_before_id: '4' },
    });
    mocks.conversationHistoryPage.mockRejectedValueOnce(new Error('读取旧页失败'));
    expect(await useConversationStore.getState().loadEarlierHistory()).toBe(false);
    expect(contents()).toEqual(['第四条']);
    expect(useConversationStore.getState().history).toMatchObject({
      pages: 1,
      hasMore: true,
      nextBeforeId: '4',
      loadingOlder: false,
      olderError: '读取旧页失败',
      snapshotStale: false,
    });

    mocks.conversationHistoryPage.mockResolvedValueOnce(
      olderPage({
        messages: [historyMessage('3', '第三条')],
        has_more: false,
        next_before_id: null,
      })
    );
    expect(await useConversationStore.getState().retryEarlierHistory()).toBe(true);
    expect(contents()).toEqual(['第三条', '第四条']);
    expect(useConversationStore.getState().history).toMatchObject({
      pages: 2,
      olderError: null,
      hasMore: false,
    });
  });

  it('快照不一致时拒绝拼接旧页并明确要求重新打开会话', async () => {
    await openFirstPage([historyMessage('4', '第四条')], {
      history: { snapshot_id: 'snapshot-1', has_more: true, next_before_id: '4' },
    });
    mocks.conversationHistoryPage.mockResolvedValueOnce(
      olderPage({
        snapshot_id: 'snapshot-2',
        messages: [historyMessage('3', '另一快照的旧页')],
        has_more: true,
        next_before_id: '3',
      })
    );
    expect(await useConversationStore.getState().loadEarlierHistory()).toBe(false);
    expect(contents()).toEqual(['第四条']);
    expect(useConversationStore.getState().history).toMatchObject({
      snapshotId: 'snapshot-1',
      pages: 1,
      hasMore: false,
      snapshotStale: true,
    });
    expect(useConversationStore.getState().history.olderError).toContain('快照');
  });

  it('切换会话后迟到的旧页不能覆盖当前视图', async () => {
    await openFirstPage([historyMessage('4', 'A 的最近一页')], {
      history: { snapshot_id: 'snapshot-a1', has_more: true, next_before_id: '4' },
    });
    const late = deferred<Record<string, unknown>>();
    mocks.conversationHistoryPage.mockReturnValueOnce(late.promise);
    const paging = useConversationStore.getState().loadEarlierHistory();

    mocks.getConversation.mockResolvedValueOnce(
      firstPage([historyMessage('b1', 'B 的正文')], {
        id: 'conversation-b',
        conversation_id: 'conversation-b',
        history: { snapshot_id: 'snapshot-b', has_more: false, next_before_id: null },
      })
    );
    expect(await useConversationStore.getState().loadConversation('conversation-b')).toBe(true);
    late.resolve(
      olderPage({ snapshot_id: 'snapshot-a1', messages: [historyMessage('2', 'A 的迟到旧页')] })
    );
    expect(await paging).toBe(false);
    expect(contents()).toEqual(['B 的正文']);
    expect(useConversationStore.getState()).toMatchObject({ activeId: 'conversation-b' });
    expect(useConversationStore.getState().history).toMatchObject({
      conversationId: 'conversation-b',
      snapshotId: 'snapshot-b',
      pages: 1,
    });
  });

  it('A→B→A 后仍拒绝旧快照的迟到页面', async () => {
    await openFirstPage([historyMessage('4', 'A 旧快照正文')], {
      history: { snapshot_id: 'snapshot-a1', has_more: true, next_before_id: '4' },
    });
    const late = deferred<Record<string, unknown>>();
    mocks.conversationHistoryPage.mockReturnValueOnce(late.promise);
    const paging = useConversationStore.getState().loadEarlierHistory();

    mocks.getConversation.mockResolvedValueOnce(
      firstPage([historyMessage('b1', 'B 正文')], {
        id: 'conversation-b',
        conversation_id: 'conversation-b',
        history: { snapshot_id: 'snapshot-b', has_more: false, next_before_id: null },
      })
    );
    await useConversationStore.getState().loadConversation('conversation-b');
    mocks.getConversation.mockResolvedValueOnce(
      firstPage([historyMessage('9', 'A 新快照正文')], {
        history: { snapshot_id: 'snapshot-a2', has_more: true, next_before_id: '9' },
      })
    );
    await useConversationStore.getState().loadConversation('conversation-1');

    late.resolve(
      olderPage({ snapshot_id: 'snapshot-a1', messages: [historyMessage('2', 'A 旧快照旧页')] })
    );
    expect(await paging).toBe(false);
    expect(contents()).toEqual(['A 新快照正文']);
    expect(useConversationStore.getState().history).toMatchObject({
      snapshotId: 'snapshot-a2',
      nextBeforeId: '9',
      pages: 1,
    });
  });

  it('切换工作区丢弃分页状态并拒绝迟到的旧页', async () => {
    await openFirstPage([historyMessage('4', '工作区一正文')], {
      history: { snapshot_id: 'snapshot-1', has_more: true, next_before_id: '4' },
    });
    const late = deferred<Record<string, unknown>>();
    mocks.conversationHistoryPage.mockReturnValueOnce(late.promise);
    const paging = useConversationStore.getState().loadEarlierHistory();

    useConversationStore.getState().detachForWorkspace('workspace-2');
    expect(useConversationStore.getState().history).toMatchObject({
      conversationId: null,
      hasMore: false,
      pages: 0,
    });
    late.resolve(olderPage({ messages: [historyMessage('2', '迟到旧页')] }));
    expect(await paging).toBe(false);
    // 工作区切换先丢弃分页状态；迟到的旧页不能把上一工作区的内容重新写回。
    expect(contents()).toEqual(['工作区一正文']);
    expect(useConversationStore.getState().history).toMatchObject({ conversationId: null });
  });

  it('正文已显示但模型尚未恢复时保持只读并区分呈现状态', async () => {
    const restore = deferred<ReturnType<typeof readyReceipt>>();
    mocks.restoreConversation.mockReturnValueOnce(restore.promise);
    mocks.getConversation.mockResolvedValueOnce(
      firstPage([historyMessage('1', '可读正文')], {
        history: { snapshot_id: 'snapshot-1', has_more: false, next_before_id: null },
      })
    );
    expect(await useConversationStore.getState().loadConversation('conversation-1')).toBe(true);
    expect(useConversationStore.getState().history.restore).toBe('idle');
    const opening = ensureConversationReady({
      workspaceId: 'global',
      workspaceGeneration: 'global',
    });
    await waitFor(() => expect(contents()).toEqual(['可读正文']));
    expect(useConversationStore.getState().history).toMatchObject({
      restore: 'restoring',
      restoreError: null,
    });
    // 正文已可读，但模型上下文未恢复：仍为只读、不可发送。
    expect(useChatStore.getState().isHistoryView).toBe(true);
    restore.resolve(readyReceipt('conversation-1', 'snapshot-1'));
    expect(await opening).toBe(true);
    expect(useConversationStore.getState().history).toMatchObject({ restore: 'ready' });
    expect(useChatStore.getState().isHistoryView).toBe(false);
  });

  it('模型恢复失败时保留正文、标记只读并给出失败原因', async () => {
    mocks.restoreConversation.mockRejectedValueOnce(new Error('上下文文件缺失'));
    await openFirstPage([historyMessage('1', '仍可阅读的正文')]);
    expect(
      await ensureConversationReady({ workspaceId: 'global', workspaceGeneration: 'global' })
    ).toBe(false);
    expect(contents()).toEqual(['仍可阅读的正文']);
    expect(useChatStore.getState().isHistoryView).toBe(true);
    expect(useConversationStore.getState().history).toMatchObject({
      restore: 'failed',
      restoreError: '上下文文件缺失',
    });
  });

  it('超大正文返回后端引用，未加载时不冒充完整正文并可按需取全文', async () => {
    await openFirstPage([
      historyMessage('7', '', 'assistant', {
        content: null,
        content_ref: {
          ref: 'content-7',
          bytes: String(new TextEncoder().encode('完整正文'.repeat(10)).byteLength),
        },
      }),
    ]);
    const [message] = useChatStore.getState().messages;
    expect(message).toMatchObject({
      content: '',
      contentRef: {
        ref: 'content-7',
        bytes: String(new TextEncoder().encode('完整正文'.repeat(10)).byteLength),
      },
      contentLoadState: 'unloaded',
    });
    expect(useConversationStore.getState().history.pages).toBe(1);

    mocks.readHistoryContent.mockResolvedValueOnce({
      ref: 'content-7',
      content: '完整正文'.repeat(10),
      bytes: String(new TextEncoder().encode('完整正文'.repeat(10)).byteLength),
      complete: true,
      next_cursor: null,
    });
    expect(
      await useConversationStore.getState().loadHistoryMessageContent(String(message?.id))
    ).toBe(true);
    expect(mocks.readHistoryContent).toHaveBeenCalledWith(
      { workspaceId: 'global', workspaceGeneration: 'global' },
      'conversation-1',
      'content-7',
      null
    );
    expect(useChatStore.getState().messages[0]).toMatchObject({
      content: '完整正文'.repeat(10),
      contentLoadState: 'loaded',
    });
  });

  it('超大正文读取失败保留已装载页面与引用，可再次尝试', async () => {
    await openFirstPage(
      [
        historyMessage('6', '普通正文'),
        historyMessage('7', '', 'assistant', {
          content: null,
          content_ref: {
            ref: 'content-7',
            bytes: String(new TextEncoder().encode('读回全文').byteLength),
          },
        }),
      ],
      { history: { snapshot_id: 'snapshot-1', has_more: true, next_before_id: '6' } }
    );
    const target = useChatStore.getState().messages[1];
    mocks.readHistoryContent.mockRejectedValueOnce(new Error('读取全文失败'));
    expect(
      await useConversationStore.getState().loadHistoryMessageContent(String(target?.id))
    ).toBe(false);
    expect(contents()).toEqual(['普通正文', '']);
    expect(useChatStore.getState().messages[1]).toMatchObject({ contentLoadState: 'failed' });
    expect(useConversationStore.getState().history).toMatchObject({
      pages: 1,
      hasMore: true,
      nextBeforeId: '6',
      olderError: null,
    });

    mocks.readHistoryContent.mockResolvedValueOnce({
      ref: 'content-7',
      content: '读回全文',
      bytes: String(new TextEncoder().encode('读回全文').byteLength),
      complete: true,
      next_cursor: null,
    });
    expect(
      await useConversationStore.getState().loadHistoryMessageContent(String(target?.id))
    ).toBe(true);
    expect(contents()).toEqual(['普通正文', '读回全文']);
  });

  it('实时窗口裁剪已装载前缀后停止向前合并，避免缺页或错序', async () => {
    await openFirstPage([historyMessage('5', '第五条')], {
      history: { snapshot_id: 'snapshot-1', has_more: true, next_before_id: '5' },
    });
    mocks.conversationHistoryPage.mockResolvedValueOnce(
      olderPage({
        messages: [historyMessage('4', '第四条')],
        has_more: true,
        next_before_id: '4',
      })
    );
    expect(await useConversationStore.getState().loadEarlierHistory()).toBe(true);
    // 模拟实时窗口裁剪掉已装载的最早页面（MAX_MESSAGES 或显式清理）。
    useChatStore.setState({
      messages: useChatStore.getState().messages.slice(-1),
    });
    expect(await useConversationStore.getState().loadEarlierHistory()).toBe(false);
    expect(mocks.conversationHistoryPage).toHaveBeenCalledTimes(1);
    expect(useConversationStore.getState().history).toMatchObject({
      hasMore: false,
      nextBeforeId: null,
      olderError: '当前视图已不含已装载的最早页面，请重新打开会话后继续读取',
    });
    expect(contents()).toEqual(['第五条']);
  });

  it('拒绝缺失冻结快照身份的首屏，保留当前视图且不发送恢复请求', async () => {
    useChatStore.setState({
      messages: [{ id: 'current', role: 'user', content: '当前正文', timestamp: 1 }],
    });
    mocks.getConversation.mockResolvedValueOnce(
      firstPage([historyMessage('1', '不合格首屏')], { history: null })
    );
    expect(await useConversationStore.getState().loadConversation('conversation-1')).toBe(false);
    expect(contents()).toEqual(['当前正文']);
    expect(mocks.restoreConversation).not.toHaveBeenCalled();
  });

  it('首屏读取失败保留当前视图与已装载分页状态', async () => {
    await openFirstPage([historyMessage('4', 'A 已显示正文')], {
      history: { snapshot_id: 'snapshot-a', has_more: true, next_before_id: '4' },
    });
    const before = useChatStore.getState().messages;
    mocks.getConversation.mockRejectedValueOnce(new Error('读取会话失败'));
    expect(await useConversationStore.getState().loadConversation('conversation-2')).toBe(false);
    expect(useChatStore.getState().messages).toBe(before);
    expect(useConversationStore.getState()).toMatchObject({
      activeId: 'conversation-1',
      isLoading: false,
      loadingId: null,
    });
    expect(useConversationStore.getState().history).toMatchObject({
      conversationId: 'conversation-1',
      snapshotId: 'snapshot-a',
      hasMore: true,
      nextBeforeId: '4',
    });
  });

  it('旧页消息使用页级身份，避免与首屏合成工具引用冲突', async () => {
    await openFirstPage(
      [
        historyMessage('5', '首屏助手', 'assistant', {
          tool_calls: [
            { id: 'call-5', type: 'function', function: { name: 'read', arguments: '{}' } },
          ],
        }),
      ],
      { history: { snapshot_id: 'snapshot-1', has_more: true, next_before_id: '5' } }
    );
    mocks.conversationHistoryPage.mockResolvedValueOnce(
      olderPage({
        messages: [
          historyMessage('3', '旧页助手', 'assistant', {
            tool_calls: [
              { id: 'call-3', type: 'function', function: { name: 'read', arguments: '{}' } },
            ],
          }),
        ],
        has_more: false,
      })
    );
    expect(await useConversationStore.getState().loadEarlierHistory()).toBe(true);
    const [older, first] = useChatStore.getState().messages;
    const olderToolIds = (older?.transcriptTools ?? []).map((record) => record.id);
    const firstToolIds = (first?.transcriptTools ?? []).map((record) => record.id);
    expect(olderToolIds).toHaveLength(1);
    expect(firstToolIds).toHaveLength(1);
    expect(olderToolIds).not.toEqual(firstToolIds);
    // 页面位置不因分页而改变原顺序。
    expect(useChatStore.getState().messages.map((message) => message.content)).toEqual([
      '旧页助手',
      '首屏助手',
    ]);
  });
});

describe('后台会话的主聊天记录', () => {
  const scope = { workspaceId: 'global', workspaceGeneration: 'global' };
  const user = { role: 'user', content: '原始问题', history_message_id: '1' };
  const assistant = (id: string) => ({
    role: 'assistant',
    history_message_id: '2',
    content: '原始回答',
    final_answer_confirmed: true,
    turn_source: {
      workspace_id: 'global',
      conversation_id: id,
      execution_id: 'execution',
      root_turn_id: 'original',
      turn_id: 'original',
    },
  });
  const run = (id: string) => ({
    conversation_id: id,
    workspace_id: 'global',
    status: 'completed' as const,
    root_message_id: id.startsWith('cron:') ? '' : 'original',
  });
  async function open(id: string) {
    mocks.getConversation.mockResolvedValueOnce({ dialogue_only: true, messages: [user] });
    expect(await useConversationStore.getState().loadConversation(id)).toBe(true);
  }
  it.each(['channel:sha256:test', 'cron:daily:slot'])(
    '刷新 %s 已确认的回复且不重复展示',
    async (id) => {
      await open(id);
      mocks.getConversation.mockResolvedValueOnce({
        dialogue_only: true,
        history: { snapshot_id: 'after' },
        messages: [user, assistant(id)],
      });
      const refresh = () =>
        useConversationStore.getState().refreshBackgroundDialogue(scope, run(id));
      expect(await refresh()).toBe(true);
      expect(await refresh()).toBe(true);
      expect(mocks.getConversation).toHaveBeenCalledTimes(2);
      expect(useChatStore.getState().messages.map((m) => m.content)).toEqual([
        '原始问题',
        '原始回答',
      ]);
      expect(mocks.restoreConversation).not.toHaveBeenCalled();
    }
  );
  it('重开同一 IM 的三轮历史，折叠过程时仍逐轮显示原问题和唯一的最终回复', async () => {
    const { ConversationTimeline } = await import('../components/chat/ConversationTimeline');
    const id = 'channel:sha256:multi-turn';
    const messages = [1, 2, 3].flatMap((turn) => {
      const source = {
        workspace_id: 'global',
        conversation_id: id,
        root_turn_id: `root-${turn}`,
        turn_id: `root-${turn}`,
        execution_id: `execution-${turn}`,
      };
      return [
        { ...user, history_message_id: String(turn * 3), content: `问题 ${turn}` },
        ...(turn === 1
          ? []
          : [
              {
                role: 'assistant',
                history_message_id: String(turn * 3 + 1),
                turn_source: source,
                content: null,
                native_message_info: { native: true, canonical_ordinal: String(turn * 3) },
                native_display_ref: `process-${turn}`,
                final_answer_confirmed: false,
              },
            ]),
        {
          ...assistant(id),
          history_message_id: String(turn * 3 + 2),
          turn_source: source,
          final_answer_source: {
            execution_id: source.execution_id,
            request_id: `request-${turn}`,
            sequence: '7',
            blocks: [],
          },
          content: `确认回答 ${turn}`,
        },
      ];
    });
    mocks.getConversation.mockResolvedValueOnce({ dialogue_only: true, messages });
    expect(await useConversationStore.getState().loadConversation(id)).toBe(true);
    const view = render(
      createElement(ConversationTimeline, {
        messages: useChatStore.getState().messages,
        containerKey: id,
      })
    );
    const replies = view.getAllByRole('region', { name: '最终结果' });
    expect(replies).toHaveLength(3);
    for (const [index, reply] of replies.entries()) {
      const question = view.getByText(`问题 ${index + 1}`);
      expect(within(reply).getByText(`确认回答 ${index + 1}`)).toBeTruthy();
      expect(
        question.compareDocumentPosition(reply) & Node.DOCUMENT_POSITION_FOLLOWING
      ).toBeTruthy();
      if (index > 0)
        expect(
          replies[index - 1].compareDocumentPosition(question) & Node.DOCUMENT_POSITION_FOLLOWING
        ).toBeTruthy();
    }
    expect(mocks.nativeDisplayPage).not.toHaveBeenCalled();
  });

  it('不根据完成状态添加候选正文，也不跨会话接受迟到的回复', async () => {
    const id = 'channel:sha256:test';
    await open(id);
    const refresh = () => useConversationStore.getState().refreshBackgroundDialogue(scope, run(id));
    mocks.getConversation.mockResolvedValueOnce({
      dialogue_only: true,
      history: { snapshot_id: 'before' },
      messages: [user, { ...assistant(id), final_answer_confirmed: false }],
    });
    expect(await refresh()).toBe(false);
    expect(useChatStore.getState().messages.map((m) => m.content)).toEqual(['原始问题']);
    const pending = deferred<unknown>();
    mocks.getConversation.mockReturnValueOnce(pending.promise);
    const old = refresh();
    await open('other');
    pending.resolve({
      dialogue_only: true,
      history: { snapshot_id: 'late' },
      messages: [user, assistant(id)],
    });
    expect(await old).toBe(false);
    expect(useConversationStore.getState().activeId).toBe('other');
    expect(useChatStore.getState().messages.map((m) => m.content)).toEqual(['原始问题']);
  });
});

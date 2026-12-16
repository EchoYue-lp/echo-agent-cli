// @vitest-environment jsdom
import { createHash, webcrypto } from 'node:crypto';
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { QueuedChatInput } from '../../hooks/useTauriChat';
import type { TaskRun, TaskRunControlReceipt, BackgroundCellState } from '../../generated';
import type { Workspace } from '../../api/endpoints';
import { conversationApi } from '../../api/endpoints';

const mocks = vi.hoisted(() => {
  Object.defineProperty(window, 'matchMedia', {
    configurable: true,
    value: () => ({ matches: false }),
  });
  return {
    queue: [] as QueuedChatInput[],
    submitting: false,
    renderRealBubble: false,
    send: vi.fn(),
    replace: vi.fn(),
    remove: vi.fn(),
    abandon: vi.fn(),
    reorder: vi.fn(),
    steer: vi.fn(),
    update: vi.fn(),
    pause: vi.fn(),
    cancel: vi.fn(),
    chatCancel: vi.fn(),
    resume: vi.fn(),
    refresh: vi.fn(),
  };
});
vi.mock('../../hooks/useTauriChat', () => ({
  useTauriChat: () => ({
    queuedInputs: mocks.queue,
    isSubmitting: mocks.submitting,
    sendMessage: mocks.send,
    sendApproval: vi.fn(),
    sendInput: vi.fn(),
    sendSelection: vi.fn(),
    cancel: mocks.chatCancel,
    clearQueuedMessages: vi.fn(),
    replaceQueuedMessage: mocks.replace,
    removeQueuedMessage: mocks.remove,
    abandonChannelRecoveryInput: mocks.abandon,
    reorderQueuedMessage: mocks.reorder,
    steerQueuedMessage: mocks.steer,
  }),
}));
// Keep the real ChatPanel/AgentPane/footer and controls; unrelated surfaces do
// not take part in these TaskRuntime and durable-input presentation contracts.
vi.mock('./ChatInput', () => ({ ChatInput: () => <div aria-label="测试输入框" /> }));
vi.mock('./MessageBubble', async (importOriginal) => {
  const actual = await importOriginal<typeof import('./MessageBubble')>();
  return {
    MessageBubble: (props: Parameters<typeof actual.MessageBubble>[0]) =>
      mocks.renderRealBubble ? <actual.MessageBubble {...props} /> : null,
  };
});
vi.mock('./HitlDialog', () => ({ HitlDialog: () => null }));
vi.mock('./WelcomeScreen', () => ({ WelcomeScreen: () => null }));
vi.mock('./FailureToast', () => ({ FailureToast: () => null }));

import { ChatPanel } from './ChatPanel';
import { useTaskRuntimeStore } from '../../stores/taskRuntimeStore';
import { useWorkspaceStore } from '../../stores/workspaceStore';
import { initialHistoryReadState, useConversationStore } from '../../stores/conversationStore';
import { useChatStore } from '../../stores/chatStore';
import { useSubagentRunStore } from '../../stores/subagentRunStore';
import { productDataScope, sameProductDataScope } from '../../lib/productDataScope';

const originalActions = useTaskRuntimeStore.getState();
const workspace: Workspace = {
  id: 'workspace-a',
  name: 'A',
  root: '/data/a',
  project_root: '/code/a',
  kind: { type: 'code' },
  metadata: { tags: [], project_location: { kind: 'local' as const, path: '/code/a' } },
  product_data_generation: 'generation-a',
  created_at: '',
  last_active: '',
};
const run: TaskRun = {
  run_id: 'run-a',
  workspace_id: workspace.id,
  conversation_id: 'conversation-a',
  root_message_id: 'message-a',
  domain_profile: 'general',
  domain_binding: null,
  goal: '原目标 中文 🧭',
  goal_revision: 1,
  goal_sha256: 'goal-a',
  status: 'paused',

  route: 'diagnostic',
  attended_mode: 'attended',
  created_at: '2026-10-26T00:00:00Z',
  updated_at: '2026-10-26T00:00:00Z',
};
function deferred<T>() {
  let resolve: (value: T) => void = () => undefined;
  let reject: (reason: Error) => void = () => undefined;
  const promise = new Promise<T>((done, fail) => {
    resolve = done;
    reject = fail;
  });
  return { promise, resolve, reject };
}
function queueItem(id: string, text = `Steer ${id}`): QueuedChatInput {
  return {
    id,
    text,
    workspaceId: workspace.id,
    conversationId: run.conversation_id,
    attachments: [],
    phase: 'persisted',
    drained: false,
    identity: {
      address: { workspace_id: workspace.id, conversation_id: run.conversation_id },
      input_id: id,
      revision: 1,
      payload_sha256: `sha-${id}`,
    },
  };
}
function liveRun() {
  return useTaskRuntimeStore.getState().activeRun;
}
function updateRun(patch: Partial<TaskRun>) {
  useTaskRuntimeStore.setState({ activeRun: { ...(liveRun() ?? run), ...patch }, error: null });
}
function beginEdit(text = '新目标 中文 🚀') {
  fireEvent.click(screen.getByRole('button', { name: '编辑当前目标' }));
  fireEvent.change(screen.getByRole('textbox', { name: '编辑当前目标' }), {
    target: { value: text },
  });
  fireEvent.click(screen.getByRole('button', { name: /^保存$/ }));
}

/** Small synthetic branch-adapter fixture; real post-restore races above use the actual store. */
function openedBranchForTest(id: string, targetContent: string) {
  const scope = productDataScope(useWorkspaceStore.getState().current);
  const epoch = useConversationStore.getState().newConversationEpoch;
  useConversationStore.setState({
    activeId: id,
    history: {
      ...initialHistoryReadState,
      pages: 1,
      conversationId: id,
      workspaceId: scope.workspaceId,
      workspaceGeneration: scope.workspaceGeneration,
      snapshotId: `synthetic-branch:${id}`,
      restore: 'ready',
    },
  });
  return {
    id,
    targetContent,
    canSend: () =>
      useConversationStore.getState().activeId === id &&
      useConversationStore.getState().newConversationEpoch === epoch &&
      sameProductDataScope(scope, productDataScope(useWorkspaceStore.getState().current)) &&
      useConversationStore.getState().history.restore === 'ready',
  };
}
function cell(phase: BackgroundCellState['phase']): BackgroundCellState {
  return {
    cell_id: 'cell-a',
    name: 'work',
    command_hash: 'hash',
    turn_id: null,
    execution_id: null,
    call_id: null,
    phase,
    terminal_cause: null,
    terminal_message: null,
    exit_code: null,
    artifact_status: 'not_requested',
    artifact_message: null,
    total_output_bytes: 0,
    output_truncated: false,
    output_excerpt: null,
    artifact_path: null,
    artifact_sha256: null,
    started_at: '',
    finished_at: null,
  };
}

beforeEach(() => {
  vi.resetAllMocks();
  mocks.submitting = false;
  vi.spyOn(conversationApi, 'agentInputs').mockResolvedValue([]);
  mocks.queue = [];
  mocks.renderRealBubble = false;
  useSubagentRunStore.getState().clear();
  useTaskRuntimeStore.getState().stopPolling();
  useWorkspaceStore.setState({ current: workspace, isLoading: false });
  useConversationStore.setState({
    workspaceId: workspace.id,
    activeId: run.conversation_id,
    newConversationEpoch: 1,
    isLoading: false,
    conversations: [],
    sideConversations: [],
    history: initialHistoryReadState,
  });
  useChatStore.setState({
    messages: [],
    agentInputs: [],
    agentInputsBinding: null,
    agentInputReadError: null,
    pendingHitlRequests: [],
    isStreaming: false,
    isCancelled: false,
    runStatus: 'idle',
  });
  useTaskRuntimeStore.setState({
    activeRun: run,
    taskScope: {
      workspaceId: workspace.id,
      workspaceGeneration: workspace.product_data_generation,
    },
    todos: [],
    nextTodoAfterId: null,
    invocations: [],
    nextInvocationAfterId: null,
    error: null,
    continuation: null,
    backgroundCells: [],
    historySnapshot: null,
    selectedRunId: null,
    updateGoal: mocks.update,
    pause: mocks.pause,
    cancel: mocks.cancel,
    resumeTaskRun: mocks.resume,
    refresh: mocks.refresh,
  });
  mocks.refresh.mockResolvedValue(undefined);
  mocks.update.mockImplementation(async (_target, revision: number, goal: string) => {
    updateRun({ goal, goal_revision: revision + 1, goal_sha256: 'updated-goal' });
    return true;
  });
  mocks.pause.mockImplementation(async () => {
    updateRun({ status: 'paused' });
    return { success: true, run_id: run.run_id };
  });
  mocks.cancel.mockResolvedValue({ success: true, run_id: run.run_id });
  mocks.resume.mockImplementation(async () => {
    updateRun({ status: 'running' });
    return { kind: 'resumed', run_id: run.run_id, turn_id: null };
  });
  mocks.replace.mockResolvedValue(true);
  mocks.steer.mockResolvedValue(true);
  Object.defineProperty(HTMLElement.prototype, 'scrollIntoView', {
    configurable: true,
    value: vi.fn(),
  });
  Object.defineProperty(HTMLElement.prototype, 'scrollTo', {
    configurable: true,
    value: vi.fn(),
  });
});
afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  useTaskRuntimeStore.setState({
    updateGoal: originalActions.updateGoal,
    pause: originalActions.pause,
    cancel: originalActions.cancel,
    resumeTaskRun: originalActions.resumeTaskRun,
    refresh: originalActions.refresh,
  });
  vi.useRealTimers();
});

describe('chat scroll ownership', () => {
  it('follows new messages and streaming inside the message list without scrolling ancestors', () => {
    render(<ChatPanel />);
    const list = screen.getByRole('log', { name: '消息列表' });
    Object.defineProperty(list, 'scrollHeight', { configurable: true, value: 1600 });
    const scroll = vi.mocked(list.scrollTo);
    const ancestorScroll = vi.mocked(HTMLElement.prototype.scrollIntoView);
    scroll.mockClear();
    ancestorScroll.mockClear();

    act(() =>
      useChatStore.setState({
        messages: [
          {
            id: 'scroll-message',
            role: 'user',
            content: '追加消息',
            timestamp: 1,
          },
        ],
      })
    );
    expect(scroll).toHaveBeenLastCalledWith({ top: 1600, behavior: 'smooth' });
    expect(scroll.mock.contexts.at(-1)).toBe(list);

    act(() => useChatStore.setState({ isStreaming: true }));
    expect(scroll).toHaveBeenLastCalledWith({ top: 1600, behavior: 'auto' });
    expect(ancestorScroll).not.toHaveBeenCalled();
  });

  it('preserves the reader position until they return near the bottom', () => {
    render(<ChatPanel />);
    const list = screen.getByRole('log', { name: '消息列表' });
    Object.defineProperty(list, 'scrollHeight', { configurable: true, value: 1600 });
    Object.defineProperty(list, 'clientHeight', { configurable: true, value: 400 });
    list.scrollTop = 200;
    fireEvent.scroll(list);
    const scroll = vi.mocked(list.scrollTo);
    scroll.mockClear();

    act(() =>
      useChatStore.setState({
        messages: [
          {
            id: 'while-reading',
            role: 'user',
            content: '阅读历史时的新消息',
            timestamp: 1,
          },
        ],
      })
    );
    expect(scroll).not.toHaveBeenCalled();
    expect(list.scrollTop).toBe(200);

    list.scrollTop = 1150;
    fireEvent.scroll(list);
    act(() => useChatStore.setState({ isStreaming: true }));
    expect(scroll).toHaveBeenCalledWith({ top: 1600, behavior: 'auto' });
    expect(scroll.mock.contexts.at(-1)).toBe(list);
  });
});

describe('主交互页入口', () => {
  it('通过顶部入口读取当前历史的子智能体，并忽略上一会话的迟到响应', async () => {
    const select = (conversationId: string) =>
      useConversationStore.setState({
        activeId: conversationId,
        history: {
          ...initialHistoryReadState,
          workspaceId: workspace.id,
          conversationId,
          snapshotId: `snapshot-${conversationId}`,
          dialogueOnly: true,
          pages: 1,
        },
      });
    const records = (conversationId: string, agent: string) => ({
      workspace_id: workspace.id,
      workspace_generation: workspace.product_data_generation,
      conversation_id: conversationId,
      snapshot_id: `snapshot-${conversationId}`,
      records: [
        {
          cursor: { stream_id: conversationId, sequence: '1' },
          event_id: `event-${conversationId}`,
          content_hash: 'original-hash',
          timestamp: '2026-12-01T00:00:00Z',
          scope: {
            workspace_id: workspace.id,
            conversation_id: conversationId,
            root_turn_id: 'root',
            turn_id: 'turn',
            message_id: 'root',
          },
          payload: {
            kind: 'subagent' as const,
            data: {
              event: {
                workspace_id: workspace.id,
                conversation_id: conversationId,
                run_id: 'original-run',
                execution_id: agent,
                scope: 'subagent' as const,
                event: 'failed' as const,
                agent,
                payload: {},
                framework_event: null,
              },
            },
          },
        },
      ],
      next_cursor: null,
      incomplete: false,
    });
    let finishOld!: (value: ReturnType<typeof records>) => void;
    const read = vi
      .spyOn(conversationApi, 'subagentHistory')
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            finishOld = resolve;
          })
      )
      .mockResolvedValueOnce(records('second', '当前 explorer'));
    select('first');
    render(<ChatPanel />);
    expect(read).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole('button', { name: '子智能体' }));
    expect(read).toHaveBeenCalledTimes(1);
    act(() => select('second'));
    fireEvent.click(screen.getByRole('button', { name: '子智能体' }));
    expect(await screen.findByText('当前 explorer')).toBeTruthy();
    await act(async () => finishOld(records('first', '旧 explorer')));
    expect(screen.queryByText('旧 explorer')).toBeNull();
    expect(Object.values(useSubagentRunStore.getState().runs).map((entry) => entry.agent)).toEqual([
      '当前 explorer',
    ]);
  });

  it('从顶部打开子智能体的持久正文，返回原会话，期间无需恢复模型窗口', async () => {
    const child = 'agent_session-00000000-0000-4000-8000-000000000123';
    mocks.renderRealBubble = true;
    const timestamp = '2026-12-01T00:00:00Z';
    useConversationStore.setState({
      history: {
        ...initialHistoryReadState,
        workspaceId: workspace.id,
        conversationId: run.conversation_id,
        snapshotId: 'parent-snapshot',
        dialogueOnly: true,
        pages: 1,
      },
    });
    useSubagentRunStore.getState().clear();
    vi.spyOn(conversationApi, 'subagentHistory').mockResolvedValue({
      workspace_id: workspace.id,
      workspace_generation: workspace.product_data_generation,
      conversation_id: run.conversation_id,
      snapshot_id: 'parent-snapshot',
      next_cursor: null,
      incomplete: false,
      records: [
        {
          preview_only: true,
          cursor: { stream_id: 'parent-stream', sequence: '1' },
          event_id: 'parent-event',
          content_hash: 'parent-hash',
          timestamp,
          scope: {
            workspace_id: workspace.id,
            conversation_id: run.conversation_id,
            root_turn_id: 'root',
            turn_id: 'root',
            message_id: 'root',
          },
          payload: {
            kind: 'subagent',
            data: {
              event: {
                workspace_id: workspace.id,
                conversation_id: run.conversation_id,
                run_id: 'parent-run',
                execution_id: 'child-execution',
                scope: 'subagent',
                event: 'failed',
                agent: 'History explorer',
                payload: {},
                framework_event: {
                  schema_version: 5,
                  event_id: 'child-event',
                  content_hash: 'child-hash',
                  sequence: 1,
                  stream_id: 'child-stream',
                  turn_id: 'root',
                  message_id: 'root',
                  execution_id: 'child-execution',
                  parent_event_id: null,
                  timestamp,
                  parent_agent: 'parent',
                  agent_name: 'History explorer',
                  agent_session_id: 'child-agent',
                  child_conversation_id: child,
                  child_turn_id: 'child-turn',
                  child_message_id: 'child-message',
                  parent_execution_id: null,
                  agent_path: null,
                },
              },
            },
          },
        },
      ],
    });
    const read = vi.spyOn(conversationApi, 'get').mockImplementation(async (_workspace, id) => ({
      id,
      conversation_id: id,
      workspace_id: workspace.id,
      workspace_generation: workspace.product_data_generation,
      dialogue_only: true,
      tool_summaries: [],
      title: '',
      created_at: '',
      updated_at: '',
      messages: [
        {
          history_message_id: id === child ? '1' : '2',
          role: 'user',
          content: id === child ? '子会话保存的原始输入' : '主会话保存的原始输入',
          created_at: '2026-12-01T00:00:00Z',
        },
      ],
      history: { snapshot_id: `snapshot-${id}`, has_more: false, next_before_id: null },
    }));
    const restore = vi.spyOn(conversationApi, 'restore');
    render(<ChatPanel />);
    expect(read).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole('button', { name: /^子智能体/ }));
    fireEvent.click(await screen.findByRole('button', { name: /History explorer/ }));
    expect(await screen.findByText('子会话保存的原始输入')).toBeTruthy();
    expect(screen.queryByLabelText('测试输入框')).toBeNull();
    expect(read).toHaveBeenNthCalledWith(1, workspace.id, child, {
      limit: 50,
      workspaceGeneration: workspace.product_data_generation,
      dialogue: true,
    });
    fireEvent.click(screen.getByRole('button', { name: '返回主会话' }));
    expect(await screen.findByText('主会话保存的原始输入')).toBeTruthy();
    expect(screen.getByLabelText('测试输入框')).toBeTruthy();
    expect(restore).not.toHaveBeenCalled();
  });

  it('已选中对话时也不提供顶部新建支线入口', () => {
    render(<ChatPanel />);
    expect(screen.queryByRole('button', { name: '新建支线对话' })).toBeNull();
    expect(screen.getByLabelText('测试输入框')).toBeTruthy();
    expect(screen.getByRole('button', { name: '编辑当前目标' })).toBeTruthy();
  });
});

describe('真实流式消息与等待状态', () => {
  it('已有真实操作状态时不叠加第二条空白等待提示', () => {
    mocks.renderRealBubble = true;
    useChatStore.getState().startAssistantMessage('operation-waiting');
    useChatStore.getState().setRunStatus('thinking');
    useChatStore.getState().observeActivity('request:one', '模型正在响应');
    const { container } = render(<ChatPanel />);
    expect(screen.getByLabelText('当前执行状态')).toBeTruthy();
    expect(screen.getByText('模型正在响应')).toBeTruthy();
    expect(container.querySelectorAll('.spinner')).toHaveLength(0);
  });

  it('从空native Reasoning、空白delta到可见内容只保留一处等待状态', () => {
    mocks.renderRealBubble = true;
    useChatStore.setState({
      messages: [{ id: 'stream-user', role: 'user', content: '用户问题', timestamp: 1 }],
    });
    const id = useChatStore.getState().startAssistantMessage('stream-thinking');
    const { container } = render(<ChatPanel />);
    const append = (
      block_id: string,
      delta: string,
      sequence: number,
      phase: 'reasoning' | 'commentary' = 'reasoning'
    ) =>
      act(() =>
        useChatStore.getState().appendAssistantBlock(id, {
          block_id,
          request_id: 'request',
          sequence,
          phase,
          delta,
          complete: false,
          provider: 'fixture',
          reasoning: null,
        })
      );
    expect(container.querySelectorAll('.spinner')).toHaveLength(1);
    append('reason', '', 0);
    append('reason', ' \n\t ', 1);
    expect(container.querySelectorAll('.spinner')).toHaveLength(1);
    append('reason', '正在分析 中文 🧭', 2);
    expect(container.querySelectorAll('.spinner')).toHaveLength(0);
    fireEvent.click(screen.getByRole('button', { name: '展开思考' }));
    expect(screen.getAllByText('正在分析 中文 🧭')).toHaveLength(2);
    append('reason-next', '', 3);
    expect(container.querySelectorAll('.spinner')).toHaveLength(0);
    append('body', '正文首段 中文', 4, 'commentary');
    expect(screen.getByText('正文首段 中文')).toBeTruthy();
    act(() => useChatStore.getState().applyFinalAnswer(id, '完整回复 中文'));
    act(() => useChatStore.getState().settleAssistantMessage(id));
    expect(screen.getByText('完整回复 中文')).toBeTruthy();
    expect(screen.getByRole('button', { name: '分拆对话' })).toBeTruthy();
    expect(container.querySelectorAll('.spinner')).toHaveLength(0);
  });

  it('offers one fork only after the runtime confirms a final reply', () => {
    mocks.renderRealBubble = true;
    useConversationStore.setState({ activeId: 'source-runtime-final' });
    useChatStore.setState({
      isStreaming: false,
      messages: [
        { id: 'u-final', role: 'user', content: '用户问题', timestamp: 1 },
        {
          id: 'progress-final',
          role: 'assistant',
          content: '公开进度',
          timestamp: 2,
        },
        {
          id: 'reply-final',
          role: 'assistant',
          content: '尚未确认的回答',
          timestamp: 3,
        },
      ],
    });
    render(<ChatPanel />);
    expect(screen.queryByRole('button', { name: '分拆对话' })).toBeNull();
    act(() => useChatStore.getState().applyFinalAnswer('reply-final', '已通过原运行时收尾的回答'));
    expect(screen.getAllByRole('button', { name: '分拆对话' })).toHaveLength(1);
    act(() => useChatStore.getState().appendLocalAssistantNote('保存状态提示'));
    expect(screen.getAllByRole('button', { name: '分拆对话' })).toHaveLength(1);
  });

  it('仅有空白正文时继续等待，首个正文字符到达后由真实气泡承接', () => {
    mocks.renderRealBubble = true;
    const id = useChatStore.getState().startAssistantMessage('stream-text');
    const { container } = render(<ChatPanel />);
    act(() => useChatStore.getState().appendToken(id, ' \n\t '));
    expect(container.querySelectorAll('.spinner'), '空白正文被气泡隐藏时仍应显示等待').toHaveLength(
      1
    );
    expect(screen.queryByRole('button', { name: '复制' })).toBeNull();
    act(() => useChatStore.getState().appendToken(id, '正文 中文 🧭'));
    expect(screen.getByText('正文 中文 🧭')).toBeTruthy();
    expect(container.querySelectorAll('.spinner')).toHaveLength(0);
    act(() =>
      useChatStore.getState().appendAssistantBlock(id, {
        block_id: 'empty-reason',
        request_id: 'request',
        sequence: 0,
        phase: 'reasoning',
        delta: '',
        complete: false,
        provider: null,
        reasoning: null,
      })
    );
    expect(container.querySelectorAll('.spinner')).toHaveLength(0);
  });
});

describe('composer Goal controls', () => {
  it('saves through the original revision/CAS then verifies the canonical projection', async () => {
    render(<ChatPanel />);
    beginEdit();
    await waitFor(() => expect(screen.getByText(/目标已更新；/)).toBeTruthy());
    expect(mocks.update).toHaveBeenCalledWith(
      {
        workspace_id: workspace.id,
        run_id: run.run_id,
        workspace_generation: workspace.product_data_generation,
      },
      1,
      '新目标 中文 🚀',
      '用户更新目标'
    );
    expect(mocks.refresh).toHaveBeenCalledWith(workspace.id, run.run_id);
    expect(screen.queryByRole('textbox', { name: '编辑当前目标' })).toBeNull();
    // 版本号不再作为默认标题，只在编辑辅助信息里保留。
    expect(screen.getByText('目标')).toBeTruthy();
    expect(screen.queryByText('Goal r2')).toBeNull();
    expect(screen.getByText(/旧任务计划与证据已失效/)).toBeTruthy();
    expect(mocks.pause).not.toHaveBeenCalled();
  });

  it.each(['false', 'throw'] as const)(
    'keeps the draft and reports a %s update failure',
    async (failure) => {
      if (failure === 'false') mocks.update.mockResolvedValue(false);
      else mocks.update.mockRejectedValue(new Error('CAS revision conflict'));
      render(<ChatPanel />);
      beginEdit('保留此草稿');
      await waitFor(() => expect(screen.getByRole('alert')).toBeTruthy());
      expect(
        (screen.getByRole('textbox', { name: '编辑当前目标' }) as HTMLInputElement).value
      ).toBe('保留此草稿');
      expect(screen.queryByText(/目标已更新；/)).toBeNull();
      expect(liveRun()?.goal_revision).toBe(1);
    }
  );

  it('does not call a successful receipt canonical until the updated record is readable', async () => {
    mocks.update.mockResolvedValue(true);
    render(<ChatPanel />);
    beginEdit();
    await waitFor(() => expect(screen.getByRole('alert').textContent).toContain('记录尚未确认'));
    expect(screen.getByRole('textbox', { name: '编辑当前目标' })).toBeTruthy();
    expect(screen.queryByText(/目标已更新；/)).toBeNull();
  });

  it('waits for pause and visible command work before sending the same captured CAS', async () => {
    updateRun({ status: 'running' });
    const pause = deferred<TaskRunControlReceipt>();
    mocks.pause.mockReturnValue(pause.promise);
    let observations = 0;
    mocks.refresh.mockImplementation(async () => {
      observations += 1;
      if (observations === 1) {
        updateRun({ status: 'paused' });
        useTaskRuntimeStore.setState({ backgroundCells: [cell('running')] });
      } else useTaskRuntimeStore.setState({ backgroundCells: [] });
    });
    render(<ChatPanel />);
    beginEdit('运行中修改');
    expect(screen.getByRole('status').textContent).toContain('正在请求暂停');
    expect(
      (screen.getByRole('textbox', { name: '编辑当前目标' }) as HTMLInputElement).disabled
    ).toBe(true);
    expect(mocks.update).not.toHaveBeenCalled();
    await act(async () => pause.resolve({ success: true, run_id: run.run_id }));
    expect(screen.getByRole('status').textContent).toContain('等待任务安全点');
    expect(mocks.update).not.toHaveBeenCalled();
    await waitFor(() => expect(mocks.update).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(screen.getByText(/目标已更新；/)).toBeTruthy());
    expect(mocks.pause).toHaveBeenCalledTimes(1);
  });

  it('re-observes an explicit active-driver CAS rejection before a later accepted update', async () => {
    const accepted = async (_target: unknown, revision: number, goal: string) => {
      updateRun({ goal, goal_revision: revision + 1, goal_sha256: 'updated-goal' });
      return true;
    };
    mocks.update
      .mockImplementationOnce(async () => {
        const error = 'goal update rejected for run run-a: run still has an active driver';
        useTaskRuntimeStore.setState({ error });
        throw new Error(error);
      })
      .mockImplementation(accepted);
    mocks.refresh.mockImplementation(async () => useTaskRuntimeStore.setState({ error: null }));
    render(<ChatPanel />);
    beginEdit();
    await waitFor(() => expect(screen.getByText(/目标已更新；/)).toBeTruthy());
    expect(mocks.update).toHaveBeenCalledTimes(2);
  });

  it.each(['false', 'throw'] as const)(
    'does not update after a %s pause result',
    async (failure) => {
      updateRun({ status: 'pending' });
      if (failure === 'false')
        mocks.pause.mockResolvedValue({ success: false, run_id: run.run_id });
      else mocks.pause.mockRejectedValue(new Error('pause observation failed'));
      render(<ChatPanel />);
      beginEdit('保留暂停失败草稿');
      await waitFor(() => expect(screen.getByRole('alert')).toBeTruthy());
      expect(mocks.update).not.toHaveBeenCalled();
      expect(
        (screen.getByRole('textbox', { name: '编辑当前目标' }) as HTMLInputElement).value
      ).toBe('保留暂停失败草稿');
    }
  );

  it('stops at a failed canonical read and preserves the draft', async () => {
    mocks.refresh.mockImplementation(async () =>
      useTaskRuntimeStore.setState({ error: 'journal unavailable' })
    );
    render(<ChatPanel />);
    beginEdit();
    await waitFor(() =>
      expect(screen.getByRole('alert').textContent).toContain('journal unavailable')
    );
    expect(mocks.update).not.toHaveBeenCalled();
    expect(screen.getByRole('textbox', { name: '编辑当前目标' })).toBeTruthy();
  });

  it('can retry a retained draft after a fresh read clears the previous backend error', async () => {
    mocks.update.mockImplementationOnce(async () => {
      useTaskRuntimeStore.setState({ error: 'CAS conflict' });
      throw new Error('CAS conflict');
    });
    mocks.refresh.mockImplementation(async () => useTaskRuntimeStore.setState({ error: null }));
    render(<ChatPanel />);
    beginEdit('失败后仍然保留');
    await waitFor(() => expect(screen.getByRole('alert').textContent).toContain('CAS conflict'));
    fireEvent.click(screen.getByRole('button', { name: /^保存$/ }));
    await waitFor(() => expect(screen.getByText(/目标已更新；/)).toBeTruthy());
    expect(mocks.update).toHaveBeenCalledTimes(2);
  });

  it('ends a bounded safe-point observation with the draft retained and no Goal mutation', async () => {
    vi.useFakeTimers();
    updateRun({ status: 'running' });
    mocks.pause.mockResolvedValue({ success: true, run_id: run.run_id });
    render(<ChatPanel />);
    beginEdit('等待超时仍保留');
    await act(async () => {
      await vi.advanceTimersByTimeAsync(30_000);
    });
    expect(screen.getByRole('alert').textContent).toContain('等待安全点超时');
    expect(mocks.update).not.toHaveBeenCalled();
    expect((screen.getByRole('textbox', { name: '编辑当前目标' }) as HTMLInputElement).value).toBe(
      '等待超时仍保留'
    );
    expect(liveRun()?.goal).toBe(run.goal);
  });

  it('keeps the captured edit revision when another update arrives while typing', async () => {
    render(<ChatPanel />);
    fireEvent.click(screen.getByRole('button', { name: '编辑当前目标' }));
    fireEvent.change(screen.getByRole('textbox', { name: '编辑当前目标' }), {
      target: { value: '旧版本草稿' },
    });
    act(() => updateRun({ goal: '外部更新', goal_revision: 2 }));
    fireEvent.click(screen.getByRole('button', { name: /^保存$/ }));
    await waitFor(() => expect(screen.getByRole('alert').textContent).toContain('目标版本已变化'));
    expect(mocks.update).not.toHaveBeenCalled();
    expect((screen.getByRole('textbox', { name: '编辑当前目标' }) as HTMLInputElement).value).toBe(
      '旧版本草稿'
    );
  });

  it.each(['false', 'throw', 'foreign'] as const)(
    'reports %s cancellation without success',
    async (failure) => {
      if (failure === 'throw') mocks.cancel.mockRejectedValue(new Error('cancel backend error'));
      else
        mocks.cancel.mockResolvedValue({
          success: failure === 'foreign',
          run_id: failure === 'foreign' ? 'other' : run.run_id,
        });
      render(<ChatPanel />);
      fireEvent.click(screen.getByRole('button', { name: '结束并删除当前目标' }));
      await waitFor(() => expect(screen.getByRole('alert')).toBeTruthy());
      expect(screen.queryByText('目标已结束')).toBeNull();
      expect(screen.queryByText('结束请求已接受，等待运行结算')).toBeNull();
    }
  );

  it('shows accepted cancellation as awaiting settlement while the canonical run is nonterminal', async () => {
    render(<ChatPanel />);
    fireEvent.click(screen.getByRole('button', { name: '结束并删除当前目标' }));
    await waitFor(() => expect(screen.getByText('结束请求已接受，等待运行结算')).toBeTruthy());
    expect(screen.queryByText('目标已结束')).toBeNull();
  });

  it('removes the Goal only after the canonical run becomes cancelled', async () => {
    mocks.cancel.mockImplementation(async () => {
      updateRun({ status: 'cancelled' });
      return { success: true, run_id: run.run_id };
    });
    render(<ChatPanel />);
    fireEvent.click(screen.getByRole('button', { name: '结束并删除当前目标' }));
    await waitFor(() => expect(screen.queryByRole('region', { name: '当前目标' })).toBeNull());
    expect(liveRun()?.goal).toBe(run.goal);
  });

  it.each(['conversation', 'workspace', 'generation', 'run', 'draft-epoch'] as const)(
    'fences a late pause when %s changes',
    async (change) => {
      updateRun({ status: 'running' });
      const pending = deferred<TaskRunControlReceipt>();
      mocks.pause.mockReturnValue(pending.promise);
      render(<ChatPanel />);
      beginEdit();
      act(() => {
        if (change === 'conversation')
          useConversationStore.setState({ activeId: 'conversation-b' });
        if (change === 'workspace')
          useWorkspaceStore.setState({ current: { ...workspace, id: 'workspace-b' } });
        if (change === 'generation')
          useWorkspaceStore.setState({
            current: { ...workspace, product_data_generation: 'generation-b' },
          });
        if (change === 'run') updateRun({ run_id: 'run-b' });
        if (change === 'draft-epoch') useConversationStore.setState({ newConversationEpoch: 2 });
      });
      await act(async () => pending.resolve({ success: true, run_id: run.run_id }));
      expect(mocks.refresh).not.toHaveBeenCalled();
      expect(mocks.update).not.toHaveBeenCalled();
      expect(screen.queryByText(/目标已更新；/)).toBeNull();
    }
  );

  it('does not resume an old operation after leaving and returning to the same run', async () => {
    updateRun({ status: 'running' });
    const pending = deferred<TaskRunControlReceipt>();
    mocks.pause.mockReturnValue(pending.promise);
    render(<ChatPanel />);
    beginEdit('旧稿');
    act(() => useConversationStore.setState({ activeId: 'other' }));
    act(() => useConversationStore.setState({ activeId: run.conversation_id }));
    fireEvent.click(screen.getByRole('button', { name: '编辑当前目标' }));
    fireEvent.change(screen.getByRole('textbox', { name: '编辑当前目标' }), {
      target: { value: '回到当前运行的新稿' },
    });
    await act(async () => pending.resolve({ success: true, run_id: run.run_id }));
    expect(mocks.update).not.toHaveBeenCalled();
    expect(mocks.refresh).not.toHaveBeenCalled();
    expect((screen.getByRole('textbox', { name: '编辑当前目标' }) as HTMLInputElement).value).toBe(
      '回到当前运行的新稿'
    );
  });

  it('keeps a successor run busy when an older same-view CAS receipt settles', async () => {
    const old = deferred<boolean>();
    const next = deferred<boolean>();
    mocks.update.mockReturnValueOnce(old.promise).mockReturnValueOnce(next.promise);
    render(<ChatPanel />);
    beginEdit('A draft');
    await waitFor(() => expect(mocks.update).toHaveBeenCalledTimes(1));
    act(() => updateRun({ run_id: 'run-b', goal: 'B goal' }));
    beginEdit('B draft');
    await waitFor(() => expect(mocks.update).toHaveBeenCalledTimes(2));
    await act(async () => old.resolve(true));
    expect((screen.getByRole('textbox', { name: '编辑当前目标' }) as HTMLInputElement).value).toBe(
      'B draft'
    );
    expect((screen.getByRole('button', { name: /^保存$/ }) as HTMLButtonElement).disabled).toBe(
      true
    );
    expect(screen.queryByText(/目标已更新；/)).toBeNull();
    await act(async () => next.resolve(false));
    expect((screen.getByRole('textbox', { name: '编辑当前目标' }) as HTMLInputElement).value).toBe(
      'B draft'
    );
  });
});

describe('composer Steer controls', () => {
  it('通过可聚焦按钮按相邻输入身份排序，首尾方向不发送请求', () => {
    mocks.queue = [queueItem('a'), queueItem('b'), queueItem('c')];
    render(<ChatPanel />);
    const first = within(screen.getByRole('group', { name: 'Steer 1' }));
    const middle = within(screen.getByRole('group', { name: 'Steer 2' }));
    const last = within(screen.getByRole('group', { name: 'Steer 3' }));
    expect((first.getByRole('button', { name: '上移 Steer' }) as HTMLButtonElement).disabled).toBe(
      true
    );
    expect((last.getByRole('button', { name: '下移 Steer' }) as HTMLButtonElement).disabled).toBe(
      true
    );
    const up = middle.getByRole('button', { name: '上移 Steer' });
    up.focus();
    expect(document.activeElement).toBe(up);
    fireEvent.click(up);
    expect(mocks.reorder).toHaveBeenLastCalledWith('b', 'a');
    fireEvent.click(middle.getByRole('button', { name: '下移 Steer' }));
    expect(mocks.reorder).toHaveBeenLastCalledWith('b', 'c');
    expect(mocks.reorder).toHaveBeenCalledTimes(2);
  });

  it('键盘排序不能跨相邻渠道输入或绕过正在处理的编辑', async () => {
    mocks.queue = [queueItem('a'), { ...queueItem('channel'), channelOwned: true }, queueItem('b')];
    const view = render(<ChatPanel />);
    expect(
      (
        within(screen.getByRole('group', { name: 'Steer 1' })).getByRole('button', {
          name: '下移 Steer',
        }) as HTMLButtonElement
      ).disabled
    ).toBe(true);
    expect(
      (
        within(screen.getByRole('group', { name: 'Steer 3' })).getByRole('button', {
          name: '上移 Steer',
        }) as HTMLButtonElement
      ).disabled
    ).toBe(true);
    mocks.queue = [queueItem('a'), queueItem('b')];
    view.rerender(<ChatPanel />);
    const pending = deferred<boolean>();
    mocks.replace.mockReturnValueOnce(pending.promise);
    const first = within(screen.getByRole('group', { name: 'Steer 1' }));
    fireEvent.click(first.getByRole('button', { name: '编辑排队消息' }));
    fireEvent.click(first.getByRole('button', { name: '保存 Steer 编辑' }));
    expect((first.getByRole('button', { name: '下移 Steer' }) as HTMLButtonElement).disabled).toBe(
      true
    );
    fireEvent.click(first.getByRole('button', { name: '下移 Steer' }));
    expect(mocks.reorder).not.toHaveBeenCalled();
    await act(async () => pending.resolve(false));
    expect((first.getByRole('button', { name: '下移 Steer' }) as HTMLButtonElement).disabled).toBe(
      false
    );
  });

  it.each(['composition', 'webkit'] as const)(
    'keeps a %s IME confirmation in the editor until a separate save',
    async (mode) => {
      mocks.queue = [queueItem('a')];
      render(<ChatPanel />);
      fireEvent.click(screen.getByRole('button', { name: '编辑排队消息' }));
      const editor = screen.getByRole('textbox', { name: '编辑排队消息' });
      fireEvent.change(editor, { target: { value: '尚在选词的中文' } });
      fireEvent.keyDown(editor, {
        key: 'Enter',
        isComposing: mode === 'composition',
        keyCode: mode === 'webkit' ? 229 : 13,
      });
      expect(mocks.replace).not.toHaveBeenCalled();
      expect((editor as HTMLInputElement).value).toBe('尚在选词的中文');
      fireEvent.keyDown(editor, { key: 'Enter', isComposing: false, keyCode: 13 });
      await waitFor(() =>
        expect(mocks.replace).toHaveBeenCalledExactlyOnceWith('a', '尚在选词的中文')
      );
    }
  );

  it('uses the original edit/reorder/delete/execute callbacks for the addressed queue item', async () => {
    mocks.queue = [queueItem('a'), queueItem('b')];
    render(<ChatPanel />);
    expect(screen.getByText('Steer · 2 条')).toBeTruthy();
    const a = screen.getByRole('group', { name: 'Steer 1' });
    const b = screen.getByRole('group', { name: 'Steer 2' });
    fireEvent.dragStart(a);
    fireEvent.dragOver(b);
    fireEvent.drop(b);
    expect(mocks.reorder).toHaveBeenCalledWith('a', 'b');
    fireEvent.click(within(a).getByRole('button', { name: '编辑排队消息' }));
    fireEvent.change(within(a).getByRole('textbox', { name: '编辑排队消息' }), {
      target: { value: '修改后的 Steer 🧭' },
    });
    fireEvent.click(within(a).getByRole('button', { name: '保存 Steer 编辑' }));
    await waitFor(() => expect(mocks.replace).toHaveBeenCalledWith('a', '修改后的 Steer 🧭'));
    await waitFor(() => expect(within(a).queryByRole('textbox')).toBeNull());
    fireEvent.click(within(b).getByRole('button', { name: '立即执行 Steer' }));
    await waitFor(() => expect(mocks.steer).toHaveBeenCalledWith('b'));
    await waitFor(() => expect(screen.getByText('已送达当前任务')).toBeTruthy());
    fireEvent.click(within(b).getByRole('button', { name: '移出队列' }));
    expect(mocks.remove).toHaveBeenCalledWith('b');
  });

  it.each(['false', 'throw'] as const)(
    'keeps the edit draft after a %s replacement',
    async (failure) => {
      mocks.queue = [queueItem('a')];
      if (failure === 'false') mocks.replace.mockResolvedValue(false);
      else mocks.replace.mockRejectedValue(new Error('queue revision changed'));
      render(<ChatPanel />);
      fireEvent.click(screen.getByRole('button', { name: '编辑排队消息' }));
      fireEvent.change(screen.getByRole('textbox', { name: '编辑排队消息' }), {
        target: { value: '不丢草稿' },
      });
      fireEvent.click(screen.getByRole('button', { name: '保存 Steer 编辑' }));
      await waitFor(() => expect(screen.getByRole('alert')).toBeTruthy());
      expect(
        (screen.getByRole('textbox', { name: '编辑排队消息' }) as HTMLInputElement).value
      ).toBe('不丢草稿');
    }
  );

  it('refuses to submit an editor whose underlying queue identity changed', async () => {
    mocks.queue = [queueItem('a')];
    const ui = render(<ChatPanel />);
    fireEvent.click(screen.getByRole('button', { name: '编辑排队消息' }));
    fireEvent.change(screen.getByRole('textbox', { name: '编辑排队消息' }), {
      target: { value: '过期草稿' },
    });
    mocks.queue = [
      {
        ...queueItem('a', '另一次编辑'),
        identity: { ...queueItem('a').identity, revision: 2, payload_sha256: 'new' },
      },
    ];
    ui.rerender(<ChatPanel />);
    fireEvent.click(screen.getByRole('button', { name: '保存 Steer 编辑' }));
    expect(mocks.replace).not.toHaveBeenCalled();
    expect(screen.getByRole('alert').textContent).toContain('排队消息已变化');
  });

  it('keeps an attachment-only edit without treating an unconfirmed execution as retained', async () => {
    mocks.queue = [
      {
        ...queueItem('a'),
        attachments: [{ name: 'a.txt', mime_type: 'text/plain', data: 'YQ==', size: 1 }],
      },
    ];
    mocks.steer.mockResolvedValue(false);
    render(<ChatPanel />);
    fireEvent.click(screen.getByRole('button', { name: '编辑排队消息' }));
    fireEvent.change(screen.getByRole('textbox', { name: '编辑排队消息' }), {
      target: { value: '' },
    });
    fireEvent.keyDown(screen.getByRole('textbox', { name: '编辑排队消息' }), { key: 'Enter' });
    await waitFor(() => expect(mocks.replace).toHaveBeenCalledWith('a', ''));
    await waitFor(() => expect(screen.queryByRole('textbox', { name: '编辑排队消息' })).toBeNull());
    fireEvent.click(screen.getByRole('button', { name: '立即执行 Steer' }));
    await waitFor(() =>
      expect(screen.getByText('尚未确认送达，请查看输入状态或错误后重试')).toBeTruthy()
    );
  });

  it('does not describe an explicit rejected Steer as safe-point waiting', async () => {
    mocks.queue = [{ ...queueItem('a'), steerOutcome: 'rejected' }];
    mocks.steer.mockResolvedValue(false);
    render(<ChatPanel />);
    fireEvent.click(screen.getByRole('button', { name: '立即执行 Steer' }));
    await waitFor(() =>
      expect(screen.getByText('尚未确认送达，请查看输入状态或错误后重试')).toBeTruthy()
    );
    expect(screen.getByText('已拒绝')).toBeTruthy();
    expect(screen.queryByText('已保留在队列，等待可用安全点')).toBeNull();
  });

  it('offers an explicit abandon action only for a recovery-required channel input', () => {
    mocks.queue = [
      { ...queueItem('channel'), channelOwned: true, phase: 'recovery_required' },
      queueItem('gui'),
    ];
    render(<ChatPanel />);
    const owned = screen.getByRole('group', { name: 'Steer 1' });
    const abandon = within(owned).getByRole('button', { name: '放弃这条待恢复消息' });
    expect((abandon as HTMLButtonElement).disabled).toBe(false);
    // 停止排队不等于撤销已发生操作：移除入口对渠道项仍然禁用。
    expect(
      (within(owned).getByRole('button', { name: '移出队列' }) as HTMLButtonElement).disabled
    ).toBe(true);
    fireEvent.click(abandon);
    expect(mocks.abandon).toHaveBeenCalledWith('channel');
    expect(mocks.remove).not.toHaveBeenCalled();
    expect(mocks.steer).not.toHaveBeenCalled();
  });

  it('does not offer abandon for channel input that is not blocked by recovery', () => {
    mocks.queue = [{ ...queueItem('channel'), channelOwned: true }];
    render(<ChatPanel />);
    const owned = screen.getByRole('group', { name: 'Steer 1' });
    expect(within(owned).queryByRole('button', { name: '放弃这条待恢复消息' })).toBeNull();
    for (const button of within(owned).getAllByRole('button'))
      expect((button as HTMLButtonElement).disabled).toBe(true);
  });

  it('does not let a channel-owned input be dragged, edited, executed or removed', () => {
    mocks.queue = [{ ...queueItem('channel'), channelOwned: true }, queueItem('gui')];
    render(<ChatPanel />);
    const owned = screen.getByRole('group', { name: 'Steer 1' });
    const gui = screen.getByRole('group', { name: 'Steer 2' });
    expect(owned.draggable).toBe(false);
    expect(within(owned).getByText('渠道处理')).toBeTruthy();
    for (const button of within(owned).getAllByRole('button'))
      expect((button as HTMLButtonElement).disabled).toBe(true);
    fireEvent.dragStart(gui);
    fireEvent.drop(owned);
    fireEvent.dragStart(owned);
    fireEvent.drop(gui);
    expect(mocks.reorder).not.toHaveBeenCalled();
    expect(mocks.replace).not.toHaveBeenCalled();
    expect(mocks.remove).not.toHaveBeenCalled();
    expect(mocks.steer).not.toHaveBeenCalled();
  });
});

describe('canonical branch prefix', () => {
  for (const pauseAt of ['branch-return', 'target-restore'] as const) {
    it.each(['conversation', 'workspace', 'generation', 'view-epoch', 'same-target'] as const)(
      `preserves the created branch but sends only to its original opened target after ${pauseAt}: %s`,
      async (transition) => {
        mocks.renderRealBubble = true;
        useTaskRuntimeStore.setState({ activeRun: null });
        const originalBranch = useConversationStore.getState().branchCurrent;
        const targetId = 'opened-original-branch';
        const snapshotId = 'opened-original-branch-S';
        const restored = {
          success: true,
          message_count: 1,
          workspace_id: workspace.id,
          workspace_generation: workspace.product_data_generation,
          conversation_id: targetId,
          snapshot_id: snapshotId,
          readiness: 'ready' as const,
        };
        const restoreGate = deferred<typeof restored>();
        const callerGate = deferred<void>();
        const reachedTarget = deferred<void>();
        const branchRpc = vi.spyOn(conversationApi, 'branch').mockResolvedValue({
          success: true,
          source_id: run.conversation_id,
          id: targetId,
          message_count: 1,
          target_content: '原目标用户问题',
        });
        vi.spyOn(conversationApi, 'list').mockResolvedValue([]);
        vi.spyOn(conversationApi, 'get').mockResolvedValue({
          id: targetId,
          conversation_id: targetId,
          database_id: 'original-branch-db',
          workspace_id: workspace.id,
          workspace_generation: workspace.product_data_generation,
          tool_summaries: [],
          title: '原已创建分支',
          created_at: '',
          updated_at: '',
          messages: [
            {
              role: 'user',
              content: '保留前缀',
              created_at: '2026-11-16T00:00:00Z',
              history_message_id: 'target-prefix',
            },
          ],
          history: { snapshot_id: snapshotId, has_more: false, next_before_id: null },
        });
        const restoreRpc = vi
          .spyOn(conversationApi, 'restore')
          .mockImplementation(async () =>
            pauseAt === 'target-restore' ? restoreGate.promise : restored
          );
        const returnGate = vi.fn(async (id: string) => {
          const receipt = await originalBranch(id);
          reachedTarget.resolve();
          await callerGate.promise;
          return receipt;
        });
        useConversationStore.setState({ branchCurrent: returnGate });
        useChatStore.setState({
          messages: [
            { id: 'original-user', role: 'user', content: '原目标用户问题', timestamp: 1 },
            {
              id: 'original-answer',
              role: 'assistant',
              content: '原确认回答',
              finalAnswerConfirmed: true,
              timestamp: 2,
            },
          ],
        });
        try {
          render(<ChatPanel />);
          fireEvent.click(screen.getByRole('button', { name: '重新生成' }));
          await waitFor(() => expect(restoreRpc).toHaveBeenCalledTimes(1));
          if (pauseAt === 'branch-return') {
            await reachedTarget.promise;
            expect(useConversationStore.getState().activeId).toBe(targetId);
            expect(useConversationStore.getState().history.restore).toBe('ready');
          }
          if (transition !== 'same-target')
            act(() => {
              const targetWorkspace = transition === 'workspace' ? 'workspace-b' : workspace.id;
              const targetGeneration =
                transition === 'generation'
                  ? 'replacement-generation'
                  : workspace.product_data_generation;
              useWorkspaceStore.setState({
                current: {
                  ...workspace,
                  id: targetWorkspace,
                  product_data_generation: targetGeneration,
                },
              });
              useConversationStore.setState({
                workspaceId: targetWorkspace,
                activeId: transition === 'view-epoch' ? targetId : 'new-ready-conversation',
                newConversationEpoch: transition === 'view-epoch' ? 2 : 1,
                isLoading: false,
                history: {
                  ...initialHistoryReadState,
                  workspaceId: targetWorkspace,
                  conversationId: transition === 'view-epoch' ? targetId : 'new-ready-conversation',
                  pages: 1,
                  snapshotId: 'new-Ready-S',
                  restore: 'ready',
                },
              });
              useChatStore.setState({
                messages: [
                  {
                    id: 'new-view-user',
                    role: 'user',
                    content: '新就绪视图不可错发',
                    timestamp: 3,
                  },
                ],
              });
            });
          await act(async () => {
            restoreGate.resolve(restored);
            callerGate.resolve();
          });
          if (transition === 'same-target') {
            await waitFor(() =>
              expect(mocks.send).toHaveBeenCalledExactlyOnceWith('原目标用户问题', undefined)
            );
            expect(useConversationStore.getState().activeId).toBe(targetId);
          } else {
            expect(mocks.send).not.toHaveBeenCalled();
            expect(useChatStore.getState().messages[0]?.content).toBe('新就绪视图不可错发');
          }
          expect(branchRpc).toHaveBeenCalledTimes(1);
        } finally {
          useConversationStore.setState({ branchCurrent: originalBranch });
        }
      }
    );
  }

  it.each(['workspace', 'generation', 'conversation-epoch', 'same-row-version'] as const)(
    'does not branch or send a same-ID replacement after original cancel pauses across %s',
    async (transition) => {
      mocks.renderRealBubble = true;
      useTaskRuntimeStore.setState({ activeRun: null });
      const originalBranch = useConversationStore.getState().branchCurrent;
      const branch = vi.fn().mockResolvedValue({ id: 'wrong-branch', targetContent: '新视图内容' });
      useConversationStore.setState({ branchCurrent: branch });
      const cancellation = deferred<void>();
      mocks.chatCancel.mockReturnValue(cancellation.promise);
      useChatStore.setState({
        messages: [
          {
            id: 'history:1',
            role: 'user',
            content: '原用户问题',
            timestamp: 1,
            historyMessageId: '1',
            historySnapshotId: 'original-S',
            historyWorkspaceGeneration: workspace.product_data_generation,
          },
          {
            id: 'history:2',
            role: 'assistant',
            content: '原已确认回答',
            finalAnswerConfirmed: true,
            timestamp: 2,
          },
        ],
      });
      try {
        render(<ChatPanel />);
        fireEvent.click(screen.getByRole('button', { name: '重新生成' }));
        expect(mocks.chatCancel).toHaveBeenCalledTimes(1);
        act(() => {
          if (transition === 'workspace') {
            useWorkspaceStore.setState({
              current: { ...workspace, id: 'workspace-b', product_data_generation: 'generation-b' },
            });
            useConversationStore.setState({ workspaceId: 'workspace-b' });
          } else if (transition === 'generation')
            useWorkspaceStore.setState({
              current: { ...workspace, product_data_generation: 'replacement-generation' },
            });
          else if (transition === 'conversation-epoch')
            useConversationStore.setState({ newConversationEpoch: 2 });
          const generation = useWorkspaceStore.getState().current?.product_data_generation;
          useChatStore.setState({
            messages: [
              {
                id: 'history:1',
                role: 'user',
                content: '新视图同名问题',
                timestamp: 3,
                historyMessageId: '1',
                historySnapshotId: 'replacement-S',
                historyWorkspaceGeneration: generation,
              },
              {
                id: 'history:2',
                role: 'assistant',
                content: '新视图回答',
                finalAnswerConfirmed: true,
                timestamp: 4,
              },
            ],
          });
        });
        await act(async () => cancellation.resolve());
        expect(branch).not.toHaveBeenCalled();
        expect(mocks.send).not.toHaveBeenCalled();
        expect(useChatStore.getState().messages[0]?.content).toBe('新视图同名问题');
      } finally {
        useConversationStore.setState({ branchCurrent: originalBranch });
      }
    }
  );

  it('重新生成后续回复时保留前缀native与工具顺序，不把新steps随旧round一起清空', async () => {
    mocks.renderRealBubble = true;
    useTaskRuntimeStore.setState({ activeRun: null });
    const original = useConversationStore.getState().branchCurrent;
    const branch = vi
      .fn()
      .mockImplementation(async () => openedBranchForTest('branch-canonical', '第二轮问题'));
    useConversationStore.setState({ branchCurrent: branch });
    useChatStore.setState({
      isStreaming: false,
      messages: [
        { id: 'u1', role: 'user', content: '第一轮问题', timestamp: 1 },
        {
          id: 'a1',
          role: 'assistant',
          content: '第一轮已确认回答',
          timestamp: 2,
          finalAnswerConfirmed: true,
          assistantBlocks: [
            {
              block: {
                block_id: 'before',
                request_id: 'request-one',
                sequence: 0,
                phase: 'commentary',
                delta: '原生进度',
                complete: true,
                provider: null,
                reasoning: null,
              },
              content: '原生进度',
            },
          ],
          executionSteps: [
            { type: 'assistant', index: 0 },
            { type: 'tool', callId: 'original-tool' },
          ],
        },
        { id: 'u2', role: 'user', content: '第二轮问题', timestamp: 3 },
        {
          id: 'a2',
          role: 'assistant',
          content: '第二轮已确认回答',
          timestamp: 4,
          finalAnswerConfirmed: true,
        },
      ],
    });
    try {
      render(<ChatPanel />);
      const buttons = screen.getAllByRole('button', { name: '重新生成' });
      const last = buttons.at(-1);
      if (!last) throw new Error('missing regenerate');
      fireEvent.click(last);
      await waitFor(() => expect(mocks.send).toHaveBeenCalled());
      const prefix = useChatStore
        .getState()
        .messages.find((message) => message.role === 'assistant');
      expect(prefix?.assistantBlocks?.at(0)?.block.block_id).toBe('before');
      expect(prefix?.executionSteps).toEqual([
        { type: 'assistant', index: 0 },
        { type: 'tool', callId: 'original-tool' },
      ]);
    } finally {
      useConversationStore.setState({ branchCurrent: original });
    }
  });
});

describe('历史重发的原附件完整性', () => {
  beforeEach(() => vi.stubGlobal('crypto', webcrypto));
  afterEach(() => vi.unstubAllGlobals());

  it('drains only the selected message resource page then restores a 400k original data URL before regenerating', async () => {
    mocks.renderRealBubble = true;
    useTaskRuntimeStore.setState({ activeRun: null });
    const original = useConversationStore.getState().branchCurrent;
    const branch = vi
      .fn()
      .mockImplementation(async () => openedBranchForTest('resend-branch', '原图片问题'));
    useConversationStore.setState({ branchCurrent: branch });
    const url = 'data:image/png;base64,' + 'a'.repeat(400000);
    const reference = {
      ref: 'original-resource-url',
      bytes: String(new TextEncoder().encode(url).byteLength),
      sha256: createHash('sha256').update(url).digest('hex'),
      field: 'metadata_text' as const,
    };
    const historyId = '9007199254740993';
    const user = {
      id: 'original-user',
      role: 'user' as const,
      content: '原图片问题',
      timestamp: 1,
      historyMessageId: historyId,
      historySnapshotId: 'original-snapshot',
      historyWorkspaceGeneration: workspace.product_data_generation,
      nativeHistory: {
        displayRef: 'original-display',
        cursor: 'original-attachment-page',
        state: 'partial' as const,
        hasMore: true,
        error: null,
        pendingDetailCount: 1,
        parts: [],
        info: {
          native: false,
          canonical_ordinal: '0',
          metadata_complete: false,
          raw_blocks: null,
          approved_blocks: null,
          execution_status: { state: 'absent' as const },
          publication_pending: false,
          provenance_pending: true,
        },
      },
    };
    useChatStore.setState({
      messages: [
        user,
        {
          id: 'original-answer',
          role: 'assistant',
          content: '原回答',
          timestamp: 2,
          finalAnswerConfirmed: true,
        },
      ],
    });
    const fields = {
      name: { state: 'loaded', value: '原图片.png' },
      mime_type: { state: 'loaded', value: 'image/png' },
      size: { state: 'loaded', value: '6' },
      source: { state: 'loaded', value: 'upload' },
      url: { state: 'deferred', reference },
    };
    const fragment = {
      message: { role: 'user', content: null, created_at: '2026-11-14T00:00:00Z' },
      native_parts: [],
      approved_tool_calls: [],
      activity_page: null,
      display_fragment: { kind: 'resources', body_complete: true, body_ref: null },
      resource_page: {
        history_message_id: historyId,
        version_id: 'original-version',
        display_content_kind: 'absent',
        text_joiner: '',
        display_content: null,
        content_ref: null,
        parts: [],
        attachments: [
          {
            position: '0',
            original_node: {
              kind: 'object',
              path: '/attachments/0',
              position: '0',
              name: null,
              child_count: '5',
              value: null,
              reference: { view_ref: 'original-node' },
            },
            fields,
          },
        ],
        has_more: false,
        next_after: null,
        complete: false,
        pending_detail_count: 1,
      },
    };
    const native = vi.spyOn(conversationApi, 'nativeDisplayPage').mockResolvedValueOnce({
      ...fragment,
      workspace_id: workspace.id,
      workspace_generation: workspace.product_data_generation,
      conversation_id: run.conversation_id,
      snapshot_id: 'original-snapshot',
      history_message_id: historyId,
      native_display_ref: 'original-display',
      fragments: [fragment],
      tool_summaries: [],
      has_more: false,
      next_cursor: null,
      pending_detail_count: 1,
      display_state: 'pending',
    } as Awaited<ReturnType<typeof conversationApi.nativeDisplayPage>>);
    const result = deferred<{
      ref: string;
      bytes: string;
      content: string;
      complete: boolean;
      next_cursor: null;
    }>();
    const read = vi.spyOn(conversationApi, 'historyContent').mockReturnValueOnce(result.promise);
    try {
      render(<ChatPanel />);
      fireEvent.click(screen.getByRole('button', { name: '重新生成' }));
      await waitFor(() => expect(read).toHaveBeenCalled());
      expect(native).toHaveBeenCalledTimes(1);
      expect(branch).not.toHaveBeenCalled();
      expect(mocks.send).not.toHaveBeenCalled();
      await act(async () =>
        result.resolve({
          ref: reference.ref,
          bytes: reference.bytes,
          content: url,
          complete: true,
          next_cursor: null,
        })
      );
      await waitFor(() => expect(mocks.send).toHaveBeenCalled());
      expect(mocks.send).toHaveBeenCalledExactlyOnceWith('原图片问题', [
        {
          name: '原图片.png',
          mime_type: 'image/png',
          size: 6,
          source: 'upload',
          data: 'a'.repeat(400000),
        },
      ]);
    } finally {
      useConversationStore.setState({ branchCurrent: original });
    }
  });

  it.each(['regenerate', 'edit'] as const)(
    'reads original deferred attachments before %s creates a branch or sends',
    async (mode) => {
      mocks.renderRealBubble = true;
      useTaskRuntimeStore.setState({ activeRun: null });
      const original = useConversationStore.getState().branchCurrent;
      const branch = vi
        .fn()
        .mockImplementation(async () => openedBranchForTest('resend-branch', '原问题'));
      useConversationStore.setState({ branchCurrent: branch });
      const attachment = {
        name: '原图片.png',
        mime_type: 'image/png',
        size: 6,
        url: 'data:image/png;base64,5Y6f5paH',
        source: 'upload' as const,
      };
      const raw = JSON.stringify({ attachments: [attachment] });
      const reference = {
        ref: 'original-attachments',
        bytes: String(new TextEncoder().encode(raw).byteLength),
        sha256: createHash('sha256').update(raw).digest('hex'),
      };
      useChatStore.setState({
        messages: [
          {
            id: 'original-user',
            role: 'user',
            content: '原问题',
            timestamp: 1,
            historyMessageId: '9007199254740993',
            historySnapshotId: 'original-snapshot',
            historyWorkspaceGeneration: workspace.product_data_generation,
            deferredHistoryFields: { attachments_json: reference },
          },
          {
            id: 'original-answer',
            role: 'assistant',
            content: '原回答',
            timestamp: 2,
            finalAnswerConfirmed: true,
          },
        ],
      });
      const result = deferred<{
        ref: string;
        bytes: string;
        content: string;
        complete: boolean;
        next_cursor: null;
      }>();
      const read = vi.spyOn(conversationApi, 'historyContent').mockReturnValueOnce(result.promise);
      try {
        render(<ChatPanel />);
        if (mode === 'regenerate')
          fireEvent.click(screen.getByRole('button', { name: '重新生成' }));
        else {
          fireEvent.click(screen.getByRole('button', { name: '编辑' }));
          fireEvent.change(screen.getByRole('textbox'), { target: { value: '编辑后的原问题' } });
          fireEvent.click(screen.getByRole('button', { name: '发送' }));
        }
        await waitFor(() => expect(read).toHaveBeenCalled());
        expect(branch).not.toHaveBeenCalled();
        expect(mocks.send).not.toHaveBeenCalled();
        await act(async () =>
          result.resolve({
            ref: reference.ref,
            bytes: reference.bytes,
            content: raw,
            complete: true,
            next_cursor: null,
          })
        );
        await waitFor(() => expect(mocks.send).toHaveBeenCalled());
        expect(branch).toHaveBeenCalledExactlyOnceWith('original-user');
        expect(mocks.send).toHaveBeenCalledExactlyOnceWith(
          mode === 'regenerate' ? '原问题' : '编辑后的原问题',
          [
            {
              name: attachment.name,
              mime_type: attachment.mime_type,
              size: attachment.size,
              data: '5Y6f5paH',
              source: 'upload',
            },
          ]
        );
      } finally {
        useConversationStore.setState({ branchCurrent: original });
      }
    }
  );

  it.each(['source-change', 'unavailable-blob'] as const)(
    'refuses branch and send after %s while original attachment loading is pending',
    async (failure) => {
      mocks.renderRealBubble = true;
      useTaskRuntimeStore.setState({ activeRun: null });
      const original = useConversationStore.getState().branchCurrent;
      const branch = vi.fn().mockResolvedValue({ id: 'must-not-create', targetContent: '原问题' });
      useConversationStore.setState({ branchCurrent: branch });
      const raw = JSON.stringify({
        attachments: [
          {
            name: '原文件.txt',
            mime_type: 'text/plain',
            size: 6,
            url:
              failure === 'unavailable-blob'
                ? 'artifact://original-file'
                : 'data:text/plain;base64,5Y6f5paH',
          },
        ],
      });
      const reference = {
        ref: 'original-attachments',
        bytes: String(new TextEncoder().encode(raw).byteLength),
        sha256: createHash('sha256').update(raw).digest('hex'),
      };
      useChatStore.setState({
        messages: [
          {
            id: 'original-user',
            role: 'user',
            content: '原问题',
            timestamp: 1,
            historyMessageId: '9',
            historySnapshotId: 'original-snapshot',
            historyWorkspaceGeneration: workspace.product_data_generation,
            deferredHistoryFields: { attachments_json: reference },
          },
          {
            id: 'answer',
            role: 'assistant',
            content: '原回答',
            timestamp: 2,
            finalAnswerConfirmed: true,
          },
        ],
      });
      const result = deferred<{
        ref: string;
        bytes: string;
        content: string;
        complete: boolean;
        next_cursor: null;
      }>();
      const read = vi.spyOn(conversationApi, 'historyContent').mockReturnValueOnce(result.promise);
      try {
        render(<ChatPanel />);
        fireEvent.click(screen.getByRole('button', { name: '重新生成' }));
        await waitFor(() => expect(read).toHaveBeenCalled());
        if (failure === 'source-change')
          act(() => useConversationStore.setState({ activeId: 'new-conversation' }));
        await act(async () =>
          result.resolve({
            ref: reference.ref,
            bytes: reference.bytes,
            content: raw,
            complete: true,
            next_cursor: null,
          })
        );
        await new Promise((resolve) => setTimeout(resolve, 0));
        expect(branch).not.toHaveBeenCalled();
        expect(mocks.send).not.toHaveBeenCalled();
      } finally {
        useConversationStore.setState({ branchCurrent: original });
      }
    }
  );
});

it.each([
  {
    from: { workspace_id: 'source', conversation_id: 'sender' },
    label: '来自 Agent · source/sender',
  },
  { from: null, label: '来自 Agent · 来源未提供' },
])(
  'shows a typed inbox-only Agent input in the real empty ChatPanel with $label',
  ({ from, label }) => {
    mocks.renderRealBubble = true;
    useTaskRuntimeStore.setState({ activeRun: null });
    const record = {
      message_id: 'inbox-only',
      route: { workspace_id: workspace.id, conversation_id: run.conversation_id },
      payload: {
        message_id: 'inbox-only',
        from,
        to: { workspace_id: workspace.id, conversation_id: run.conversation_id },
        origin: 'agent' as const,
        payload: { kind: 'text' as const, text: '只有真实收件，没有本地用户或助手消息' },
        created_at: '2026-10-28T07:00:00Z',
      },
      persisted_at: '2026-10-28T07:00:00Z',
      phase: 'persisted',
      outcome: null,
      drained: false,
      reason: null,
      turn_id: null,
      attempt: 0,
    };
    useChatStore.setState({
      agentInputs: [record],
      agentInputsBinding: JSON.stringify([
        workspace.id,
        workspace.product_data_generation,
        run.conversation_id,
        1,
      ]),
    });
    render(<ChatPanel />);
    expect(screen.getByText(label)).toBeDefined();
    expect(screen.getByText('只有真实收件，没有本地用户或助手消息')).toBeDefined();
    expect(screen.queryByRole('button', { name: '编辑' })).toBeNull();
    expect(useChatStore.getState().messages).toEqual([]);
  }
);

it('等待首条启动回执只显示正在提交，不冒充后端运行状态', () => {
  mocks.submitting = true;
  render(<ChatPanel />);
  expect(screen.getByText('正在提交')).toBeTruthy();
  expect(useChatStore.getState().runStatus).toBe('idle');
});

describe('composer Goal 暂停与恢复', () => {
  function seedRunningSubagent() {
    useSubagentRunStore.setState({
      runs: {
        'run-a\u0000run-a:task-1:1:1': {
          subagentRunId: 'run-a:task-1:1:1',
          runId: run.run_id,
          workspaceId: workspace.id,
          conversationId: run.conversation_id,
          status: 'running',
          agent: 'coder',
          startedAt: 1,
          events: [],
        },
      },
    });
  }

  it('暂停按精确目标发出并等待原运行确认后才显示已暂停', async () => {
    updateRun({ status: 'running' });
    const pending = deferred<TaskRunControlReceipt>();
    mocks.pause.mockReturnValue(pending.promise);
    render(<ChatPanel />);
    fireEvent.click(screen.getByRole('button', { name: '暂停当前目标' }));
    expect(mocks.pause).toHaveBeenCalledWith({
      workspace_id: workspace.id,
      run_id: run.run_id,
      workspace_generation: workspace.product_data_generation,
    });
    expect(screen.getByText('暂停请求处理中')).toBeTruthy();
    expect(screen.queryByRole('button', { name: '恢复当前目标' })).toBeNull();
    await act(async () => {
      // 暂停只改变信号；只有原运行回执 + 刷新后的记录确认进入 paused 才能显示恢复。
      updateRun({ status: 'paused' });
      pending.resolve({ success: true, run_id: run.run_id });
      await pending.promise;
    });
    await waitFor(() => expect(screen.getByRole('button', { name: '恢复当前目标' })).toBeTruthy());
    expect(screen.getByText('目标已暂停')).toBeTruthy();
  });

  it('暂停被拒绝时保留原错误，不伪装成已暂停', async () => {
    updateRun({ status: 'running' });
    mocks.pause.mockResolvedValue({ success: false, run_id: run.run_id });
    render(<ChatPanel />);
    fireEvent.click(screen.getByRole('button', { name: '暂停当前目标' }));
    await waitFor(() => expect(screen.getByRole('alert')).toBeTruthy());
    expect(screen.queryByRole('button', { name: '恢复当前目标' })).toBeNull();
    expect(screen.getByRole('button', { name: '暂停当前目标' })).toBeTruthy();
  });

  it('原运行已失败时禁用暂停并说明原因', () => {
    updateRun({ status: 'failed' });
    render(<ChatPanel />);
    const pause = screen.getByRole('button', { name: '暂停当前目标' }) as HTMLButtonElement;
    expect(pause.disabled).toBe(true);
    expect(pause.title).toBe('原运行已失败，请在任务详情中处理');
  });

  it('仍有子执行结算时禁用恢复并提示等待', () => {
    updateRun({ status: 'paused' });
    seedRunningSubagent();
    render(<ChatPanel />);
    const resume = screen.getByRole('button', { name: '恢复当前目标' }) as HTMLButtonElement;
    expect(resume.disabled).toBe(true);
    expect(resume.title).toBe('等待 1 个子智能体结算');
    expect(screen.getByText(/等待 1 个子智能体结算/)).toBeTruthy();
  });

  it('结算完成后恢复走原 resume 分流并回到运行中', async () => {
    updateRun({ status: 'paused' });
    render(<ChatPanel />);
    const resume = screen.getByRole('button', { name: '恢复当前目标' }) as HTMLButtonElement;
    expect(resume.disabled).toBe(false);
    fireEvent.click(resume);
    await waitFor(() =>
      expect(mocks.resume).toHaveBeenCalledWith({
        workspace_id: workspace.id,
        run_id: run.run_id,
        workspace_generation: workspace.product_data_generation,
      })
    );
    await waitFor(() => expect(screen.getByText('目标已恢复运行')).toBeTruthy());
  });

  it('Interrupted remains terminal while the exact follow-up receipt is shown', async () => {
    updateRun({ status: 'interrupted' });
    mocks.resume.mockResolvedValueOnce({
      kind: 'followup_queued',
      previous_run_id: run.run_id,
      delivery: {
        message_id: 'accepted-interrupted-followup',
        target: { workspace_id: workspace.id, conversation_id: run.conversation_id },
        phase: 'mailbox_accepted',
        outcome: null,
        drained: false,
        reason: null,
        persisted_at: '2026-11-17T10:00:00Z',
        duplicate: true,
        durability: { status: 'confirmed' },
      },
    });
    render(<ChatPanel />);
    expect(screen.queryByRole('button', { name: '恢复当前目标' })).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: '在本会话接续已中断运行' }));
    await waitFor(() => expect(screen.getByRole('status').textContent).toContain('接续消息已存在'));
    expect(screen.getByRole('status').textContent).toContain('accepted-interrupted-followup');
    expect(mocks.refresh).not.toHaveBeenCalled();
    expect(liveRun()?.status).toBe('interrupted');
    expect(
      (screen.getByRole('button', { name: '编辑当前目标' }) as HTMLButtonElement).disabled
    ).toBe(true);
  });

  it('does not present an Interrupted TaskRun as a live pause or resume target', () => {
    updateRun({ status: 'interrupted' });
    render(<ChatPanel />);
    expect(screen.getByRole('button', { name: '在本会话接续已中断运行' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: '恢复当前目标' })).toBeNull();
    expect(screen.queryByRole('button', { name: '暂停当前目标' })).toBeNull();
    expect(
      (screen.getByRole('button', { name: '结束并删除当前目标' }) as HTMLButtonElement).disabled
    ).toBe(true);
  });

  it('恢复失败时保留目标条与原错误', async () => {
    updateRun({ status: 'paused' });
    mocks.resume.mockRejectedValue(new Error('run is not resumable'));
    render(<ChatPanel />);
    fireEvent.click(screen.getByRole('button', { name: '恢复当前目标' }));
    await waitFor(() =>
      expect(screen.getByRole('alert').textContent).toContain('run is not resumable')
    );
    expect(screen.getByRole('region', { name: '当前目标' })).toBeTruthy();
  });
});

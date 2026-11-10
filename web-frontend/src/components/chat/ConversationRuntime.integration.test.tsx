// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { PlanRevision, TaskRun, TodoItem, TodoStatus } from '../../generated';
import type { Workspace } from '../../api/endpoints';
import { conversationApi } from '../../api/endpoints';

vi.hoisted(() => {
  Object.defineProperty(window, 'matchMedia', {
    configurable: true,
    value: () => ({ matches: false, addEventListener: () => {}, removeEventListener: () => {} }),
  });
});

vi.mock('../../hooks/useTauriChat', () => ({
  useTauriChat: () => ({
    queuedInputs: [],
    isSubmitting: false,
    sendMessage: vi.fn(),
    sendApproval: vi.fn(),
    sendInput: vi.fn(),
    sendSelection: vi.fn(),
    cancel: vi.fn(),
    clearQueuedMessages: vi.fn(),
    replaceQueuedMessage: vi.fn(),
    removeQueuedMessage: vi.fn(),
    abandonChannelRecoveryInput: vi.fn(),
    reorderQueuedMessage: vi.fn(),
    steerQueuedMessage: vi.fn(),
  }),
}));
vi.mock('./ChatInput', () => ({ ChatInput: () => <div aria-label="测试输入框" /> }));
vi.mock('./MessageBubble', () => ({ MessageBubble: () => null }));
vi.mock('./HitlDialog', () => ({ HitlDialog: () => null }));
vi.mock('./WelcomeScreen', () => ({ WelcomeScreen: () => null }));
vi.mock('./FailureToast', () => ({ FailureToast: () => null }));

import { ChatPanel } from './ChatPanel';
import { useTaskRuntimeStore } from '../../stores/taskRuntimeStore';
import { useWorkspaceStore } from '../../stores/workspaceStore';
import { useConversationStore } from '../../stores/conversationStore';
import { useChatStore } from '../../stores/chatStore';
import { useSubagentRunStore, type ExecutionEvent } from '../../stores/subagentRunStore';
import { useContextPaneStore } from '../../stores/contextPaneStore';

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
  goal: '完成本次重构 🧭',
  goal_revision: 1,
  goal_sha256: 'goal-a',
  status: 'running',
  plan_id: 'plan-a',
  route: 'task',
  attended_mode: 'attended',
  created_at: '2026-11-10T00:00:00Z',
  updated_at: '2026-11-10T00:00:00Z',
};

function plan(overrides: Partial<PlanRevision> = {}): PlanRevision {
  return {
    plan_id: 'plan-a',
    run_id: run.run_id,
    revision: 1,
    domain_profile: 'general',
    domain_binding: null,
    goal_revision: run.goal_revision,
    goal_sha256: run.goal_sha256,
    assumptions: [],
    risks: [],
    execution_mode: 'sequential',
    tasks: [],
    ...overrides,
  };
}

function todo(index: number, status: TodoStatus): TodoItem {
  return {
    id: `todo-${index}`,
    run_id: run.run_id,
    task_id: `task-${index}`,
    title: `任务 ${index}`,
    status,
    retry_count: 0,
    max_retries: 1,
    owner_agent: null,
    started_at: null,
    completed_at: null,
    summary: null,
  };
}

/** 走真实 reducer 的 ingress，而不是直接改 store.runs。 */
function ingest(event: Partial<ExecutionEvent> & { subagent_run_id: string }) {
  act(() => {
    useSubagentRunStore.getState().ingest({
      kind: 'subagent',
      run_id: run.run_id,
      workspace_id: workspace.id,
      conversation_id: run.conversation_id,
      agent: 'coder',
      event: 'started',
      ...event,
    } as ExecutionEvent);
  });
}

beforeEach(() => {
  Object.defineProperty(HTMLElement.prototype, 'scrollIntoView', {
    configurable: true,
    value: vi.fn(),
  });
  Object.defineProperty(HTMLElement.prototype, 'scrollTo', {
    configurable: true,
    value: vi.fn(),
  });
  vi.spyOn(conversationApi, 'agentInputs').mockResolvedValue([]);
  useSubagentRunStore.getState().clear();
  useTaskRuntimeStore.getState().stopPolling();
  useContextPaneStore.getState().reset();
  useWorkspaceStore.setState({ current: workspace, isLoading: false });
  useConversationStore.setState({
    workspaceId: workspace.id,
    activeId: run.conversation_id,
    newConversationEpoch: 1,
    isLoading: false,
    conversations: [],
    sideConversations: [],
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
    plan: plan(),
    taskScope: {
      workspaceId: workspace.id,
      workspaceGeneration: workspace.product_data_generation,
    },
    todos: [],
    events: [],
    error: null,
    continuation: null,
    backgroundCells: [],
    historySnapshot: null,
    selectedRunId: null,
    generatingPlan: false,
  });
  useSubagentRunStore.getState().setReadBinding({
    workspaceId: workspace.id,
    workspaceGeneration: workspace.product_data_generation,
    conversationId: run.conversation_id,
    status: 'complete',
    reasons: [],
  });
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe('会话运行状态两端一致', () => {
  it('A02：普通对话没有正式计划时显示子智能体但不伪造任务条', () => {
    useTaskRuntimeStore.setState({
      activeRun: { ...run, route: 'conversation', plan_id: null },
      plan: null,
    });
    ingest({ subagent_run_id: 'run-a:inline:1:1' });
    render(<ChatPanel />);
    expect(screen.getByRole('button', { name: '子智能体：1 运行中' })).toBeTruthy();
    expect(screen.queryByRole('region', { name: '当前任务进度' })).toBeNull();
  });

  it('A03/A04：重试是独立实例，重复投递不重复计数', () => {
    ingest({ subagent_run_id: 'run-a:task-1:1:1', task_id: 'task-1', attempt: 1 });
    ingest({
      subagent_run_id: 'run-a:task-1:1:1',
      task_id: 'task-1',
      attempt: 1,
      event_id: 'duplicate',
    } as never);
    ingest({ subagent_run_id: 'run-a:task-1:1:2', task_id: 'task-1', attempt: 2 });
    render(<ChatPanel />);
    expect(screen.getByRole('button', { name: '子智能体：2 运行中' })).toBeTruthy();
  });

  it('A08：任务条按 canonical Todo 统计，异常不计入已完成', () => {
    useTaskRuntimeStore.setState({
      todos: [
        todo(1, 'completed'),
        todo(2, 'completed'),
        todo(3, 'running'),
        todo(4, 'pending'),
        todo(5, 'blocked'),
        todo(6, 'failed'),
      ],
    });
    render(<ChatPanel />);
    const strip = screen.getByRole('region', { name: '当前任务进度' });
    expect(within(strip).getByText('2 已完成')).toBeTruthy();
    expect(within(strip).getByText('1 进行中')).toBeTruthy();
    expect(within(strip).getByText('1 待处理')).toBeTruthy();
    expect(within(strip).getByText('1 阻塞')).toBeTruthy();
    expect(within(strip).getByText('1 失败')).toBeTruthy();
  });

  it('A08：Goal 版本更新后任务条显示待同步而不是旧完成率', () => {
    useTaskRuntimeStore.setState({
      activeRun: { ...run, goal_revision: 2, goal_sha256: 'goal-b' },
      todos: [todo(1, 'completed')],
    });
    render(<ChatPanel />);
    expect(screen.getByText('目标已更新，计划待同步')).toBeTruthy();
    expect(screen.queryByText('1 已完成')).toBeNull();
  });

  it('A09：任务行定位到既有任务详情，不复制控制', async () => {
    useTaskRuntimeStore.setState({ todos: [todo(1, 'running'), todo(2, 'completed')] });
    render(<ChatPanel />);
    fireEvent.click(screen.getByRole('button', { name: /展开/ }));
    fireEvent.click(screen.getByRole('button', { name: /任务 2/ }));
    await waitFor(() =>
      expect(useContextPaneStore.getState().target).toEqual({
        kind: 'tasks',
        focus: {
          workspaceId: workspace.id,
          workspaceGeneration: workspace.product_data_generation,
          runId: run.run_id,
          taskId: 'task-2',
        },
      })
    );
  });

  it('A09：子智能体弹层打开精确执行详情', () => {
    ingest({ subagent_run_id: 'run-a:task-1:1:1', task_id: 'task-1' });
    render(<ChatPanel />);
    fireEvent.click(screen.getByRole('button', { name: '子智能体：1 运行中' }));
    fireEvent.click(
      screen.getByRole('dialog', { name: '子智能体运行状态' }).querySelector('button')!
    );
    expect(useContextPaneStore.getState().target).toEqual({
      kind: 'subagent',
      runId: run.run_id,
      subagentRunId: 'run-a:task-1:1:1',
    });
  });

  it('A07：切换会话后旧记录与读取完整性一起失效', () => {
    ingest({ subagent_run_id: 'run-a:task-1:1:1', task_id: 'task-1' });
    render(<ChatPanel />);
    expect(screen.getByRole('button', { name: '子智能体：1 运行中' })).toBeTruthy();
    act(() => {
      useConversationStore.setState({ activeId: 'conversation-b' });
      useTaskRuntimeStore.setState({ activeRun: null, plan: null, todos: [] });
    });
    // 新会话沿用旧集合会串范围，因此旧计数必须消失，只保留"同步中"。
    expect(screen.queryByRole('button', { name: /运行中|已结束/ })).toBeNull();
    expect(screen.getByRole('button', { name: '子智能体同步中' })).toBeTruthy();
    expect(screen.queryByRole('region', { name: '当前任务进度' })).toBeNull();
  });

  it('A06：读取不完整时顶部只说状态不完整', () => {
    useSubagentRunStore.getState().setReadBinding({
      workspaceId: workspace.id,
      workspaceGeneration: workspace.product_data_generation,
      conversationId: run.conversation_id,
      status: 'incomplete',
      reasons: ['历史记录缺少展示补充'],
    });
    ingest({ subagent_run_id: 'run-a:task-1:1:1' });
    render(<ChatPanel />);
    expect(screen.getByRole('button', { name: '子智能体状态不完整' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: /1 运行中/ })).toBeNull();
  });
});

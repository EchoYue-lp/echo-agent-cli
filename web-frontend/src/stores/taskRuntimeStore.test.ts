import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const mocks = vi.hoisted(() => ({
  pauseRun: vi.fn(),
  cancelRun: vi.fn(),
  listRuns: vi.fn(),
  updateGoal: vi.fn(),
  configureContinuation: vi.fn(),
  resumeRun: vi.fn(),
  latestRunForConversation: vi.fn(),
  listWorkTodos: vi.fn(),
  listAgentInvocations: vi.fn(),
  listArtifacts: vi.fn(),
  listRecoveryBlockers: vi.fn(),
  getContinuation: vi.fn(),
  listBackgroundCells: vi.fn(),
  resolveRecoveryExecution: vi.fn(),
  getRun: vi.fn(),
  listEvents: vi.fn(),
  listToolExecutions: vi.fn(),
}));

vi.mock('../api/endpoints', () => ({
  taskRuntimeApi: mocks,
  toolExecutionApi: { list: mocks.listToolExecutions },
}));

import type { RunContinuationState, TaskRun, RuntimeTaskEvent } from '../generated';
import type { AgentInvocation, WorkTodoPage } from '../types/ordinaryWork';
import type { ProductDataScope, TaskEventPage, TaskRunPage } from '../api/endpoints';
import { useSubagentRunStore } from './subagentRunStore';
import { useTaskRuntimeStore, taskRuntimePresentation } from './taskRuntimeStore';
import { useToolExecutionStore } from './toolExecutionStore';
import { useChatPreviewStore } from './chatPreviewStore';
import { useConversationStore } from './conversationStore';
import { useWorkspaceStore } from './workspaceStore';

const originalRefresh = useTaskRuntimeStore.getState().refresh;

describe('real continuation receipt preview admission', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    useChatPreviewStore.setState(useChatPreviewStore.getInitialState(), true);
    useTaskRuntimeStore.getState().reset();
    useWorkspaceStore.setState({ current: null, isLoading: false });
    useConversationStore.setState({
      workspaceId: 'global',
      activeId: 'conversation-1',
      newConversationEpoch: 0,
    });
    useTaskRuntimeStore.setState({
      activeRun: { ...run('paused'), workspace_id: 'global' },
      taskScope: { workspaceId: 'global', workspaceGeneration: 'global' },
      refresh: vi.fn().mockResolvedValue(undefined),
    });
  });
  afterEach(() => {
    useTaskRuntimeStore.setState({ refresh: originalRefresh });
    useChatPreviewStore.getState().close();
    useConversationStore.setState({ activeId: null });
  });

  it('arms only after the actual foreground continuation receipt, using its original new turn identity', async () => {
    const accepted = deferred<{ kind: 'continuation_resumed'; run_id: string; turn_id: string }>();
    mocks.resumeRun.mockReturnValue(accepted.promise);
    const action = useTaskRuntimeStore.getState().resumeTaskRun();
    expect(useChatPreviewStore.getState().owner).toBeNull();
    accepted.resolve({
      kind: 'continuation_resumed',
      run_id: 'run-1',
      turn_id: 'actual-resumed-turn',
    });
    await action;
    expect(useChatPreviewStore.getState().owner).toEqual({
      workspace_id: 'global',
      workspace_generation: 'global',
      conversation_id: 'conversation-1',
      turn_id: 'actual-resumed-turn',
      message_id: 'actual-resumed-turn',
    });
    expect(useChatPreviewStore.getState().observation).toBeNull();
    expect(useTaskRuntimeStore.getState().activeRun?.status).toBe('paused');
  });

  it('does not arm for a planned resume without an original foreground turn', async () => {
    mocks.resumeRun.mockResolvedValue({ kind: 'resumed', run_id: 'run-1', turn_id: null });
    await useTaskRuntimeStore.getState().resumeTaskRun();
    expect(useChatPreviewStore.getState().owner).toBeNull();
  });

  it.each(['close', 'cancel'] as const)(
    'does not reopen preview from a late continuation receipt after %s in the same view',
    async (transition) => {
      const accepted = deferred<{
        kind: 'continuation_resumed';
        run_id: string;
        turn_id: string;
      }>();
      mocks.resumeRun.mockReturnValue(accepted.promise);
      mocks.cancelRun.mockResolvedValue({ success: true, run_id: 'run-1' });
      const originalEpoch = useChatPreviewStore.getState().activation;
      const action = useTaskRuntimeStore.getState().resumeTaskRun();
      expect(mocks.resumeRun).toHaveBeenCalledWith('global', 'run-1', 'global');
      if (transition === 'cancel') await useTaskRuntimeStore.getState().cancel('run-1');
      else useChatPreviewStore.getState().close();
      expect(useChatPreviewStore.getState().activation).toBeGreaterThan(originalEpoch);
      const receipt = {
        kind: 'continuation_resumed' as const,
        run_id: 'run-1',
        turn_id: 'late-same-view-turn',
      };
      accepted.resolve(receipt);
      expect(await action).toEqual(receipt);
      expect(useChatPreviewStore.getState().owner).toBeNull();
      expect(useChatPreviewStore.getState().closed).toBe(true);
      expect(useTaskRuntimeStore.getState().activeRun?.status).toBe('paused');
    }
  );

  it('rejects a late same-ID receipt after leaving and revisiting the original view', async () => {
    const accepted = deferred<{ kind: 'continuation_resumed'; run_id: string; turn_id: string }>();
    mocks.resumeRun.mockReturnValue(accepted.promise);
    const action = useTaskRuntimeStore.getState().resumeTaskRun();
    useConversationStore.setState({ activeId: 'other-conversation' });
    useConversationStore.setState({ activeId: 'conversation-1', newConversationEpoch: 1 });
    accepted.resolve({ kind: 'continuation_resumed', run_id: 'run-1', turn_id: 'late-turn' });
    await action;
    expect(useChatPreviewStore.getState().owner).toBeNull();
  });

  it('records an interrupted-run follow-up without changing the old run or arming its preview', async () => {
    const interrupted = { ...run('interrupted'), workspace_id: 'global' };
    useTaskRuntimeStore.setState({ activeRun: interrupted });
    const receipt = {
      kind: 'followup_queued' as const,
      previous_run_id: interrupted.run_id,
      delivery: {
        message_id: 'accepted-followup',
        target: { workspace_id: 'global', conversation_id: 'conversation-1' },
        phase: 'mailbox_accepted' as const,
        outcome: null,
        drained: false,
        reason: null,
        persisted_at: '2026-11-17T10:00:00Z',
        duplicate: false,
        durability: { status: 'confirmed' as const },
      },
    };
    mocks.resumeRun.mockResolvedValueOnce(receipt);
    await expect(useTaskRuntimeStore.getState().resumeTaskRun()).resolves.toEqual(receipt);
    expect(useTaskRuntimeStore.getState().activeRun).toEqual(interrupted);
    expect(useChatPreviewStore.getState().owner).toBeNull();
  });
});

function run(status: TaskRun['status']): TaskRun {
  return {
    run_id: 'run-1',
    workspace_id: 'workspace-1',
    conversation_id: 'conversation-1',
    root_message_id: 'message-1',
    domain_profile: 'ai_coding',
    domain_binding: null,
    status,
    goal: 'analyze project',
    goal_revision: 1,
    goal_sha256: 'goal-sha256',

    route: 'formal_plan',
    attended_mode: 'attended',
    created_at: '2026-07-24T00:00:00Z',
    updated_at: '2026-07-24T00:00:00Z',
  };
}

function deferred<T>() {
  let resolve: (value: T) => void = () => undefined;
  let reject: (reason: Error) => void = () => undefined;
  const promise = new Promise<T>((next, fail) => {
    resolve = next;
    reject = fail;
  });
  return { promise, resolve, reject };
}

function eventPage(events: RuntimeTaskEvent[] = [], after = '0', hasMore = false): TaskEventPage {
  return {
    tool_database_id: 'test-tool-db',
    tool_product_data_generation: 'product-generation-1',
    events,
    next_after_sequence: events.at(-1)?.seq ?? after,
    has_more: hasMore,
  };
}

function note(seq: string, runId = 'run-1'): RuntimeTaskEvent {
  return {
    seq,
    run_id: runId,

    step_id: null,
    event_type: 'note',
    payload: { message: `记录 ${seq} 中文 🧭` },
    timestamp: '2026-07-30T01:00:00Z',
  };
}

function childInvocation(): AgentInvocation {
  return {
    owner: {
      database_id: 'test-tool-db',
      product_data_generation: 'product-generation-1',
      scope_generation: 'product-generation-1',
      scope_id: 'workspace-1',
      owner_run_id: 'run-1',
      owner_conversation_id: 'conversation-1',
    },
    revision: '1',
    execution_id: 'run-1:task-1:1:1',
    session_id: 'stable-child-session',
    agent_id: 'reader',
    agent_role: 'explorer',
    conversation_id: 'child-conversation-1',
    parent_run_id: 'run-1',
    parent_execution_id: null,
    turn_id: 'child-turn-1',
    status: 'settled',
    outcome: 'completed',
    result: null,
  };
}

// Mirrors the flattened Rust AgentInvocation JSON. The stable session owner is
// intentionally distinct from this call's parent; this is no producer capture.
function continuedChildInvocation(): AgentInvocation {
  return JSON.parse(`{
    "owner": {
      "database_id": "test-tool-db",
      "product_data_generation": "product-generation-1",
      "scope_id": "workspace-1",
      "scope_generation": "product-generation-1",
      "owner_run_id": "first-parent",
      "owner_conversation_id": "first-parent-conversation"
    },
    "revision": "3", "producer_epoch": "original-producer",
    "execution_id": "continued-execution", "session_id": "stable-child-session",
    "agent_id": "reader", "agent_role": "explorer",
    "conversation_id": "stable-child-conversation", "parent_run_id": "later-parent",
    "parent_execution_id": null, "turn_id": "continued-child-turn",
    "status": "settled", "outcome": "failed", "result": null
  }`) as AgentInvocation;
}

describe('taskRuntimeStore recovery controls', () => {
  const refresh = vi.fn().mockResolvedValue(undefined);

  beforeEach(() => {
    vi.clearAllMocks();
    mocks.pauseRun.mockResolvedValue({ success: true, run_id: 'run-1' });
    mocks.updateGoal.mockResolvedValue({
      ...run('paused'),
      goal: 'revised goal',
      goal_revision: 2,
      goal_sha256: 'revised-goal-sha256',
    });
    mocks.configureContinuation.mockResolvedValue({
      enabled: true,
      token_budget: 200_000,
      time_budget_seconds: null,
    });
    mocks.resumeRun.mockResolvedValue({ kind: 'resumed', run_id: 'run-1' });
    useTaskRuntimeStore.getState().reset();
    useTaskRuntimeStore.setState({
      activeRun: run('paused'),
      taskScope: { workspaceId: 'workspace-1', workspaceGeneration: 'generation-1' },
      error: null,
      refresh,
    });
  });

  afterEach(() => {
    useTaskRuntimeStore.setState({ refresh: originalRefresh });
  });

  it('pauses through the shared runtime API and refreshes the canonical run', async () => {
    await useTaskRuntimeStore.getState().pause('run-1');

    expect(mocks.pauseRun).toHaveBeenCalledWith('workspace-1', 'run-1', 'generation-1');
    expect(refresh).toHaveBeenCalledWith('workspace-1', 'run-1');
  });

  it('preserves a typed no-op receipt without claiming a new pause or terminal state', async () => {
    mocks.pauseRun.mockResolvedValue({ success: false, run_id: 'run-1' });
    useTaskRuntimeStore.setState({ activeRun: run('completed') });

    const receipt = await useTaskRuntimeStore.getState().pause('run-1');

    expect(receipt).toEqual({ success: false, run_id: 'run-1' });
    expect(useTaskRuntimeStore.getState().activeRun?.status).toBe('completed');
    expect(refresh).toHaveBeenCalledWith('workspace-1', 'run-1');
  });

  it('updates continuation budgets and refreshes the canonical projection', async () => {
    await useTaskRuntimeStore.getState().updateContinuationBudgets('run-1', 200_000, null);

    expect(mocks.configureContinuation).toHaveBeenCalledWith(
      'workspace-1',
      'run-1',
      200_000,
      null,
      'generation-1'
    );
    expect(refresh).toHaveBeenCalledWith('workspace-1', 'run-1');
  });

  it('updates the Goal with the exact revision and refreshes the canonical projection', async () => {
    await expect(
      useTaskRuntimeStore.getState().updateGoal('run-1', 1, 'revised goal', 'scope changed')
    ).resolves.toBe(true);

    expect(mocks.updateGoal).toHaveBeenCalledWith(
      'workspace-1',
      'run-1',
      1,
      'revised goal',
      'scope changed',
      'generation-1'
    );
    expect(refresh).toHaveBeenCalledWith('workspace-1', 'run-1');
  });

  it('rejects Goal update failures instead of reporting a successful revision', async () => {
    mocks.updateGoal.mockRejectedValue(new Error('stale Goal revision'));

    await expect(
      useTaskRuntimeStore.getState().updateGoal('run-1', 1, 'revised goal', 'scope changed')
    ).rejects.toThrow('stale Goal revision');
    expect(useTaskRuntimeStore.getState().error).toBe('stale Goal revision');
  });

  it('rejects cancellation failures so Goal deletion cannot be shown as complete', async () => {
    mocks.cancelRun.mockRejectedValue(new Error('cancel rejected'));

    await expect(useTaskRuntimeStore.getState().cancel('run-1')).rejects.toThrow('cancel rejected');
    expect(useTaskRuntimeStore.getState().error).toBe('cancel rejected');
  });

  it('surfaces a recovery barrier when resume is rejected', async () => {
    mocks.resumeRun.mockRejectedValue(new Error('unresolved recovery barriers'));

    await useTaskRuntimeStore.getState().resumeTaskRun();

    expect(useTaskRuntimeStore.getState().error).toBe('unresolved recovery barriers');
    expect(refresh).not.toHaveBeenCalled();
  });

  it('resolves only the original execution barrier with a checked reason and captured scope, without replay or resume', async () => {
    useTaskRuntimeStore.setState({
      recoveryBlockers: [
        {
          run_id: 'run-1',
          execution_id: 'original-execution',
          call_id: 'original-call',
          tool_name: 'shell',
          reason: 'unknown effect',
        },
      ],
    });
    mocks.resolveRecoveryExecution.mockResolvedValue(undefined);
    const beforeRun = useTaskRuntimeStore.getState().activeRun;
    expect(
      await useTaskRuntimeStore
        .getState()
        .resolveRecoveryExecution(
          'original-execution',
          'original-call',
          ' 已人工核对原外部效果 ',
          'run-1'
        )
    ).toBe(true);
    expect(mocks.resolveRecoveryExecution).toHaveBeenCalledExactlyOnceWith(
      'workspace-1',
      'generation-1',
      'run-1',
      'original-execution',
      'original-call',
      '已人工核对原外部效果'
    );
    expect(refresh).toHaveBeenCalledWith('workspace-1', 'run-1');
    expect(mocks.resumeRun).not.toHaveBeenCalled();
    expect(useTaskRuntimeStore.getState().activeRun).toBe(beforeRun);
  });

  it('requires a checked reason and the original blocker before invoking recovery resolution', async () => {
    useTaskRuntimeStore.setState({
      recoveryBlockers: [
        {
          run_id: 'run-1',
          execution_id: 'original-execution',
          call_id: 'original-call',
          tool_name: 'shell',
          reason: 'unknown effect',
        },
      ],
    });
    await expect(
      useTaskRuntimeStore
        .getState()
        .resolveRecoveryExecution('original-execution', 'original-call', '  ', 'run-1')
    ).rejects.toThrow('人工检查说明');
    await expect(
      useTaskRuntimeStore
        .getState()
        .resolveRecoveryExecution('another-execution', 'original-call', '已检查', 'run-1')
    ).rejects.toThrow('阻塞已变化');
    expect(mocks.resolveRecoveryExecution).not.toHaveBeenCalled();
    expect(mocks.resumeRun).not.toHaveBeenCalled();
  });

  it('keeps a late recovery resolution receipt out of a replacement same-ID host scope', async () => {
    useTaskRuntimeStore.setState({
      recoveryBlockers: [
        {
          run_id: 'run-1',
          execution_id: 'original-execution',
          call_id: 'original-call',
          tool_name: 'shell',
          reason: 'unknown effect',
        },
      ],
    });
    const receipt = deferred<void>();
    mocks.resolveRecoveryExecution.mockReturnValueOnce(receipt.promise);
    const resolving = useTaskRuntimeStore
      .getState()
      .resolveRecoveryExecution('original-execution', 'original-call', '已检查', 'run-1');
    useTaskRuntimeStore.setState({
      taskScope: { workspaceId: 'workspace-1', workspaceGeneration: 'replacement-host' },
      error: 'new-view-notice',
    });
    receipt.resolve();
    expect(await resolving).toBe(true);
    expect(refresh).not.toHaveBeenCalled();
    expect(mocks.resumeRun).not.toHaveBeenCalled();
    expect(useTaskRuntimeStore.getState().error).toBe('new-view-notice');
    expect(useTaskRuntimeStore.getState().activeRun?.status).toBe('paused');
  });
});

describe('taskRuntimeStore conversation loading', () => {
  beforeEach(() => {
    useTaskRuntimeStore.setState({ refresh: originalRefresh });
    useTaskRuntimeStore.getState().reset();
    useTaskRuntimeStore
      .getState()
      .bindScope({ workspaceId: 'workspace-1', workspaceGeneration: 'generation-1' });
    vi.resetAllMocks();
    mocks.pauseRun.mockResolvedValue({ success: true, run_id: 'run-1' });
    useTaskRuntimeStore
      .getState()
      .bindScope({ workspaceId: 'workspace-1', workspaceGeneration: 'generation-1' });
    mocks.listWorkTodos.mockResolvedValue({ items: [], next_after_id: null });
    mocks.listAgentInvocations.mockResolvedValue({ items: [], next_after_id: null });
    mocks.listArtifacts.mockResolvedValue([]);
    mocks.listRecoveryBlockers.mockResolvedValue([]);
    mocks.getContinuation.mockResolvedValue(null);
    mocks.listBackgroundCells.mockResolvedValue([]);
    mocks.listEvents.mockImplementation((_workspace: string, _run: string, after = '0') =>
      Promise.resolve(eventPage([], after))
    );
    mocks.listToolExecutions.mockResolvedValue({ summaries: [], pending_detail_count: 0 });
    useSubagentRunStore.getState().clear();
    useToolExecutionStore.getState().clear();
  });

  afterEach(() => {
    useTaskRuntimeStore.getState().reset();
  });

  it('reads a later parent call from its stable first owner and preserves the real child failure', async () => {
    const parent = {
      ...run('completed'),
      run_id: 'later-parent',
      conversation_id: 'later-conversation',
    };
    const call = continuedChildInvocation();
    mocks.latestRunForConversation.mockResolvedValueOnce(parent);
    mocks.listAgentInvocations.mockResolvedValueOnce({ items: [call], next_after_id: null });
    mocks.listEvents.mockResolvedValueOnce(
      eventPage([
        {
          ...note('1', parent.run_id),
          event_type: 'tool_completed',
          step_id: 'continued-call',
          payload: {
            execution_id: call.execution_id,
            call_id: 'continued-call',
            tool_name: 'read_file',
          },
        },
      ])
    );
    mocks.listToolExecutions.mockResolvedValueOnce({
      summaries: [
        {
          id: 'continued-detail',
          detail_ref: 'continued-detail',
          database_id: call.owner.database_id,
          workspace_id: parent.workspace_id,
          conversation_id: call.conversation_id,
          run_id: parent.run_id,
          owner: { kind: 'subagent', subagent_run_id: call.execution_id },
          call_id: 'continued-call',
          name: 'read_file',
          args_preview: '',
          status: 'failed',
          started_at: 100,
          finished_at: 120,
          duration_ms: 20,
        },
      ],
      pending_detail_count: 0,
    });

    await useTaskRuntimeStore
      .getState()
      .loadByConversation(parent.workspace_id, parent.conversation_id);

    expect(useTaskRuntimeStore.getState().error).toBeNull();
    expect(useTaskRuntimeStore.getState().toolReadError).toBeNull();
    expect(useTaskRuntimeStore.getState().invocations).toEqual([call]);
    expect(useTaskRuntimeStore.getState().toolDatabaseOwner).toMatchObject({
      workspace_generation: 'generation-1',
      product_data_generation: 'product-generation-1',
    });
    expect(
      useSubagentRunStore.getState().runs['later-parent\u0000continued-execution']
    ).toMatchObject({
      runId: parent.run_id,
      conversationId: parent.conversation_id,
      childConversationId: 'stable-child-conversation',
      status: 'failed',
      invocation: call,
    });
    expect(useToolExecutionStore.getState().tools['continued-detail']).toMatchObject({
      conversation_id: 'stable-child-conversation',
      run_id: 'later-parent',
      status: 'failed',
    });
    expect(call.owner.owner_run_id).toBe('first-parent');
    expect(call.owner.owner_conversation_id).toBe('first-parent-conversation');
  });

  it.each(['database', 'scope', 'parent', 'product generation', 'scope generation'] as const)(
    'rejects a continued invocation with a foreign %s before reading or projecting child details',
    async (foreign) => {
      const parent = {
        ...run('completed'),
        run_id: 'later-parent',
        conversation_id: 'later-conversation',
      };
      const call = continuedChildInvocation();
      if (foreign === 'database') call.owner.database_id = 'foreign-database';
      if (foreign === 'scope') call.owner.scope_id = 'foreign-scope';
      if (foreign === 'parent') call.parent_run_id = 'foreign-parent';
      if (foreign === 'product generation') call.owner.product_data_generation = 'foreign-product';
      if (foreign === 'scope generation') call.owner.scope_generation = 'foreign-product';
      mocks.latestRunForConversation.mockResolvedValueOnce(parent);
      mocks.listAgentInvocations.mockResolvedValueOnce({ items: [call], next_after_id: null });
      await useTaskRuntimeStore
        .getState()
        .loadByConversation(parent.workspace_id, parent.conversation_id);
      expect(useTaskRuntimeStore.getState().error).toContain(
        '普通工作/调用当前页不属于原父运行、数据库或产品代际'
      );
      expect(mocks.listToolExecutions).not.toHaveBeenCalled();
      expect(useSubagentRunStore.getState().runs).toEqual({});
    }
  );

  it('reads the shared conversation Todo through a new run while the old run remains Interrupted', async () => {
    const original = { ...run('interrupted'), run_id: 'first-parent' };
    const next = { ...original, run_id: 'later-parent', status: 'completed' as const };
    const todo = {
      owner: { ...childInvocation().owner, owner_run_id: original.run_id },
      revision: '7',
      todo_id: 'same-conversation-todo',
      content: '检查已保存结果',
      status: 'in_progress' as const,
    };
    mocks.latestRunForConversation.mockResolvedValueOnce(original).mockResolvedValueOnce(next);
    mocks.listWorkTodos
      .mockResolvedValueOnce({ items: [todo], next_after_id: null })
      .mockResolvedValueOnce({
        items: [
          {
            ...todo,
            owner: { ...todo.owner, owner_run_id: next.run_id },
            revision: '8',
            status: 'completed',
          },
        ],
        next_after_id: null,
      });
    await useTaskRuntimeStore
      .getState()
      .loadByConversation(original.workspace_id, original.conversation_id);
    expect(useTaskRuntimeStore.getState().activeRun?.status).toBe('interrupted');
    await useTaskRuntimeStore
      .getState()
      .loadByConversation(next.workspace_id, next.conversation_id);
    expect(useTaskRuntimeStore.getState().activeRun?.run_id).toBe(next.run_id);
    expect(useTaskRuntimeStore.getState().todos).toEqual([
      expect.objectContaining({ todo_id: todo.todo_id, revision: '8', status: 'completed' }),
    ]);
    expect(original.status).toBe('interrupted');
    expect(todo.revision).toBe('7');
  });

  it.each(['database', 'product generation'] as const)(
    'does not read or ingest a replacement %s behind the same parent run',
    async (replacement) => {
      const parent = {
        ...run('completed'),
        run_id: 'later-parent',
        conversation_id: 'later-conversation',
      };
      const call = continuedChildInvocation();
      mocks.latestRunForConversation.mockResolvedValueOnce(parent);
      mocks.listAgentInvocations.mockResolvedValueOnce({ items: [call], next_after_id: null });
      await useTaskRuntimeStore
        .getState()
        .loadByConversation(parent.workspace_id, parent.conversation_id);
      const originalOwner = useTaskRuntimeStore.getState().toolDatabaseOwner;
      const replaced = continuedChildInvocation();
      const page = eventPage([
        {
          ...note('1', parent.run_id),
          event_type: 'tool_completed',
          step_id: 'continued-call',
          payload: {
            execution_id: call.execution_id,
            call_id: 'continued-call',
            tool_name: 'read_file',
          },
        },
      ]);
      if (replacement === 'database') {
        page.tool_database_id = 'replacement-database';
        replaced.owner.database_id = page.tool_database_id;
      } else {
        page.tool_product_data_generation = 'replacement-generation';
        replaced.owner.scope_generation = page.tool_product_data_generation;
        replaced.owner.product_data_generation = page.tool_product_data_generation;
      }
      mocks.getRun.mockResolvedValueOnce(parent);
      mocks.listEvents.mockResolvedValueOnce(page);
      mocks.listAgentInvocations.mockResolvedValueOnce({ items: [replaced], next_after_id: null });
      await useTaskRuntimeStore.getState().refresh(parent.workspace_id, parent.run_id);
      expect(useTaskRuntimeStore.getState().error).toContain(
        '同一运行的工具数据库或原工作空间代际发生变化'
      );
      expect(useTaskRuntimeStore.getState().toolDatabaseOwner).toBe(originalOwner);
      expect(mocks.listToolExecutions).not.toHaveBeenCalled();
      expect(useTaskRuntimeStore.getState().invocations).toEqual([call]);
    }
  );

  it('keeps Goal activities while paging more than 500 later events', async () => {
    mocks.latestRunForConversation.mockResolvedValue(run('completed'));
    mocks.getRun.mockResolvedValue(run('completed'));
    const goal = {
      ...note('1'),
      event_type: 'run_goal_updated' as const,
      payload: { new_goal_revision: 2 },
    };
    mocks.listEvents.mockResolvedValueOnce(eventPage([goal], '0', true));
    await useTaskRuntimeStore.getState().loadByConversation('workspace-1', 'conversation-1');
    expect(useTaskRuntimeStore.getState().hasMoreEvents).toBe(true);
    for (const [start, count, more] of [
      [2, 256, true],
      [258, 256, true],
      [514, 188, false],
    ] as const) {
      const events = Array.from({ length: count }, (_, index) => note(String(start + index)));
      mocks.listEvents.mockResolvedValueOnce(eventPage(events, String(start - 1), more));
      await useTaskRuntimeStore.getState().refresh('workspace-1', 'run-1');
    }
    expect(useTaskRuntimeStore.getState().events).toHaveLength(500);
    expect(useTaskRuntimeStore.getState().events.some((event) => event.seq === '1')).toBe(false);
    expect(useTaskRuntimeStore.getState().goalActivityProjection.events).toEqual([goal]);
    expect(useTaskRuntimeStore.getState().goalActivityProjection.truncated).toBe(false);
    expect(useTaskRuntimeStore.getState().hasMoreEvents).toBe(false);
  });

  it('starts polling for an active run and stops after loading its terminal snapshot', async () => {
    mocks.latestRunForConversation.mockResolvedValueOnce(run('running'));

    await useTaskRuntimeStore.getState().loadByConversation('workspace-1', 'conversation-1');

    expect(useTaskRuntimeStore.getState().error).toBeNull();
    expect(useTaskRuntimeStore.getState().activeRun?.status).toBe('running');
    expect(useTaskRuntimeStore.getState().pollingInterval).not.toBeNull();

    mocks.latestRunForConversation.mockResolvedValueOnce(run('completed'));
    await useTaskRuntimeStore.getState().loadByConversation('workspace-1', 'conversation-1');

    expect(useTaskRuntimeStore.getState().activeRun?.status).toBe('completed');
    expect(useTaskRuntimeStore.getState().pollingInterval).toBeNull();
  });

  it('hydrates token and time budgets from the canonical continuation snapshot', async () => {
    const continuation = {
      enabled: true,
      auto_resume_after_restart: false,
      token_budget: 100_000,
      time_budget_seconds: 7_200,
      tokens_used: 12_000,
      time_used_seconds: 90,
      compaction_count: 2,
      next_turn_ordinal: 4,
      active_turn: null,
      last_turn: null,
      pause: null,
      blocker_audit: null,
      provider_retry: null,
      deferred: false,
      deferred_reason: null,
    } satisfies RunContinuationState;
    mocks.latestRunForConversation.mockResolvedValueOnce(run('completed'));
    mocks.getContinuation.mockResolvedValueOnce(continuation);

    await useTaskRuntimeStore.getState().loadByConversation('workspace-1', 'conversation-1');

    expect(mocks.getContinuation).toHaveBeenCalledWith('workspace-1', 'run-1', 'generation-1');
    expect(useTaskRuntimeStore.getState().continuation).toEqual(continuation);
  });

  it('restores persisted Subagent tool execution summaries only for exact tool boundaries on the loaded event page', async () => {
    useTaskRuntimeStore
      .getState()
      .bindScope({ workspaceId: 'workspace-1', workspaceGeneration: 'generation-1' });
    mocks.listEvents.mockResolvedValueOnce(
      eventPage([
        {
          ...note('1'),
          event_type: 'tool_completed',
          step_id: 'call-1',
          payload: { execution_id: 'run-1:task-1:1:1', call_id: 'call-1', tool_name: 'read_file' },
        },
      ])
    );
    mocks.latestRunForConversation.mockResolvedValueOnce(run('completed'));
    mocks.listAgentInvocations.mockResolvedValueOnce({
      items: [childInvocation()],
      next_after_id: null,
    });
    mocks.listToolExecutions.mockResolvedValueOnce({
      summaries: [
        {
          id: 'tool-detail-1',
          database_id: 'test-tool-db',
          workspace_id: 'workspace-1',
          call_id: 'call-1',
          owner: { kind: 'subagent', subagent_run_id: 'run-1:task-1:1:1' },
          conversation_id: 'child-conversation-1',
          run_id: 'run-1',
          name: 'read_file',
          args_preview: '{"path":"src/main.rs"}',
          status: 'succeeded',
          started_at: 100,
          finished_at: 120,
          duration_ms: 20,
          detail_ref: 'tool-detail-1',
        },
      ],
      pending_detail_count: 0,
    });

    await useTaskRuntimeStore.getState().loadByConversation('workspace-1', 'conversation-1');

    expect(mocks.listToolExecutions).toHaveBeenCalledWith(
      {
        workspaceId: 'workspace-1',
        workspaceGeneration: 'generation-1',
        databaseId: 'test-tool-db',
        conversationId: 'child-conversation-1',
      },
      [{ owner: { kind: 'subagent', subagent_run_id: 'run-1:task-1:1:1' }, call_id: 'call-1' }]
    );
    expect(useToolExecutionStore.getState().tools['tool-detail-1']).toMatchObject({
      name: 'read_file',
      status: 'succeeded',
      conversation_id: 'child-conversation-1',
      run_id: 'run-1',
      owner: { kind: 'subagent', subagent_run_id: 'run-1:task-1:1:1' },
      database_id: 'test-tool-db',
      workspace_generation: 'generation-1',
    });
  });

  it('surfaces a child summary whose conversation does not match the original invocation', async () => {
    mocks.listEvents.mockResolvedValueOnce(
      eventPage([
        {
          ...note('1'),
          event_type: 'tool_completed',
          step_id: 'call-1',
          payload: { execution_id: 'run-1:task-1:1:1', call_id: 'call-1', tool_name: 'read_file' },
        },
      ])
    );
    mocks.latestRunForConversation.mockResolvedValueOnce(run('completed'));
    mocks.listAgentInvocations.mockResolvedValueOnce({
      items: [childInvocation()],
      next_after_id: null,
    });
    mocks.listToolExecutions.mockResolvedValueOnce({
      summaries: [
        {
          id: 'foreign-tool-detail',
          database_id: 'test-tool-db',
          workspace_id: 'workspace-1',
          call_id: 'call-1',
          owner: { kind: 'subagent', subagent_run_id: 'run-1:task-1:1:1' },
          conversation_id: 'unrelated-child-conversation',
          run_id: 'run-1',
          name: 'read_file',
          args_preview: '',
          status: 'succeeded',
          started_at: 100,
          finished_at: 120,
          duration_ms: 20,
          detail_ref: 'foreign-tool-detail',
        },
      ],
      pending_detail_count: 0,
    });

    await useTaskRuntimeStore.getState().loadByConversation('workspace-1', 'conversation-1');

    expect(useTaskRuntimeStore.getState().toolReadError).toContain(
      '子工具摘要不属于原运行、调用、子会话或物理数据库'
    );
    expect(useTaskRuntimeStore.getState().activeRun).toMatchObject({
      run_id: 'run-1',
      status: 'completed',
    });
    expect(useTaskRuntimeStore.getState().events).toHaveLength(1);
    expect(useToolExecutionStore.getState().tools['foreign-tool-detail']).toBeUndefined();
  });

  it('finds the exact child owner on a later invocation page before reading its tool summary', async () => {
    mocks.listEvents.mockResolvedValueOnce(
      eventPage([
        {
          ...note('1'),
          event_type: 'tool_completed',
          step_id: 'call-1',
          payload: { execution_id: 'run-1:task-1:1:1', call_id: 'call-1', tool_name: 'read_file' },
        },
      ])
    );
    mocks.latestRunForConversation.mockResolvedValueOnce(run('completed'));
    mocks.listAgentInvocations
      .mockResolvedValueOnce({ items: [], next_after_id: 'invocation-page-2' })
      .mockResolvedValueOnce({ items: [childInvocation()], next_after_id: null });
    mocks.listToolExecutions.mockResolvedValueOnce({
      summaries: [
        {
          id: 'paged-child-tool',
          database_id: 'test-tool-db',
          workspace_id: 'workspace-1',
          call_id: 'call-1',
          owner: { kind: 'subagent', subagent_run_id: 'run-1:task-1:1:1' },
          conversation_id: 'child-conversation-1',
          run_id: 'run-1',
          name: 'read_file',
          args_preview: '',
          status: 'failed',
          started_at: 100,
          finished_at: 120,
          duration_ms: 20,
          detail_ref: 'paged-child-tool',
        },
      ],
      pending_detail_count: 0,
    });

    await useTaskRuntimeStore.getState().loadByConversation('workspace-1', 'conversation-1');

    expect(mocks.listAgentInvocations).toHaveBeenNthCalledWith(
      2,
      { workspaceId: 'workspace-1', workspaceGeneration: 'generation-1' },
      'run-1',
      undefined,
      'invocation-page-2',
      100
    );
    expect(useToolExecutionStore.getState().tools['paged-child-tool']).toMatchObject({
      conversation_id: 'child-conversation-1',
      status: 'failed',
    });
  });

  it('reconciles a prior pending child detail while preserving the next missing call', async () => {
    const firstPage = eventPage(
      [
        {
          ...note('1'),
          event_type: 'tool_completed',
          step_id: 'call-1',
          payload: { execution_id: 'run-1:task-1:1:1', call_id: 'call-1', tool_name: 'read_file' },
        },
      ],
      '0',
      true
    );
    mocks.listEvents.mockResolvedValueOnce(firstPage);
    mocks.latestRunForConversation.mockResolvedValueOnce(run('running'));
    mocks.getRun.mockResolvedValue(run('running'));
    mocks.listAgentInvocations.mockResolvedValue({
      items: [childInvocation()],
      next_after_id: null,
    });
    mocks.listToolExecutions
      .mockResolvedValueOnce({ summaries: [], pending_detail_count: 1 })
      .mockResolvedValueOnce({
        summaries: [
          {
            id: 'late-original-detail',
            database_id: 'test-tool-db',
            workspace_id: 'workspace-1',
            call_id: 'call-1',
            owner: { kind: 'subagent', subagent_run_id: 'run-1:task-1:1:1' },
            conversation_id: 'child-conversation-1',
            run_id: 'run-1',
            name: 'read_file',
            args_preview: '',
            status: 'succeeded',
            started_at: 100,
            finished_at: 120,
            duration_ms: 20,
            detail_ref: 'late-original-detail',
          },
        ],
        pending_detail_count: 1,
      });

    await useTaskRuntimeStore.getState().loadByConversation('workspace-1', 'conversation-1');
    const pendingKey = JSON.stringify(['run-1', 'run-1:task-1:1:1', 'call-1']);
    expect(useTaskRuntimeStore.getState().pendingToolDetailKeys).toEqual([pendingKey]);

    mocks.listEvents.mockResolvedValueOnce(
      eventPage(
        [
          {
            ...note('2'),
            event_type: 'tool_completed',
            step_id: 'call-2',
            payload: {
              execution_id: 'run-1:task-1:1:1',
              call_id: 'call-2',
              tool_name: 'read_file',
            },
          },
        ],
        '1',
        false
      )
    );
    mocks.listToolExecutions.mockResolvedValueOnce({
      summaries: [
        {
          id: 'late-original-detail',
          database_id: 'test-tool-db',
          workspace_id: 'workspace-1',
          call_id: 'call-1',
          owner: { kind: 'subagent', subagent_run_id: 'run-1:task-1:1:1' },
          conversation_id: 'child-conversation-1',
          run_id: 'run-1',
          name: 'read_file',
          args_preview: '',
          status: 'succeeded',
          started_at: 100,
          finished_at: 120,
          duration_ms: 20,
          detail_ref: 'late-original-detail',
        },
      ],
      pending_detail_count: 1,
    });
    await useTaskRuntimeStore.getState().refresh('workspace-1', 'run-1');

    expect(mocks.listToolExecutions).toHaveBeenCalledTimes(2);
    expect(useTaskRuntimeStore.getState().toolReadError).toBeNull();
    expect(useTaskRuntimeStore.getState().pendingToolDetailKeys).toEqual([
      JSON.stringify(['run-1', 'run-1:task-1:1:1', 'call-2']),
    ]);
    expect(useToolExecutionStore.getState().tools['late-original-detail']).toMatchObject({
      call_id: 'call-1',
      conversation_id: 'child-conversation-1',
      status: 'succeeded',
    });
  });

  it('ignores a stale conversation load that resolves after the active conversation', async () => {
    const first = deferred<TaskRun | null>();
    const secondRun = {
      ...run('completed'),
      run_id: 'run-2',
      conversation_id: 'conversation-2',
      root_message_id: 'message-2',
    };
    mocks.latestRunForConversation
      .mockReturnValueOnce(first.promise)
      .mockResolvedValueOnce(secondRun);

    const firstLoad = useTaskRuntimeStore
      .getState()
      .loadByConversation('workspace-1', 'conversation-1');
    const secondLoad = useTaskRuntimeStore
      .getState()
      .loadByConversation('workspace-1', 'conversation-2');
    await secondLoad;
    first.resolve(run('completed'));
    await firstLoad;

    expect(useTaskRuntimeStore.getState().activeRun?.run_id).toBe('run-2');
  });

  it('ignores an older refresh that resolves after a newer terminal refresh', async () => {
    const staleRun = deferred<TaskRun | null>();
    mocks.getRun.mockReturnValueOnce(staleRun.promise).mockResolvedValueOnce(run('completed'));
    mocks.listEvents.mockImplementation((_workspace: string, _run: string, after = '0') =>
      Promise.resolve(eventPage([], after))
    );

    const staleRefresh = useTaskRuntimeStore.getState().refresh('workspace-1', 'run-1');
    const terminalRefresh = useTaskRuntimeStore.getState().refresh('workspace-1', 'run-1');
    await terminalRefresh;
    staleRun.resolve(run('running'));
    await staleRefresh;

    expect(useTaskRuntimeStore.getState().activeRun?.status).toBe('completed');
  });
  const scope: ProductDataScope = {
    workspaceId: 'workspace-1',
    workspaceGeneration: 'generation-1',
  };

  it.each(['conversation', 'history'] as const)(
    'keeps the canonical Goal refresh after an older initial %s snapshot resolves',
    async (view) => {
      const original = { ...run('paused'), domain_profile: 'general' as const };
      const live = { ...original, run_id: 'run-live' };
      const plan: WorkTodoPage = { items: [], next_after_id: null };
      mocks.listWorkTodos.mockImplementation((_workspace: string, runId: string) =>
        Promise.resolve({ ...plan, run_id: runId })
      );
      mocks.latestRunForConversation.mockResolvedValue(view === 'history' ? live : original);
      useTaskRuntimeStore.getState().bindScope(scope);
      await useTaskRuntimeStore.getState().loadByConversation('workspace-1', 'conversation-1');
      if (view === 'history') {
        mocks.getRun.mockResolvedValue(original);
        await useTaskRuntimeStore.getState().loadByRun(scope, original.run_id);
      }

      const oldPlan = deferred<WorkTodoPage>();
      const readsBefore = mocks.listWorkTodos.mock.calls.length;
      mocks.listWorkTodos.mockReturnValueOnce(oldPlan.promise);
      const oldLoad =
        view === 'history'
          ? useTaskRuntimeStore.getState().loadByRun(scope, original.run_id)
          : useTaskRuntimeStore.getState().loadByConversation('workspace-1', 'conversation-1');
      await vi.waitFor(() => expect(mocks.listWorkTodos).toHaveBeenCalledTimes(readsBefore + 1));
      // 除 plan 外的旧快照已返回；后面只释放这一个旧请求，不手写更新后的store状态。
      expect(mocks.listWorkTodos).toHaveBeenCalledWith(
        { workspaceId: 'workspace-1', workspaceGeneration: 'generation-1' },
        original.run_id
      );
      const revised = {
        ...original,
        goal: '修订后的目标',
        goal_revision: 2,
        goal_sha256: 'revised-goal-sha256',
      };
      mocks.updateGoal.mockResolvedValue(revised);
      mocks.getRun.mockResolvedValue(revised);
      mocks.listEvents.mockResolvedValue(eventPage([note('1')], '0'));

      await expect(
        useTaskRuntimeStore.getState().updateGoal(original.run_id, 1, revised.goal, '用户修订目标')
      ).resolves.toBe(true);
      expect(mocks.updateGoal).toHaveBeenLastCalledWith(
        'workspace-1',
        original.run_id,
        1,
        revised.goal,
        '用户修订目标',
        'generation-1'
      );
      expect(taskRuntimePresentation(useTaskRuntimeStore.getState()).activeRun).toEqual(revised);
      oldPlan.resolve(plan);
      await oldLoad;

      const current = taskRuntimePresentation(useTaskRuntimeStore.getState());
      expect(current.activeRun).toEqual(revised);
      expect(current.lastSeq).toBe('1');
      expect(current.events.map((event) => event.seq)).toEqual(['1']);
      expect(current.error).toBeNull();
      expect(useTaskRuntimeStore.getState().loadingRun).toBe(false);
      expect(useTaskRuntimeStore.getState().pollingInterval).not.toBeNull();
      expect(useTaskRuntimeStore.getState().activeRun?.run_id).toBe(
        view === 'history' ? live.run_id : original.run_id
      );
    }
  );

  it.each(['conversation', 'history'] as const)(
    'settles a still-current initial %s snapshot after a failed refresh',
    async (view) => {
      const original = run('paused');
      mocks.latestRunForConversation.mockResolvedValue(original);
      mocks.getRun.mockResolvedValue(original);
      useTaskRuntimeStore.getState().bindScope(scope);
      await useTaskRuntimeStore.getState().loadByConversation('workspace-1', 'conversation-1');
      if (view === 'history') {
        useTaskRuntimeStore.setState({ activeRun: { ...original, run_id: 'live-other' } });
        await useTaskRuntimeStore.getState().loadByRun(scope, original.run_id);
      }
      const pendingPlan = deferred<WorkTodoPage>();
      const readsBefore = mocks.listWorkTodos.mock.calls.length;
      mocks.listWorkTodos.mockReturnValueOnce(pendingPlan.promise);
      const initial =
        view === 'history'
          ? useTaskRuntimeStore.getState().loadByRun(scope, original.run_id)
          : useTaskRuntimeStore.getState().loadByConversation('workspace-1', 'conversation-1');
      await vi.waitFor(() => expect(mocks.listWorkTodos).toHaveBeenCalledTimes(readsBefore + 1));
      mocks.getRun.mockRejectedValueOnce(new Error('受控刷新失败'));
      await useTaskRuntimeStore.getState().refresh('workspace-1', original.run_id);
      expect(taskRuntimePresentation(useTaskRuntimeStore.getState()).error).toBe('受控刷新失败');

      pendingPlan.resolve({ items: [], next_after_id: null });
      await initial;
      expect(taskRuntimePresentation(useTaskRuntimeStore.getState()).activeRun).toEqual(original);
      expect(taskRuntimePresentation(useTaskRuntimeStore.getState()).error).toBeNull();
      expect(useTaskRuntimeStore.getState().loadingRun).toBe(false);
      expect(useTaskRuntimeStore.getState().pollingInterval).not.toBeNull();
    }
  );

  it.each(['conversation', 'history'] as const)(
    'reports an initial %s snapshot failure without leaving a loading owner',
    async (view) => {
      mocks.latestRunForConversation.mockResolvedValue(run('paused'));
      mocks.getRun.mockResolvedValue(run('paused'));
      mocks.listWorkTodos.mockRejectedValueOnce(new Error('受控初始载入失败'));
      useTaskRuntimeStore.getState().bindScope(scope);
      if (view === 'history') {
        await useTaskRuntimeStore.getState().loadByRun(scope, 'run-1');
        expect(useTaskRuntimeStore.getState().historyError).toBe('受控初始载入失败');
      } else {
        await useTaskRuntimeStore.getState().loadByConversation('workspace-1', 'conversation-1');
        expect(useTaskRuntimeStore.getState().error).toBe('受控初始载入失败');
      }
      expect(useTaskRuntimeStore.getState().loadingRun).toBe(false);
      expect(useTaskRuntimeStore.getState().pollingInterval).toBeNull();
    }
  );

  it.each(['conversation', 'history', 'shared', 'shared-unloaded'] as const)(
    'retires r1 initial data after an accepted Goal CAS even when refresh fails (%s)',
    async (view) => {
      const original = run('paused');
      const revised = {
        ...original,
        goal: '已持久提交的 Goal 2',
        goal_revision: 2,
        goal_sha256: 'goal-2',
      };
      const plan: WorkTodoPage = { items: [], next_after_id: null };
      mocks.listWorkTodos.mockResolvedValue(plan);
      mocks.getRun.mockResolvedValue(original);
      mocks.latestRunForConversation.mockResolvedValue(
        view === 'history' ? { ...original, run_id: 'run-live' } : original
      );
      useTaskRuntimeStore.getState().bindScope(scope);
      await useTaskRuntimeStore.getState().loadByConversation('workspace-1', 'conversation-1');
      if (view === 'history' || view === 'shared')
        await useTaskRuntimeStore.getState().loadByRun(scope, original.run_id);
      const oldPlan = deferred<WorkTodoPage>();
      const readsBefore = mocks.listWorkTodos.mock.calls.length;
      mocks.listWorkTodos.mockReturnValueOnce(oldPlan.promise);
      const pending =
        view === 'conversation'
          ? useTaskRuntimeStore.getState().loadByConversation('workspace-1', 'conversation-1')
          : useTaskRuntimeStore.getState().loadByRun(scope, original.run_id);
      await vi.waitFor(() => expect(mocks.listWorkTodos).toHaveBeenCalledTimes(readsBefore + 1));

      mocks.updateGoal.mockResolvedValue(revised);
      mocks.getRun.mockRejectedValueOnce(new Error('受控 CAS 后刷新失败'));
      await useTaskRuntimeStore.getState().updateGoal(original.run_id, 1, revised.goal, '明确修订');
      const accepted = taskRuntimePresentation(useTaskRuntimeStore.getState());
      const loadingAfterAccepted = useTaskRuntimeStore.getState().loadingRun;
      oldPlan.resolve(plan);
      await pending;

      expect(accepted.activeRun).toEqual(revised);
      expect(accepted.error).toBe('受控 CAS 后刷新失败');
      expect(loadingAfterAccepted).toBe(false);
      const current = taskRuntimePresentation(useTaskRuntimeStore.getState());
      expect(current.activeRun).toEqual(revised);
      expect(current.error).toBe('受控 CAS 后刷新失败');
      expect(current.todos).toEqual([]);
      expect(useTaskRuntimeStore.getState().pollingInterval).not.toBeNull();
      mocks.getRun.mockResolvedValue(revised);
      if (view === 'history' || view === 'shared')
        await useTaskRuntimeStore.getState().refreshHistory();
      else await useTaskRuntimeStore.getState().refresh('workspace-1', original.run_id);
      expect(taskRuntimePresentation(useTaskRuntimeStore.getState()).error).toBeNull();
      if (view === 'shared' || view === 'shared-unloaded') {
        expect(useTaskRuntimeStore.getState().error).toBeNull();
        expect(useTaskRuntimeStore.getState().historySnapshot?.error).toBeNull();
      }
      if (view === 'shared' || view === 'shared-unloaded') {
        mocks.latestRunForConversation.mockResolvedValue({ ...original, run_id: 'run-next' });
        await useTaskRuntimeStore.getState().loadByConversation('workspace-1', 'conversation-1');
        expect(taskRuntimePresentation(useTaskRuntimeStore.getState()).activeRun).toEqual(revised);
      }
    }
  );

  it('keeps a selected chat run canonical while retaining its independent history cursor', async () => {
    const original = run('paused');
    const revised = { ...original, goal: '修订 Goal 2', goal_revision: 2, goal_sha256: 'goal-2' };
    mocks.latestRunForConversation.mockResolvedValue(original);
    mocks.getRun.mockResolvedValue(original);
    useTaskRuntimeStore.getState().bindScope(scope);
    mocks.listEvents.mockResolvedValueOnce(eventPage([note('1'), note('2'), note('3')]));
    await useTaskRuntimeStore.getState().loadByConversation('workspace-1', 'conversation-1');
    mocks.listEvents.mockResolvedValueOnce(eventPage([note('1')], '0', true));
    await useTaskRuntimeStore.getState().loadByRun(scope, original.run_id);
    const oldPlan = deferred<WorkTodoPage>();
    mocks.listWorkTodos.mockReturnValueOnce(oldPlan.promise);
    mocks.listEvents.mockResolvedValueOnce(eventPage([note('1')], '0', true));
    const readsBefore = mocks.listWorkTodos.mock.calls.length;
    const pending = useTaskRuntimeStore.getState().loadByRun(scope, original.run_id);
    await vi.waitFor(() => expect(mocks.listWorkTodos).toHaveBeenCalledTimes(readsBefore + 1));
    mocks.updateGoal.mockResolvedValue(revised);
    mocks.getRun.mockResolvedValue(revised);
    mocks.listEvents.mockResolvedValueOnce(eventPage([note('4')], '3'));
    await useTaskRuntimeStore
      .getState()
      .updateGoal(original.run_id, 1, revised.goal, '保持同一目标');
    const loadingAfterAccepted = useTaskRuntimeStore.getState().loadingRun;
    oldPlan.resolve({ items: [], next_after_id: null });
    await pending;

    expect(useTaskRuntimeStore.getState().historySnapshot?.activeRun).toEqual(revised);
    expect(useTaskRuntimeStore.getState().historySnapshot?.lastSeq).toBe('1');
    expect(useTaskRuntimeStore.getState().historySnapshot?.hasMoreEvents).toBe(true);
    expect(useTaskRuntimeStore.getState().lastSeq).toBe('4');
    expect(loadingAfterAccepted).toBe(false);
    mocks.latestRunForConversation.mockResolvedValue({ ...original, run_id: 'run-next' });
    await useTaskRuntimeStore.getState().loadByConversation('workspace-1', 'conversation-1');
    expect(taskRuntimePresentation(useTaskRuntimeStore.getState()).activeRun).toEqual(revised);
  });

  it.each(['conversation', 'history'] as const)(
    'does not downgrade a newer canonical %s projection when an older Goal receipt arrives',
    async (view) => {
      const original = run('paused');
      const receipt = deferred<TaskRun>();
      const revised = { ...original, goal_revision: 2, goal_sha256: 'goal-2', goal: 'Goal 2' };
      const newer = { ...original, goal_revision: 3, goal_sha256: 'goal-3', goal: 'Goal 3' };
      const plan: WorkTodoPage = { items: [], next_after_id: null };
      mocks.latestRunForConversation.mockResolvedValue(original);
      mocks.getRun.mockResolvedValue(original);
      useTaskRuntimeStore.getState().bindScope(scope);
      await useTaskRuntimeStore.getState().loadByConversation('workspace-1', 'conversation-1');
      await useTaskRuntimeStore.getState().loadByRun(scope, original.run_id);
      mocks.updateGoal.mockReturnValueOnce(receipt.promise);
      const action = useTaskRuntimeStore
        .getState()
        .updateGoal(original.run_id, 1, revised.goal, '较早提交');
      mocks.getRun.mockResolvedValue(newer);
      mocks.listWorkTodos.mockResolvedValue(plan);
      if (view === 'history') await useTaskRuntimeStore.getState().refreshHistory();
      else await useTaskRuntimeStore.getState().refresh('workspace-1', original.run_id);
      const observed: Array<{ goal: number }> = [];
      const unsubscribe = useTaskRuntimeStore.subscribe((state) => {
        const current = view === 'history' ? state.historySnapshot : state;
        observed.push({
          goal: current?.activeRun?.goal_revision ?? 0,
        });
      });
      try {
        receipt.resolve(revised);
        await action;
      } finally {
        unsubscribe();
      }
      expect(observed.length).toBeGreaterThan(0);
      expect(observed.every((item) => item.goal >= 3)).toBe(true);
      const current =
        view === 'history'
          ? useTaskRuntimeStore.getState().historySnapshot
          : useTaskRuntimeStore.getState();
      expect(current?.activeRun).toEqual(newer);
      expect(current?.todos).toEqual(plan.items);
    }
  );

  it.each(['success', 'failure'] as const)(
    'keeps a captured history visit %s out of a newer A-B-A visit even when A is live chat',
    async (outcome) => {
      mocks.latestRunForConversation.mockResolvedValue(run('paused'));
      mocks.getRun.mockImplementation((_workspace: string, runId: string) =>
        Promise.resolve({ ...run('paused'), run_id: runId })
      );
      useTaskRuntimeStore.getState().bindScope(scope);
      await useTaskRuntimeStore.getState().loadByConversation(scope.workspaceId, 'conversation-1');
      await useTaskRuntimeStore.getState().loadByRun(scope, 'run-1');
      const first = deferred<{ success: boolean; run_id: string }>();
      const next = deferred<{ success: boolean; run_id: string }>();
      mocks.pauseRun.mockReturnValueOnce(first.promise).mockReturnValueOnce(next.promise);
      const oldAction = useTaskRuntimeStore.getState().pause({
        workspace_id: scope.workspaceId,
        workspace_generation: scope.workspaceGeneration,
        run_id: 'run-1',
      });
      await useTaskRuntimeStore.getState().loadByRun(scope, 'run-b');
      await useTaskRuntimeStore.getState().loadByRun(scope, 'run-1');
      let newSettled = false;
      const newAction = useTaskRuntimeStore
        .getState()
        .pause('run-1')
        .finally(() => {
          newSettled = true;
        });
      const calls = mocks.getRun.mock.calls.length;
      if (outcome === 'success') first.resolve({ success: true, run_id: 'run-1' });
      else first.reject(new Error('OLD_VISIT_FAILURE'));
      await oldAction;
      expect(useTaskRuntimeStore.getState().error).toBeNull();
      expect(useTaskRuntimeStore.getState().historySnapshot?.error).toBeNull();
      expect(mocks.getRun).toHaveBeenCalledTimes(calls);
      expect(newSettled).toBe(false);
      expect(taskRuntimePresentation(useTaskRuntimeStore.getState()).activeRun?.run_id).toBe(
        'run-1'
      );
      next.resolve({ success: true, run_id: 'run-1' });
      await newAction;
      expect(newSettled).toBe(true);
      expect(useTaskRuntimeStore.getState().error).toBeNull();
    }
  );

  it('keeps an accepted canonical Goal receipt after a same-run history revisit', async () => {
    const original = run('paused');
    const revised = {
      ...original,
      goal: '用户规范新目标',
      goal_revision: 2,
      goal_sha256: 'goal-2',
    };
    mocks.latestRunForConversation.mockResolvedValue(original);
    mocks.getRun.mockImplementation((_workspace: string, runId: string) =>
      Promise.resolve({ ...original, run_id: runId })
    );
    useTaskRuntimeStore.getState().bindScope(scope);
    await useTaskRuntimeStore.getState().loadByConversation(scope.workspaceId, 'conversation-1');
    await useTaskRuntimeStore.getState().loadByRun(scope, 'run-1');
    const committed = deferred<TaskRun>();
    mocks.updateGoal.mockReturnValueOnce(committed.promise);
    const action = useTaskRuntimeStore
      .getState()
      .updateGoal('run-1', 1, revised.goal, '用户明确修改');
    await useTaskRuntimeStore.getState().loadByRun(scope, 'run-b');
    await useTaskRuntimeStore.getState().loadByRun(scope, 'run-1');
    mocks.getRun.mockResolvedValue(revised);
    committed.resolve(revised);
    await expect(action).resolves.toBe(true);
    expect(useTaskRuntimeStore.getState().activeRun).toEqual(revised);
    expect(taskRuntimePresentation(useTaskRuntimeStore.getState()).activeRun).toEqual(revised);
    expect(useTaskRuntimeStore.getState().historySnapshot?.activeRun).toEqual(revised);
  });

  it('does not retire a pending inventory read when next page has no continuation', async () => {
    const page = deferred<TaskRunPage>();
    mocks.listRuns.mockReturnValueOnce(page.promise);
    const pending = useTaskRuntimeStore.getState().loadRuns(scope, ['completed']);
    await useTaskRuntimeStore.getState().loadRuns(scope, [], true);
    page.resolve({ items: [run('completed')], next_continuation: null });
    await pending;
    expect(useTaskRuntimeStore.getState().loadingRuns).toBe(false);
    expect(useTaskRuntimeStore.getState().runPage).toHaveLength(1);
    expect(useTaskRuntimeStore.getState().runStatuses).toEqual(['completed']);
  });

  it('loads an exact historical run without asking for the newer run in its conversation', async () => {
    mocks.getRun.mockResolvedValue(run('completed'));
    mocks.latestRunForConversation.mockResolvedValue({ ...run('running'), run_id: 'newer-run' });

    await useTaskRuntimeStore.getState().loadByRun(scope, 'run-1');

    expect(mocks.getRun).toHaveBeenCalledWith('workspace-1', 'run-1', 'generation-1');
    expect(mocks.latestRunForConversation).not.toHaveBeenCalled();
    expect(taskRuntimePresentation(useTaskRuntimeStore.getState()).activeRun?.run_id).toBe('run-1');
    await useTaskRuntimeStore.getState().loadByConversation('workspace-1', 'conversation-1');
    expect(mocks.latestRunForConversation).toHaveBeenCalledTimes(1);
    expect(useTaskRuntimeStore.getState().activeRun?.run_id).toBe('newer-run');
    expect(taskRuntimePresentation(useTaskRuntimeStore.getState()).activeRun?.run_id).toBe('run-1');
    expect(useTaskRuntimeStore.getState().selectedRunId).toBe('run-1');
  });

  it('keeps event history incomplete until its explicit next page has been consumed', async () => {
    mocks.getRun.mockResolvedValue(run('completed'));
    mocks.listEvents
      .mockResolvedValueOnce(eventPage([note('1')], '0', true))
      .mockResolvedValueOnce(eventPage([note('2')], '1', false));

    await useTaskRuntimeStore.getState().loadByRun(scope, 'run-1');
    expect(taskRuntimePresentation(useTaskRuntimeStore.getState()).hasMoreEvents).toBe(true);
    expect(taskRuntimePresentation(useTaskRuntimeStore.getState()).lastSeq).toBe('1');
    await useTaskRuntimeStore.getState().loadMoreEvents();
    expect(mocks.listEvents).toHaveBeenLastCalledWith('workspace-1', 'run-1', '1', 'generation-1');
    expect(taskRuntimePresentation(useTaskRuntimeStore.getState()).hasMoreEvents).toBe(false);
    expect(
      taskRuntimePresentation(useTaskRuntimeStore.getState()).events.map((event) => event.seq)
    ).toEqual(['1', '2']);
  });

  it('uses the original run continuation and retains only the current inventory page', async () => {
    const older = { ...run('completed'), run_id: 'older' };
    mocks.listRuns
      .mockResolvedValueOnce({ items: [run('completed')], next_continuation: 'opaque-next' })
      .mockResolvedValueOnce({ items: [older], next_continuation: null });
    await useTaskRuntimeStore.getState().loadRuns(scope, ['completed']);
    await useTaskRuntimeStore.getState().loadRuns(scope, [], true);
    expect(mocks.listRuns).toHaveBeenLastCalledWith(scope, ['completed'], 'opaque-next');
    expect(useTaskRuntimeStore.getState().runPage.map((item) => item.run_id)).toEqual(['older']);
    expect(useTaskRuntimeStore.getState().nextRunContinuation).toBeNull();
  });

  it('fences a late inventory result when the same workspace gets another generation', async () => {
    const old = deferred<TaskRunPage>();
    const changed = { ...scope, workspaceGeneration: 'generation-2' };
    mocks.listRuns.mockReturnValueOnce(old.promise).mockResolvedValueOnce({
      items: [{ ...run('completed'), run_id: 'new-generation' }],
      next_continuation: null,
    });
    const oldRead = useTaskRuntimeStore.getState().loadRuns(scope);
    await useTaskRuntimeStore.getState().loadRuns(changed);
    old.resolve({ items: [run('running')], next_continuation: 'old-next' });
    await oldRead;
    expect(useTaskRuntimeStore.getState().taskScope).toEqual(changed);
    expect(useTaskRuntimeStore.getState().runPage.at(0)?.run_id).toBe('new-generation');
    expect(useTaskRuntimeStore.getState().nextRunContinuation).toBeNull();
  });

  it('preserves a displayed run page when the following query fails instead of showing an empty complete list', async () => {
    mocks.listRuns
      .mockResolvedValueOnce({ items: [run('completed')], next_continuation: 'next' })
      .mockRejectedValueOnce(new Error('journal recovery failed'));
    await useTaskRuntimeStore.getState().loadRuns(scope);
    await useTaskRuntimeStore.getState().loadRuns(scope, [], true);
    expect(useTaskRuntimeStore.getState().runPage).toHaveLength(1);
    expect(useTaskRuntimeStore.getState().nextRunContinuation).toBe('next');
    expect(useTaskRuntimeStore.getState().runListError).toContain('journal recovery failed');
  });

  it('does not advance the event cursor or clear the known page when a journal gap is reported', async () => {
    mocks.getRun.mockResolvedValue(run('completed'));
    mocks.listEvents
      .mockResolvedValueOnce(eventPage([note('1')], '0', true))
      .mockResolvedValueOnce(eventPage([note('3')], '1', false));
    await useTaskRuntimeStore.getState().loadByRun(scope, 'run-1');
    await useTaskRuntimeStore.getState().loadMoreEvents();
    expect(taskRuntimePresentation(useTaskRuntimeStore.getState()).error).toContain('缺口');
    expect(taskRuntimePresentation(useTaskRuntimeStore.getState()).lastSeq).toBe('1');
    expect(taskRuntimePresentation(useTaskRuntimeStore.getState()).hasMoreEvents).toBe(true);
    expect(
      taskRuntimePresentation(useTaskRuntimeStore.getState()).events.map((event) => event.seq)
    ).toEqual(['1']);
  });

  it('ignores a late first event page after a different historical run was selected', async () => {
    const firstPage = deferred<TaskEventPage>();
    const other = { ...run('completed'), run_id: 'run-2' };
    mocks.getRun.mockResolvedValueOnce(run('completed')).mockResolvedValueOnce(other);
    mocks.listEvents
      .mockReturnValueOnce(firstPage.promise)
      .mockResolvedValueOnce(eventPage([], '0'));
    const first = useTaskRuntimeStore.getState().loadByRun(scope, 'run-1');
    await vi.waitFor(() => expect(mocks.listEvents).toHaveBeenCalledTimes(1));
    await useTaskRuntimeStore.getState().loadByRun(scope, 'run-2');
    firstPage.resolve(eventPage([note('1')], '0', true));
    await first;
    expect(taskRuntimePresentation(useTaskRuntimeStore.getState()).activeRun?.run_id).toBe('run-2');
    expect(taskRuntimePresentation(useTaskRuntimeStore.getState()).lastSeq).toBe('0');
    expect(taskRuntimePresentation(useTaskRuntimeStore.getState()).hasMoreEvents).toBe(false);
  });
  it('does not refresh the old run when its accepted control settles after another selection', async () => {
    const accepted = deferred<{ success: boolean; run_id: string }>();
    mocks.getRun
      .mockResolvedValueOnce(run('running'))
      .mockResolvedValueOnce({ ...run('completed'), run_id: 'run-2' });
    await useTaskRuntimeStore.getState().loadByRun(scope, 'run-1');
    mocks.pauseRun.mockReturnValueOnce(accepted.promise);
    const action = useTaskRuntimeStore.getState().pause('run-1');
    await useTaskRuntimeStore.getState().loadByRun(scope, 'run-2');
    accepted.resolve({ success: true, run_id: 'run-1' });
    await action;
    expect(mocks.getRun).toHaveBeenCalledTimes(2);
    expect(taskRuntimePresentation(useTaskRuntimeStore.getState()).activeRun?.run_id).toBe('run-2');
    expect(taskRuntimePresentation(useTaskRuntimeStore.getState()).error).toBeNull();
  });
  it('keeps chat progress and status on its live run while caching only one history detail', async () => {
    const live = { ...run('paused'), run_id: 'run-live' };
    const old = { ...run('failed'), run_id: 'run-old' };
    mocks.latestRunForConversation.mockResolvedValueOnce(live);
    await useTaskRuntimeStore.getState().loadByConversation('workspace-1', 'conversation-1');
    const chatTodos = useTaskRuntimeStore.getState().todos;
    mocks.getRun.mockResolvedValueOnce(old);
    await useTaskRuntimeStore.getState().loadByRun(scope, old.run_id);
    expect(useTaskRuntimeStore.getState().activeRun?.run_id).toBe('run-live');
    expect(useTaskRuntimeStore.getState().activeRun?.status).toBe('paused');
    expect(useTaskRuntimeStore.getState().todos).toBe(chatTodos);
    expect(taskRuntimePresentation(useTaskRuntimeStore.getState()).activeRun?.run_id).toBe(
      'run-old'
    );
    expect(useTaskRuntimeStore.getState().historySnapshot?.activeRun?.run_id).toBe('run-old');
  });

  it('targets an historical control without replacing the live chat run or dismissing another prompt', async () => {
    const live = { ...run('paused'), run_id: 'run-live' };
    const old = { ...run('paused'), run_id: 'run-old' };
    mocks.latestRunForConversation.mockResolvedValueOnce(live);
    await useTaskRuntimeStore.getState().loadByConversation('workspace-1', 'conversation-1');
    mocks.getRun.mockResolvedValue(old);
    await useTaskRuntimeStore.getState().loadByRun(scope, old.run_id);
    const prompt = {
      runId: live.run_id,
      goal: 'current',
      newMessage: 'input',
      resolve: vi.fn(async () => {}),
    };
    useTaskRuntimeStore.getState().openInterruptPrompt(prompt);
    mocks.resumeRun.mockResolvedValueOnce({ kind: 'resumed', run_id: old.run_id, turn_id: null });
    await useTaskRuntimeStore.getState().resumeTaskRun({
      workspace_id: 'workspace-1',
      run_id: old.run_id,
      workspace_generation: scope.workspaceGeneration,
    });
    expect(mocks.resumeRun).toHaveBeenCalledWith('workspace-1', 'run-old', 'generation-1');
    expect(useTaskRuntimeStore.getState().activeRun?.run_id).toBe('run-live');
    expect(useTaskRuntimeStore.getState().interruptPrompt).toBe(prompt);
  });
  it.each([
    ['conversation', 'refresh'],
    ['conversation', 'goal-receipt'],
    ['history', 'refresh'],
    ['history', 'goal-receipt'],
  ] as const)(
    'pins a selected run while a new %s run loads across the old run %s',
    async (view, update) => {
      const first = { ...run('paused'), run_id: 'run-live' };
      const successor = { ...first, run_id: 'run-successor' };
      mocks.latestRunForConversation.mockResolvedValueOnce(first);
      useTaskRuntimeStore.getState().bindScope(scope);
      await useTaskRuntimeStore.getState().loadByConversation('workspace-1', 'conversation-1');
      mocks.getRun.mockResolvedValue(first);
      await useTaskRuntimeStore.getState().loadByRun(scope, first.run_id);
      const accepted = deferred<TaskRun>();
      mocks.updateGoal.mockReturnValueOnce(accepted.promise);
      const action =
        update === 'goal-receipt'
          ? useTaskRuntimeStore.getState().updateGoal(first.run_id, 1, 'revised A', '用户修改')
          : null;
      const nextPlan = deferred<WorkTodoPage>();
      mocks.listWorkTodos.mockImplementation((_workspace: string, runId: string) =>
        runId === successor.run_id
          ? nextPlan.promise
          : Promise.resolve({ items: [], next_after_id: null })
      );
      mocks.latestRunForConversation.mockResolvedValueOnce(successor);
      mocks.getRun.mockImplementation((_workspace: string, runId: string) =>
        Promise.resolve(runId === successor.run_id ? successor : first)
      );
      const nextRead =
        view === 'conversation'
          ? useTaskRuntimeStore.getState().loadByConversation('workspace-1', 'conversation-1')
          : useTaskRuntimeStore.getState().loadByRun(scope, successor.run_id);
      await vi.waitFor(() =>
        expect(mocks.listWorkTodos).toHaveBeenCalledWith(
          { workspaceId: 'workspace-1', workspaceGeneration: 'generation-1' },
          successor.run_id
        )
      );
      if (action) {
        const revised = { ...first, goal: 'revised A', goal_revision: 2 };
        mocks.getRun.mockImplementation((_workspace: string, runId: string) =>
          Promise.resolve(runId === successor.run_id ? successor : revised)
        );
        accepted.resolve(revised);
        await action;
        expect(useTaskRuntimeStore.getState().activeRun?.goal_revision).toBe(2);
      } else {
        await useTaskRuntimeStore.getState().refresh('workspace-1', first.run_id);
      }
      nextPlan.resolve({ items: [], next_after_id: null });
      await nextRead;
      const state = useTaskRuntimeStore.getState();
      expect(state.activeRun?.run_id).toBe(
        view === 'conversation' ? successor.run_id : first.run_id
      );
      expect(state.historySnapshot?.activeRun?.run_id).toBe(
        view === 'conversation' ? first.run_id : successor.run_id
      );
      expect(taskRuntimePresentation(state).activeRun?.run_id).toBe(
        view === 'conversation' ? first.run_id : successor.run_id
      );
      expect(state.loadingRun).toBe(false);
      expect(state.error).toBeNull();
      expect(state.historyError).toBeNull();
      expect(state.pollingInterval).not.toBeNull();
    }
  );

  it('settles only the new detail busy owner after following chat supersedes a pending detail', async () => {
    const old = deferred<TaskRun | null>();
    const next = deferred<TaskRun | null>();
    mocks.getRun.mockReturnValueOnce(old.promise).mockReturnValueOnce(next.promise);
    const oldRead = useTaskRuntimeStore.getState().loadByRun(scope, 'run-1');
    expect(useTaskRuntimeStore.getState().loadingRun).toBe(true);
    await useTaskRuntimeStore.getState().followConversation('workspace-1', 'conversation-1');
    expect(useTaskRuntimeStore.getState().loadingRun).toBe(false);
    const nextRead = useTaskRuntimeStore.getState().loadByRun(scope, 'run-2');
    old.resolve(run('completed'));
    await oldRead;
    expect(useTaskRuntimeStore.getState().loadingRun).toBe(true);
    next.resolve({ ...run('completed'), run_id: 'run-2' });
    await nextRead;
    expect(useTaskRuntimeStore.getState().loadingRun).toBe(false);
    expect(taskRuntimePresentation(useTaskRuntimeStore.getState()).activeRun?.run_id).toBe('run-2');
  });

  it.each([false, true])(
    'releases superseded event busy state without clearing a new reader, replacedScope=%s',
    async (replacedScope) => {
      const oldPage = deferred<TaskEventPage>();
      const nextPage = deferred<TaskEventPage>();
      mocks.getRun.mockResolvedValue(run('completed'));
      mocks.listEvents.mockResolvedValueOnce(eventPage([note('1')], '0', true));
      await useTaskRuntimeStore.getState().loadByRun(scope, 'run-1');
      mocks.listEvents.mockReturnValueOnce(oldPage.promise);
      const oldRead = useTaskRuntimeStore.getState().loadMoreEvents();
      expect(useTaskRuntimeStore.getState().loadingEvents).toBe(true);
      const nextScope = replacedScope ? { ...scope, workspaceGeneration: 'generation-2' } : scope;
      mocks.getRun.mockResolvedValue({ ...run('completed'), run_id: 'run-2' });
      mocks.listEvents.mockResolvedValueOnce(eventPage([note('1', 'run-2')], '0', true));
      await useTaskRuntimeStore.getState().loadByRun(nextScope, 'run-2');
      expect(useTaskRuntimeStore.getState().loadingEvents).toBe(false);
      mocks.listEvents.mockReturnValueOnce(nextPage.promise);
      const nextRead = useTaskRuntimeStore.getState().loadMoreEvents();
      expect(useTaskRuntimeStore.getState().loadingEvents).toBe(true);
      oldPage.resolve(eventPage([note('2')], '1', false));
      await oldRead;
      expect(useTaskRuntimeStore.getState().loadingEvents).toBe(true);
      nextPage.resolve(eventPage([note('2', 'run-2')], '1', false));
      await nextRead;
      expect(useTaskRuntimeStore.getState().loadingEvents).toBe(false);
      expect(taskRuntimePresentation(useTaskRuntimeStore.getState()).lastSeq).toBe('2');
    }
  );

  it('sends the captured generation and does not project its late receipt into a replacement same-id run', async () => {
    mocks.getRun.mockResolvedValue(run('paused'));
    await useTaskRuntimeStore.getState().loadByRun(scope, 'run-1');
    const old = deferred<{ success: boolean; run_id: string }>();
    mocks.pauseRun.mockReturnValueOnce(old.promise);
    const action = useTaskRuntimeStore.getState().pause('run-1');
    expect(mocks.pauseRun).toHaveBeenLastCalledWith('workspace-1', 'run-1', 'generation-1');
    const changed = { ...scope, workspaceGeneration: 'generation-2' };
    await useTaskRuntimeStore.getState().loadByRun(changed, 'run-1');
    const successor = {
      runId: 'run-1',
      goal: 'new generation',
      newMessage: 'B',
      resolve: vi.fn(async () => {}),
    };
    useTaskRuntimeStore.getState().openInterruptPrompt(successor);
    const readsBefore = mocks.getRun.mock.calls.length;
    old.resolve({ success: true, run_id: 'run-1' });
    await action;
    expect(mocks.getRun).toHaveBeenCalledTimes(readsBefore);
    expect(useTaskRuntimeStore.getState().interruptPrompt).toBe(successor);
    await useTaskRuntimeStore.getState().pause('run-1');
    expect(mocks.pauseRun).toHaveBeenLastCalledWith('workspace-1', 'run-1', 'generation-2');
  });
});

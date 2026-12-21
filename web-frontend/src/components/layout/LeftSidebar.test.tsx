// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, waitFor, within } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { Workspace } from '../../api/endpoints';
import type { ConversationListItem } from '../../types/api';
import type { TaskRun } from '../../generated';

const mocks = vi.hoisted(() => ({
  list: vi.fn(),
  listRuns: vi.fn(),
  loadByRun: vi.fn(),
  openTasks: vi.fn(),
  search: vi.fn(),
  switchTo: vi.fn(),
  load: vi.fn(),
  toast: vi.fn(),
  setArchived: vi.fn(),
  openChat: vi.fn(),
  runtime: {
    taskScope: null as { workspaceId: string; workspaceGeneration: string } | null,
    selectedRunId: null as string | null,
    historySnapshot: null as { activeRun: TaskRun } | null,
    historyError: null as string | null,
  },
  ui: {
    navigationEpoch: 0,
    theme: 'light',
    toggleTheme: vi.fn(),
    openSettings: vi.fn(),
    setActiveSettingsTab: vi.fn(),
    toggleTerminal: vi.fn(),
    openWorkspaceDialog: vi.fn(),
    beginNavigation: (): number => 0,
  },
  workspace: {
    workspaces: [] as Workspace[],
    current: null as Workspace | null,
    isLoading: false,
    switchTo: vi.fn(),
    delete: vi.fn(),
    exit: vi.fn(),
  },
  conversation: {
    workspaceId: 'global',
    conversations: [],
    conversationListNextOffset: null as number | null,
    loadingMoreConversations: false,
    sideConversations: [],
    activeId: null as string | null,
    loadingId: null as string | null,
    isLoading: false,
    newConversationEpoch: 0,
    loadConversation: vi.fn(),
    refreshBackgroundDialogue: vi.fn().mockResolvedValue(true),
    loadMoreConversations: vi.fn(),
    retainCurrentSelection: vi.fn(),
    startNew: vi.fn(),
    archiveConversation: vi.fn(),
    deleteConversation: vi.fn(),
    renameConversation: vi.fn(),
    retrySideConversation: vi.fn(),
  },
}));
vi.mock('../../stores/uiStore', () => ({
  useUiStore: Object.assign((select: (state: typeof mocks.ui) => unknown) => select(mocks.ui), {
    getState: () => mocks.ui,
  }),
}));
vi.mock('../../stores/workspaceStore', () => ({
  useWorkspaceStore: Object.assign(
    (select: (state: typeof mocks.workspace) => unknown) => select(mocks.workspace),
    { getState: () => mocks.workspace }
  ),
}));
vi.mock('../../stores/conversationStore', () => ({
  useConversationStore: Object.assign(
    (select: (state: typeof mocks.conversation) => unknown) => select(mocks.conversation),
    { getState: () => mocks.conversation }
  ),
}));
vi.mock('../../stores/toastStore', () => ({
  useToastStore: { getState: () => ({ addToast: mocks.toast }) },
}));
vi.mock('../../stores/workspaceViewStore', () => ({
  useWorkspaceViewStore: { getState: () => ({ openChat: mocks.openChat }) },
}));
vi.mock('../../api/endpoints', () => ({
  conversationApi: { list: mocks.list, search: mocks.search, setArchived: mocks.setArchived },
  taskRuntimeApi: { listRuns: mocks.listRuns },
}));
vi.mock('../../stores/taskRuntimeStore', () => ({
  useTaskRuntimeStore: { getState: () => ({ ...mocks.runtime, loadByRun: mocks.loadByRun }) },
}));
vi.mock('../../stores/contextPaneStore', () => ({
  useContextPaneStore: { getState: () => ({ openTasks: mocks.openTasks }) },
}));
vi.mock('../../lib/tauri-bridge', () => ({ fileSystem: { openPath: vi.fn() } }));
vi.mock('../sessions/CheckpointDialog', () => ({
  CheckpointDialog: ({
    workspaceId,
    conversationId,
    conversationTitle,
    onClose,
  }: {
    workspaceId: string;
    conversationId: string;
    conversationTitle?: string;
    onClose: () => void;
  }) => (
    <div
      role="dialog"
      aria-label="会话检查点"
      data-workspace={workspaceId}
      data-conversation={conversationId}
    >
      <span>{conversationTitle}</span>
      <button type="button" onClick={onClose}>
        关闭检查点
      </button>
    </div>
  ),
}));
import { LeftSidebar } from './LeftSidebar';

const workspace = (id: string): Workspace => ({
  id,
  name: id,
  root: `/product-data/${id}`,
  project_root: `/code/${id}`,
  kind: { type: 'code' },
  metadata: { tags: [], project_location: { kind: 'local' as const, path: `/code/${id}` } },
  product_data_generation: `${id}-v1`,
  created_at: '',
  last_active: id,
});
const task = (id: string, extra: Partial<ConversationListItem> = {}): ConversationListItem => ({
  id: 1,
  conversation_id: id,
  title: id,
  message_count: 1,
  created_at: '2026-10-25',
  updated_at: '2026-10-25',
  ...extra,
});
function deferred<T>() {
  let resolve: (value: T) => void = () => undefined;
  const promise = new Promise<T>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}
afterEach(cleanup);
const runtimeRuns = new Map<string, TaskRun>();
beforeEach(() => {
  vi.clearAllMocks();
  const a = workspace('a');
  const b = workspace('b');
  mocks.workspace.workspaces = [a, b];
  mocks.workspace.current = a;
  mocks.workspace.isLoading = false;
  mocks.conversation.workspaceId = 'a';
  mocks.conversation.conversations = [];
  mocks.conversation.conversationListNextOffset = null;
  mocks.conversation.loadingMoreConversations = false;
  mocks.conversation.loadMoreConversations.mockReset();
  mocks.conversation.sideConversations = [];
  mocks.conversation.activeId = null;
  mocks.conversation.newConversationEpoch = 0;
  mocks.ui.navigationEpoch = 0;
  mocks.ui.beginNavigation = () => ++mocks.ui.navigationEpoch;
  mocks.conversation.loadConversation = mocks.load;
  mocks.conversation.retainCurrentSelection.mockImplementation(
    (id: string) => mocks.conversation.activeId === id
  );
  mocks.workspace.switchTo = mocks.switchTo;
  mocks.list.mockImplementation(async (id: string) => (id === 'b' ? [task('remote-task')] : []));
  mocks.switchTo.mockImplementation(async (id: string) => {
    mocks.conversation.newConversationEpoch += 1;
    mocks.workspace.current = mocks.workspace.workspaces.find((item) => item.id === id) ?? null;
    mocks.conversation.workspaceId = id;
  });
  mocks.load.mockResolvedValue(true);
  mocks.listRuns.mockReset();
  mocks.listRuns.mockResolvedValue({ items: [], next_continuation: null });
  runtimeRuns.clear();
  mocks.runtime.taskScope = null;
  mocks.runtime.selectedRunId = null;
  mocks.runtime.historySnapshot = null;
  mocks.runtime.historyError = null;
  mocks.loadByRun.mockImplementation(
    async (scope: { workspaceId: string; workspaceGeneration: string }, id: string) => {
      mocks.runtime.taskScope = scope;
      const original = runtimeRuns.get(id);
      if (!original) throw new Error('test fixture missing original run');
      mocks.runtime.selectedRunId = id;
      mocks.runtime.historySnapshot = { activeRun: original };
    }
  );
  mocks.search.mockReset();
  mocks.search.mockResolvedValue([]);
});

describe('task and workspace navigation', () => {
  it('renames a recent conversation by context menu or double-click in its own workspace', async () => {
    let title = 'remote-task';
    mocks.list.mockImplementation(async (id: string) =>
      id === 'b' ? [task('remote-task', { title })] : []
    );
    mocks.conversation.renameConversation.mockImplementation(async (_id: string, name: string) => {
      title = name;
    });
    const view = render(<LeftSidebar onNewTask={vi.fn()} />);
    const row = await view.findByRole('button', { name: '打开任务 remote-task，b' });
    fireEvent.contextMenu(row, { clientX: 30, clientY: 40 });
    fireEvent.click(view.getByRole('button', { name: '重命名' }));
    const input = view.getByRole('textbox', { name: '修改标题' });
    fireEvent.change(input, { target: { value: '新的标题' } });
    fireEvent.submit(input.closest('form')!);
    const renamed = await view.findByRole('button', { name: '打开任务 新的标题，b' });
    expect(mocks.conversation.renameConversation).toHaveBeenCalledExactlyOnceWith(
      'remote-task',
      '新的标题',
      { workspaceId: 'b', workspaceGeneration: 'b-v1' }
    );
    fireEvent.doubleClick(renamed);
    expect(view.getByRole('textbox', { name: '修改标题' })).toHaveProperty('value', '新的标题');
    fireEvent.keyDown(view.getByRole('textbox', { name: '修改标题' }), { key: 'Escape' });
    expect(view.queryByRole('textbox', { name: '修改标题' })).toBeNull();
    expect(mocks.switchTo).not.toHaveBeenCalled();
  });
  it('offers reconnect for a remote recent-task transition without loading the old chat', async () => {
    const remote = {
      ...workspace('b'),
      metadata: {
        tags: [],
        project_location: {
          kind: 'ssh' as const,
          host: '111.229.245.175',
          user: 'ubuntu',
          port: 22,
          path: '/home/ubuntu/ssh-test',
        },
      },
    };
    mocks.workspace.workspaces = [workspace('a'), remote];
    mocks.switchTo.mockRejectedValueOnce(new Error('project SSH connection has not been prepared'));
    const view = render(<LeftSidebar onNewTask={vi.fn()} />);
    fireEvent.click(await view.findByRole('button', { name: '打开任务 remote-task，b' }));
    await waitFor(() =>
      expect(mocks.ui.openWorkspaceDialog).toHaveBeenCalledWith('ssh', {
        workspaceId: 'b',
        workspaceGeneration: 'b-v1',
      })
    );
    expect(mocks.switchTo).toHaveBeenCalledExactlyOnceWith('b', undefined, 'b-v1');
    expect(mocks.load).not.toHaveBeenCalled();
    expect(mocks.openChat).not.toHaveBeenCalled();
  });
  it('fences a recent remote task to its captured generation when the id is replaced during switch', async () => {
    const remote = {
      ...workspace('b'),
      metadata: {
        tags: [],
        project_location: {
          kind: 'ssh' as const,
          host: '111.229.245.175',
          user: 'ubuntu',
          port: 22,
          path: '/home/ubuntu/ssh-test',
        },
      },
    };
    mocks.workspace.workspaces = [workspace('a'), remote];
    mocks.switchTo.mockImplementationOnce(async (_id, _connection, generation) => {
      expect(generation).toBe('b-v1');
      mocks.workspace.workspaces = [
        workspace('a'),
        { ...remote, product_data_generation: 'replacement' },
      ];
      throw new Error('stale workspace generation');
    });
    const view = render(<LeftSidebar onNewTask={vi.fn()} />);
    fireEvent.click(await view.findByRole('button', { name: '打开任务 remote-task，b' }));
    await waitFor(() =>
      expect(mocks.toast).toHaveBeenCalledWith('error', 'stale workspace generation')
    );
    expect(mocks.switchTo).toHaveBeenCalledExactlyOnceWith('b', undefined, 'b-v1');
    expect(mocks.ui.openWorkspaceDialog).not.toHaveBeenCalled();
    expect(mocks.workspace.current?.id).toBe('a');
    expect(mocks.load).not.toHaveBeenCalled();
    expect(mocks.openChat).not.toHaveBeenCalled();
  });
  it('does not open a reconnect intent after a newer navigation or replacement generation', async () => {
    const remote = {
      ...workspace('remote'),
      metadata: {
        tags: [],
        project_location: {
          kind: 'ssh' as const,
          host: 'host',
          user: 'ubuntu',
          port: 22,
          path: '/project',
        },
      },
    };
    mocks.workspace.workspaces.push(remote);
    let reject: (e: Error) => void = () => {};
    mocks.switchTo.mockImplementationOnce(
      () =>
        new Promise((_, fail) => {
          reject = fail;
        })
    );
    const view = render(<LeftSidebar onNewTask={vi.fn()} />);
    fireEvent.click(view.getByRole('button', { name: '打开工作空间 remote' }));
    mocks.ui.beginNavigation();
    mocks.workspace.workspaces = mocks.workspace.workspaces.map((x) =>
      x.id === 'remote' ? { ...x, product_data_generation: 'replacement' } : x
    );
    await act(async () => reject(new Error('project SSH connection has not been prepared')));
    expect(mocks.ui.openWorkspaceDialog).not.toHaveBeenCalled();
    expect(mocks.openChat).not.toHaveBeenCalled();
  });

  it('routes a saved SSH workspace switch failure to its original reconnect dialog', async () => {
    const remote = {
      ...workspace('remote'),
      metadata: {
        tags: [],
        project_location: {
          kind: 'ssh' as const,
          host: '111.229.245.175',
          user: 'ubuntu',
          port: 22,
          path: '/home/ubuntu/ssh-test',
        },
      },
    };
    mocks.workspace.workspaces.push(remote);
    mocks.switchTo.mockRejectedValueOnce(
      new Error('Failed to switch workspace: project SSH connection has not been prepared')
    );
    const view = render(<LeftSidebar onNewTask={vi.fn()} />);
    fireEvent.click(view.getByRole('button', { name: '打开工作空间 remote' }));
    await waitFor(() =>
      expect(mocks.ui.openWorkspaceDialog).toHaveBeenCalledWith('ssh', {
        workspaceId: 'remote',
        workspaceGeneration: 'remote-v1',
      })
    );
    expect(mocks.openChat).not.toHaveBeenCalled();
    expect(mocks.workspace.current?.id).toBe('a');
    expect(mocks.toast).toHaveBeenCalledWith('error', expect.stringContaining('重新连接'));
  });

  const run = (id: string, conversationId: string): TaskRun => {
    const original: TaskRun = {
      run_id: id,
      workspace_id: 'a',
      conversation_id: conversationId,
      root_message_id: `root-${id}`,
      domain_profile: 'general',
      domain_binding: null,
      status: 'failed',
      goal: `运行 ${id}`,
      goal_revision: 1,
      goal_sha256: `goal-${id}`,

      route: 'agent_task_plan',
      attended_mode: 'attended',
      created_at: '2026-10-31T15:17:00Z',
      updated_at: '2026-10-31T15:17:20Z',
    };
    runtimeRuns.set(id, original);
    return original;
  };
  it.each(['different', 'same'] as const)(
    'stops recent navigation when transcript loading returns false with %s activeId',
    async (selection) => {
      const original = run('failed-recent', 'cron:daily:failed-recent');
      mocks.conversation.activeId = selection === 'same' ? original.conversation_id : 'old-chat';
      mocks.list.mockImplementation(async (id: string) =>
        id === 'a' ? [task(original.conversation_id)] : []
      );
      mocks.listRuns.mockImplementation(async (scope: { workspaceId: string }) => ({
        items: scope.workspaceId === 'a' ? [original] : [],
        next_continuation: null,
      }));
      mocks.load.mockImplementation(async () => {
        mocks.toast('error', '无法加载会话或工具历史；原始记录保留，请重试');
        return false;
      });
      const view = render(<LeftSidebar onNewTask={vi.fn()} />);
      fireEvent.click(await view.findByRole('button', { name: '打开任务 运行 failed-recent，a' }));
      await act(async () => {});
      expect(mocks.load).toHaveBeenCalledExactlyOnceWith(
        original.conversation_id,
        undefined,
        false,
        expect.any(Function)
      );
      expect(mocks.loadByRun).not.toHaveBeenCalled();
      expect(mocks.openChat).not.toHaveBeenCalled();
      expect(mocks.openTasks).not.toHaveBeenCalled();
      expect(mocks.conversation.activeId).toBe(
        selection === 'same' ? original.conversation_id : 'old-chat'
      );
      expect(mocks.toast).toHaveBeenCalledExactlyOnceWith(
        'error',
        '无法加载会话或工具历史；原始记录保留，请重试'
      );
    }
  );
  it.each(['different', 'same'] as const)(
    'does not open an ordinary conversation after a false load with %s activeId',
    async (selection) => {
      const conversationId = 'ordinary-unreadable';
      const previousId = selection === 'same' ? conversationId : 'old-chat';
      mocks.conversation.activeId = previousId;
      mocks.list.mockImplementation(async (id: string) =>
        id === 'a' ? [task(conversationId)] : []
      );
      mocks.load.mockImplementation(async () => {
        mocks.toast('error', '无法加载会话或工具历史；原始记录保留，请重试');
        return false;
      });
      const view = render(<LeftSidebar onNewTask={vi.fn()} />);
      fireEvent.click(await view.findByRole('button', { name: '打开任务 ordinary-unreadable，a' }));
      await act(async () => {});
      expect(mocks.load).toHaveBeenCalledExactlyOnceWith(
        conversationId,
        undefined,
        false,
        expect.any(Function)
      );
      expect(mocks.conversation.activeId).toBe(previousId);
      expect(mocks.loadByRun).not.toHaveBeenCalled();
      expect(mocks.openChat).not.toHaveBeenCalled();
      expect(mocks.openTasks).not.toHaveBeenCalled();
      expect(mocks.toast).toHaveBeenCalledExactlyOnceWith(
        'error',
        '无法加载会话或工具历史；原始记录保留，请重试'
      );
    }
  );
  it('does not mistake a retained same-run snapshot for a successful reload', async () => {
    const original = run('same-unreadable', 'cron:daily:same-unreadable');
    mocks.list.mockResolvedValue([]);
    mocks.listRuns.mockImplementation(async (scope: { workspaceId: string }) => ({
      items: scope.workspaceId === 'a' ? [original] : [],
      next_continuation: null,
    }));
    mocks.runtime.taskScope = { workspaceId: 'a', workspaceGeneration: 'a-v1' };
    mocks.runtime.selectedRunId = original.run_id;
    mocks.runtime.historySnapshot = { activeRun: original };
    mocks.loadByRun.mockImplementation(async () => {
      mocks.runtime.historyError = 'same-run journal read failed';
    });
    const view = render(<LeftSidebar onNewTask={vi.fn()} />);
    fireEvent.click(await view.findByRole('button', { name: '打开任务 运行 same-unreadable，a' }));
    await waitFor(() =>
      expect(mocks.toast).toHaveBeenCalledWith('error', 'same-run journal read failed')
    );
    expect(mocks.runtime.selectedRunId).toBe(original.run_id);
    expect(mocks.runtime.historySnapshot?.activeRun).toBe(original);
    expect(mocks.openChat).not.toHaveBeenCalled();
    expect(mocks.openTasks).not.toHaveBeenCalled();
  });
  it.each([
    'selected run',
    'scope',
    'generation',
    'snapshot run',
    'snapshot workspace',
    'snapshot conversation',
  ])('does not navigate when the loaded %s differs from the selected row', async (mismatch) => {
    const original = run('identity-check', 'cron:daily:identity-check');
    mocks.list.mockResolvedValue([]);
    mocks.listRuns.mockImplementation(async (scope: { workspaceId: string }) => ({
      items: scope.workspaceId === 'a' ? [original] : [],
      next_continuation: null,
    }));
    mocks.loadByRun.mockImplementation(async () => {
      mocks.runtime.taskScope = {
        workspaceId: mismatch === 'scope' ? 'b' : 'a',
        workspaceGeneration: mismatch === 'generation' ? 'a-v2' : 'a-v1',
      };
      mocks.runtime.selectedRunId = mismatch === 'selected run' ? 'other-run' : original.run_id;
      mocks.runtime.historySnapshot = {
        activeRun: {
          ...original,
          run_id: mismatch === 'snapshot run' ? 'other-run' : original.run_id,
          workspace_id: mismatch === 'snapshot workspace' ? 'b' : original.workspace_id,
          conversation_id:
            mismatch === 'snapshot conversation' ? 'other-conversation' : original.conversation_id,
        },
      };
    });
    const view = render(<LeftSidebar onNewTask={vi.fn()} />);
    fireEvent.click(await view.findByRole('button', { name: '打开任务 运行 identity-check，a' }));
    await waitFor(() =>
      expect(mocks.toast).toHaveBeenCalledWith('error', '原任务结果尚未载入或身份不匹配')
    );
    expect(mocks.openChat).not.toHaveBeenCalled();
    expect(mocks.openTasks).not.toHaveBeenCalled();
  });
  it('preserves ordinary conversation navigation after a successful read', async () => {
    mocks.list.mockImplementation(async (id: string) =>
      id === 'a' ? [task('ordinary-readable')] : []
    );
    const view = render(<LeftSidebar onNewTask={vi.fn()} />);
    fireEvent.click(await view.findByRole('button', { name: '打开任务 ordinary-readable，a' }));
    await waitFor(() => expect(mocks.openChat).toHaveBeenCalledOnce());
    expect(mocks.load).toHaveBeenCalledExactlyOnceWith(
      'ordinary-readable',
      undefined,
      false,
      expect.any(Function)
    );
    expect(mocks.loadByRun).not.toHaveBeenCalled();
    expect(mocks.openTasks).not.toHaveBeenCalled();
    expect(mocks.toast).not.toHaveBeenCalled();
  });
  it('keeps the previous run selection and error without opening it after an unavailable run read', async () => {
    const original = run('unreadable', 'cron:daily:unreadable');
    const previous = run('previous', 'cron:daily:previous');
    mocks.list.mockResolvedValue([]);
    mocks.listRuns.mockImplementation(async (scope: { workspaceId: string }) => ({
      items: scope.workspaceId === 'a' ? [original] : [],
      next_continuation: null,
    }));
    mocks.runtime.selectedRunId = previous.run_id;
    mocks.runtime.historySnapshot = { activeRun: previous };
    // 与原loadByRun一致：失败保持旧选择，通过historyError报告，不抛异常。
    mocks.loadByRun.mockImplementation(async () => {
      mocks.runtime.historyError = 'journal permission denied';
    });
    const view = render(<LeftSidebar onNewTask={vi.fn()} />);
    fireEvent.click(await view.findByRole('button', { name: '打开任务 运行 unreadable，a' }));
    await waitFor(() =>
      expect(mocks.toast).toHaveBeenCalledWith('error', 'journal permission denied')
    );
    expect(mocks.runtime.selectedRunId).toBe(previous.run_id);
    expect(mocks.runtime.historySnapshot?.activeRun).toBe(previous);
    expect(mocks.openChat).not.toHaveBeenCalled();
    expect(mocks.openTasks).not.toHaveBeenCalled();
    expect(mocks.load).not.toHaveBeenCalled();
  });
  it('shows persisted IM and cron runs even when no GUI conversation has been opened', async () => {
    mocks.list.mockResolvedValue([]);
    mocks.listRuns.mockImplementation(async (scope: { workspaceId: string }) => ({
      items:
        scope.workspaceId === 'a'
          ? [run('im', 'channel:sha256:one'), run('cron', 'cron:daily:slot-1')]
          : [],
      next_continuation: null,
    }));
    const view = render(<LeftSidebar onNewTask={vi.fn()} />);
    expect(await view.findByRole('button', { name: '打开任务 运行 im，a' })).toBeTruthy();
    expect(view.getByRole('button', { name: '打开任务 运行 cron，a' })).toBeTruthy();
    expect(view.getByText('IM · 失败')).toBeTruthy();
    expect(view.getByText('定时 · 失败')).toBeTruthy();
    fireEvent.click(view.getByRole('button', { name: '打开任务 运行 im，a' }));
    await waitFor(() =>
      expect(mocks.loadByRun).toHaveBeenCalledWith(
        { workspaceId: 'a', workspaceGeneration: 'a-v1' },
        'im'
      )
    );
    expect(mocks.openTasks).toHaveBeenCalled();
    expect(mocks.load).not.toHaveBeenCalled();
  });
  it('refreshes background history on focus without a foreground conversation mutation', async () => {
    mocks.list.mockResolvedValue([]);
    const view = render(<LeftSidebar onNewTask={vi.fn()} />);
    await waitFor(() => expect(view.getByText('从一个新任务开始')).toBeTruthy());
    mocks.listRuns.mockImplementation(async (scope: { workspaceId: string }) => ({
      items: scope.workspaceId === 'a' ? [run('later', 'channel:sha256:later')] : [],
      next_continuation: null,
    }));
    fireEvent.focus(window);
    expect(await view.findByRole('button', { name: '打开任务 运行 later，a' })).toBeTruthy();
  });
  it('keeps each background run once and retains ordinary GUI conversation rows', async () => {
    mocks.list.mockImplementation(async (id: string) =>
      id === 'a'
        ? [task('channel:sha256:shared', { title: '不重复显示此会话行' }), task('ordinary-gui')]
        : []
    );
    const first = run('first', 'channel:sha256:shared');
    const second = { ...run('second', 'channel:sha256:shared'), status: 'cancelled' as const };
    mocks.listRuns.mockImplementation(async (scope: { workspaceId: string }) => ({
      items:
        scope.workspaceId === 'a'
          ? [first, first, second, run('ordinary-run', 'ordinary-gui')]
          : [],
      next_continuation: null,
    }));
    const view = render(<LeftSidebar onNewTask={vi.fn()} />);
    expect(await view.findAllByRole('button', { name: '打开任务 运行 first，a' })).toHaveLength(1);
    expect(view.getAllByRole('button', { name: '打开任务 运行 second，a' })).toHaveLength(1);
    expect(view.getByText('IM · 已取消')).toBeTruthy();
    expect(view.queryByText('不重复显示此会话行')).toBeNull();
    expect(view.getByRole('button', { name: '打开任务 ordinary-gui，a' })).toBeTruthy();
    expect(view.queryByText('运行 ordinary-run')).toBeNull();
    fireEvent.click(view.getByRole('button', { name: '打开任务 运行 second，a' }));
    await waitFor(() =>
      expect(mocks.loadByRun).toHaveBeenCalledWith(
        { workspaceId: 'a', workspaceGeneration: 'a-v1' },
        'second'
      )
    );
    expect(mocks.load).toHaveBeenCalledExactlyOnceWith(
      'channel:sha256:shared',
      undefined,
      false,
      expect.any(Function)
    );
  });
  it('shows an Interrupted TaskRun as terminal recent history without offering resume there', async () => {
    const interrupted = {
      ...run('interrupted-recent', 'channel:sha256:interrupted'),
      status: 'interrupted' as const,
    };
    mocks.list.mockResolvedValue([]);
    mocks.listRuns.mockImplementation(async (scope: { workspaceId: string }) => ({
      items: scope.workspaceId === 'a' ? [interrupted] : [],
      next_continuation: null,
    }));

    const view = render(<LeftSidebar onNewTask={vi.fn()} />);
    const item = await view.findByRole('button', {
      name: '打开任务 运行 interrupted-recent，a',
    });
    expect(item.textContent).toContain('IM · 已中断');
    expect(view.queryByRole('button', { name: '继续执行原运行' })).toBeNull();
  });
  it('rejects a delayed run page after its workspace generation has changed', async () => {
    mocks.list.mockResolvedValue([]);
    const pending = deferred<{ items: TaskRun[]; next_continuation: string | null }>();
    mocks.listRuns.mockImplementation(
      (scope: { workspaceId: string; workspaceGeneration: string }) =>
        scope.workspaceId === 'b' && scope.workspaceGeneration === 'b-v1'
          ? pending.promise
          : Promise.resolve({ items: [], next_continuation: null })
    );
    const view = render(<LeftSidebar onNewTask={vi.fn()} />);
    await waitFor(() =>
      expect(mocks.listRuns).toHaveBeenCalledWith(
        { workspaceId: 'b', workspaceGeneration: 'b-v1' },
        [],
        null,
        8
      )
    );
    mocks.workspace.workspaces = [
      workspace('a'),
      { ...workspace('b'), product_data_generation: 'b-v2' },
    ];
    await act(async () =>
      pending.resolve({
        items: [{ ...run('stale', 'cron:daily:slot'), workspace_id: 'b' }],
        next_continuation: null,
      })
    );
    expect(view.queryByRole('button', { name: '打开任务 运行 stale，b' })).toBeNull();
    expect(mocks.loadByRun).not.toHaveBeenCalled();
  });
  it('reads an older finite run page only after the user asks for more', async () => {
    mocks.list.mockResolvedValue([]);
    mocks.listRuns.mockImplementation(
      async (scope: { workspaceId: string }, _statuses, cursor) => ({
        items:
          scope.workspaceId !== 'a' ? [] : [run(cursor ? 'older' : 'latest', 'cron:daily:slot')],
        next_continuation: scope.workspaceId === 'a' && !cursor ? 'older-page' : null,
      })
    );
    const view = render(<LeftSidebar onNewTask={vi.fn()} />);
    expect(await view.findByRole('button', { name: '打开任务 运行 latest，a' })).toBeTruthy();
    expect(mocks.listRuns).not.toHaveBeenCalledWith(
      { workspaceId: 'a', workspaceGeneration: 'a-v1' },
      [],
      'older-page',
      8
    );
    fireEvent.click(view.getByRole('button', { name: '查看更多任务' }));
    expect(await view.findByRole('button', { name: '打开任务 运行 older，a' })).toBeTruthy();
    expect(view.getAllByRole('button', { name: '打开任务 运行 latest，a' })).toHaveLength(1);
    expect(mocks.listRuns).toHaveBeenCalledWith(
      { workspaceId: 'a', workspaceGeneration: 'a-v1' },
      [],
      'older-page',
      8
    );
  });
  it.each(['channel:sender', 'cron:task:slot'])(
    '补读新落盘的 %s 会话，并在完成时刷新已打开的主聊天',
    async (id) => {
      vi.useFakeTimers();
      try {
        const running = { ...run('observed', id), status: 'running' as const };
        const completed = { ...running, status: 'completed' as const };
        let current = running as TaskRun;
        mocks.conversation.activeId = id;
        mocks.list.mockResolvedValue([]);
        mocks.listRuns.mockImplementation(async (scope: { workspaceId: string }) => ({
          items: scope.workspaceId === 'a' ? [current] : [],
          next_continuation: null,
        }));
        render(<LeftSidebar onNewTask={vi.fn()} />);
        await act(async () => vi.advanceTimersByTime(1000));
        expect(mocks.conversation.refreshBackgroundDialogue).not.toHaveBeenCalled();
        current = completed;
        mocks.list.mockImplementation(async (workspaceId: string) =>
          workspaceId === 'a' ? [task(id)] : []
        );
        await act(async () => vi.advanceTimersByTime(5000));
        await act(async () => vi.advanceTimersByTime(500));
        expect(mocks.conversation.refreshBackgroundDialogue).toHaveBeenCalledExactlyOnceWith(
          { workspaceId: 'a', workspaceGeneration: 'a-v1' },
          completed
        );
        await act(async () => vi.advanceTimersByTime(6000));
        expect(mocks.conversation.refreshBackgroundDialogue).toHaveBeenCalledTimes(1);
        expect(mocks.loadByRun).not.toHaveBeenCalled();
      } finally {
        vi.useRealTimers();
      }
    }
  );
  it('stops hidden polling and refreshes immediately when the page becomes visible', async () => {
    mocks.list.mockResolvedValue([]);
    const view = render(<LeftSidebar onNewTask={vi.fn()} />);
    await waitFor(() => expect(view.getByText('从一个新任务开始')).toBeTruthy());
    const calls = mocks.listRuns.mock.calls.length;
    const oldHidden = Object.getOwnPropertyDescriptor(document, 'hidden');
    try {
      Object.defineProperty(document, 'hidden', { configurable: true, value: true });
      fireEvent(document, new Event('visibilitychange'));
      vi.useFakeTimers();
      await act(async () => vi.advanceTimersByTime(15000));
      expect(mocks.listRuns).toHaveBeenCalledTimes(calls);
      Object.defineProperty(document, 'hidden', { configurable: true, value: false });
      await act(async () => fireEvent(document, new Event('visibilitychange')));
      expect(mocks.listRuns.mock.calls.length).toBeGreaterThan(calls);
    } finally {
      vi.useRealTimers();
      if (oldHidden) Object.defineProperty(document, 'hidden', oldHidden);
      else Reflect.deleteProperty(document, 'hidden');
    }
  });
  it('deduplicates a retained conversation after partial metadata failure and a new run', async () => {
    const conversationId = 'channel:sha256:partial';
    mocks.list.mockImplementation(async (id: string) =>
      id === 'a'
        ? [task(conversationId, { title: '旧IM会话' }), task('ordinary-retained')]
        : id === 'b'
          ? [task(conversationId, { title: '另一工作空间的同ID会话' })]
          : []
    );
    const view = render(<LeftSidebar onNewTask={vi.fn()} />);
    expect(await view.findByRole('button', { name: '打开任务 旧IM会话，a' })).toBeTruthy();
    mocks.list.mockImplementation(async (id: string) => {
      if (id === 'a') throw new Error('metadata temporarily unavailable');
      return id === 'b' ? [task(conversationId, { title: '另一工作空间的同ID会话' })] : [];
    });
    mocks.listRuns.mockImplementation(async (scope: { workspaceId: string }) => ({
      items: scope.workspaceId === 'a' ? [run('new-background', conversationId)] : [],
      next_continuation: null,
    }));
    fireEvent.focus(window);
    expect(
      await view.findByRole('button', { name: '打开任务 运行 new-background，a' })
    ).toBeTruthy();
    expect(view.queryByRole('button', { name: '打开任务 旧IM会话，a' })).toBeNull();
    expect(view.getByRole('button', { name: '打开任务 ordinary-retained，a' })).toBeTruthy();
    expect(view.getByRole('button', { name: '打开任务 另一工作空间的同ID会话，b' })).toBeTruthy();
    expect(view.getByText('1 个工作空间的最近任务暂时无法读取')).toBeTruthy();
  });
  it('keeps new-task distinct from adding a workspace and preserves service discovery', async () => {
    const start = vi.fn();
    const view = render(<LeftSidebar onNewTask={start} />);
    fireEvent.click(view.getByRole('button', { name: '新建任务' }));
    expect(start).toHaveBeenCalledOnce();
    expect(mocks.ui.openWorkspaceDialog).not.toHaveBeenCalled();
    fireEvent.click(view.getByRole('button', { name: '添加工作空间' }));
    expect(mocks.ui.openWorkspaceDialog).toHaveBeenCalledOnce();
    fireEvent.click(view.getByRole('button', { name: 'IM 渠道' }));
    expect(mocks.ui.setActiveSettingsTab).toHaveBeenLastCalledWith('channels');
    fireEvent.click(view.getByRole('button', { name: '定时任务' }));
    expect(mocks.ui.setActiveSettingsTab).toHaveBeenLastCalledWith('scheduler');
    await waitFor(() =>
      expect(view.getByRole('button', { name: '打开任务 remote-task，b' })).toBeTruthy()
    );
  });
  it('does not accept a new draft while the original workspace transition is unsettled', async () => {
    mocks.workspace.isLoading = true;
    const start = vi.fn();
    const view = render(<LeftSidebar onNewTask={start} />);
    const button = view.getByRole('button', { name: '新建任务' }) as HTMLButtonElement;
    expect(button.disabled).toBe(true);
    fireEvent.click(button);
    expect(start).not.toHaveBeenCalled();
    await waitFor(() => expect(mocks.list).toHaveBeenCalled());
  });
  it('waits for the original workspace transition before loading the task', async () => {
    const transition = deferred<void>();
    mocks.switchTo.mockImplementation((id: string) => {
      return transition.promise.then(() => {
        // 与真实fenced switch相同，只有原生接受后才分离来源投影。
        mocks.conversation.newConversationEpoch += 1;
        mocks.workspace.current = mocks.workspace.workspaces.find((item) => item.id === id) ?? null;
        mocks.conversation.workspaceId = id;
      });
    });
    const view = render(<LeftSidebar onNewTask={vi.fn()} />);
    fireEvent.click(await view.findByRole('button', { name: '打开任务 remote-task，b' }));
    expect(mocks.switchTo).toHaveBeenCalledWith('b', undefined, 'b-v1');
    expect(mocks.load).not.toHaveBeenCalled();
    await act(async () => transition.resolve());
    expect(mocks.load).toHaveBeenCalledExactlyOnceWith(
      'remote-task',
      undefined,
      false,
      expect.any(Function)
    );
    expect(mocks.openChat).toHaveBeenCalledOnce();
  });
  it('does not load the old task after a newer new-task intent', async () => {
    const transition = deferred<void>();
    mocks.switchTo.mockImplementation(() => {
      mocks.conversation.newConversationEpoch += 1;
      return transition.promise.then(() => {
        mocks.workspace.current = mocks.workspace.workspaces[1] ?? null;
        mocks.conversation.workspaceId = 'b';
      });
    });
    const view = render(
      <LeftSidebar
        onNewTask={() => {
          mocks.ui.beginNavigation();
          mocks.conversation.newConversationEpoch += 1;
        }}
      />
    );
    fireEvent.click(await view.findByRole('button', { name: '打开任务 remote-task，b' }));
    fireEvent.click(view.getByRole('button', { name: '新建任务' }));
    await act(async () => transition.resolve());
    expect(mocks.load).not.toHaveBeenCalled();
    expect(mocks.openChat).not.toHaveBeenCalled();
  });
  it('rejects a row whose workspace id was reused with another generation', async () => {
    const view = render(<LeftSidebar onNewTask={vi.fn()} />);
    const row = await view.findByRole('button', { name: '打开任务 remote-task，b' });
    const replacement = workspace('b');
    replacement.product_data_generation = 'b-v2';
    mocks.workspace.workspaces = [workspace('a'), replacement];
    fireEvent.click(row);
    expect(mocks.switchTo).not.toHaveBeenCalled();
    expect(mocks.load).not.toHaveBeenCalled();
    expect(mocks.toast).toHaveBeenCalled();
  });
  it('excludes archived and side conversations from the recent task projection', async () => {
    mocks.list.mockResolvedValue([
      task('ordinary'),
      task('archived', { archived: true }),
      task('side', {
        side_conversation: {} as NonNullable<ConversationListItem['side_conversation']>,
      }),
    ]);
    const view = render(<LeftSidebar onNewTask={vi.fn()} />);
    await waitFor(() => expect(view.getAllByText('ordinary')).toHaveLength(3));
    expect(view.queryByText('archived')).toBeNull();
    expect(view.queryByText('side')).toBeNull();
  });
  it('bounds initial reads to six scopes and at most two concurrent metadata calls', async () => {
    mocks.workspace.workspaces = Array.from({ length: 20 }, (_, index) => workspace(`w${index}`));
    const pending: Array<ReturnType<typeof deferred<ConversationListItem[]>>> = [];
    let active = 0;
    let maximum = 0;
    mocks.list.mockImplementation(() => {
      active += 1;
      maximum = Math.max(maximum, active);
      const entry = deferred<ConversationListItem[]>();
      pending.push(entry);
      return entry.promise.finally(() => {
        active -= 1;
      });
    });
    const view = render(<LeftSidebar onNewTask={vi.fn()} />);
    expect(mocks.list).toHaveBeenCalledTimes(2);
    for (let index = 0; index < 3; index += 1)
      await act(async () => {
        for (const entry of pending.splice(0)) entry.resolve([]);
      });
    await waitFor(() => expect(mocks.list).toHaveBeenCalledTimes(6));
    expect(maximum).toBe(2);
    expect(view.getByRole('button', { name: '查看更多任务' })).toBeTruthy();
  });
  it.each(['different workspace', 'same id new generation'])(
    'rejects already-visible search rows after %s, while B search is pending',
    async (replacement) => {
      mocks.search
        .mockResolvedValueOnce([task('search-result')])
        .mockReturnValueOnce(new Promise(() => undefined));
      const view = render(<LeftSidebar onNewTask={vi.fn()} />);
      fireEvent.change(view.getByRole('textbox', { name: '搜索任务或工作空间' }), {
        target: { value: 'search' },
      });
      const label = await view.findByText('search-result');
      const row = label.closest('[role="button"]');
      if (!row) throw new Error('Search row missing');
      fireEvent.click(row);
      await waitFor(() =>
        expect(mocks.load).toHaveBeenCalledWith(
          'search-result',
          undefined,
          false,
          expect.any(Function)
        )
      );
      mocks.load.mockClear();
      const next = workspace(replacement === 'different workspace' ? 'b' : 'a');
      if (replacement === 'same id new generation') next.product_data_generation = 'a-v2';
      mocks.workspace.current = next;
      // Simulate a live scope update before React commits the next rendering.
      fireEvent.keyDown(row, { key: 'Enter' });
      expect(mocks.load).not.toHaveBeenCalled();
      view.rerender(<LeftSidebar onNewTask={vi.fn()} />);
      expect(view.queryByText('search-result')).toBeNull();
    }
  );
});

it('最近任务可以折叠和重新展开，不重新请求或改变工作空间', async () => {
  mocks.list.mockImplementation(async (id: string) => (id === 'a' ? [task('collapsible')] : []));
  const view = render(<LeftSidebar onNewTask={vi.fn()} />);
  const item = await view.findByRole('button', { name: '打开任务 collapsible，a' });
  const toggle = view.getByRole('button', { name: '最近任务' });
  const calls = mocks.list.mock.calls.length;
  expect(toggle.getAttribute('aria-expanded')).toBe('true');
  fireEvent.click(toggle);
  expect(toggle.getAttribute('aria-expanded')).toBe('false');
  expect(view.queryByRole('button', { name: '打开任务 collapsible，a' })).toBeNull();
  expect(view.getByRole('button', { name: '添加工作空间' })).toBeTruthy();
  fireEvent.click(toggle);
  expect(toggle.getAttribute('aria-expanded')).toBe('true');
  expect(view.getByRole('button', { name: '打开任务 collapsible，a' })).toBe(item);
  expect(mocks.list.mock.calls.length).toBe(calls);
});

it('shows all active workspace conversations without a recent/archive subheading', () => {
  mocks.workspace.current = workspace('a');
  mocks.workspace.workspaces = [workspace('a')];
  mocks.conversation.conversations = Array.from({ length: 7 }, (_, i) => ({
    id: `active-${i}`,
    title: `活跃会话${i}`,
    messageCount: 2,
    archived: false,
  })) as never;
  const view = render(<LeftSidebar onNewTask={() => undefined} />);
  fireEvent.click(view.getByRole('button', { name: '打开工作空间 a' }));
  expect(view.queryByText('最近会话')).toBeNull();
  expect(view.queryByText('管理归档')).toBeNull();
  expect(view.getByRole('button', { name: '打开会话 活跃会话6' })).toBeTruthy();
});

it('loads the next conversation metadata page from the expanded workspace list', () => {
  mocks.workspace.current = workspace('a');
  mocks.workspace.workspaces = [workspace('a')];
  mocks.conversation.conversationListNextOffset = 50;
  const view = render(<LeftSidebar onNewTask={() => undefined} />);
  fireEvent.click(view.getByRole('button', { name: '打开工作空间 a' }));
  fireEvent.click(view.getByRole('button', { name: '查看更多对话' }));
  expect(mocks.conversation.loadMoreConversations).toHaveBeenCalledTimes(1);
});

it('keeps internal Subagent sessions out of recent tasks and workspace history', async () => {
  mocks.workspace.workspaces = [workspace('a')];
  const rows = [
    task('primary', { title: '主会话', message_count: 149 }),
    task('agent_session-00000000-0000-4000-8000-000000000001', { title: '', message_count: 252 }),
    task('agent_session-00000000-0000-4000-8000-000000000002', { title: '', message_count: 178 }),
    task('agent_session-00000000-0000-4000-8000-000000000003', { title: '', message_count: 148 }),
  ];
  mocks.list.mockImplementation(async (id: string) => (id === 'a' ? rows : []));
  mocks.conversation.conversations = rows.map((row) => ({
    id: row.conversation_id,
    title: row.title,
    messageCount: row.message_count,
  })) as never;
  const view = render(<LeftSidebar onNewTask={() => undefined} />);
  fireEvent.click(view.getByRole('button', { name: '打开工作空间 a' }));

  expect(await view.findByRole('button', { name: '打开任务 主会话，a' })).toBeTruthy();
  expect(view.getByRole('button', { name: '打开会话 主会话' })).toBeTruthy();
  expect(view.queryAllByRole('button', { name: '打开任务 新任务，a' })).toHaveLength(0);
  expect(view.queryAllByRole('button', { name: '打开会话 新对话' })).toHaveLength(0);
});

it('filters Subagent sessions from sidebar search by identity rather than title', async () => {
  mocks.search.mockResolvedValue([
    task('agent_session-user-label', { title: '项目会话' }),
    task('agent_session-00000000-0000-4000-8000-000000000001', { title: 'explorer 搜索命中' }),
  ]);
  const view = render(<LeftSidebar onNewTask={() => undefined} />);
  fireEvent.change(view.getByRole('textbox', { name: '搜索任务或工作空间' }), {
    target: { value: '搜索' },
  });

  expect(await view.findByText('项目会话')).toBeTruthy();
  expect(view.queryByText('explorer 搜索命中')).toBeNull();
});

it('opens admitted workspace history before slow Agent restoration returns', async () => {
  mocks.workspace.current = workspace('a');
  mocks.workspace.workspaces = [workspace('a')];
  mocks.conversation.conversations = [
    { id: 'history', title: '慢恢复历史', messageCount: 2, archived: false },
  ] as never;
  let finish: (value: boolean) => void = () => undefined;
  mocks.load.mockImplementationOnce(
    (_id: string, _guard: unknown, _defer: boolean, onProjected: () => void) => {
      onProjected();
      return new Promise<boolean>((resolve) => {
        finish = resolve;
      });
    }
  );
  const view = render(<LeftSidebar onNewTask={() => undefined} />);
  fireEvent.click(view.getByRole('button', { name: '打开工作空间 a' }));
  fireEvent.click(view.getByRole('button', { name: '打开会话 慢恢复历史' }));
  expect(mocks.openChat).toHaveBeenCalled();
  await act(async () => {
    finish(true);
  });
});

it('reopens the selected conversation from another workbench without reloading its context', () => {
  mocks.workspace.current = workspace('a');
  mocks.workspace.workspaces = [workspace('a')];
  mocks.conversation.activeId = 'selected';
  mocks.conversation.conversations = [
    { id: 'selected', title: '已选择的会话', messageCount: 2, archived: false },
  ] as never;
  const view = render(<LeftSidebar onNewTask={() => undefined} />);
  fireEvent.click(view.getByRole('button', { name: '打开工作空间 a' }));
  fireEvent.click(view.getByRole('button', { name: '打开会话 已选择的会话' }));
  expect(mocks.openChat).toHaveBeenCalledTimes(1);
  expect(mocks.load).not.toHaveBeenCalled();
});

it('shows the chat while the selected conversation is loading so its approvals can be answered', async () => {
  mocks.workspace.current = workspace('a');
  mocks.workspace.workspaces = [workspace('a')];
  mocks.conversation.conversations = [
    { id: 'waiting', title: '待审批的会话', archived: false },
  ] as never;
  let finish!: (loaded: boolean) => void;
  mocks.load.mockImplementationOnce((id: string) => {
    mocks.conversation.loadingId = id;
    return new Promise<boolean>((resolve) => {
      finish = resolve;
    });
  });
  const view = render(<LeftSidebar onNewTask={() => undefined} />);
  fireEvent.click(view.getByRole('button', { name: '打开工作空间 a' }));
  fireEvent.click(view.getByRole('button', { name: '打开会话 待审批的会话' }));
  expect(mocks.openChat).toHaveBeenCalledOnce();
  await act(async () => {
    mocks.conversation.loadingId = null;
    finish(false);
  });
  expect(mocks.openChat).toHaveBeenCalledOnce();
});

it('opens session checkpoints and keeps archived management out of the sidebar', async () => {
  mocks.workspace.current = workspace('a');
  mocks.workspace.workspaces = [workspace('a')];
  mocks.conversation.conversations = [
    { id: 'active-1', title: '待检查点', messageCount: 2, archived: false },
  ] as never;
  const view = render(<LeftSidebar onNewTask={vi.fn()} />);
  fireEvent.click(view.getByRole('button', { name: '打开工作空间 a' }));
  fireEvent.click(await view.findByRole('button', { name: '会话检查点 待检查点' }));
  const checkpoint = view.getByRole('dialog', { name: '会话检查点' });
  expect(checkpoint.getAttribute('data-workspace')).toBe('a');
  expect(checkpoint.getAttribute('data-conversation')).toBe('active-1');
  expect(within(checkpoint).getByText('待检查点')).toBeTruthy();
  fireEvent.click(within(checkpoint).getByRole('button', { name: '关闭检查点' }));
  expect(view.queryByRole('dialog', { name: '会话检查点' })).toBeNull();

  expect(view.queryByRole('button', { name: '已归档会话' })).toBeNull();
});

it('archives a recent task in its captured workspace from the row action', async () => {
  mocks.list.mockImplementation(async (id: string) => (id === 'b' ? [task('remote-task')] : []));
  mocks.setArchived.mockResolvedValue({ success: true, archived: true });
  const view = render(<LeftSidebar onNewTask={vi.fn()} />);
  await view.findByRole('button', { name: '打开任务 remote-task，b' });

  fireEvent.click(view.getByRole('button', { name: '归档任务 remote-task，b' }));
  await waitFor(() => expect(mocks.setArchived).toHaveBeenCalledWith('b', 'remote-task', true));
});

// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

vi.hoisted(() => {
  Object.defineProperty(window, 'matchMedia', {
    configurable: true,
    value: () => ({ matches: false }),
  });
});
import { SchedulerPanel } from './SchedulerPanel';

const addToast = vi.hoisted(() => vi.fn());
vi.mock('../../stores/toastStore', () => ({
  useToastStore: (selector: (state: { addToast: typeof addToast }) => unknown) =>
    selector({ addToast }),
}));
vi.mock('../../stores/workspaceStore', () => ({
  useWorkspaceStore: (selector: (state: { current: null; workspaces: [] }) => unknown) =>
    selector({ current: null, workspaces: [] }),
}));

const api = vi.hoisted(() => ({
  list: vi.fn(),
  create: vi.fn(),
  preview: vi.fn(),
  edit: vi.fn(),
  run: vi.fn(),
  updateStatus: vi.fn(),
  delete: vi.fn(),
  history: vi.fn(),
}));
const background = vi.hoisted(() => ({ background: vi.fn(), configure: vi.fn() }));
const notifications = vi.hoisted(() => ({
  options: vi.fn(),
  configuration: vi.fn(),
  configure: vi.fn(),
  result: vi.fn(),
}));
vi.mock('../../api/endpoints', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../../api/endpoints')>();
  return {
    ...actual,
    schedulerApi: api,
    channelApi: { status: async () => ({ channels: [], configuration_revision: 'current' }) },
    weixinNotificationApi: notifications,
    wecomNotificationApi: background,
  };
});
const task = {
  id: 'task-a',
  definition_id: 'definition-old',
  control_revision: 7,
  name: '任务 A',
  cron_expr: '* * * * *',
  prompt: '检查结果',
  status: 'enabled',
  last_run_at: null,
  last_result: null,
  created_at: '2026-10-24T00:00:00Z',
  timezone: 'local',
  next_run: null,
  next_run_local: null,
  timezone_label: '本机时区（UTC+08:00）',
  workspace_id: 'global',
  metadata: { workspace_id: 'global', schedule_kind: 'cron' },
  schedule_kind: 'cron',
  binding: { state: 'bound', description: '个人微信', problem: null },
  expired: false,
  version: { task_id: 'task-a', definition_id: 'definition-old', control_revision: '7' },
};
const taskBVersion = { task_id: 'task-b', definition_id: 'definition-old', control_revision: '7' };

afterEach(cleanup);
beforeEach(() => {
  vi.clearAllMocks();
  api.list.mockResolvedValue([task]);
  api.preview.mockResolvedValue({
    valid: true,
    error: null,
    next_run: '2026-10-25T00:00:00Z',
    next_run_local: '2026-10-25T08:00:00+08:00',
    timezone_label: '本机时区（UTC+08:00）',
  });
  notifications.configuration.mockResolvedValue({ enabled: false, revision: 'notification-1' });
  notifications.result.mockImplementation(async (runId: string) => ({
    configured: false,
    run_id: runId,
  }));
});

describe('original scheduler management receipts', () => {
  it('edits the captured definition and retains the form on a stale-definition response', async () => {
    api.edit.mockResolvedValue({
      success: false,
      cause: 'definition_conflict',
      error: '定义已变化',
    });
    render(<SchedulerPanel />);
    fireEvent.click(await screen.findByRole('button', { name: '编辑任务 A' }));
    fireEvent.change(screen.getByPlaceholderText('任务名称'), { target: { value: '新名称' } });
    await waitFor(() =>
      expect(api.preview).toHaveBeenCalledWith({ cron_expr: '* * * * *', timezone: 'local' })
    );
    await waitFor(() =>
      expect((screen.getByRole('button', { name: '保存修改' }) as HTMLButtonElement).disabled).toBe(
        false
      )
    );
    fireEvent.click(screen.getByRole('button', { name: '保存修改' }));
    await waitFor(() =>
      expect(api.edit).toHaveBeenCalledWith(
        task.version,
        expect.objectContaining({ name: '新名称' })
      )
    );
    expect(screen.getByDisplayValue('新名称')).toBeTruthy();
    expect(await screen.findByText(/定义已变化/)).toBeTruthy();
    expect(api.create).not.toHaveBeenCalled();
  });

  it('编辑回执丢失后只回读列表，保留表单并提醒核实原任务', async () => {
    api.edit.mockResolvedValue({
      success: false,
      cause: 'commit_outcome_unknown',
      outcome_unknown: true,
      error: '写入结果未确认，原任务版本已变化',
    });
    render(<SchedulerPanel />);
    fireEvent.click(await screen.findByRole('button', { name: '编辑任务 A' }));
    fireEvent.change(screen.getByPlaceholderText('任务名称'), { target: { value: '待核对' } });
    const save = screen.getByRole('button', { name: '保存修改' }) as HTMLButtonElement;
    await waitFor(() => expect(save.disabled).toBe(false));
    const before = api.list.mock.calls.length;
    fireEvent.click(save);
    expect(await screen.findByText(/原任务版本已变化/)).toBeTruthy();
    await waitFor(() => expect(api.list.mock.calls.length).toBeGreaterThan(before));
    expect(api.edit).toHaveBeenCalledTimes(1);
    expect(api.create).not.toHaveBeenCalled();
    expect(screen.getByDisplayValue('待核对')).toBeTruthy();
    expect(addToast).toHaveBeenCalledWith('warning', expect.stringContaining('写入结果未确认'));
  });

  it('keeps an unknown physical/commit result distinct from completed execution', async () => {
    api.run.mockResolvedValue({
      success: false,
      outcome_unknown: true,
      cause: 'store_failed',
      result: 'callback finished',
      error: 'terminal commit unknown',
      occurrence: {
        task_id: 'task-a',
        definition_id: 'definition-old',
        occurrence_id: 'manual-a',
        scheduled_at: '2026-10-24T00:00:00Z',
        trigger: 'manual',
      },
      attempt_id: 'attempt-a',
      attempt: 1,
    });
    render(<SchedulerPanel />);
    fireEvent.click(await screen.findByRole('button', { name: '手动运行' }));
    expect(await screen.findByText(/结算未知/)).toBeTruthy();
    expect(screen.queryByText('运行完成')).toBeNull();
    expect(screen.getByText(/manual-a/)).toBeTruthy();
    expect(screen.getByText('callback finished')).toBeTruthy();
    expect(api.run).toHaveBeenCalledTimes(1);
  });

  it('reads the exact manual run receipt separately from successful task completion', async () => {
    api.run.mockResolvedValue({
      success: true,
      result: '真实任务结果',
      run_lookup: {
        lookup: 'found',
        run: {
          run_id: 'manual-run-original',
          workspace_id: 'workspace-original',
          conversation_id: 'conversation-original',
          status: 'completed',
        },
      },
    });
    notifications.result.mockResolvedValue({
      configured: true,
      run_id: 'manual-run-original',
      phase: 'effect_started',
      outcome: 'outcome_unknown',
    });
    render(<SchedulerPanel />);
    fireEvent.click(await screen.findByRole('button', { name: '手动运行' }));
    expect(await screen.findByText('运行完成')).toBeTruthy();
    expect(await screen.findByText('微信发送结果未知，请勿直接重发')).toBeTruthy();
    expect(notifications.result).toHaveBeenCalledWith('manual-run-original', 'workspace-original');
    expect(api.history).not.toHaveBeenCalled();
    expect(api.run).toHaveBeenCalledTimes(1);
  });
});

function deferred<T>() {
  let complete!: (value: T) => void;
  const promise = new Promise<T>((resolve) => {
    complete = resolve;
  });
  return { promise, resolve: (value: T) => complete(value) };
}

describe('manual occurrence observations stay with their original task', () => {
  it('keeps concurrent pending/result panels and never unlocks another pending task', async () => {
    const first = deferred<{ success: boolean; result: string }>();
    const second = deferred<{ success: boolean; result: string }>();
    api.list.mockResolvedValue([
      task,
      { ...task, id: 'task-b', name: '任务 B', version: taskBVersion },
    ]);
    api.run.mockImplementation((id: string) => (id === 'task-a' ? first.promise : second.promise));
    render(<SchedulerPanel />);
    const buttons = await screen.findAllByRole('button', { name: '手动运行' });
    fireEvent.click(buttons[0]);
    fireEvent.click(buttons[1]);
    expect(screen.getAllByText('运行中...')).toHaveLength(2);
    expect((buttons[0] as HTMLButtonElement).disabled).toBe(true);
    expect((buttons[1] as HTMLButtonElement).disabled).toBe(true);
    await act(async () => first.resolve({ success: true, result: 'A 的原始回执' }));
    expect(screen.getByText('A 的原始回执')).toBeTruthy();
    expect(screen.getByText('运行中...')).toBeTruthy();
    expect((buttons[1] as HTMLButtonElement).disabled).toBe(true);
    fireEvent.click(buttons[1]);
    expect(api.run.mock.calls).toEqual([
      ['task-a', task.version],
      ['task-b', taskBVersion],
    ]);
    await act(async () => second.resolve({ success: true, result: 'B 的原始回执' }));
    expect(screen.getByText('A 的原始回执')).toBeTruthy();
    expect(screen.getByText('B 的原始回执')).toBeTruthy();
    expect(screen.getAllByText('运行完成')).toHaveLength(2);
  });

  it('does not replace B with a late A failure and permits a fresh manual A after settlement', async () => {
    const first = deferred<{ success: boolean; outcome_unknown?: boolean; error?: string }>();
    api.list.mockResolvedValue([
      task,
      { ...task, id: 'task-b', name: '任务 B', version: taskBVersion },
    ]);
    api.run.mockImplementation((id: string) =>
      id === 'task-a'
        ? first.promise
        : Promise.resolve({
            success: true,
            result: 'B 独立 occurrence',
          })
    );
    render(<SchedulerPanel />);
    const buttons = await screen.findAllByRole('button', { name: '手动运行' });
    fireEvent.click(buttons[0]);
    fireEvent.click(buttons[1]);
    await screen.findByText('B 独立 occurrence');
    await act(async () =>
      first.resolve({ success: false, outcome_unknown: true, error: 'A 结算未知' })
    );
    expect(screen.getByText('B 独立 occurrence')).toBeTruthy();
    expect(screen.getByText('A 结算未知')).toBeTruthy();
    expect(api.run).toHaveBeenCalledTimes(2);
    api.run.mockResolvedValueOnce({ success: true, result: 'A 的第二个独立 occurrence' });
    fireEvent.click(buttons[0]);
    expect(await screen.findByText('A 的第二个独立 occurrence')).toBeTruthy();
    expect(screen.getByText('B 独立 occurrence')).toBeTruthy();
    expect(api.run.mock.calls).toEqual([
      ['task-a', task.version],
      ['task-b', taskBVersion],
      ['task-a', task.version],
    ]);
  });

  it('retains an IPC rejection as unconfirmed execution without automatically rerunning', async () => {
    api.run.mockRejectedValue(new Error('原 owner 的响应连接已关闭'));
    render(<SchedulerPanel />);
    fireEvent.click(await screen.findByRole('button', { name: '手动运行' }));
    expect(await screen.findByText(/结算未知/)).toBeTruthy();
    expect(screen.queryByText('运行完成')).toBeNull();
    expect(addToast).toHaveBeenCalledWith('warning', expect.stringContaining('回执未确认'));
    expect(api.run).toHaveBeenCalledTimes(1);
    expect(api.history).not.toHaveBeenCalled();
  });

  it('keeps the latest task list when independent operations refresh out of order', async () => {
    const first = deferred<{ success: boolean; result: string }>();
    const second = deferred<{ success: boolean; result: string }>();
    const oldList = deferred<Array<typeof task>>();
    const tasks = [task, { ...task, id: 'task-b', name: '任务 B', version: taskBVersion }];
    api.list.mockResolvedValue(tasks);
    api.run.mockImplementation((id: string) => (id === 'task-a' ? first.promise : second.promise));
    render(<SchedulerPanel />);
    const buttons = await screen.findAllByRole('button', { name: '手动运行' });
    fireEvent.click(buttons[0]);
    fireEvent.click(buttons[1]);
    api.list
      .mockReturnValueOnce(oldList.promise)
      .mockResolvedValueOnce([{ ...task, name: '最新定义 A' }, tasks[1]]);
    await act(async () => first.resolve({ success: true, result: 'A 已返回' }));
    await act(async () => second.resolve({ success: true, result: 'B 已返回' }));
    expect(screen.getByText('最新定义 A')).toBeTruthy();
    await act(async () => oldList.resolve(tasks));
    expect(screen.getByText('最新定义 A')).toBeTruthy();
    expect(screen.queryByText('任务 A')).toBeNull();
  });

  it('drops a closed panel observer while the admitted original operation continues', async () => {
    const original = deferred<{ success: boolean; result: string }>();
    api.run.mockReturnValue(original.promise);
    const old = render(<SchedulerPanel />);
    fireEvent.click(await screen.findByRole('button', { name: '手动运行' }));
    old.unmount();
    render(<SchedulerPanel />);
    await screen.findByText('任务 A');
    const listCalls = api.list.mock.calls.length;
    addToast.mockClear();
    await act(async () => original.resolve({ success: true, result: '旧页面已准入的真实回执' }));
    expect(screen.queryByText('旧页面已准入的真实回执')).toBeNull();
    expect(addToast).not.toHaveBeenCalled();
    expect(api.list).toHaveBeenCalledTimes(listCalls);
    expect(api.run).toHaveBeenCalledTimes(1);
  });
});

it('previews once and interval choices in the selected timezone using the backend', async () => {
  render(<SchedulerPanel />);
  fireEvent.click(await screen.findByTitle('添加任务'));
  fireEvent.change(screen.getByLabelText('执行方式'), { target: { value: 'once' } });
  fireEvent.change(screen.getByLabelText('任务时区'), { target: { value: '+08:00' } });
  fireEvent.change(screen.getByLabelText('执行日期和时间'), {
    target: { value: '2099-01-12T15:30' },
  });
  await waitFor(() =>
    expect(api.preview).toHaveBeenCalledWith({ at: '2099-01-12T15:30', timezone: '+08:00' })
  );
  fireEvent.change(screen.getByLabelText('执行方式'), { target: { value: 'interval' } });
  fireEvent.change(screen.getByLabelText('间隔'), { target: { value: '0 */2 * * *' } });
  await waitFor(() =>
    expect(api.preview).toHaveBeenCalledWith({ every_minutes: 120, timezone: '+08:00' })
  );
});

it('新建时明确选择钉钉会话，选择未完成时不能提交为默认渠道', async () => {
  api.list.mockResolvedValue([]);
  api.create.mockResolvedValue({ success: true });
  notifications.options.mockResolvedValue({
    connections: { dingtalk: 'connected' },
    revision: 'current',
    wecom: [],
    contacts: [{ channel: 'dingtalk', peer: 'member', group: false, key: 'one' }],
  });
  render(<SchedulerPanel />);
  fireEvent.click(await screen.findByTitle('添加任务'));
  fireEvent.change(screen.getByPlaceholderText('任务名称'), { target: { value: '早报' } });
  fireEvent.change(screen.getByPlaceholderText(/Cron 表达式/), { target: { value: '0 2 * * *' } });
  fireEvent.change(screen.getByPlaceholderText(/执行的提示词/), { target: { value: '测试' } });
  const create = screen.getByRole('button', { name: '保存为暂停任务' });
  await waitFor(() => expect(create).toHaveProperty('disabled', false));
  fireEvent.click(screen.getByRole('button', { name: '钉钉' }));
  expect(screen.getByRole('button', { name: '创建任务' })).toBe(create);
  expect(create).toHaveProperty('disabled', true);
  expect(await screen.findByText('单聊 · member')).toBeTruthy();
  expect(screen.queryByLabelText('接收会话')).toBeNull();
  await waitFor(() => expect(create).toHaveProperty('disabled', false));
  fireEvent.click(create);
  await waitFor(() =>
    expect(api.create).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({
        notification_choice: {
          channel: 'dingtalk',
          revision: 'current',
          group: false,
          contact: 'one',
        },
      })
    )
  );
});
it('saves a background target independently of a cron definition and reloads the actual binding', async () => {
  api.list.mockResolvedValue([]);
  background.background
    .mockResolvedValueOnce({ revision: 'one', wecom: null })
    .mockResolvedValueOnce({ revision: 'two', wecom: { bot_id: 'bot', group: false, peer: 'u' } })
    .mockResolvedValueOnce({ revision: 'three', wecom: null });
  render(<SchedulerPanel />);
  expect(background.background).not.toHaveBeenCalled();
  fireEvent.click(await screen.findByRole('button', { name: /后台任务通知/ }));
  fireEvent.change(await screen.findByLabelText('后台任务企微目标 ID'), { target: { value: 'u' } });
  fireEvent.click(screen.getByRole('button', { name: '启用后台任务企微通知' }));
  expect(await screen.findByText('bot · 成员 u')).toBeTruthy();
  expect(background.configure).toHaveBeenCalledWith('one', undefined, 'u', false);
  fireEvent.click(screen.getByRole('button', { name: '停用后台任务企微通知' }));
  await waitFor(() =>
    expect(background.configure).toHaveBeenLastCalledWith('two', undefined, null, false)
  );
  await waitFor(() => expect(background.background).toHaveBeenCalledTimes(3));
  expect(await screen.findByLabelText('后台任务企微目标 ID')).toHaveProperty('value', '');
  expect(notifications.configure).not.toHaveBeenCalled();
});

it('新建任务可以明确稍后设置，不默选微信或企微，也不请求接收人', async () => {
  api.list.mockResolvedValue([]);
  api.create.mockResolvedValue({
    success: true,
    task: { status: 'disabled' },
    notification_error: '待设置通知',
  });
  render(<SchedulerPanel />);
  fireEvent.click(await screen.findByTitle('添加任务'));
  expect(screen.getByRole('button', { name: '稍后手动设置' }).getAttribute('aria-pressed')).toBe(
    'true'
  );
  expect(screen.queryByText(/默认渠道/)).toBeNull();
  fireEvent.change(screen.getByPlaceholderText('任务名称'), { target: { value: '晨报' } });
  fireEvent.change(screen.getByPlaceholderText(/Cron 表达式/), { target: { value: '0 7 * * *' } });
  fireEvent.change(screen.getByPlaceholderText(/执行的提示词/), { target: { value: '测试' } });
  const create = screen.getByRole('button', { name: '保存为暂停任务' });
  await waitFor(() => expect(create).toHaveProperty('disabled', false));
  fireEvent.click(create);
  await waitFor(() =>
    expect(api.create).toHaveBeenCalledExactlyOnceWith({
      name: '晨报',
      cron_expr: '0 7 * * *',
      prompt: '测试',
      timezone: 'local',
      workspace_id: 'global',
    })
  );
  expect(notifications.options).not.toHaveBeenCalled();
  expect(notifications.configure).not.toHaveBeenCalled();
  expect(background.configure).not.toHaveBeenCalled();
  expect(addToast).toHaveBeenCalledWith('warning', '待设置通知');
});
it('renders the batch binding summary without per-task configuration reads', async () => {
  api.list.mockResolvedValue([
    task,
    {
      ...task,
      id: 't2',
      definition_id: 'd2',
      name: '日报',
      binding: { state: 'unbound', description: null, problem: null },
      version: { task_id: 't2', definition_id: 'd2', control_revision: '7' },
    },
  ]);
  render(<SchedulerPanel />);
  expect(await screen.findByText('日报')).toBeTruthy();
  expect(screen.getByText('个人微信')).toBeTruthy();
  expect(screen.getByText('待设置')).toBeTruthy();
  expect(notifications.configuration).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole('button', { name: '设置推送' }));
  await waitFor(() => expect(notifications.configuration).toHaveBeenCalledWith('t2', 'd2'));
  expect(notifications.configure).not.toHaveBeenCalled();
  expect(background.configure).not.toHaveBeenCalled();
});

it('separates pending binding, expired, disabled and unknown delivery states', async () => {
  api.list.mockResolvedValue([
    {
      ...task,
      id: 'pending',
      name: '待绑定任务',
      status: 'disabled',
      binding: { state: 'unbound', description: null, problem: null },
      version: { ...task.version, task_id: 'pending' },
    },
    {
      ...task,
      id: 'expired',
      name: '过期任务',
      status: 'disabled',
      expired: true,
      next_run: null,
      next_run_local: null,
      version: { ...task.version, task_id: 'expired' },
    },
    {
      ...task,
      id: 'unknown',
      name: '发送未知任务',
      status: 'disabled',
      recent_notification_run: { run_id: 'run-unknown', workspace_id: 'global' },
      version: { ...task.version, task_id: 'unknown' },
    },
    {
      ...task,
      id: 'idle',
      name: '计划未启用任务',
      status: 'disabled',
      version: { ...task.version, task_id: 'idle' },
    },
  ]);
  notifications.result.mockImplementation(async (runId: string) => ({
    configured: true,
    run_id: runId,
    phase: 'effect_started',
    outcome: 'outcome_unknown',
  }));
  render(<SchedulerPanel />);
  expect(await screen.findByText('待绑定任务')).toBeTruthy();
  expect(screen.getByText('待绑定')).toBeTruthy();
  expect(screen.getByText('已过期')).toBeTruthy();
  expect(await screen.findByText('发送结果未知')).toBeTruthy();
  expect(screen.getAllByText('未启用')).toHaveLength(4);
  expect(notifications.result).toHaveBeenCalledWith('run-unknown', 'global');
});

it('opens a once task in once mode and saves a typed at with the exact version', async () => {
  api.list.mockResolvedValue([
    {
      ...task,
      id: 'once-task',
      name: '一次任务',
      schedule_kind: 'once',
      cron_expr: '0 30 15 12 1 * 2099',
      timezone: '+08:00',
      next_run: '2099-01-12T07:30:00Z',
      next_run_local: '2099-01-12T15:30:00+08:00',
      version: { task_id: 'once-task', definition_id: 'definition-old', control_revision: '7' },
    },
  ]);
  api.edit.mockResolvedValue({ success: true });
  render(<SchedulerPanel />);
  fireEvent.click(await screen.findByRole('button', { name: '编辑一次任务' }));
  expect((screen.getByLabelText('执行方式') as HTMLSelectElement).value).toBe('once');
  expect((screen.getByLabelText('执行日期和时间') as HTMLInputElement).value).toBe(
    '2099-01-12T15:30'
  );
  expect((screen.getByLabelText('任务时区') as HTMLInputElement).value).toBe('+08:00');
  fireEvent.change(screen.getByLabelText('执行日期和时间'), {
    target: { value: '2099-02-01T09:00' },
  });
  await waitFor(() =>
    expect(api.preview).toHaveBeenCalledWith({ at: '2099-02-01T09:00', timezone: '+08:00' })
  );
  fireEvent.change(screen.getByLabelText('任务时区'), { target: { value: '+09:00' } });
  await waitFor(() =>
    expect(api.preview).toHaveBeenCalledWith({ at: '2099-02-01T09:00', timezone: '+09:00' })
  );
  const save = screen.getByRole('button', { name: '保存修改' }) as HTMLButtonElement;
  await waitFor(() => expect(save.disabled).toBe(false));
  fireEvent.click(save);
  await waitFor(() =>
    expect(api.edit).toHaveBeenCalledWith(
      { task_id: 'once-task', definition_id: 'definition-old', control_revision: '7' },
      expect.objectContaining({
        name: '一次任务',
        prompt: '检查结果',
        timezone: '+09:00',
        at: '2099-02-01T09:00',
      })
    )
  );
  const update = api.edit.mock.calls[0][1];
  expect(update).not.toHaveProperty('metadata');
  expect(update).not.toHaveProperty('cron_expr');
});

it('edits an expired once task prompt without re-sending timezone or schedule', async () => {
  api.list.mockResolvedValue([
    {
      ...task,
      id: 'expired-once',
      name: '过期一次',
      schedule_kind: 'once',
      cron_expr: '0 0 9 1 1 * 2020',
      timezone: '+08:00',
      expired: true,
      next_run: null,
      next_run_local: null,
      version: { task_id: 'expired-once', definition_id: 'definition-old', control_revision: '7' },
    },
  ]);
  api.edit.mockResolvedValue({ success: true });
  render(<SchedulerPanel />);
  fireEvent.click(await screen.findByRole('button', { name: '编辑过期一次' }));
  fireEvent.change(screen.getByPlaceholderText('执行的提示词 / Prompt'), {
    target: { value: '新提示' },
  });
  const save = screen.getByRole('button', { name: '保存修改' }) as HTMLButtonElement;
  await waitFor(() => expect(save.disabled).toBe(false));
  fireEvent.click(save);
  await waitFor(() => expect(api.edit).toHaveBeenCalled());
  const update = api.edit.mock.calls[0][1];
  expect(update).toMatchObject({ name: '过期一次', prompt: '新提示' });
  expect(update).not.toHaveProperty('timezone');
  expect(update).not.toHaveProperty('at');
  expect(update).not.toHaveProperty('cron_expr');
});

it('saves a changed interval as every_minutes instead of a cron string', async () => {
  api.list.mockResolvedValue([
    {
      ...task,
      id: 'interval-task',
      name: '间隔任务',
      schedule_kind: 'interval',
      cron_expr: '*/5 * * * *',
      version: { task_id: 'interval-task', definition_id: 'definition-old', control_revision: '7' },
    },
  ]);
  api.edit.mockResolvedValue({ success: true });
  render(<SchedulerPanel />);
  fireEvent.click(await screen.findByRole('button', { name: '编辑间隔任务' }));
  expect((screen.getByLabelText('执行方式') as HTMLSelectElement).value).toBe('interval');
  fireEvent.change(screen.getByLabelText('间隔'), { target: { value: '*/10 * * * *' } });
  await waitFor(() =>
    expect(api.preview).toHaveBeenCalledWith({ every_minutes: 10, timezone: 'local' })
  );
  const save = screen.getByRole('button', { name: '保存修改' }) as HTMLButtonElement;
  await waitFor(() => expect(save.disabled).toBe(false));
  fireEvent.click(save);
  await waitFor(() =>
    expect(api.edit).toHaveBeenCalledWith(
      { task_id: 'interval-task', definition_id: 'definition-old', control_revision: '7' },
      expect.objectContaining({ every_minutes: 10 })
    )
  );
  expect(api.edit.mock.calls[0][1]).not.toHaveProperty('cron_expr');
});

it('refuses to write a row without an exact version and refreshes instead', async () => {
  api.list.mockResolvedValue([{ ...task, version: undefined }]);
  render(<SchedulerPanel />);
  fireEvent.click(await screen.findByRole('button', { name: '手动运行' }));
  await waitFor(() =>
    expect(addToast).toHaveBeenCalledWith('warning', '任务版本未知，请刷新后重试')
  );
  expect(api.run).not.toHaveBeenCalled();
});

// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { WeixinNotificationConfiguration, WeixinNotificationResult } from './WeixinNotification';

const api = vi.hoisted(() => ({
  configuration: vi.fn(),
  configure: vi.fn(),
  result: vi.fn(),
  wecom: vi.fn(),
  wecomSelection: vi.fn(),
  options: vi.fn(),
  select: vi.fn(),
}));
vi.mock('../../api/endpoints', () => ({
  weixinNotificationApi: api,
  wecomNotificationApi: { configure: api.wecom },
}));

const connections = {
  dingtalk: 'connected',
  weixin: 'connected',
  wecom: 'connected',
  feishu: 'connected',
};
async function edit() {
  const button = screen.getByRole('button', { name: /^(更换|设置推送)$/ });
  fireEvent.click(button);
  await settle();
}
function deferred<T>() {
  let resolve: ((value: T) => void) | undefined;
  const promise = new Promise<T>((complete) => {
    resolve = complete;
  });
  return { promise, resolve: (value: T) => resolve?.(value) };
}

async function settle() {
  await act(async () => {});
}

beforeEach(() => {
  vi.useFakeTimers();
  vi.resetAllMocks();
  api.options.mockResolvedValue({ connections, revision: 'config-1', contacts: [], wecom: [] });
  api.configuration.mockResolvedValue({ enabled: false, revision: 'config-1' });
  api.configure.mockResolvedValue({ enabled: true, revision: 'config-2' });
});
afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

it('updates the original task and definition with its configuration revision', async () => {
  api.configure.mockResolvedValue({ enabled: true, revision: 'config-2', account_id: 'account' });
  render(
    <WeixinNotificationConfiguration task={{ id: 'task-1', definition_id: 'definition-1' }} />
  );
  await settle();
  await edit();
  expect(screen.getByText('保存')).toHaveProperty('disabled', true);
  fireEvent.click(screen.getByRole('button', { name: '微信' }));
  fireEvent.click(screen.getByRole('button', { name: '保存' }));
  await settle();
  expect(api.configuration).toHaveBeenCalledWith('task-1', 'definition-1');
  expect(api.configure).toHaveBeenCalledWith('task-1', 'definition-1', 'config-1', true);
  expect(screen.getByText('微信 · 本人')).toBeTruthy();
  expect(api.configure).toHaveBeenCalledTimes(1);
  expect(screen.queryByText('保存')).toBeNull();
  expect(screen.queryByRole('textbox')).toBeNull();
});

it('automatically reconciles an unconfirmed update without a second write', async () => {
  api.configure.mockRejectedValue(new Error('configuration changed'));
  api.configuration
    .mockResolvedValueOnce({ enabled: false, revision: 'config-1' })
    .mockRejectedValueOnce(new Error('read unavailable'));
  render(
    <WeixinNotificationConfiguration task={{ id: 'task-1', definition_id: 'definition-1' }} />
  );
  await settle();
  await edit();
  expect(screen.getByText('保存')).toHaveProperty('disabled', true);
  fireEvent.click(screen.getByRole('button', { name: '微信' }));
  fireEvent.click(screen.getByRole('button', { name: '保存' }));
  await settle();
  expect(screen.getByRole('alert').textContent).toBe('暂时无法确认当前配置，正在自动重试。');
  expect(screen.queryByText('微信 · 本人')).toBeNull();
  expect((screen.getByRole('button', { name: '保存' }) as HTMLButtonElement).disabled).toBe(true);
  api.configuration.mockResolvedValue({ enabled: true, revision: 'config-2' });
  expect(screen.queryByText('重新载入通知配置')).toBeNull();
  await act(async () => vi.advanceTimersByTimeAsync(4000));
  await settle();
  expect(screen.getByText('微信 · 本人')).toBeTruthy();
  expect(api.configure).toHaveBeenCalledTimes(1);
});

it('does not apply a previous definition response after the task changes', async () => {
  const old = deferred<{ enabled: boolean; revision: string; account_id: string }>();
  api.configuration.mockReturnValueOnce(old.promise);
  const view = render(
    <WeixinNotificationConfiguration task={{ id: 'task-1', definition_id: 'definition-1' }} />
  );
  view.rerender(
    <WeixinNotificationConfiguration task={{ id: 'task-2', definition_id: 'definition-2' }} />
  );
  await settle();
  await act(async () => old.resolve({ enabled: true, revision: 'old', account_id: 'old-account' }));
  expect(screen.queryByText('微信 · 本人')).toBeNull();
  await edit();
  expect(screen.getByText('保存')).toHaveProperty('disabled', true);
  fireEvent.click(screen.getByRole('button', { name: '微信' }));
  fireEvent.click(screen.getByRole('button', { name: '保存' }));
  expect(api.configure).toHaveBeenCalledWith('task-2', 'definition-2', 'config-1', true);
  await settle();
});

it('polls only its exact run until the original producer reports a terminal outcome', async () => {
  api.result
    .mockResolvedValueOnce({ configured: true, run_id: 'run-1', phase: 'awaiting_result' })
    .mockResolvedValueOnce({ configured: true, run_id: 'run-1', phase: 'effect_started' })
    .mockResolvedValue({
      configured: true,
      run_id: 'run-1',
      phase: 'turn_settled',
      outcome: 'completed',
    });
  render(<WeixinNotificationResult runId="run-1" />);
  await settle();
  expect(screen.getByText('等待本次任务结果后发送微信通知')).toBeTruthy();
  await act(async () => vi.advanceTimersByTimeAsync(2000));
  expect(screen.getByText('微信发送已开始，结果待确认')).toBeTruthy();
  expect(screen.queryByText('微信已接受结果通知')).toBeNull();
  await act(async () => vi.advanceTimersByTimeAsync(2000));
  expect(screen.getByText('微信已接受结果通知')).toBeTruthy();
  await act(async () => vi.advanceTimersByTimeAsync(10000));
  expect(api.result.mock.calls).toEqual([['run-1'], ['run-1'], ['run-1']]);
  expect(api.configure).not.toHaveBeenCalled();
});

it('keeps an unknown send outcome terminal without claiming acceptance or retrying', async () => {
  api.result.mockResolvedValue({
    configured: true,
    run_id: 'run-unknown',
    phase: 'effect_started',
    outcome: 'outcome_unknown',
    reason: '服务回执未确认',
  });
  render(<WeixinNotificationResult runId="run-unknown" />);
  await settle();
  expect(screen.getByText('微信发送结果未知，请勿直接重发')).toBeTruthy();
  expect(screen.getByText('服务回执未确认')).toBeTruthy();
  await act(async () => vi.advanceTimersByTimeAsync(10000));
  expect(api.result).toHaveBeenCalledTimes(1);
  expect(screen.queryByText('微信已接受结果通知')).toBeNull();
});

it('ignores a late result after changing runs and stops on no frozen obligation', async () => {
  const old = deferred<{ configured: boolean; run_id: string; outcome: string }>();
  api.result.mockReturnValueOnce(old.promise).mockResolvedValue({
    configured: false,
    run_id: 'run-2',
  });
  const view = render(<WeixinNotificationResult runId="run-1" />);
  view.rerender(<WeixinNotificationResult runId="run-2" />);
  await settle();
  await act(async () => old.resolve({ configured: true, run_id: 'run-1', outcome: 'completed' }));
  expect(screen.getByText('本次运行未配置微信结果通知')).toBeTruthy();
  expect(screen.queryByText('微信已接受结果通知')).toBeNull();
  await act(async () => vi.advanceTimersByTimeAsync(10000));
  expect(api.result.mock.calls).toEqual([['run-1'], ['run-2']]);
});

it('selects a WeCom group for the original scheduler definition and displays its receipt', async () => {
  api.configuration.mockResolvedValue({ enabled: false, revision: 'rev', wecom_available: true });
  api.result.mockResolvedValue({
    configured: true,
    run_id: 'r',
    channel: 'wecom',
    outcome: 'completed',
  });
  render(
    <>
      <WeixinNotificationConfiguration task={{ id: 't', definition_id: 'd' }} />
      <WeixinNotificationResult runId="r" />
    </>
  );
  await settle();
  expect(screen.getByText('企业微信已接受结果通知')).toBeTruthy();
  api.options.mockResolvedValue({
    connections,
    revision: 'rev',
    contacts: [],
    wecom: [{ peer: 'g', group: true, last_seen: 1760000000 }],
  });
  api.select.mockResolvedValue({
    enabled: false,
    revision: 'after',
    wecom: { peer: 'g', group: true },
  });
  await edit();
  fireEvent.click(screen.getByRole('button', { name: '企业微信' }));
  await settle();
  expect(screen.queryByRole('textbox')).toBeNull();
  expect(screen.queryByText(/成员或群 ID/)).toBeNull();
  fireEvent.click(screen.getByRole('button', { name: '群聊' }));
  fireEvent.change(screen.getByLabelText('接收会话'), { target: { value: 'g' } });
  fireEvent.click(screen.getByRole('button', { name: '保存' }));
  await settle();
  expect(api.select).toHaveBeenCalledExactlyOnceWith('t', 'd', {
    channel: 'wecom',
    revision: 'rev',
    peer: 'g',
    group: true,
  });
});

it('shows only configured background receipts and never reuses a previous result', async () => {
  api.result
    .mockResolvedValueOnce({
      configured: true,
      run_id: 'first',
      channel: 'wecom',
      outcome: 'outcome_unknown',
    })
    .mockResolvedValueOnce({ configured: false, run_id: 'second' });
  const view = render(<WeixinNotificationResult runId="first" hideUnconfigured />);
  await settle();
  expect(screen.getByText('企业微信发送结果未知，请勿直接重发')).toBeTruthy();
  view.rerender(<WeixinNotificationResult runId="second" hideUnconfigured />);
  await settle();
  expect(view.container.textContent).toBe('');
});

it.each([
  ['feishu', '飞书'],
  ['qqbot', 'QQ'],
])(
  'displays and clears the original %s channel without defaulting to Weixin',
  async (source, label) => {
    api.configuration.mockResolvedValue({ enabled: false, revision: 'r1', source_im: source });
    api.configure.mockResolvedValue({ enabled: false, revision: 'r2' });
    const onChanged = vi.fn();
    render(
      <WeixinNotificationConfiguration
        task={{ id: 'task', definition_id: 'def' }}
        onChanged={onChanged}
      />
    );
    await settle();
    expect(screen.getByText(label + ' · 原会话')).toBeTruthy();
    expect(screen.queryByText('暂停任务并解除通知')).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: '更多推送操作' }));
    fireEvent.click(screen.getByRole('button', { name: '暂停任务并解除通知' }));
    expect(api.configure).not.toHaveBeenCalled();
    fireEvent.click(screen.getByText('确认暂停并解除'));
    await settle();
    expect(api.configure).toHaveBeenCalledWith('task', 'def', 'r1', false);
    expect(onChanged).toHaveBeenCalledOnce();
  }
);

it.each([
  ['dingtalk', '钉钉'],
  ['feishu', '飞书'],
] as const)('单步从微信切换到 %s 的原工作区会话', async (channel, name) => {
  api.configuration.mockResolvedValue({ enabled: true, revision: 'rev', account_id: 'wx' });
  api.options.mockResolvedValue({
    connections,
    revision: 'rev',
    contacts: [{ key: 'contact-key', channel, peer: 'group', group: true }],
    wecom: [],
  });
  api.select.mockResolvedValue({ enabled: false, revision: 'next', source_im: channel });
  render(
    <WeixinNotificationConfiguration
      task={{ id: 'task', definition_id: 'def', workspace_id: 'project' }}
    />
  );
  await settle();
  await edit();
  fireEvent.click(screen.getByRole('button', { name }));
  await settle();
  expect(api.options).toHaveBeenCalledWith('project');
  fireEvent.change(screen.getByLabelText('接收会话'), { target: { value: '0' } });
  expect(screen.getByText(/群内所有人/)).toBeTruthy();
  fireEvent.click(screen.getByText('保存'));
  await settle();
  expect(api.select).toHaveBeenCalledExactlyOnceWith('task', 'def', {
    channel,
    revision: 'rev',
    contact: 'contact-key',
    group: true,
  });
  expect(api.configure).not.toHaveBeenCalled();
  expect(screen.getByText(name + ' · 原会话')).toBeTruthy();
});
it('未验证的会话不得回退到微信，拒绝结果与已绑定状态独立', async () => {
  api.configuration.mockResolvedValue({ enabled: true, revision: 'config-1' });
  api.result.mockResolvedValue({
    channel: 'weixin',
    configured: true,
    run_id: 'r',
    outcome: 'failed',
    reason: 'Weixin rejected send: -2',
  });
  render(
    <WeixinNotificationConfiguration
      task={{
        id: 't',
        definition_id: 'd',
        recent_notification_run: { run_id: 'r', workspace_id: 'global' },
      }}
    />
  );
  await settle();
  expect(screen.getByText('微信 · 本人')).toBeTruthy();
  expect(screen.getByText(/微信拒绝了这次发送/)).toBeTruthy();
  await edit();
  fireEvent.click(screen.getByRole('button', { name: '钉钉' }));
  await settle();
  expect(screen.getByText('保存')).toHaveProperty('disabled', true);
  expect(api.select).not.toHaveBeenCalled();
  expect(api.configure).not.toHaveBeenCalled();
});

it('已绑定微信时隐藏高级操作，取消更换不会修改或暂停原任务', async () => {
  api.configuration.mockResolvedValue({ revision: 'config-1', enabled: true, account_id: 'demo' });
  render(<WeixinNotificationConfiguration task={{ id: 't', definition_id: 'd' }} />);
  await settle();
  expect(screen.getByText('微信 · 本人')).toBeTruthy();
  expect(screen.queryByText('暂停任务并解除通知')).toBeNull();
  expect(screen.queryByText('重新载入通知配置')).toBeNull();
  expect(api.options).not.toHaveBeenCalled();
  await edit();
  expect(screen.queryByText('刷新会话')).toBeNull();
  fireEvent.click(screen.getByRole('button', { name: '钉钉' }));
  expect(screen.getByText(/自动更新/)).toBeTruthy();
  fireEvent.click(screen.getByText('取消'));
  await act(async () => vi.advanceTimersByTimeAsync(12000));
  expect(api.options).toHaveBeenCalledTimes(1);
  expect(screen.getByText('微信 · 本人')).toBeTruthy();
  expect(api.select).not.toHaveBeenCalled();
  expect(api.configure).not.toHaveBeenCalled();
});

it('自动发现唯一私聊并预选，直到用户保存才替换原绑定', async () => {
  api.configuration.mockResolvedValue({ enabled: true, revision: 'config-1' });
  api.options
    .mockResolvedValueOnce({ connections, revision: 'config-1', wecom: [], contacts: [] })
    .mockResolvedValue({
      connections,
      revision: 'config-1',
      wecom: [],
      contacts: [{ channel: 'dingtalk', key: 'one', peer: 'employee', group: false }],
    });
  api.select.mockResolvedValue({
    enabled: false,
    revision: 'new',
    source_im: 'dingtalk',
    source_destination: { peer: 'employee', group: false },
  });
  render(
    <WeixinNotificationConfiguration
      task={{ id: 't', definition_id: 'd', workspace_id: 'global' }}
    />
  );
  await settle();
  await edit();
  fireEvent.click(screen.getByRole('button', { name: '钉钉' }));
  expect(screen.getByText('保存')).toHaveProperty('disabled', true);
  await act(async () => vi.advanceTimersByTimeAsync(4000));
  expect(screen.getByText('单聊 · employee')).toBeTruthy();
  expect(screen.getByText('保存')).toHaveProperty('disabled', false);
  expect(api.select).not.toHaveBeenCalled();
  fireEvent.click(screen.getByText('保存'));
  await settle();
  expect(api.select).toHaveBeenCalledExactlyOnceWith('t', 'd', {
    channel: 'dingtalk',
    contact: 'one',
    revision: 'config-1',
    group: false,
  });
  expect(api.configure).not.toHaveBeenCalled();
  expect(screen.getByText('钉钉 · 单聊 employee')).toBeTruthy();
  expect(screen.queryByText('保存')).toBeNull();
});

it('切换失败自动回读，保留原绑定且不自动重放请求', async () => {
  api.configuration.mockResolvedValue({ enabled: true, revision: 'config-1' });
  api.options.mockResolvedValue({
    connections,
    revision: 'config-1',
    wecom: [{ peer: 'a', group: false }],
    contacts: [],
  });
  api.select.mockRejectedValue(new Error('接收人未授权'));
  render(<WeixinNotificationConfiguration task={{ id: 't', definition_id: 'd' }} />);
  await settle();
  await edit();
  fireEvent.click(screen.getByRole('button', { name: '企业微信' }));
  fireEvent.click(screen.getByText('保存'));
  await settle();
  expect(screen.getByRole('alert').textContent).toContain('接收人未授权');
  expect(api.configuration).toHaveBeenCalledTimes(2);
  expect(screen.getByText('微信 · 本人')).toBeTruthy();
  await act(async () => vi.advanceTimersByTimeAsync(8000));
  expect(api.select).toHaveBeenCalledTimes(1);
  expect(api.configure).not.toHaveBeenCalled();
});

it('唯一群聊不能预选，接收人消失时不悄悄改为另一个人', async () => {
  api.options.mockResolvedValue({
    connections,
    revision: 'config-1',
    contacts: [],
    wecom: [{ peer: 'group', group: true }],
  });
  render(<WeixinNotificationConfiguration task={{ id: 't', definition_id: 'd' }} />);
  await settle();
  await edit();
  fireEvent.click(screen.getByRole('button', { name: '企业微信' }));
  expect(screen.getByText('保存')).toHaveProperty('disabled', true);
  fireEvent.click(screen.getByRole('button', { name: '群聊' }));
  expect(screen.getByText('保存')).toHaveProperty('disabled', true);
  fireEvent.change(screen.getByLabelText('接收会话'), { target: { value: 'group' } });
  expect(screen.getByText('保存')).toHaveProperty('disabled', false);
  api.options.mockResolvedValue({
    connections,
    revision: 'config-1',
    contacts: [],
    wecom: [{ peer: 'another', group: false }],
  });
  await act(async () => vi.advanceTimersByTimeAsync(4000));
  expect(screen.getByText('保存')).toHaveProperty('disabled', true);
  expect(api.select).not.toHaveBeenCalled();
});

it('已有的机器人单聊与群聊分开，唯一单聊可直接保存并且不暴露 ID', async () => {
  api.options.mockResolvedValue({
    connections,
    revision: 'config-1',
    contacts: [],
    wecom: [
      { peer: 'hidden-employee', group: false, last_seen: 1760000000 },
      { peer: 'another-room', group: true },
    ],
  });
  api.configuration.mockResolvedValue({ revision: 'config-1', enabled: true });
  api.select.mockResolvedValue({
    revision: 'next',
    enabled: false,
    wecom: { peer: 'hidden-employee', group: false },
  });
  render(<WeixinNotificationConfiguration task={{ id: 't', definition_id: 'd' }} />);
  await settle();
  await edit();
  fireEvent.click(screen.getByRole('button', { name: '企业微信' }));
  expect(screen.getByRole('button', { name: '机器人单聊' }).getAttribute('aria-pressed')).toBe(
    'true'
  );
  expect(screen.getByText('保存')).toHaveProperty('disabled', false);
  expect(screen.queryByText(/hidden-employee|another-room/)).toBeNull();
  fireEvent.click(screen.getByText('保存'));
  await settle();
  expect(api.select).toHaveBeenCalledExactlyOnceWith('t', 'd', {
    channel: 'wecom',
    revision: 'config-1',
    group: false,
    peer: 'hidden-employee',
  });
  expect(api.configure).not.toHaveBeenCalled();
  expect(screen.getByText('企业微信 · 机器人单聊')).toBeTruthy();
  expect(api.wecomSelection).not.toHaveBeenCalled();
});
it.each([false, true])('通过企微口令选择接收位置，确认前不改任务 group=%s', async (group) => {
  api.wecomSelection.mockImplementation(async (_w, _r, _group, action) =>
    action === 'begin'
      ? { phase: 'waiting', id: 'local', phrase: '绑定通知 000123' }
      : action === 'status'
        ? { phase: 'confirmed', peer: 'verified', group }
        : { phase: 'cancelled' }
  );
  api.select.mockResolvedValue({
    revision: 'next',
    enabled: false,
    wecom: { peer: 'verified', group },
  });
  render(<WeixinNotificationConfiguration task={{ id: 't', definition_id: 'd' }} />);
  await settle();
  await edit();
  fireEvent.click(screen.getByRole('button', { name: '企业微信' }));
  if (group) fireEvent.click(screen.getByRole('button', { name: '群聊' }));
  fireEvent.click(
    screen.getByRole('button', { name: group ? '在企微群里指定接收会话' : '在企业微信中确认单聊' })
  );
  await act(async () => vi.advanceTimersByTimeAsync(5));
  expect(screen.getByText('绑定通知 000123')).toBeTruthy();
  expect(screen.getByText('保存')).toHaveProperty('disabled', true);
  await act(async () => vi.advanceTimersByTimeAsync(1800));
  expect(screen.getByText(/已确认发送口令/)).toBeTruthy();
  expect(api.select).not.toHaveBeenCalled();
  expect(api.wecomSelection).toHaveBeenCalledWith('global', 'config-1', group, 'cancel', 'local');
  fireEvent.click(screen.getByText('保存'));
  await settle();
  expect(api.select).toHaveBeenCalledExactlyOnceWith('t', 'd', {
    channel: 'wecom',
    revision: 'config-1',
    group,
    peer: 'verified',
  });
});
it('关闭已打开的企微口令后，迟到的确认不能更换接收人', async () => {
  const waiting = deferred<{ phase: string; peer: string; group: boolean }>();
  api.wecomSelection.mockImplementation(async (_w, _r, _g, op) =>
    op === 'begin'
      ? { id: 'local', phrase: '绑定通知 000123', phase: 'waiting' }
      : op === 'status'
        ? waiting.promise
        : { phase: 'cancelled' }
  );
  render(<WeixinNotificationConfiguration task={{ id: 't', definition_id: 'd' }} />);
  await settle();
  await edit();
  fireEvent.click(screen.getByRole('button', { name: '企业微信' }));
  fireEvent.click(screen.getByText('在企业微信中确认单聊'));
  await act(async () => vi.advanceTimersByTimeAsync(1600));
  fireEvent.click(screen.getByText('取消'));
  await act(async () => waiting.resolve({ phase: 'confirmed', group: false, peer: 'late' }));
  expect(api.wecomSelection).toHaveBeenCalledWith('global', 'config-1', false, 'cancel', 'local');
  expect(api.select).not.toHaveBeenCalled();
  expect(screen.queryByText(/已确认发送口令/)).toBeNull();
});

it('uses the list binding summary without reading configuration until the picker opens', async () => {
  render(
    <WeixinNotificationConfiguration
      task={{
        id: 'task-1',
        definition_id: 'definition-1',
        binding: { state: 'bound', description: '个人微信', problem: null },
      }}
    />
  );
  await settle();
  expect(screen.getByText('个人微信')).toBeTruthy();
  expect(api.configuration).not.toHaveBeenCalled();
  await edit();
  expect(api.configuration).toHaveBeenCalledWith('task-1', 'definition-1');
  expect(screen.getByText('保存')).toBeTruthy();
});

it.each([
  ['unbound', { state: 'unbound', description: null, problem: null }, '待设置'],
  [
    'legacy_reselect',
    { state: 'legacy_reselect', description: null, problem: '请重新选择通知目标' },
    '请重新选择通知目标',
  ],
  [
    'invalid',
    { state: 'invalid', description: null, problem: '原微信授权已失效' },
    '原微信授权已失效',
  ],
])('renders %s binding separately without reading configuration', async (_state, binding, text) => {
  render(
    <WeixinNotificationConfiguration
      task={{ id: 'task-1', definition_id: 'definition-1', binding }}
    />
  );
  await settle();
  expect(screen.getByText(text)).toBeTruthy();
  expect(api.configuration).not.toHaveBeenCalled();
});

it('passes the exact task version on bind and lifts an unknown delivery outcome', async () => {
  const version = {
    task_id: 'task-1',
    definition_id: 'definition-1',
    control_revision: '9007199254740993',
  };
  const onObservation = vi.fn();
  api.result.mockResolvedValue({
    configured: true,
    run_id: 'run-1',
    phase: 'effect_started',
    outcome: 'outcome_unknown',
  });
  api.configure.mockResolvedValue({ enabled: true, revision: 'config-2' });
  render(
    <WeixinNotificationConfiguration
      task={{
        id: 'task-1',
        definition_id: 'definition-1',
        version,
        binding: { state: 'unbound', description: null, problem: null },
        recent_notification_run: { run_id: 'run-1', workspace_id: 'global' },
      }}
      onObservation={onObservation}
    />
  );
  await settle();
  expect(screen.getByText('微信发送结果未知，请勿直接重发')).toBeTruthy();
  expect(onObservation).toHaveBeenCalledWith({
    runId: 'run-1',
    outcome: 'outcome_unknown',
    phase: 'effect_started',
    configured: true,
  });
  await edit();
  fireEvent.click(screen.getByRole('button', { name: '微信' }));
  fireEvent.click(screen.getByRole('button', { name: '保存' }));
  await settle();
  expect(api.configure).toHaveBeenCalledWith('task-1', 'definition-1', 'config-1', true, version);
});

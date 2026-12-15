// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { ChannelsPanel } from './ChannelsPanel';
const api = vi.hoisted(() => ({
  configuration: vi.fn(),
  save: vi.fn(),
  status: vi.fn(),
  control: vi.fn(),
}));
const notifications = vi.hoisted(() => ({ background: vi.fn(), configure: vi.fn() }));
const wecomQr = vi.hoisted(() => ({ begin: vi.fn(), status: vi.fn(), cancel: vi.fn() }));
const qrApi = vi.hoisted(() => ({
  begin: vi.fn(),
  status: vi.fn(),
  verify: vi.fn(),
  cancel: vi.fn(),
  forget: vi.fn(),
}));
vi.mock('../../api/endpoints', () => ({
  channelApi: api,
  weixinQrApi: qrApi,
  wecomQrApi: wecomQr,
  wecomNotificationApi: notifications,
}));
const configuration = {
  revision: 'desired-new',
  weixin: { enabled: false, has_credential: false },
  qq: { enabled: true, app_id: 'app', has_secret: true },
  feishu: {
    enabled: false,
    app_id: '',
    has_secret: false,
    mode: 'long_poll',
    webhook_bind: '127.0.0.1:9000',
    webhook_path: '/webhook/feishu',
    has_verification_token: false,
  },
  session: { timeout_minutes: 30 },
};
const instance = {
  id: 'qqbot',
  registered: true,
  configuration_revision: 'desired-new',
  applied_configuration_revision: 'applied-old',
  mutation_epoch: '9',
  completed_cleanup_failures: [],
  handler_attached: true,
  active_invocations: 1,
  shutdown_settled: false,
  pump_shutdown_settled: false,
  transport: { phase: 'unknown', evidence: null, error: null, observed_at: null },
};
beforeEach(() => {
  vi.clearAllMocks();
  wecomQr.status
    .mockReset()
    .mockResolvedValue({ phase: 'idle', configuration_revision: 'desired-new' });
  wecomQr.begin.mockReset();
  wecomQr.cancel.mockReset();
  notifications.background.mockResolvedValue({ revision: 'desired-new', wecom: null });
  api.configuration.mockResolvedValue(configuration);
  api.status.mockResolvedValue({ configuration_revision: 'desired-new', channels: [instance] });
  qrApi.status.mockResolvedValue({
    phase: 'idle',
    has_credential: false,
    configuration_revision: 'desired-new',
  });
});
afterEach(cleanup);
it('preserves omitted secrets and keeps saving separate from original connection control', async () => {
  api.save.mockResolvedValue({ ...configuration, revision: 'saved' });
  render(<ChannelsPanel />);
  const app = await screen.findByLabelText('QQ Bot App ID');
  fireEvent.change(app, { target: { value: 'new-app' } });
  fireEvent.click(screen.getByRole('button', { name: '保存QQ Bot配置' }));
  await waitFor(() =>
    expect(api.save).toHaveBeenCalledWith(
      expect.objectContaining({
        channel: 'qqbot',
        expected_revision: 'desired-new',
        app_id: 'new-app',
        secret: { action: 'preserve' },
      })
    )
  );
  expect(api.control).not.toHaveBeenCalled();
  expect(await screen.findByText('QQ Bot配置已保存')).toBeTruthy();
  expect(screen.queryByText('在线')).toBeNull();
});
it('disconnects the delivered old instance even when desired revision is newer', async () => {
  api.control.mockResolvedValue({ configuration_revision: 'desired-new', channels: [instance] });
  render(<ChannelsPanel />);
  fireEvent.click(await screen.findByRole('button', { name: '断开QQ Bot' }));
  await waitFor(() =>
    expect(api.control).toHaveBeenCalledWith('qqbot', 'desired-new', instance, 'stop')
  );
  expect(screen.getAllByText(/未知/).length).toBeGreaterThan(0);
  expect(screen.queryByText('已断开')).toBeNull();
});
it('shows completed cleanup errors separately from current connection evidence', async () => {
  api.status.mockResolvedValue({
    configuration_revision: 'desired-new',
    channels: [
      {
        ...instance,
        completed_cleanup_failures: ['old pump failed'],
        shutdown_settled: true,
        handler_attached: false,
        active_invocations: 0,
      },
    ],
  });
  render(<ChannelsPanel />);
  expect(await screen.findByText('上次清理已结算，保留失败记录：old pump failed')).toBeTruthy();
  expect(screen.getByText(/原连接资源已结算/)).toBeTruthy();
  expect(screen.queryByText('在线')).toBeNull();
});
it('preserves Feishu secret handling while Weixin uses its dedicated QR card', async () => {
  api.save.mockResolvedValue({ ...configuration, revision: 'saved' });
  render(<ChannelsPanel />);
  fireEvent.change(await screen.findByLabelText('飞书 App ID'), {
    target: { value: 'feishu-app' },
  });
  fireEvent.click(screen.getByRole('button', { name: '保存飞书配置' }));
  await waitFor(() =>
    expect(api.save).toHaveBeenCalledWith(
      expect.objectContaining({
        channel: 'feishu',
        expected_revision: 'desired-new',
        app_id: 'feishu-app',
        secret: { action: 'preserve' },
        verification_token: { action: 'preserve' },
      })
    )
  );
  expect(screen.getByRole('button', { name: '获取微信二维码' })).toBeTruthy();
  expect(screen.queryByLabelText('个人微信密钥')).toBeNull();
  expect(api.control).not.toHaveBeenCalled();
});

it.each([
  ['qqbot', 'QQ Bot'],
  ['feishu', '飞书'],
] as const)('%s在原IM页保留启用、AppID及设置/明确清除密钥', async (channel, name) => {
  api.save
    .mockResolvedValueOnce({ ...configuration, revision: 'saved' })
    .mockResolvedValueOnce({ ...configuration, revision: 'cleared' });
  render(<ChannelsPanel />);
  const app = await screen.findByLabelText(`${name} App ID`);
  fireEvent.change(app, { target: { value: `${channel}-new-app` } });
  const enabled = screen.getByLabelText(`启用${name}配置`) as HTMLInputElement;
  if (!enabled.checked) fireEvent.click(enabled);
  const secret = screen.getByLabelText(`${name}密钥`) as HTMLInputElement;
  expect(secret.type).toBe('password');
  fireEvent.change(secret, { target: { value: 'synthetic-test-secret' } });
  fireEvent.click(screen.getByRole('button', { name: `保存${name}配置` }));
  await waitFor(() =>
    expect(api.save).toHaveBeenNthCalledWith(
      1,
      expect.objectContaining({
        channel,
        expected_revision: 'desired-new',
        enabled: true,
        app_id: `${channel}-new-app`,
        secret: { action: 'set', value: 'synthetic-test-secret' },
      })
    )
  );
  await waitFor(() => expect(secret.value).toBe(''));
  fireEvent.click(screen.getByLabelText(`明确清除${name}密钥`));
  fireEvent.click(screen.getByRole('button', { name: `保存${name}配置` }));
  await waitFor(() =>
    expect(api.save).toHaveBeenNthCalledWith(
      2,
      expect.objectContaining({
        channel,
        expected_revision: 'saved',
        secret: { action: 'clear' },
      })
    )
  );
  expect(api.control).not.toHaveBeenCalled();
});

it('飞书模式、webhook及验证token继续使用原渠道保存合同', async () => {
  api.save.mockResolvedValue({ ...configuration, revision: 'saved' });
  render(<ChannelsPanel />);
  fireEvent.change(await screen.findByLabelText('飞书连接模式'), {
    target: { value: 'webhook' },
  });
  fireEvent.change(screen.getByLabelText('飞书监听地址'), {
    target: { value: '127.0.0.1:9012' },
  });
  fireEvent.change(screen.getByLabelText('飞书webhook路径'), { target: { value: '/events' } });
  const token = screen.getByLabelText('飞书Verification token') as HTMLInputElement;
  expect(token.type).toBe('password');
  fireEvent.change(token, { target: { value: 'synthetic-verification-token' } });
  fireEvent.click(screen.getByRole('button', { name: '保存飞书配置' }));
  await waitFor(() =>
    expect(api.save).toHaveBeenCalledWith(
      expect.objectContaining({
        channel: 'feishu',
        mode: 'webhook',
        webhook_bind: '127.0.0.1:9012',
        webhook_path: '/events',
        secret: { action: 'preserve' },
        verification_token: { action: 'set', value: 'synthetic-verification-token' },
      })
    )
  );
  expect(await screen.findByText('飞书配置已保存')).toBeTruthy();
  expect(api.control).not.toHaveBeenCalled();
});

it.each([
  ['qqbot', 'QQ Bot'],
  ['feishu', '飞书'],
] as const)('%s缺值校验或保存失败不清草稿、不冒保存成功', async (channel, name) => {
  api.save.mockRejectedValueOnce(new Error('已启用渠道缺少App ID或密钥'));
  render(<ChannelsPanel />);
  const app = await screen.findByLabelText(`${name} App ID`);
  fireEvent.change(app, { target: { value: '' } });
  const enabled = screen.getByLabelText(`启用${name}配置`) as HTMLInputElement;
  if (!enabled.checked) fireEvent.click(enabled);
  const secret = screen.getByLabelText(`${name}密钥`) as HTMLInputElement;
  fireEvent.change(secret, { target: { value: 'synthetic-draft-secret' } });
  fireEvent.click(screen.getByRole('button', { name: `保存${name}配置` }));
  expect(await screen.findByRole('alert')).toHaveProperty(
    'textContent',
    '已启用渠道缺少App ID或密钥'
  );
  expect(api.save).toHaveBeenCalledWith(
    expect.objectContaining({ channel, app_id: '', enabled: true })
  );
  expect(screen.queryByText(`${name}配置已保存`)).toBeNull();
  expect(secret.value).toBe('synthetic-draft-secret');
  expect((app as HTMLInputElement).value).toBe('');
  expect(
    (screen.getByRole('button', { name: `保存${name}配置` }) as HTMLButtonElement).disabled
  ).toBe(false);
  expect(api.control).not.toHaveBeenCalled();
});
it('does not reconnect saved Weixin authorization or infer Ready when opening the page', async () => {
  api.configuration.mockResolvedValue({
    ...configuration,
    weixin: { enabled: true, has_credential: true, account_id: 'personal-account' },
  });
  api.status.mockResolvedValue({
    configuration_revision: 'desired-new',
    channels: [
      { ...instance, id: 'weixin', transport: { ...instance.transport, phase: 'stopped' } },
    ],
  });
  qrApi.status.mockResolvedValue({
    phase: 'authorized',
    has_credential: true,
    account_id: 'personal-account',
    configuration_revision: 'desired-new',
  });
  render(<ChannelsPanel />);
  expect(await screen.findByText('授权已保存')).toBeTruthy();
  expect(screen.queryByText('授权已保存，正在连接')).toBeNull();
  expect(screen.getByText('微信连接：传输已停止')).toBeTruthy();
  expect(screen.queryByText(/微信.*已确认/)).toBeNull();
  expect(api.control).not.toHaveBeenCalled();
});

it('仅在原微信鉴权轮询已就绪时显示确认，保留其它渠道的证据门槛', async () => {
  api.status.mockResolvedValue({
    configuration_revision: 'desired-new',
    channels: [
      {
        ...instance,
        id: 'weixin',
        transport: { ...instance.transport, phase: 'ready', evidence: 'weixin_authenticated_poll' },
      },
      {
        ...instance,
        transport: { ...instance.transport, phase: 'ready', evidence: 'qq_session_ready' },
      },
      {
        ...instance,
        id: 'feishu',
        transport: {
          ...instance.transport,
          phase: 'ready',
          evidence: 'feishu_websocket_handshake',
        },
      },
    ],
  });
  render(<ChannelsPanel />);
  expect(await screen.findByText('微信连接：微信鉴权轮询已确认')).toBeTruthy();
  expect(screen.getByText('QQ 会话就绪已确认')).toBeTruthy();
  expect(screen.getByText('飞书 WebSocket 握手已确认')).toBeTruthy();
  expect(api.control).not.toHaveBeenCalled();
});

it.each([
  ['connecting', 'weixin_authenticated_poll', '正在连接'],
  ['ready', null, '未知（尚无就绪证据）'],
])('微信阶段 %s 不因凭据或不完整证据而冒称Ready', async (phase, evidence, label) => {
  api.configuration.mockResolvedValue({
    ...configuration,
    weixin: { enabled: true, has_credential: true },
  });
  api.status.mockResolvedValue({
    configuration_revision: 'desired-new',
    channels: [
      { ...instance, id: 'weixin', transport: { ...instance.transport, phase, evidence } },
    ],
  });
  render(<ChannelsPanel />);
  expect(await screen.findByText(`微信连接：${label}`)).toBeTruthy();
  expect(screen.queryByText('微信连接：微信鉴权轮询已确认')).toBeNull();
  expect(api.control).not.toHaveBeenCalled();
});

it('微信连接区呈现原传输错误、已结算清理失败和观察时间', async () => {
  const observedAt = '2026-10-26T10:00:00Z';
  api.status.mockResolvedValue({
    configuration_revision: 'desired-new',
    channels: [
      {
        ...instance,
        id: 'weixin',
        completed_cleanup_failures: ['原微信 reader 关闭失败'],
        transport: {
          phase: 'failed',
          evidence: null,
          error: '微信鉴权轮询失败，请重新连接',
          observed_at: observedAt,
        },
      },
    ],
  });
  render(<ChannelsPanel />);
  const connection = within(await screen.findByRole('region', { name: '微信连接状态' }));
  expect(await connection.findByText('微信连接：连接失败')).toBeTruthy();
  expect(connection.getByText('微信鉴权轮询失败，请重新连接')).toBeTruthy();
  expect(connection.getByText('上次清理已结算，保留失败记录：原微信 reader 关闭失败')).toBeTruthy();
  expect(connection.getByText(`观察于 ${new Date(observedAt).toLocaleString()}`)).toBeTruthy();
});

it('Ready仍显示消息准入错误，并只通过原状态轮询清除', async () => {
  const admissionError = '消息尚未接纳；请重试原消息';
  const ready = {
    ...instance,
    id: 'weixin',
    transport: {
      ...instance.transport,
      phase: 'ready',
      evidence: 'weixin_authenticated_poll',
      error: admissionError,
    },
  };
  api.status
    .mockResolvedValueOnce({ configuration_revision: 'desired-new', channels: [ready] })
    .mockResolvedValueOnce({
      configuration_revision: 'desired-new',
      channels: [{ ...ready, transport: { ...ready.transport, error: null } }],
    });

  vi.useFakeTimers();
  let unmount: (() => void) | undefined;
  try {
    await act(async () => {
      ({ unmount } = render(<ChannelsPanel />));
    });
    const connection = within(screen.getByRole('region', { name: '微信连接状态' }));
    expect(connection.getByText('微信连接：微信鉴权轮询已确认')).toBeTruthy();
    expect(connection.getByRole('alert').textContent).toBe(admissionError);
    expect(api.status).toHaveBeenCalledTimes(1);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(2000);
    });

    expect(api.status).toHaveBeenCalledTimes(2);
    expect(connection.getByText('微信连接：微信鉴权轮询已确认')).toBeTruthy();
    expect(connection.queryByText(admissionError)).toBeNull();
    expect(connection.queryByRole('alert')).toBeNull();
    expect(api.control).not.toHaveBeenCalled();
    expect(api.save).not.toHaveBeenCalled();
    expect(qrApi.begin).not.toHaveBeenCalled();
    expect(qrApi.verify).not.toHaveBeenCalled();
    expect(qrApi.cancel).not.toHaveBeenCalled();
    expect(qrApi.forget).not.toHaveBeenCalled();
  } finally {
    unmount?.();
    vi.useRealTimers();
  }
});

it('saves WeCom access separately from connection control and only sends entered credentials', async () => {
  const wecom = {
    enabled: true,
    app_id: 'bot',
    has_secret: true,
    access: 'allowlist',
    direct: false,
    users: [],
    groups: [],
  };
  api.configuration.mockResolvedValue({ ...configuration, wecom });
  api.save.mockResolvedValue({ ...configuration, wecom, revision: 'saved' });
  api.status.mockResolvedValue({
    channels: [
      {
        ...instance,
        id: 'wecom',
        handler_attached: false,
        discovered: [['member', 'group']],
        transport: { phase: 'ready', evidence: 'wecom_subscribed' },
      },
    ],
  });
  render(<ChannelsPanel />);
  expect(await screen.findByLabelText('企业微信 Bot ID')).toBeTruthy();
  expect(await screen.findByText('未连接')).toBeTruthy();
  expect(screen.getByText(/成员 member/)).toBeTruthy();
  fireEvent.click(screen.getByLabelText('允许授权成员单聊'));
  fireEvent.change(screen.getByLabelText('允许的成员 ID'), { target: { value: 'member,member' } });
  fireEvent.change(screen.getByLabelText('允许的群 ID'), { target: { value: 'group' } });
  fireEvent.click(screen.getByRole('button', { name: '保存企业微信配置' }));
  await waitFor(() =>
    expect(api.save).toHaveBeenCalledWith({
      channel: 'wecom',
      expected_revision: 'desired-new',
      enabled: true,
      app_id: 'bot',
      secret: { action: 'preserve' },
      access: 'allowlist',
      users: ['member'],
      groups: ['group'],
      direct: true,
    })
  );
  expect(api.control).not.toHaveBeenCalled();
});

it('saves a background target independently of a cron definition and reloads the actual binding', async () => {
  api.configuration.mockResolvedValue({
    ...configuration,
    wecom: {
      enabled: true,
      app_id: 'bot',
      has_secret: true,
      direct: true,
      users: ['u'],
      groups: [],
    },
  });
  notifications.background
    .mockResolvedValueOnce({ revision: 'one', wecom: null })
    .mockResolvedValueOnce({ revision: 'two', wecom: { bot_id: 'bot', group: false, peer: 'u' } });
  render(<ChannelsPanel />);
  fireEvent.click(await screen.findByText('后台任务通知'));
  fireEvent.change(await screen.findByLabelText('后台任务企微目标 ID'), { target: { value: 'u' } });
  fireEvent.click(screen.getByRole('button', { name: '启用后台任务企微通知' }));
  expect(await screen.findByText('bot · 成员 u')).toBeTruthy();
  expect(notifications.configure).toHaveBeenCalledWith('one', undefined, 'u', false);
  fireEvent.click(screen.getByRole('button', { name: '停用后台任务企微通知' }));
  await waitFor(() =>
    expect(notifications.configure).toHaveBeenLastCalledWith('two', undefined, null, false)
  );
});

const pairingConfig = {
  ...configuration,
  wecom: {
    enabled: false,
    app_id: '',
    has_secret: false,
    access: 'all',
    direct: false,
    users: [],
    groups: [],
  },
};
const waiting = {
  phase: 'waiting_scan',
  challenge_id: 'one',
  configuration_revision: 'desired-new',
  qr_svg: '<svg/>',
};
it('pairs a bot, reloads its saved identity and waits for transport evidence without sending the secret', async () => {
  api.configuration.mockResolvedValueOnce(pairingConfig).mockResolvedValue({
    ...pairingConfig,
    revision: 'committed',
    wecom: { ...pairingConfig.wecom, enabled: true, app_id: 'saved-bot', has_secret: true },
  });
  api.status.mockResolvedValue({
    channels: [{ ...instance, id: 'wecom', handler_attached: false, registered: false }],
  });
  wecomQr.begin.mockResolvedValue({ ...waiting, phase: 'generating', qr_svg: undefined });
  wecomQr.status.mockImplementation(async (id) =>
    id
      ? { phase: 'authorized', challenge_id: 'one', configuration_revision: 'committed' }
      : { phase: 'idle', configuration_revision: 'desired-new' }
  );
  render(<ChannelsPanel />);
  fireEvent.click(await screen.findByRole('button', { name: '扫码连接企业微信' }));
  await waitFor(() => expect(wecomQr.begin).toHaveBeenCalledWith('desired-new'));
  await waitFor(() =>
    expect((screen.getByLabelText('企业微信 Bot ID') as HTMLInputElement).value).toBe('saved-bot')
  );
  expect((screen.getByLabelText('企业微信密钥') as HTMLInputElement).value).toBe('');
  expect(screen.queryByText('企业微信长连接已认证')).toBeNull();
  expect(screen.queryByAltText('企业微信连接二维码')).toBeNull();
  expect(api.save).not.toHaveBeenCalled();
  expect(api.control).not.toHaveBeenCalled();
  expect(qrApi.begin).not.toHaveBeenCalled();
});
it('restores an active scan, invalidates the old poll on refresh and cancels only the current QR', async () => {
  api.configuration.mockResolvedValue(pairingConfig);
  let late: (value: unknown) => void = () => undefined;
  const held = new Promise((resolve) => {
    late = resolve;
  });
  const newer = { ...waiting, challenge_id: 'two', qr_svg: '<svg id="new"/>' };
  wecomQr.status.mockImplementation(async (id) =>
    id === 'one' ? held : id === 'two' ? newer : waiting
  );
  wecomQr.begin.mockResolvedValue(newer);
  wecomQr.cancel.mockResolvedValue({ ...newer, phase: 'cancelled', qr_svg: undefined });
  render(<ChannelsPanel />);
  await screen.findByAltText('企业微信连接二维码');
  await waitFor(() => expect(wecomQr.status).toHaveBeenCalledWith('one'));
  expect(screen.getByLabelText('企业微信 Bot ID').matches(':disabled')).toBe(true);
  fireEvent.click(screen.getByRole('button', { name: '重新获取二维码' }));
  await waitFor(() => expect(wecomQr.status).toHaveBeenCalledWith('two'));
  await act(async () => late({ ...waiting, phase: 'authorized', configuration_revision: 'stale' }));
  expect(screen.getByAltText('企业微信连接二维码').getAttribute('src')).toContain('new');
  fireEvent.click(screen.getByRole('button', { name: '取消企业微信扫码' }));
  await screen.findByText('已取消扫码。');
  expect(wecomQr.cancel).toHaveBeenCalledExactlyOnceWith('two');
  expect(api.configuration).toHaveBeenCalledTimes(1);
  expect(screen.queryByAltText('企业微信连接二维码')).toBeNull();
});
it('removes expired QR and keeps manual entry available on a scan failure', async () => {
  api.configuration.mockResolvedValue(pairingConfig);
  wecomQr.status.mockResolvedValue({ ...waiting, phase: 'expired' });
  wecomQr.begin.mockRejectedValue(new Error('must-not-render-sensitive-material'));
  render(<ChannelsPanel />);
  fireEvent.click(await screen.findByRole('button', { name: '重新获取二维码' }));
  await screen.findByText(/无法开始扫码/);
  expect(screen.queryByText(/must-not-render/)).toBeNull();
  expect(screen.queryByAltText('企业微信连接二维码')).toBeNull();
  expect(screen.getByLabelText('企业微信 Bot ID').matches(':disabled')).toBe(false);
});

it('recovers the live QR after an uncertain cancellation and clears it at expiry', async () => {
  api.configuration.mockResolvedValue(pairingConfig);
  wecomQr.status.mockResolvedValue(waiting);
  wecomQr.cancel.mockRejectedValue(new Error('private IPC details'));
  render(<ChannelsPanel />);
  await screen.findByAltText('企业微信连接二维码');
  await waitFor(() => expect(wecomQr.status).toHaveBeenCalledWith('one'));
  wecomQr.status.mockResolvedValue({ ...waiting, phase: 'waiting_confirmation' });
  fireEvent.click(screen.getByRole('button', { name: '取消企业微信扫码' }));
  await screen.findByText('已扫码，请在企业微信中确认。');
  expect(screen.getByLabelText('企业微信 Bot ID').matches(':disabled')).toBe(true);
  expect(screen.queryByText(/private IPC details/)).toBeNull();
  wecomQr.status.mockResolvedValue({ ...waiting, phase: 'expired' });
  await screen.findByText('二维码已过期，请重新获取。', {}, { timeout: 3500 });
  expect(screen.queryByAltText('企业微信连接二维码')).toBeNull();
  expect(screen.getByLabelText('企业微信 Bot ID').matches(':disabled')).toBe(false);
  expect(wecomQr.begin).not.toHaveBeenCalled();
  expect(api.save).not.toHaveBeenCalled();
});

it('protects a manual draft and blocks re-pairing while the robot is attached', async () => {
  api.configuration.mockResolvedValue(pairingConfig);
  const panel = render(<ChannelsPanel />);
  const entry = await screen.findByLabelText('企业微信 Bot ID');
  fireEvent.change(entry, { target: { value: 'unsaved-bot' } });
  const scan = screen.getByRole('button', { name: '扫码连接企业微信' });
  expect(scan.matches(':disabled')).toBe(true);
  fireEvent.click(scan);
  expect((entry as HTMLInputElement).value).toBe('unsaved-bot');
  panel.unmount();
  api.status.mockResolvedValue({
    channels: [
      { ...instance, id: 'wecom', transport: { phase: 'ready', evidence: 'wecom_subscribed' } },
    ],
  });
  render(<ChannelsPanel />);
  await screen.findByText('企业微信长连接已认证');
  expect(screen.queryByRole('button', { name: '扫码连接企业微信' })).toBeNull();
  expect(wecomQr.begin).not.toHaveBeenCalled();
});

const onlineBot = {
  ...pairingConfig,
  wecom: { ...pairingConfig.wecom, enabled: true, app_id: 'bot', has_secret: true },
};
const liveWecom = {
  ...instance,
  id: 'wecom',
  applied_configuration_revision: 'desired-new',
  active_invocations: 0,
  transport: { phase: 'ready', evidence: 'wecom_subscribed' },
  discovered: [
    ['me', null],
    ['colleague', 'team'],
  ],
};
const stoppedWecom = {
  ...liveWecom,
  mutation_epoch: '10',
  handler_attached: false,
  shutdown_settled: true,
  transport: { phase: 'stopped', evidence: null },
};

it('shows the default scope next to a verified connection without exposing credential or notification fields', async () => {
  api.configuration.mockResolvedValue(onlineBot);
  api.status.mockResolvedValue({ channels: [liveWecom] });
  render(<ChannelsPanel />);
  const card = within(await screen.findByRole('region', { name: '企业微信' }));
  expect(card.getByRole('radio', { name: '所有成员', checked: true })).toBeTruthy();
  expect(card.getByText('企业微信长连接已认证')).toBeTruthy();
  expect(card.getByText(/单聊机器人或在群里 @/)).toBeTruthy();
  expect(card.queryByLabelText('允许的成员 ID')).toBeNull();
  expect(card.queryByRole('textbox', { name: '企业微信 Bot ID' })).toBeNull();
  expect(card.queryByRole('textbox', { name: '后台任务企微目标 ID' })).toBeNull();
  expect(card.queryByRole('button', { name: /保存/ })).toBeNull();
  const advanced = card.getByRole('button', { name: '手动配置与连接详情', expanded: false });
  fireEvent.click(advanced);
  expect(card.getByRole('textbox', { name: '企业微信 Bot ID' })).toBeTruthy();
  fireEvent.click(advanced);
  expect(card.queryByRole('textbox', { name: '企业微信 Bot ID' })).toBeNull();
  expect(api.control).not.toHaveBeenCalled();
  expect(api.save).not.toHaveBeenCalled();
});

it('selects contacts without granting anyone until save, then starts from the actual stop receipt', async () => {
  api.configuration.mockResolvedValue(onlineBot);
  api.status.mockResolvedValue({ channels: [liveWecom] });
  const next = {
    ...onlineBot,
    revision: 'saved',
    wecom: {
      ...onlineBot.wecom,
      access: 'allowlist',
      direct: true,
      users: ['me', 'colleague'],
      groups: ['team'],
    },
  };
  api.save.mockResolvedValue(next);
  api.control
    .mockResolvedValueOnce({ channels: [stoppedWecom] })
    .mockResolvedValueOnce({ channels: [] });
  render(<ChannelsPanel />);
  fireEvent.click(await screen.findByRole('radio', { name: '指定成员和群' }));
  expect(screen.getByText(/当前名单不允许任何人/)).toBeTruthy();
  fireEvent.click(screen.getByRole('button', { name: '添加并允许单聊' }));
  fireEvent.click(screen.getByRole('button', { name: '添加成员和群' }));
  expect(api.save).not.toHaveBeenCalled();
  expect(api.control).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole('button', { name: '保存并重连企业微信' }));
  await screen.findByText('企业微信配置已保存');
  expect(api.control.mock.calls).toEqual([
    ['wecom', 'desired-new', liveWecom, 'stop'],
    ['wecom', 'saved', stoppedWecom, 'start'],
  ]);
  expect(api.save).toHaveBeenCalledExactlyOnceWith({
    channel: 'wecom',
    expected_revision: 'desired-new',
    enabled: true,
    app_id: 'bot',
    secret: { action: 'preserve' },
    access: 'allowlist',
    direct: true,
    users: ['me', 'colleague'],
    groups: ['team'],
  });
});

it('never writes over a changed robot or restarts when the old connection has not settled', async () => {
  api.configuration.mockResolvedValue(onlineBot);
  api.status.mockResolvedValue({ channels: [liveWecom] });
  api.control.mockResolvedValueOnce({ channels: [{ ...stoppedWecom, shutdown_settled: false }] });
  render(<ChannelsPanel />);
  fireEvent.click(await screen.findByRole('radio', { name: '仅单聊' }));
  fireEvent.click(screen.getByRole('button', { name: '保存并重连企业微信' }));
  await screen.findByText(/尚未保存/);
  expect(api.control).toHaveBeenCalledExactlyOnceWith('wecom', 'desired-new', liveWecom, 'stop');
  expect(api.save).not.toHaveBeenCalled();
});

it('keeps a saved direct-only setting after a failed reconnect and does not claim success', async () => {
  api.configuration.mockResolvedValue(onlineBot);
  api.status.mockResolvedValue({ channels: [liveWecom] });
  api.control
    .mockResolvedValueOnce({ channels: [stoppedWecom] })
    .mockRejectedValueOnce(new Error('sensitive detail'));
  api.save.mockResolvedValue({
    ...onlineBot,
    revision: 'saved',
    wecom: { ...onlineBot.wecom, access: 'direct_only' },
  });
  render(<ChannelsPanel />);
  fireEvent.click(await screen.findByRole('radio', { name: '仅单聊' }));
  fireEvent.click(screen.getByRole('button', { name: '保存并重连企业微信' }));
  await screen.findByText(/重新连接未确认/);
  expect(api.save).toHaveBeenCalledWith(expect.objectContaining({ access: 'direct_only' }));
  expect(screen.getByRole('radio', { name: '仅单聊', checked: true })).toBeTruthy();
  expect(screen.queryByText(/sensitive detail/)).toBeNull();
  expect(screen.queryByText('企业微信配置已保存')).toBeNull();
});

it('个人微信在同一卡片展示已连接账号，折叠管理项，断开后保留凭据并允许重新连接', async () => {
  const account = { enabled: true, has_credential: true, account_id: 'test-personal' };
  const ready = {
    ...instance,
    id: 'weixin',
    applied_configuration_revision: 'desired-new',
    transport: { ...instance.transport, phase: 'ready', evidence: 'weixin_authenticated_poll' },
  };
  const stopped = {
    ...ready,
    mutation_epoch: '10',
    handler_attached: false,
    shutdown_settled: true,
    transport: { ...instance.transport, phase: 'stopped' },
  };
  api.configuration.mockResolvedValue({ ...configuration, weixin: account });
  qrApi.status.mockResolvedValue({
    ...account,
    phase: 'idle',
    configuration_revision: 'desired-new',
  });
  api.status
    .mockResolvedValueOnce({ channels: [ready] })
    .mockResolvedValue({ channels: [stopped] });
  api.control
    .mockResolvedValueOnce({ channels: [stopped] })
    .mockResolvedValueOnce({ channels: [ready] });
  render(<ChannelsPanel />);
  const card = await screen.findByRole('region', { name: '个人微信' });
  const personal = within(card);
  expect(screen.getByRole('region', { name: '微信连接状态' }).closest('section')).toBe(card);
  expect(personal.getByText('已连接')).toBeTruthy();
  expect(personal.getByText('账号：test-personal')).toBeTruthy();
  expect(personal.queryByText('尚未开始扫码')).toBeNull();
  expect(personal.queryByText(/用手机微信扫码即可连接/)).toBeNull();
  expect(personal.queryByRole('button', { name: '获取微信二维码' })).toBeNull();
  expect(personal.queryByRole('button', { name: '连接微信' })).toBeNull();
  const manage = personal.getByText('账号与连接管理');
  expect(manage.closest('details')?.open).toBe(false);
  fireEvent.click(manage);
  expect(manage.closest('details')?.open).toBe(true);
  expect(personal.getByRole('button', { name: '重新扫码' })).toBeTruthy();
  // 清除授权须等二维码状态接口确认本机凭据，账号和连接状态可能先返回。
  expect(await personal.findByRole('button', { name: '清除本机微信授权' })).toBeTruthy();
  expect(api.control).not.toHaveBeenCalled();
  fireEvent.click(personal.getByRole('button', { name: '断开微信' }));
  await personal.findByText('未连接');
  expect(api.control).toHaveBeenCalledWith('weixin', 'desired-new', ready, 'stop');
  expect(qrApi.forget).not.toHaveBeenCalled();
  expect(personal.getByText('账号：test-personal')).toBeTruthy();
  api.status.mockResolvedValue({ channels: [ready] });
  fireEvent.click(personal.getByRole('button', { name: '连接微信' }));
  await waitFor(() =>
    expect(api.control).toHaveBeenLastCalledWith('weixin', 'desired-new', stopped, 'start')
  );
  expect(qrApi.begin).not.toHaveBeenCalled();
});

it('已连接时重新扫码保留原连接观察，刷新和取消只作用于当前二维码', async () => {
  const account = { enabled: true, has_credential: true, account_id: 'original-account' };
  api.configuration.mockResolvedValue({ ...configuration, weixin: account });
  api.status.mockResolvedValue({
    channels: [
      {
        ...instance,
        id: 'weixin',
        transport: { ...instance.transport, phase: 'ready', evidence: 'weixin_authenticated_poll' },
      },
    ],
  });
  const saved = { ...account, phase: 'idle', configuration_revision: 'desired-new' };
  qrApi.status.mockResolvedValue(saved);
  qrApi.begin.mockResolvedValue({
    ...saved,
    phase: 'waiting_scan',
    challenge_id: 'replacement',
    qr_svg: '<svg/>',
  });
  qrApi.cancel.mockResolvedValue({ ...saved, phase: 'cancelled', challenge_id: 'replacement' });
  render(<ChannelsPanel />);
  const personal = within(await screen.findByRole('region', { name: '个人微信' }));
  fireEvent.click(personal.getByText('账号与连接管理'));
  fireEvent.click(personal.getByRole('button', { name: '重新扫码' }));
  await personal.findByAltText('微信登录二维码');
  expect(personal.getByText('已连接')).toBeTruthy();
  expect(personal.getByRole('button', { name: '刷新微信二维码' })).toBeTruthy();
  fireEvent.click(personal.getByRole('button', { name: '取消微信扫码' }));
  await personal.findByText('扫码已取消');
  expect(qrApi.cancel).toHaveBeenCalledWith('replacement');
  expect(personal.queryByAltText('微信登录二维码')).toBeNull();
  expect(personal.getByText('账号：original-account')).toBeTruthy();
  expect(api.control).not.toHaveBeenCalled();
  expect(qrApi.forget).not.toHaveBeenCalled();
});

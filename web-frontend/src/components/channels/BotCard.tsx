import { useState } from 'react';
import {
  channelApi,
  type ManagedChannelsConfiguration,
  type ManagedChannelStatus,
  type ManagedChannelId,
  type ChannelSecretUpdate,
} from '../../api/endpoints';
import { WecomQrCard } from './WecomQrCard';
import { channels, channelReady } from './ChannelCatalog';

type Bot = 'qqbot' | 'feishu' | 'dingtalk';
const initial = (c: ManagedChannelsConfiguration, channel: Bot) => {
  const bot = c[channel === 'qqbot' ? 'qq' : channel];
  return {
    revision: c.revision,
    enabled: bot.enabled,
    app_id: bot.app_id,
    has_secret: bot.has_secret,
    mode: bot.mode ?? 'long_poll',
    webhook_bind:
      bot.webhook_bind ||
      '127.0.0.1:' + (channel === 'qqbot' ? '9001' : channel === 'dingtalk' ? '9002' : '9000'),
    webhook_path: bot.webhook_path || '/webhook/' + channel,
    has_verification_token: bot.has_verification_token,
    has_encrypt_key: bot.has_encrypt_key,
  };
};
function secretUpdate(value: string, clear: boolean): ChannelSecretUpdate {
  return clear ? { action: 'clear' } : value ? { action: 'set', value } : { action: 'preserve' };
}
type Props = {
  channel: Bot;
  configuration: ManagedChannelsConfiguration;
  status?: ManagedChannelStatus;
  connectionLabel: string;
  onControl: (
    channel: ManagedChannelId,
    revision: string,
    instance: ManagedChannelStatus,
    action: 'start' | 'stop' | 'reconnect'
  ) => Promise<void>;
  onConfiguration: (config: ManagedChannelsConfiguration) => void;
  onRefresh: () => Promise<void>;
  onClose: () => void;
};
export function BotCard({
  channel,
  configuration,
  status,
  connectionLabel,
  onControl,
  onConfiguration,
  onRefresh,
  onClose,
}: Props) {
  const dt = channel === 'dingtalk',
    qq = channel === 'qqbot',
    name = qq ? 'QQ Bot' : channels[channel].name;
  const [baseline, setBaseline] = useState(() => initial(configuration, channel));
  const [draft, setDraft] = useState(baseline);
  const [manual, setManual] = useState(!qq || baseline.has_secret || !!status?.handler_attached);
  const [scanning, setScanning] = useState(false);
  const [secret, setSecret] = useState('');
  const [clearSecret, clear] = useState(false);
  const [token, setToken] = useState('');
  const [clearToken, removeToken] = useState(false);
  const [key, setKey] = useState('');
  const [clearKey, removeKey] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [saved, setSaved] = useState(false);
  const [advanced, setAdvanced] = useState(false);
  const changed =
    JSON.stringify(draft) !== JSON.stringify(baseline) ||
    !!secret ||
    clearSecret ||
    !!token ||
    clearToken ||
    !!key ||
    clearKey;
  const hook = draft.mode === 'webhook';
  const attached = !!status?.handler_attached;
  function reset(next: ManagedChannelsConfiguration) {
    const fresh = initial(next, channel);
    setBaseline(fresh);
    setDraft(fresh);
    setSecret('');
    clear(false);
    setToken('');
    removeToken(false);
    setKey('');
    removeKey(false);
    onConfiguration(next);
  }
  async function reload() {
    setBusy(true);
    setError('');
    setSaved(false);
    try {
      reset(await channelApi.configuration());
      await onRefresh();
    } catch {
      setError('读取配置失败，请重试。');
    } finally {
      setBusy(false);
    }
  }
  async function save(connect: boolean) {
    if (busy || (connect && !status)) return;
    setError('');
    setSaved(false);
    setBusy(true);
    let committed = false;
    try {
      const next = await channelApi.save({
        channel,
        expected_revision: draft.revision,
        enabled: connect || draft.enabled,
        app_id: draft.app_id.trim(),
        secret: secretUpdate(secret, clearSecret),
        ...(channel === 'feishu' || hook || draft.mode !== baseline.mode
          ? {
              mode: draft.mode,
              webhook_bind: draft.webhook_bind.trim(),
              webhook_path: draft.webhook_path.trim(),
              ...(!qq
                ? {
                    verification_token: secretUpdate(hook ? token : '', hook && clearToken),
                    encrypt_key: secretUpdate(hook ? key : '', hook && clearKey),
                  }
                : {}),
            }
          : {}),
      });
      committed = true;
      reset(next);
      setSaved(true);
      if (connect && status)
        await onControl(channel, next.revision, status, attached ? 'reconnect' : 'start');
    } catch (e) {
      setError(
        committed
          ? '配置已保存，连接未确认。请检查状态后重试。'
          : e instanceof Error
            ? e.message
            : '保存未确认，请重新载入配置。'
      );
    } finally {
      await onRefresh();
      setBusy(false);
    }
  }
  async function control(action: 'start' | 'stop' | 'reconnect') {
    if (!status || busy) return;
    setBusy(true);
    setError('');
    try {
      await onControl(channel, draft.revision, status, action);
    } catch {
      setError('操作未确认，请检查连接状态或重新载入后再试。');
      await onRefresh();
    } finally {
      setBusy(false);
    }
  }
  const pending = busy || scanning;
  const allowControl = !!status && draft.enabled && !changed && !pending;
  const disabled = pending || !status || clearSecret || (attached && !!status.active_invocations);
  const reuse = !changed && draft.enabled && draft.has_secret;
  const primary = reuse
    ? attached
      ? '重新连接'
      : '连接'
    : attached
      ? '保存并重连'
      : hook
        ? '保存并监听'
        : '保存并连接';
  return (
    <div className="space-y-4">
      {!manual ? (
        <>
          <WecomQrCard
            qq
            onManual={() => {
              setScanning(false);
              setManual(true);
            }}
            revision={draft.revision}
            busy={busy}
            edited={changed}
            status={status}
            onScanning={setScanning}
            onAuthorized={async () => {
              await reload();
              setManual(true);
            }}
          />
        </>
      ) : (
        <form
          className="space-y-4"
          onSubmit={(e) => {
            e.preventDefault();
            if (!disabled) {
              if (reuse) void control(attached ? 'reconnect' : 'start');
              else void save(true);
            }
          }}
        >
          <fieldset disabled={pending} className="space-y-3.5 min-w-0">
            <div className="im-modes" role="group" aria-label={name + '连接模式'}>
              <button
                type="button"
                aria-pressed={!hook}
                onClick={() => setDraft({ ...draft, mode: 'long_poll' })}
              >
                {dt ? 'Stream 长连接' : 'WebSocket 长连接'}
              </button>
              <button
                type="button"
                aria-pressed={hook}
                onClick={() => setDraft({ ...draft, mode: 'webhook' })}
              >
                URL 回调
              </button>
            </div>
            <p>
              {hook
                ? '将外部 HTTPS 回调转发到下方监听地址及路径。本机监听成功后，请在平台后台验证。'
                : channels[channel].guide.split('。').slice(0, 2).join('。') + '。'}
            </p>
            <label className="im-field">
              {dt ? 'Client ID' : 'App ID'}
              <input
                aria-label={dt ? '钉钉 Client ID' : name + ' App ID'}
                value={draft.app_id}
                placeholder="请输入"
                onChange={(e) => setDraft({ ...draft, app_id: e.target.value })}
              />
            </label>
            <label className="im-field">
              {dt ? 'Client Secret' : 'App Secret'}
              <input
                aria-label={dt ? '钉钉 Client Secret' : name + '密钥'}
                type="password"
                autoComplete="new-password"
                placeholder={draft.has_secret ? '已配置，留空保留' : '请输入'}
                value={secret}
                disabled={clearSecret}
                onChange={(e) => setSecret(e.target.value)}
              />
            </label>
            {hook && (
              <>
                {!qq && (
                  <>
                    <label className="im-field">
                      {dt ? 'Token' : 'Verification Token'}
                      <input
                        aria-label={dt ? '钉钉 Token' : '飞书Verification token'}
                        type="password"
                        autoComplete="new-password"
                        disabled={clearToken}
                        value={token}
                        onChange={(e) => setToken(e.target.value)}
                        placeholder={draft.has_verification_token ? '已配置，留空保留' : '请输入'}
                      />
                    </label>
                    <label className="im-field">
                      {dt ? 'AES Key' : 'Encrypt Key（选填）'}
                      <input
                        aria-label={dt ? '钉钉 AES Key' : '飞书 Encrypt Key'}
                        type="password"
                        autoComplete="new-password"
                        disabled={clearKey}
                        value={key}
                        onChange={(e) => setKey(e.target.value)}
                        placeholder={
                          draft.has_encrypt_key
                            ? '已配置，留空保留'
                            : dt
                              ? '43 位加密密钥'
                              : '平台开启加密时填写'
                        }
                      />
                    </label>
                  </>
                )}
                <div className="im-bind grid grid-cols-2 gap-2">
                  <label className="im-field">
                    监听地址
                    <input
                      aria-label={name + '监听地址'}
                      value={draft.webhook_bind}
                      onChange={(e) => setDraft({ ...draft, webhook_bind: e.target.value })}
                    />
                  </label>
                  <label className="im-field">
                    回调路径
                    <input
                      aria-label={name + 'webhook路径'}
                      value={draft.webhook_path}
                      onChange={(e) => setDraft({ ...draft, webhook_path: e.target.value })}
                    />
                  </label>
                </div>
              </>
            )}
            {qq && !attached && (
              <button
                className="im-link"
                type="button"
                disabled={changed}
                onClick={() => setManual(false)}
              >
                改用 QQ 扫码
              </button>
            )}
            <button
              type="button"
              className="im-link"
              aria-expanded={advanced}
              onClick={() => setAdvanced(!advanced)}
            >
              {advanced ? '收起高级设置' : '高级设置与连接详情'}
            </button>
            {advanced && (
              <div className="im-advanced">
                <label>
                  <input
                    type="checkbox"
                    checked={draft.enabled}
                    onChange={(e) => setDraft({ ...draft, enabled: e.target.checked })}
                  />{' '}
                  启用{name}配置
                </label>
                <label>
                  <input
                    type="checkbox"
                    checked={clearSecret}
                    onChange={(e) => clear(e.target.checked)}
                  />{' '}
                  {dt ? '明确清除钉钉 Client Secret' : '明确清除' + name + '密钥'}
                </label>
                {hook && !qq && (
                  <>
                    <label>
                      <input
                        type="checkbox"
                        checked={clearToken}
                        onChange={(e) => removeToken(e.target.checked)}
                      />{' '}
                      明确清除 {dt ? 'Token' : 'Verification token'}
                    </label>
                    <label>
                      <input
                        type="checkbox"
                        checked={clearKey}
                        onChange={(e) => removeKey(e.target.checked)}
                      />{' '}
                      明确清除 {dt ? 'AES Key' : 'Encrypt Key'}
                    </label>
                  </>
                )}
                <div className="flex flex-wrap gap-3">
                  <button type="button" className="im-link" onClick={() => void save(false)}>
                    保存{name}配置
                  </button>
                  <button type="button" className="im-link" onClick={() => void reload()}>
                    重新载入{name}配置
                  </button>
                </div>
                <div className="flex flex-wrap gap-3">
                  <button
                    type="button"
                    className="im-link"
                    disabled={!allowControl}
                    onClick={() => void control('start')}
                  >
                    连接{name}
                  </button>
                  <button
                    type="button"
                    className="im-link"
                    disabled={!allowControl}
                    onClick={() => void control('reconnect')}
                  >
                    应用配置并重连{name}
                  </button>
                </div>
                {status && (
                  <p>
                    {status.shutdown_settled
                      ? '原连接资源已结算'
                      : attached
                        ? '原会话仍由运行时持有'
                        : '原连接清理未确认'}{' '}
                    · 活跃调用 {status.active_invocations}
                  </p>
                )}
                {status?.transport.observed_at && (
                  <p>观察于 {new Date(status.transport.observed_at).toLocaleString()}</p>
                )}
              </div>
            )}
          </fieldset>
          {changed && advanced && (
            <p>{name}配置有未保存的更改。请先保存，再连接或应用配置并重连。</p>
          )}
          {saved && !changed && <p role="status">{name}配置已保存</p>}
          {error && <p role="alert">{error}</p>}
          <div className="im-line im-form-actions flex-wrap gap-2">
            {attached ? (
              <button
                type="button"
                className="im-secondary"
                disabled={pending}
                onClick={() => void control('stop')}
              >
                断开{name}
              </button>
            ) : (
              <button type="button" className="im-secondary" disabled={pending} onClick={onClose}>
                取消
              </button>
            )}
            {channelReady(status) &&
            !changed &&
            status?.applied_configuration_revision === draft.revision ? (
              <button type="button" className="im-primary" onClick={onClose}>
                完成
              </button>
            ) : (
              <button type="submit" className="im-primary" disabled={disabled}>
                {busy ? '正在处理…' : primary}
              </button>
            )}
          </div>
        </form>
      )}
      {!manual && error && <p role="alert">{error}</p>}
      {manual && (
        <div className="space-y-1 text-xs">
          <p role="status">{connectionLabel}</p>
          {status?.transport.error && <p role="alert">{status.transport.error}</p>}
          {status?.completed_cleanup_failures.map((failure, i) => (
            <p key={i}>上次清理已结算，保留失败记录：{failure}</p>
          ))}
          {status?.applied_configuration_revision &&
            status.applied_configuration_revision !== status.configuration_revision && (
              <p>应用配置版本已更新；现有连接保持原实例，可单独断开或应用配置。</p>
            )}
          {channelReady(status) && <p>在聊天中发送“你好”，收到回复即可确认双向收发。</p>}
        </div>
      )}
    </div>
  );
}

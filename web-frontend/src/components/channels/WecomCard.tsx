import { useId, useRef, useState } from 'react';
import { Check, ChevronDown, Plus } from 'lucide-react';
import {
  channelApi,
  type ManagedChannelsConfiguration,
  type ManagedChannelStatus,
  type WecomAccessMode,
} from '../../api/endpoints';
import { WecomBackgroundNotification } from './WecomNotification';
import { WecomQrCard } from './WecomQrCard';

const modes: { value: WecomAccessMode; label: string; hint: string }[] = [
  { value: 'all', label: '所有成员', hint: '所有能单聊机器人或在群里 @ 它的成员都可以使用 Echo。' },
  {
    value: 'direct_only',
    label: '仅单聊',
    hint: '所有成员都可以单聊，群里 @ 机器人不会触发回复。',
  },
  {
    value: 'allowlist',
    label: '指定成员和群',
    hint: '只有指定成员可以使用。群聊还需添加群 ID，并在群里 @ 机器人。',
  },
];

function ids(value: string) {
  return [...new Set(value.split(/[\s,，]+/).filter(Boolean))];
}

function draftOf(config: ManagedChannelsConfiguration) {
  const bot = config.wecom;
  if (!bot) throw new Error('企业微信配置不可用');
  return {
    revision: config.revision,
    enabled: bot.enabled,
    botId: bot.app_id,
    originalId: bot.app_id,
    hasSecret: bot.has_secret,
    secret: '',
    clear: false,
    access: bot.access ?? 'allowlist',
    direct: bot.direct,
    users: bot.users.join('\n'),
    groups: bot.groups.join('\n'),
  };
}

type Props = {
  configuration: ManagedChannelsConfiguration;
  status?: ManagedChannelStatus;
  connectionLabel: string;
  onRefresh: () => Promise<void>;
  onConfiguration: (config: ManagedChannelsConfiguration) => void;
};

const input =
  'w-full rounded-md border border-[var(--border-primary)] bg-transparent px-2.5 py-2 text-sm';
const link =
  'rounded-md px-2 py-1.5 text-xs text-[var(--accent)] hover:bg-[var(--accent-bg)] disabled:opacity-50';
const summary = 'flex w-full cursor-pointer items-center justify-between py-2 text-xs font-medium';

export function WecomCard({
  configuration,
  status,
  connectionLabel,
  onRefresh,
  onConfiguration,
}: Props) {
  const [draft, setDraft] = useState(() => draftOf(configuration));
  const manualId = useId();
  const notificationId = useId();
  const [manualOpen, setManualOpen] = useState(false);
  const [notificationsOpen, setNotificationsOpen] = useState(false);
  const [edited, setEdited] = useState(false);
  const [busy, setBusy] = useState(false);
  const pending = useRef(false);
  const [scanning, setScanning] = useState(false);
  const [error, setError] = useState('');
  const [notice, setNotice] = useState('');
  const attached = !!status?.handler_attached;
  const ready =
    attached &&
    status?.transport.phase === 'ready' &&
    status.transport.evidence === 'wecom_subscribed';
  const configured = !!draft.hasSecret && !!draft.originalId;
  const stale = !!status && status.configuration_revision !== draft.revision;
  const blocked = busy || scanning;
  const restricted = draft.access === 'allowlist';
  const users = ids(draft.users);
  const groups = ids(draft.groups);
  const contacts = status?.discovered ?? [];
  const update = (changes: Partial<typeof draft>) => {
    setDraft((current) => ({ ...current, ...changes }));
    setEdited(true);
    setNotice('');
    setError('');
  };
  const reset = (next: ManagedChannelsConfiguration) => {
    setDraft(draftOf(next));
    setEdited(false);
    onConfiguration(next);
  };
  const run = async (operation: () => Promise<void>) => {
    if (pending.current) return;
    pending.current = true;
    setBusy(true);
    setError('');
    setNotice('');
    try {
      await operation();
    } catch (reason) {
      setError(
        reason instanceof Error ? reason.message : '操作未完成，请检查连接状态并重新载入配置。'
      );
    } finally {
      await onRefresh();
      pending.current = false;
      setBusy(false);
    }
  };
  const reload = () => run(async () => reset(await channelApi.configuration()));
  const control = (action: 'stop' | 'start' | 'reconnect') =>
    run(async () => {
      if (status) await channelApi.control('wecom', draft.revision, status, action);
    });
  const save = () =>
    run(async () => {
      const botId = draft.botId.trim();
      if (
        draft.enabled &&
        (!botId ||
          draft.clear ||
          (!draft.secret.trim() && (!draft.hasSecret || botId !== draft.originalId)))
      ) {
        throw new Error('启用企业微信需要 Bot ID 和密钥。更换机器人时请填写新密钥。');
      }
      if (stale) throw new Error('配置已变更，请重新载入后再保存。');
      const replacing = !!draft.originalId && botId !== draft.originalId;
      let stopped: ManagedChannelStatus | undefined;
      if (status?.handler_attached) {
        if (status.active_invocations) throw new Error('机器人正在处理消息，请在完成后再保存。');
        const receipt = await channelApi.control('wecom', draft.revision, status, 'stop');
        stopped = receipt.channels.find((item) => item.id === 'wecom');
        if (
          !stopped?.shutdown_settled ||
          stopped.handler_attached ||
          stopped.configuration_revision !== draft.revision
        ) {
          throw new Error('连接状态或配置已变更，尚未保存。请检查后重试。');
        }
      }
      const next = await channelApi
        .save({
          channel: 'wecom',
          expected_revision: draft.revision,
          enabled: draft.enabled,
          app_id: botId,
          secret: draft.clear
            ? { action: 'clear' }
            : draft.secret
              ? { action: 'set', value: draft.secret }
              : { action: 'preserve' },
          access: draft.access,
          users: replacing ? [] : users,
          groups: replacing ? [] : groups,
          direct: replacing ? false : draft.direct,
        })
        .catch(() => {
          throw new Error(
            stopped
              ? '连接已断开，未确认配置保存结果。请重新载入后检查并连接。'
              : '未确认配置保存结果，请重新载入后检查。'
          );
        });
      reset(next);
      if (stopped && next.wecom?.enabled) {
        try {
          await channelApi.control('wecom', next.revision, stopped, 'start');
        } catch {
          throw new Error('权限已保存，重新连接未确认。请检查状态后手动连接。');
        }
      }
      setNotice('企业微信配置已保存');
    });
  const add = (user: string, group: string | null) => {
    update({
      users: [...new Set([...users, user])].join('\n'),
      groups: group ? [...new Set([...groups, group])].join('\n') : draft.groups,
      direct: draft.direct || group === null,
    });
  };

  return (
    <section
      aria-label="企业微信"
      className="space-y-3 rounded-lg border border-[var(--border-primary)] p-4"
    >
      <div className="flex flex-wrap items-center gap-2">
        <h3 className="font-medium">企业微信</h3>
        <span
          role="status"
          className={
            ready
              ? 'rounded-full bg-[var(--color-success-bg)] px-2 py-1 text-xs text-[var(--color-success-text)]'
              : 'text-xs text-[var(--text-secondary)]'
          }
        >
          {ready
            ? '企业微信长连接已认证'
            : !status
              ? connectionLabel
              : !attached
                ? configured
                  ? '未连接'
                  : '未绑定'
                : connectionLabel}
        </span>
        {(attached || configured) && (
          <button
            type="button"
            className={link + ' ml-auto'}
            disabled={blocked || !status || (!attached && (!draft.enabled || edited || stale))}
            onClick={() => void control(attached ? 'stop' : 'start')}
          >
            {attached ? '断开企业微信' : '连接企业微信'}
          </button>
        )}
      </div>
      {attached &&
        status?.applied_configuration_revision &&
        status.applied_configuration_revision !== status.configuration_revision && (
          <p className="text-xs text-[var(--text-secondary)]">
            配置已变更，当前连接仍使用原配置。可在连接详情中应用并重连。
          </p>
        )}
      {status?.transport.error && (
        <p role="alert" className="text-xs text-[var(--color-error-text)]">
          {status.transport.error}
        </p>
      )}
      <WecomQrCard
        key={draft.revision}
        revision={draft.revision}
        busy={busy}
        edited={edited}
        status={status}
        onScanning={setScanning}
        onAuthorized={reload}
      />
      <form
        onSubmit={(event) => {
          event.preventDefault();
          if (!blocked && edited) void save();
        }}
      >
        <fieldset disabled={blocked} className="min-w-0 space-y-3 disabled:opacity-60">
          <legend className="mb-2 text-sm font-medium">谁可以对话</legend>
          <div className="flex flex-wrap gap-1 rounded-lg bg-[var(--action-soft)] p-1">
            {modes.map(({ value, label }) => (
              <label key={value} className="min-w-fit flex-1 cursor-pointer">
                <input
                  type="radio"
                  name="wecom-access"
                  value={value}
                  checked={draft.access === value}
                  className="peer sr-only"
                  onChange={() =>
                    update({
                      access: value,
                      direct:
                        value === 'allowlist' && !users.length && !groups.length
                          ? true
                          : draft.direct,
                    })
                  }
                />
                <span className="block rounded-md px-2 py-1.5 text-center text-xs text-[var(--text-secondary)] peer-checked:bg-[var(--settings-panel-bg)] peer-checked:font-medium peer-checked:text-[var(--accent)] peer-checked:shadow-sm peer-focus-visible:ring-2">
                  {label}
                </span>
              </label>
            ))}
          </div>
          <p className="text-xs leading-relaxed text-[var(--text-secondary)]">
            {modes.find((mode) => mode.value === draft.access)?.hint}{' '}
            获准成员可调用本机工具，仍需遵守工具审批设置。
          </p>
          {restricted && (
            <div className="space-y-2 text-xs">
              <label className="flex items-center gap-2">
                <input
                  type="checkbox"
                  checked={draft.direct}
                  onChange={(event) => update({ direct: event.target.checked })}
                />
                允许授权成员单聊
              </label>
              {contacts.length > 0 && draft.botId === draft.originalId && !stale && (
                <div className="space-y-1">
                  <p className="text-[var(--text-secondary)]">近期联系的成员和群</p>
                  <ul className="max-h-36 overflow-y-auto">
                    {contacts.map(([user, group]) => {
                      const included =
                        users.includes(user) && (group ? groups.includes(group) : draft.direct);
                      return (
                        <li
                          key={JSON.stringify([user, group])}
                          className="flex items-center justify-between gap-2"
                        >
                          <span className="break-all select-text">
                            成员 {user}
                            {group ? ' · 群 ' + group : ''}
                          </span>
                          <button
                            type="button"
                            className={link + ' inline-flex shrink-0 items-center gap-1'}
                            disabled={included}
                            onClick={() => add(user, group)}
                          >
                            {included ? <Check size={14} /> : <Plus size={14} />}
                            {included ? '已添加' : group ? '添加成员和群' : '添加并允许单聊'}
                          </button>
                        </li>
                      );
                    })}
                  </ul>
                </div>
              )}
              <label className="block space-y-1">
                允许的成员 ID
                <textarea
                  className={input}
                  rows={2}
                  value={draft.users}
                  placeholder="每行一个 ID"
                  onChange={(event) => update({ users: event.target.value })}
                />
              </label>
              <label className="block space-y-1">
                允许的群 ID
                <textarea
                  className={input}
                  rows={2}
                  value={draft.groups}
                  placeholder="留空关闭群聊"
                  onChange={(event) => update({ groups: event.target.value })}
                />
              </label>
              {(!users.length || (!draft.direct && !groups.length)) && (
                <p role="status" className="text-[var(--color-warning-text)]">
                  当前名单不允许任何人对话。请发送一条文字，再从近期联系人中添加。
                </p>
              )}
            </div>
          )}
          <div className="border-t border-[var(--border-secondary)]">
            <button
              type="button"
              className={summary}
              aria-expanded={manualOpen}
              aria-controls={manualId}
              onClick={() => setManualOpen(!manualOpen)}
            >
              手动配置与连接详情
              <ChevronDown size={14} className={manualOpen ? 'rotate-180' : ''} />
            </button>
            <div id={manualId} hidden={!manualOpen} className="space-y-2 pb-2 text-xs">
              <label className="flex items-center gap-2">
                <input
                  type="checkbox"
                  checked={draft.enabled}
                  onChange={(e) => update({ enabled: e.target.checked })}
                />
                启用企业微信配置
              </label>
              <label className="block">
                Bot ID
                <input
                  className={input}
                  aria-label="企业微信 Bot ID"
                  value={draft.botId}
                  onChange={(e) => update({ botId: e.target.value })}
                />
              </label>
              <label className="block">
                长连接密钥
                <input
                  className={input}
                  type="password"
                  autoComplete="new-password"
                  aria-label="企业微信密钥"
                  disabled={draft.clear}
                  value={draft.secret}
                  placeholder={draft.hasSecret ? '已配置，留空保留' : '尚未配置'}
                  onChange={(e) => update({ secret: e.target.value })}
                />
              </label>
              <label className="flex items-center gap-2">
                <input
                  type="checkbox"
                  checked={draft.clear}
                  onChange={(e) => update({ clear: e.target.checked })}
                />
                明确清除企业微信密钥
              </label>
              <p>启用后随 Echo 启动。换绑会清空原成员和群 ID，保留对话范围。</p>
              {status && (
                <p>
                  {status.shutdown_settled
                    ? '原连接资源已结算'
                    : status.handler_attached
                      ? '原会话仍由运行时持有'
                      : '原连接清理未确认'}{' '}
                  · 活跃调用 {status.active_invocations}
                </p>
              )}
              {status?.transport.observed_at && (
                <p>观察于 {new Date(status.transport.observed_at).toLocaleString()}</p>
              )}
              {status?.completed_cleanup_failures.map((failure, index) => (
                <p key={index} role="status">
                  上次清理已结算，保留失败记录：{failure}
                </p>
              ))}
              <button
                type="button"
                className={link}
                disabled={!status || !draft.enabled || edited || stale}
                onClick={() => void control('reconnect')}
              >
                应用配置并重连企业微信
              </button>
            </div>
          </div>
          {(edited || stale || error) && (
            <div className="flex flex-wrap items-center gap-2">
              {edited && (
                <button
                  type="submit"
                  disabled={!!stale || (attached && !!status?.active_invocations)}
                  className="rounded-md bg-[var(--accent)] px-3 py-2 text-xs text-[var(--text-on-accent)] disabled:opacity-50"
                >
                  {attached && draft.enabled
                    ? '保存并重连企业微信'
                    : attached
                      ? '保存并断开企业微信'
                      : '保存企业微信配置'}
                </button>
              )}
              <button type="button" className={link} onClick={() => void reload()}>
                重新载入企业微信配置
              </button>
              {stale && <span className="text-xs">配置已更新，请重新载入。</span>}
              {edited && attached && !!status?.active_invocations && (
                <span className="text-xs">请等待当前对话结束再保存。</span>
              )}
            </div>
          )}
        </fieldset>
      </form>
      {notice && !error && (
        <p role="status" className="text-xs">
          {notice}
        </p>
      )}
      {error && (
        <p role="alert" className="text-xs text-[var(--color-error-text)]">
          {error}
        </p>
      )}
      {!scanning && configured && (
        <div className="border-t border-[var(--border-secondary)]">
          <button
            type="button"
            className={summary}
            aria-expanded={notificationsOpen}
            aria-controls={notificationId}
            onClick={() => setNotificationsOpen(!notificationsOpen)}
          >
            后台任务通知
            <ChevronDown size={14} className={notificationsOpen ? 'rotate-180' : ''} />
          </button>
          <div id={notificationId} hidden={!notificationsOpen}>
            {notificationsOpen && <WecomBackgroundNotification key={draft.revision} />}
          </div>
        </div>
      )}
    </section>
  );
}

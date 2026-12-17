import { useMemo, lazy, Suspense, useEffect, useState, useRef } from 'react';
import { Check, ChevronRight } from 'lucide-react';
import {
  channelApi,
  weixinNotificationApi,
  type NotificationConnection,
  type TaskNotificationChannel,
  type TaskNotificationChoice,
  type TaskNotificationOptions,
} from '../../api/endpoints';
import { Brand, channelReady } from '../channels/ChannelCatalog';
import { notificationNames } from './NotificationReceipt';
import './notification-picker.css';
import { WecomRecipient } from './WecomRecipient';

const Connection = lazy(() =>
  import('../channels/ChannelsPanel').then((m) => ({ default: m.ChannelSettings }))
);
const order: TaskNotificationChannel[] = ['dingtalk', 'weixin', 'wecom', 'feishu'];
const connectionNames: Record<NotificationConnection, string> = {
  connected: '已连接',
  listening: '本机已监听',
  connecting: '连接中',
  disconnected: '前往连接',
  unknown: '状态待确认',
};
// 创建表单默认保留手动设置，只观察连接，不提前读取接收人列表。
async function connectionPreview(): Promise<TaskNotificationOptions> {
  const result = await channelApi.status();
  const connections: TaskNotificationOptions['connections'] = {
    weixin: 'unknown',
    wecom: 'unknown',
    feishu: 'unknown',
    dingtalk: 'unknown',
  };
  for (const row of result.channels) {
    if (row.id === 'qqbot') continue;
    connections[row.id] = channelReady(row)
      ? 'connected'
      : row.handler_attached &&
          row.transport.phase === 'ready' &&
          row.transport.evidence === 'local_webhook_listener'
        ? 'listening'
        : row.transport.phase === 'connecting'
          ? 'connecting'
          : 'disconnected';
  }
  return { revision: result.configuration_revision, connections, contacts: [], wecom: [] };
}
export type NotificationDraft = {
  channel: TaskNotificationChannel | 'manual';
  choice?: TaskNotificationChoice;
};
export const manualNotification: NotificationDraft = { channel: 'manual' };
type Contact = TaskNotificationOptions['contacts'][number];
const sameChoice = (a?: TaskNotificationChoice, b?: TaskNotificationChoice) =>
  a?.channel === b?.channel &&
  a?.revision === b?.revision &&
  a?.group === b?.group &&
  a?.contact === b?.contact &&
  a?.peer === b?.peer;
function candidate(
  channel: TaskNotificationChannel,
  revision: string,
  item: Contact
): TaskNotificationChoice {
  return {
    channel,
    revision,
    group: item.group,
    contact: item.key,
  };
}

export function NotificationPicker({
  workspace,
  draft,
  change,
  revision,
  disabled = false,
  current,
  onVersion,
}: {
  workspace: string;
  draft: NotificationDraft;
  change: (d: NotificationDraft) => void;
  revision?: string;
  disabled?: boolean;
  current?: string | null;
  onVersion?: (next: string) => void;
}) {
  const [snapshot, publish] = useState<TaskNotificationOptions | null>(null);
  const [connect, setConnect] = useState<TaskNotificationChannel | null>(null);
  const [unavailable, fail] = useState(false);
  const { channel, choice } = draft;
  const previewOnly = !revision && channel === 'manual';
  const [allowAuto, setAllowAuto] = useState(true);
  const options = useRef<TaskNotificationOptions | null>(null);
  // 只在打开的选择器内观察，单次请求结束后再轮询。换工作区、进入连接弹窗或保存时丢弃旧响应。
  useEffect(() => {
    if (connect || disabled) return;
    let alive = true;
    let pending = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const read = async () => {
      if (!alive || pending) return;
      pending = true;
      clearTimeout(timer);
      try {
        const result = await (previewOnly
          ? connectionPreview()
          : weixinNotificationApi.options(workspace));
        if (alive) {
          options.current = result;
          publish(result);
          fail(false);
        }
      } catch {
        if (alive) {
          options.current = null;
          publish(null);
          fail(true);
        }
      } finally {
        pending = false;
        if (alive) timer = setTimeout(() => void read(), 4000);
      }
    };
    const focus = () => {
      if (!document.hidden) void read();
    };
    void read();
    window.addEventListener('focus', focus);
    document.addEventListener('visibilitychange', focus);
    return () => {
      alive = false;
      clearTimeout(timer);
      window.removeEventListener('focus', focus);
      document.removeEventListener('visibilitychange', focus);
    };
  }, [workspace, connect, disabled, previewOnly]);
  const stale = !!snapshot && !!revision && snapshot.revision !== revision;
  useEffect(() => {
    if (stale && snapshot && !disabled) onVersion?.(snapshot.revision);
  }, [snapshot, stale, onVersion, disabled]);
  const status = channel === 'manual' ? undefined : snapshot?.connections?.[channel];
  const ready = status === 'connected' || status === 'listening';
  const recipients = useMemo<Contact[]>(
    () => (!snapshot ? [] : snapshot.contacts.filter((c) => c.channel === channel)),
    [channel, snapshot]
  );
  const selection = recipients.findIndex(
    (c) => c.group === choice?.group && c.key === choice?.contact
  );

  useEffect(() => {
    if (channel === 'manual' || disabled) return;
    if (channel === 'wecom' && snapshot && ready && !stale && !connect) return;
    let next: TaskNotificationChoice | undefined;
    if (snapshot && ready && !stale && !connect) {
      if (channel === 'weixin') next = { channel, revision: snapshot.revision };
      else if (selection >= 0 && choice?.revision === snapshot.revision) {
        next = choice;
      } else if (!choice && allowAuto && recipients.length === 1 && !recipients[0].group) {
        next = candidate(channel, snapshot.revision, recipients[0]);
      }
    }
    // 已选择的目标消失时不改投另一个会话。
    if (choice && !next) setAllowAuto(false);
    if (!sameChoice(next, choice)) change({ channel, choice: next });
  }, [
    channel,
    choice,
    change,
    snapshot,
    ready,
    stale,
    selection,
    allowAuto,
    recipients,
    disabled,
    connect,
  ]);

  function choose(next: NotificationDraft['channel']) {
    setAllowAuto(true);
    if (previewOnly) publish(null);
    change({ channel: next });
    if (next !== 'manual' && options.current?.connections?.[next] === 'disconnected')
      setConnect(next);
  }
  function returnFromConnection() {
    options.current = null;
    publish(null);
    fail(false);
    setConnect(null);
  }
  return (
    <>
      <fieldset className="notification-picker" disabled={disabled || !!connect}>
        <legend>{revision ? '选择推送渠道' : '推送渠道'}</legend>
        <div className="notification-options">
          {order.map((id) => {
            const state = snapshot?.connections?.[id];
            const stateText = state ? connectionNames[state] : unavailable ? '暂不可用' : '读取中…';
            return (
              <button
                type="button"
                key={id}
                aria-label={notificationNames[id]}
                aria-pressed={channel === id}
                onClick={() => choose(id)}
              >
                <Brand id={id} />
                <span className="notify-channel-copy">
                  <span>{notificationNames[id]}</span>
                  <small data-state={state}>
                    {current === id ? '当前 · ' : ''}
                    {stateText}
                    {state === 'disconnected' && <ChevronRight size={12} />}
                  </small>
                </span>
                {channel === id && <Check className="notify-check" size={14} aria-hidden />}
              </button>
            );
          })}
        </div>
        {!revision && (
          <button
            type="button"
            className="notify-manual"
            aria-pressed={channel === 'manual'}
            onClick={() => choose('manual')}
          >
            稍后手动设置
          </button>
        )}
        {!revision && channel === 'manual' && <p>任务先保存为暂停状态，选好接收人后可手动启用。</p>}
        {unavailable ? (
          <p role="alert">连接状态暂不可用，正在自动重试。</p>
        ) : stale ? (
          <p>正在同步最新配置…</p>
        ) : channel === 'manual' ? null : !snapshot ? (
          <p>正在确认连接…</p>
        ) : !ready ? (
          <div className="notify-line">
            <p>
              {status === 'connecting'
                ? '正在连接，连接成功后会自动更新。'
                : '请先连接' + notificationNames[channel] + '，任务设置会保留。'}
            </p>
            <button type="button" className="notify-link" onClick={() => setConnect(channel)}>
              {status === 'disconnected' ? '前往连接' : '查看连接'}
            </button>
          </div>
        ) : channel === 'weixin' ? (
          <p>接收人 · 微信扫码本人</p>
        ) : channel === 'wecom' ? (
          <WecomRecipient
            key={snapshot.revision}
            workspace={workspace}
            options={snapshot}
            draft={draft}
            change={change}
            disabled={disabled}
          />
        ) : (
          <>
            {status === 'listening' && <p>本机已监听，平台回调可达性待验证。</p>}
            {recipients.length > 0 &&
              ((selection === 0 || (!choice && allowAuto)) &&
              recipients.length === 1 &&
              !recipients[0].group ? (
                <div className="notify-single">
                  <Check size={15} />
                  <span>单聊 · {recipients[0].peer}</span>
                </div>
              ) : (
                <label className="notify-recipient">
                  接收会话
                  <select
                    value={selection < 0 ? '' : String(selection)}
                    aria-label="接收会话"
                    onChange={(e) => {
                      setAllowAuto(false);
                      const item =
                        e.target.value === '' ? null : recipients[Number(e.target.value)];
                      change({
                        channel,
                        choice: item ? candidate(channel, snapshot.revision, item) : undefined,
                      });
                    }}
                  >
                    <option value="">请选择接收会话</option>
                    {recipients.map((item, i) => (
                      <option key={item.key ?? JSON.stringify([item.peer, item.group])} value={i}>
                        {item.group ? '群聊' : '单聊'} · {item.peer}
                      </option>
                    ))}
                  </select>
                </label>
              ))}
            {recipients.length === 0 && (
              <p>
                还没有可用会话。请在{notificationNames[channel]}单聊机器人或在群里 @
                它，收到消息后这里会自动更新。
                {channel === 'dingtalk' ? '单聊需有企业员工身份。' : ''}
              </p>
            )}
            {choice?.group && <p className="notify-warning">群内所有人都能查看任务结果。</p>}
          </>
        )}
      </fieldset>
      {connect && (
        <Suspense fallback={<p>正在打开连接设置…</p>}>
          <Connection connectTo={connect} onReturn={returnFromConnection} />
        </Suspense>
      )}
    </>
  );
}

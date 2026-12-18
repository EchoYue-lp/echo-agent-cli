import { useCallback, useEffect, useRef, useState } from 'react';
import { channelApi, weixinQrApi } from '../../api/endpoints';
import { WecomCard } from './WecomCard';
import { WeixinQrCard } from './WeixinQrCard';
import type {
  ManagedChannelId,
  ManagedChannelsConfiguration,
  ManagedChannelStatus,
} from '../../api/endpoints';

import { BookOpen, X } from 'lucide-react';
import { Modal } from '../common/Modal';
import { Brand, channels, entries, channelReady, type Entry } from './ChannelCatalog';
import { SessionSettings } from './ChannelExtras';
import { BotCard } from './BotCard';
import './channels.css';
function connectionLabel(status: ManagedChannelStatus | undefined): string {
  if (!status) return '观察尚未载入';
  const { phase, evidence } = status.transport;
  if (phase === 'ready') {
    if (
      evidence === 'local_webhook_listener' &&
      ['feishu', 'qqbot', 'dingtalk'].includes(status.id)
    )
      return '本机 webhook 监听就绪（平台可达性未验证）';
    if (status.id === 'feishu') {
      if (evidence === 'feishu_websocket_handshake') return '飞书 WebSocket 握手已确认';
    }
    if (
      status.id === 'qqbot' &&
      (evidence === 'qq_session_ready' || evidence === 'qq_session_resumed')
    )
      return 'QQ 会话就绪已确认';
    if (status.id === 'wecom' && evidence === 'wecom_subscribed') return '企业微信长连接已认证';
    if (status.id === 'weixin' && evidence === 'weixin_authenticated_poll')
      return '微信鉴权轮询已确认';
    if (status.id === 'dingtalk' && evidence === 'dingtalk_stream_connected')
      return '钉钉 Stream 长连接已确认';
    return '未知（尚无就绪证据）';
  }
  return {
    stopped: '传输已停止',
    connecting: '正在连接',
    disconnected: '连接中断',
    failed: '连接失败',
    unknown: '未知',
  }[phase];
}
export function ChannelsPanel() {
  return <ChannelSettings />;
}
export function ChannelSettings({
  connectTo,
  onReturn,
}: { connectTo?: ManagedChannelId; onReturn?: () => void } = {}) {
  const [configuration, setConfiguration] = useState<ManagedChannelsConfiguration | null>(null);
  const [statuses, setStatuses] = useState<ManagedChannelStatus[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [open, setOpen] = useState<Entry | 'guide' | null>(connectTo ?? null);
  const [configError, failConfig] = useState(false);
  const [attempt, retry] = useState(0);
  const [busy, pending] = useState(false);
  const [message, setMessage] = useState('');
  const request = useRef(0);
  const mounted = useRef(true);
  const publish = useCallback(
    (channels: ManagedChannelStatus[]) =>
      setStatuses((previous) =>
        channels.map((incoming) => {
          const old = previous.find((entry) => entry.id === incoming.id);
          if (
            old?.mutation_epoch &&
            incoming.mutation_epoch &&
            /^\d+$/.test(old.mutation_epoch) &&
            /^\d+$/.test(incoming.mutation_epoch) &&
            BigInt(incoming.mutation_epoch) < BigInt(old.mutation_epoch)
          )
            return old;
          return incoming;
        })
      ),
    []
  );
  const refresh = useCallback(async () => {
    const generation = ++request.current;
    try {
      const value = await channelApi.status();
      if (mounted.current && generation === request.current) {
        publish(value.channels);
        setError(null);
      }
    } catch (failure) {
      if (mounted.current && generation === request.current)
        setError(failure instanceof Error ? failure.message : String(failure));
    }
  }, [publish]);
  useEffect(() => {
    mounted.current = true;
    let active = true;
    let timer: ReturnType<typeof setTimeout> | undefined;
    void channelApi
      .configuration()
      .then((value) => {
        if (active) {
          setConfiguration(value);
          failConfig(false);
        }
      })
      .catch(() => {
        if (active) failConfig(true);
      });
    const poll = async () => {
      await refresh();
      if (active) timer = setTimeout(() => void poll(), 2000);
    };
    void poll();
    return () => {
      active = false;
      mounted.current = false;
      if (timer) clearTimeout(timer);
    };
  }, [refresh, attempt]);
  const refreshWeixinAuthorization = useCallback(async () => {
    const next = await channelApi.configuration();
    if (!mounted.current) return;
    setConfiguration(next);
    const snapshot = await channelApi.status();
    if (!mounted.current) return;
    const instance = snapshot.channels.find((entry) => entry.id === 'weixin');
    // A new authorization is connected through the original explicit owner;
    // only its authenticated poll can subsequently publish transport Ready.
    if (next.weixin?.enabled && next.weixin.has_credential && instance) {
      const value = await channelApi.control('weixin', next.revision, instance, 'start');
      if (mounted.current) publish(value.channels);
    } else {
      publish(snapshot.channels);
    }
  }, [publish]);
  const control = async (
    channel: ManagedChannelId,
    revision: string,
    instance: ManagedChannelStatus,
    action: 'start' | 'stop' | 'reconnect'
  ) => {
    const generation = ++request.current;
    const value = await channelApi.control(channel, revision, instance, action);
    if (mounted.current && generation === request.current) publish(value.channels);
    await refresh();
  };
  const reload = useCallback(async () => {
    try {
      const next = await channelApi.configuration();
      if (mounted.current) {
        setConfiguration(next);
        failConfig(false);
      }
    } catch {
      if (mounted.current) failConfig(true);
    }
  }, []);
  const id = open && open !== 'guide' ? open : null;
  const instance = statuses.find((item) => item.id === id);
  const selected = configuration && id ? configuration[id === 'qqbot' ? 'qq' : id] : null;
  const close = () => {
    if (!busy) {
      if (onReturn) {
        onReturn();
        return;
      }
      setOpen(null);
      setMessage('');
      void reload();
      void refresh();
    }
  };
  const changeEnabled = async (enabled: boolean) => {
    if (!configuration || !instance || !id || !selected || busy) return;
    pending(true);
    setMessage('');
    let stored = false;
    try {
      let original = instance;
      if (instance.handler_attached) {
        if (instance.active_invocations) throw new Error('请等待当前对话结束后再停用。');
        const stopped = await channelApi.control(id, configuration.revision, instance, 'stop');
        const row = stopped.channels.find((s) => s.id === id);
        if (
          !row?.shutdown_settled ||
          row.handler_attached ||
          row.configuration_revision !== configuration.revision
        )
          throw new Error('原连接尚未停止或配置已变更。请重新载入。');
        original = row;
      }
      const next = await channelApi.save({
        channel: id,
        expected_revision: configuration.revision,
        enabled,
        app_id: 'app_id' in selected ? selected.app_id : '',
        secret: { action: 'preserve' },
        ...('access' in selected
          ? {
              access: selected.access,
              users: selected.users,
              groups: selected.groups,
              direct: selected.direct,
            }
          : {}),
      });
      stored = true;
      setConfiguration(next);
      if (enabled) await control(id, next.revision, original, 'start');
      else if (onReturn) onReturn();
      else setOpen(null);
    } catch (e) {
      setMessage(
        stored
          ? '已启用，连接未确认，请检查状态后重试。'
          : e instanceof Error
            ? e.message
            : '配置更新未确认，请重新载入。'
      );
    } finally {
      await refresh();
      pending(false);
    }
  };
  return (
    <>
      {!connectTo && (
        <div className="im-panel">
          <div className="im-line im-intro">
            <p>连接常用的聊天工具，给这台电脑上的 Echo 发任务、收结果。</p>
            <button type="button" className="im-link" onClick={() => setOpen('guide')}>
              <BookOpen size={15} />
              配置指南
            </button>
          </div>
          {error && <p role="alert">连接状态暂时不可用，正在重试。</p>}
          {configError && (
            <p role="alert">
              无法读取渠道配置。<button onClick={() => retry((x) => x + 1)}>重新载入</button>
            </p>
          )}
          {!configuration ? (
            !configError && <p>正在读取配置</p>
          ) : (
            <>
              <div className="im-grid">
                {entries.map((key) => {
                  if (key === 'wecom' && !configuration.wecom) return null;
                  const row = statuses.find((s) => s.id === key);
                  const config = configuration[key === 'qqbot' ? 'qq' : key];
                  const hasCredential =
                    !!config &&
                    ('has_credential' in config ? config.has_credential : config.has_secret);
                  const ready = !error && channelReady(row);
                  const listening =
                    !error &&
                    row?.transport.phase === 'ready' &&
                    row.transport.evidence === 'local_webhook_listener';
                  const failed =
                    row?.transport.phase === 'failed' || row?.transport.phase === 'disconnected';
                  const label =
                    ready || listening || row?.handler_attached
                      ? '管理'
                      : failed
                        ? '重试'
                        : hasCredential && !config?.enabled
                          ? '启用'
                          : '连接';
                  const display = error
                    ? '状态待确认'
                    : listening
                      ? '本机已监听，平台可达性待验证'
                      : row?.transport.error
                        ? '请检查连接详情'
                        : ready
                          ? '已连接'
                          : row?.transport.phase === 'connecting'
                            ? '连接中'
                            : failed
                              ? '连接异常'
                              : hasCredential
                                ? config?.enabled
                                  ? '未连接'
                                  : '已停用'
                                : '';
                  return (
                    <article key={key} className="im-entry">
                      <div className="im-line">
                        <div className="im-name">
                          <Brand id={key} />
                          <h3>{channels[key].name}</h3>
                        </div>
                        <button
                          type="button"
                          className={label === '管理' ? 'im-secondary' : 'im-primary'}
                          aria-label={label + channels[key].name}
                          onClick={() => setOpen(key)}
                        >
                          {label}
                        </button>
                      </div>
                      {display ? (
                        <p>
                          <span
                            className={ready && !row?.transport.error ? 'im-ready' : 'im-notice'}
                          >
                            {display}
                          </span>
                          {ready && !row?.transport.error && (
                            <span>
                              {' '}
                              ·{' '}
                              {key === 'wecom'
                                ? {
                                    direct_only: '仅单聊',
                                    all: '所有成员',
                                    allowlist: '指定成员和群',
                                  }[configuration.wecom?.access ?? 'allowlist']
                                : connectionLabel(row)}
                            </span>
                          )}
                        </p>
                      ) : (
                        <p>{channels[key].description}</p>
                      )}
                    </article>
                  );
                })}
              </div>
              <SessionSettings config={configuration} onSaved={setConfiguration} />
            </>
          )}
        </div>
      )}
      {open && (
        <Modal
          ariaLabelledBy="im-sheet-title"
          className="im-sheet"
          onClose={close}
          closeOnBackdrop={false}
        >
          <header className="im-line">
            <div className="im-name">
              {open !== 'guide' && <Brand id={open} />}
              <h2 id="im-sheet-title">{open === 'guide' ? '配置指南' : channels[open].name}</h2>
            </div>
            <button
              aria-label="关闭渠道详情"
              type="button"
              disabled={busy}
              className="im-link"
              onClick={close}
            >
              <X size={20} />
            </button>
          </header>
          <div className="im-detail">
            {connectTo &&
              !configuration &&
              (configError ? (
                <p role="alert">
                  读取失败。<button onClick={() => retry((n) => n + 1)}>重试</button>
                </p>
              ) : (
                <p>正在读取连接信息…</p>
              ))}
            {open === 'guide' ? (
              <div className="space-y-5">
                {entries.map((k) => (
                  <div className="flex gap-3" key={k}>
                    <Brand id={k} />
                    <div>
                      <h3>{channels[k].name}</h3>
                      <p>{channels[k].guide}</p>
                    </div>
                  </div>
                ))}
                <p>
                  URL 回调需要可被平台访问的 HTTPS
                  地址。将请求转发至本机监听地址和路径，保持请求正文及签名头不变。
                </p>
              </div>
            ) : (
              configuration &&
              id && (
                <>
                  {error && <p role="alert">正在重新获取连接状态。</p>}
                  {id === 'weixin' ? (
                    <WeixinQrCard
                      api={weixinQrApi}
                      startOnOpen={
                        !configuration.weixin?.has_credential && !instance?.handler_attached
                      }
                      expectedRevision={configuration.revision}
                      onChanged={refreshWeixinAuthorization}
                      account={configuration.weixin}
                      connection={instance}
                      connectionLabel={connectionLabel(instance)}
                      onControl={async (action) => {
                        if (instance)
                          await control('weixin', configuration.revision, instance, action);
                      }}
                    />
                  ) : id === 'wecom' ? (
                    <WecomCard
                      configuration={configuration}
                      status={instance}
                      connectionLabel={connectionLabel(instance)}
                      onConfiguration={setConfiguration}
                      onRefresh={refresh}
                    />
                  ) : (
                    <BotCard
                      channel={id}
                      configuration={configuration}
                      status={instance}
                      connectionLabel={connectionLabel(instance)}
                      onControl={control}
                      onConfiguration={setConfiguration}
                      onRefresh={refresh}
                      onClose={close}
                    />
                  )}
                  {selected &&
                    instance &&
                    ('has_secret' in selected ? selected.has_secret : selected.has_credential) && (
                      <div className="im-line im-disable">
                        <p>
                          {selected.enabled
                            ? '暂时断开后，Echo 下次启动时会尝试重连。停用保留本机配置。'
                            : '已保留本机配置，启动 Echo 时不会自动连接。'}
                        </p>
                        <button
                          className="im-secondary"
                          disabled={
                            busy ||
                            (!selected.enabled && instance.handler_attached) ||
                            !!instance.active_invocations
                          }
                          onClick={() => void changeEnabled(!selected.enabled)}
                        >
                          {selected.enabled ? '停用渠道' : '启用并连接'}
                        </button>
                      </div>
                    )}
                  {message && <p role="alert">{message}</p>}
                </>
              )
            )}
          </div>
        </Modal>
      )}
    </>
  );
}

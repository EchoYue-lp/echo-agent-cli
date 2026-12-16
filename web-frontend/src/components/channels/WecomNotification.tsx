import { useEffect, useRef, useState } from 'react';
import { wecomNotificationApi } from '../../api/endpoints';
import type { WecomDestination } from '../../api/endpoints';

type Props = {
  task?: { id: string; definition_id: string };
  revision: string;
  destination?: WecomDestination | null;
  onChanged: () => void;
};

export function WecomNotification({ task, revision, destination, onChanged }: Props) {
  const [peer, setPeer] = useState('');
  const [group, setGroup] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const pending = useRef(false);
  const label = task ? '定时任务' : '后台任务';
  const save = async () => {
    if (pending.current) return;
    pending.current = true;
    setBusy(true);
    setError('');
    try {
      await wecomNotificationApi.configure(revision, task, destination ? null : peer.trim(), group);
      onChanged();
    } catch {
      setError('无法更新通知。请刷新配置，确认机器人已连接，且目标已获授权并发送过文字。');
    } finally {
      pending.current = false;
      setBusy(false);
    }
  };
  return (
    <div className="space-y-2 border-t border-[var(--border-primary)] pt-3 text-xs">
      <p className="font-medium">{label}完成后通知企业微信</p>
      {destination ? (
        <p className="break-all">
          {destination.bot_id} · {destination.group ? '群聊' : '成员'} {destination.peer}
        </p>
      ) : (
        <>
          <p className="text-[var(--text-secondary)]">
            目标需先与机器人对话。启用后，后续{label}的成功结果会发送到所选会话
            {group ? '，群内所有人均可查看' : ''}。
          </p>
          <div className="flex gap-2">
            <select
              aria-label={label + '企微目标类型'}
              className="rounded border bg-transparent p-1"
              value={group ? 'group' : 'user'}
              onChange={(e) => {
                setGroup(e.target.value === 'group');
                setPeer('');
              }}
            >
              <option value="user">单聊</option>
              <option value="group">群聊</option>
            </select>
            <input
              aria-label={label + '企微目标 ID'}
              value={peer}
              onChange={(e) => setPeer(e.target.value)}
              className="min-w-0 flex-1 rounded border bg-transparent p-1"
              placeholder={group ? '群 ID' : '成员 ID'}
            />
          </div>
        </>
      )}
      <button
        type="button"
        className="underline disabled:opacity-50"
        disabled={busy || (!destination && !peer.trim())}
        onClick={() => void save()}
      >
        {destination ? '停用' : '启用'}
        {label}企微通知
      </button>
      {error && <p role="alert">{error}</p>}
    </div>
  );
}

export function WecomBackgroundNotification() {
  const [config, setConfig] = useState<{ revision: string; wecom: WecomDestination | null } | null>(
    null
  );
  const [reload, setReload] = useState(0);
  const [error, setError] = useState(false);
  useEffect(() => {
    let active = true;
    void wecomNotificationApi
      .background()
      .then((next) => {
        if (!active) return;
        setConfig(next);
        setError(false);
      })
      .catch(() => {
        if (active) setError(true);
      });
    return () => {
      active = false;
    };
  }, [reload]);
  if (error)
    return (
      <button type="button" onClick={() => setReload((n) => n + 1)}>
        重新读取后台通知配置
      </button>
    );
  return config ? (
    <>
      <WecomNotification
        key={config.revision}
        revision={config.revision}
        destination={config.wecom}
        onChanged={() => setReload((n) => n + 1)}
      />
      {reload > 0 && (
        <p className="text-xs">后台通知配置已刷新。继续编辑机器人前请重新载入企业微信配置。</p>
      )}
    </>
  ) : null;
}

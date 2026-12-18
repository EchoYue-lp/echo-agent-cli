import { useEffect, useState, useRef, useMemo } from 'react';
import { Check, MessageCircle, Users } from 'lucide-react';
import { weixinNotificationApi, type TaskNotificationOptions } from '../../api/endpoints';
import type { NotificationDraft } from './NotificationPicker';

type Props = {
  workspace: string;
  options: TaskNotificationOptions;
  draft: NotificationDraft;
  change: (next: NotificationDraft) => void;
  disabled: boolean;
};

function lastSeen(seconds?: number) {
  if (!seconds) return '';
  return new Date(seconds * 1000).toLocaleString('zh-CN', {
    month: 'numeric',
    day: 'numeric',
    hour: '2-digit',
    minute: '2-digit',
    hour12: false,
  });
}

function LinkPrompt({
  workspace,
  revision,
  group,
  confirm,
  close,
}: {
  workspace: string;
  revision: string;
  group: boolean;
  confirm: (peer: string) => void;
  close: () => void;
}) {
  const [phrase, setPhrase] = useState('');
  const [error, report] = useState('');
  const confirmed = useRef(confirm);
  confirmed.current = confirm;
  useEffect(() => {
    let alive = true;
    let id: string | undefined;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const release = (key: string) => {
      void weixinNotificationApi
        .wecomSelection(workspace, revision, group, 'cancel', key)
        .catch(() => {});
    };
    async function poll() {
      if (!alive || !id) return;
      try {
        const result = await weixinNotificationApi.wecomSelection(
          workspace,
          revision,
          group,
          'status',
          id
        );
        if (!alive) return;
        if (result.phase === 'confirmed' && result.group === group && result.peer) {
          confirmed.current(result.peer);
        } else if (result.phase === 'waiting') timer = setTimeout(() => void poll(), 1500);
        else report('口令已失效，请重新选择。');
      } catch {
        if (alive) report('确认未完成，请检查机器人连接后重试。');
      }
    }
    // 延迟到本次挂载生效后才申请口令，不在重复渲染时换码。
    const start = setTimeout(() => {
      void weixinNotificationApi
        .wecomSelection(workspace, revision, group, 'begin')
        .then((result) => {
          if (result.phase !== 'waiting' || !result.id || !result.phrase) {
            if (alive) report('口令不可用，请重新选择。');
            return;
          }
          if (!alive) {
            release(result.id);
            return;
          }
          id = result.id;
          setPhrase(result.phrase);
          timer = setTimeout(() => void poll(), 1500);
        })
        .catch(() => {
          if (alive) report('无法生成口令，请检查企业微信连接。');
        });
    }, 0);
    return () => {
      alive = false;
      clearTimeout(start);
      clearTimeout(timer);
      if (id) release(id);
    };
  }, [workspace, revision, group]);
  return (
    <div className="notify-link-prompt">
      {error ? (
        <p role="alert">{error}</p>
      ) : (
        <>
          <p>
            {group
              ? '在目标企微群里 @ 机器人，发送下面的口令。'
              : '打开企业微信，给已绑定的机器人单独发送下面的口令。'}
          </p>
          <strong aria-live="polite">{phrase || '正在获取口令…'}</strong>
          <p>5 分钟内有效。识别成功后，回到这里点击保存。</p>
        </>
      )}
      <button className="notify-link" type="button" onClick={close}>
        返回会话选择
      </button>
    </div>
  );
}

export function WecomRecipient({ workspace, options, draft, change, disabled }: Props) {
  const [group, setGroup] = useState(false);
  const [linking, setLinking] = useState(false);
  const [confirmed, confirm] = useState('');
  const [automatic, auto] = useState(true);
  const entries = useMemo(() => options.wecom.filter((r) => r.group === group), [options, group]);
  const only = !group && entries.length === 1 ? entries[0] : undefined;
  const choice = draft.choice;
  const selected =
    choice?.group === group && choice.revision === options.revision ? choice.peer : undefined;
  const found = entries.find((item) => item.peer === selected);
  const choosePeer = (peer?: string) =>
    change({
      channel: 'wecom',
      choice: peer ? { channel: 'wecom', revision: options.revision, group, peer } : undefined,
    });

  useEffect(() => {
    if (disabled || linking) return;
    if (choice && !found && (!confirmed || selected !== confirmed)) {
      auto(false);
      change({ channel: 'wecom' });
    } else if (!choice && only && automatic) {
      change({
        channel: 'wecom',
        choice: { channel: 'wecom', revision: options.revision, group: false, peer: only.peer },
      });
    }
  }, [
    disabled,
    linking,
    found,
    choice,
    selected,
    confirmed,
    only,
    automatic,
    change,
    options.revision,
  ]);

  function switchMode(next: boolean) {
    if (next === group) return;
    setLinking(false);
    confirm('');
    setGroup(next);
    auto(true);
    change({ channel: 'wecom' });
  }
  const begin = () => {
    auto(false);
    confirm('');
    choosePeer();
    setLinking(true);
  };
  return (
    <div className="notify-wecom">
      <div className="notify-wecom-mode" role="group" aria-label="企微接收位置">
        <button type="button" aria-pressed={!group} onClick={() => switchMode(false)}>
          <MessageCircle size={15} />
          机器人单聊
        </button>
        <button type="button" aria-pressed={group} onClick={() => switchMode(true)}>
          <Users size={15} />
          群聊
        </button>
      </div>
      {linking ? (
        <LinkPrompt
          workspace={workspace}
          revision={options.revision}
          group={group}
          close={() => {
            setLinking(false);
            auto(true);
          }}
          confirm={(peer) => {
            setLinking(false);
            confirm(peer);
            choosePeer(peer);
          }}
        />
      ) : (
        <>
          {confirmed && selected === confirmed ? (
            <div className="notify-single">
              <Check size={15} />
              {group ? '已确认发送口令的群聊' : '已确认发送口令的机器人单聊'}
            </div>
          ) : only && (automatic || found) ? (
            <div className="notify-single">
              <Check size={15} />
              <span>
                发送到与已绑定机器人的单聊
                {only.last_seen ? ' · ' + lastSeen(only.last_seen) + ' 互动' : ''}
              </span>
            </div>
          ) : entries.length > 0 ? (
            <label className="notify-recipient">
              接收会话
              <select
                aria-label="接收会话"
                value={found?.peer ?? ''}
                onChange={(e) => {
                  auto(false);
                  choosePeer(e.target.value);
                }}
              >
                <option value="">请选择{group ? '群聊' : '单聊'}</option>
                {entries.map((r, i) => (
                  <option key={r.peer} value={r.peer}>
                    {group ? '群聊' : '单聊'} {i + 1}
                    {r.last_seen ? ' · ' + lastSeen(r.last_seen) + ' 互动' : ''}
                  </option>
                ))}
              </select>
            </label>
          ) : (
            <p>
              {group
                ? '还未发现已授权的群聊。可以在目标群里指定。'
                : '还未确认接收人。可在企业微信里给机器人发一条消息，这里会自动更新。'}
            </p>
          )}
          <button type="button" className="notify-link" onClick={begin}>
            {group ? '在企微群里指定接收会话' : '在企业微信中确认单聊'}
          </button>
          {group && <p className="notify-warning">群内所有人都能查看任务结果。</p>}
        </>
      )}
    </div>
  );
}

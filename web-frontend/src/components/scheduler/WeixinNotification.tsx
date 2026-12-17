import { useState, useRef, useEffect, useCallback } from 'react';
import { Ellipsis, Bell } from 'lucide-react';
import { Brand } from '../channels/ChannelCatalog';
import { notificationNames, WeixinNotificationResult } from './NotificationReceipt';
export { WeixinNotificationResult } from './NotificationReceipt';
import {
  manualNotification,
  NotificationPicker,
  type NotificationDraft,
} from './NotificationPicker';
import {
  weixinNotificationApi,
  type WeixinNotificationConfiguration as Config,
} from '../../api/endpoints';
type Task = {
  id: string;
  definition_id: string;
  workspace_id?: string | null;
  recent_notification_run?: { run_id: string; workspace_id: string };
};
type Props = { task: Task; onChanged?: () => void };

function boundChannel(c: Config) {
  return c.source_im ?? (c.wecom ? 'wecom' : c.enabled ? 'weixin' : null);
}
function summary(c: Config) {
  const channel = boundChannel(c);
  const destination = c.source_destination ?? c.wecom;
  if (!channel) return '待设置';
  if (channel === 'weixin') return '微信 · 本人';
  if (channel === 'wecom') return destination?.group ? '企业微信 · 群聊' : '企业微信 · 机器人单聊';
  return (
    notificationNames[channel] +
    ' · ' +
    (destination ? (destination.group ? '群聊' : '单聊') + ' ' + destination.peer : '原会话')
  );
}

export function WeixinNotificationConfiguration(props: Props) {
  const { task } = props;
  return (
    <NotificationSettings
      key={JSON.stringify([task.workspace_id, task.id, task.definition_id])}
      {...props}
    />
  );
}

function NotificationSettings({ task, onChanged }: Props) {
  const [configuration, setConfiguration] = useState<Config | null>(null);
  const [mode, show] = useState<'summary' | 'edit' | 'clear'>('summary');
  const [draft, change] = useState<NotificationDraft>(manualNotification);
  const [busy, pending] = useState(false);
  const [menu, toggleMenu] = useState(false);
  const [error, report] = useState('');
  const [unconfirmed, markUnknown] = useState(false);
  const [attempt, retry] = useState(0);
  const generation = useRef(0);
  const saving = useRef(false);
  const refreshing = useRef(false);
  const actions = useRef<HTMLDivElement>(null);
  const more = useRef<HTMLButtonElement>(null);
  const current = configuration && boundChannel(configuration);
  const recent = task.recent_notification_run;
  const editing = mode === 'edit';
  const { id, definition_id: definition } = task;

  const read = useCallback(async () => {
    if (saving.current || refreshing.current) return;
    const gen = ++generation.current;
    refreshing.current = true;
    try {
      const next = await weixinNotificationApi.configuration(id, definition);
      if (gen !== generation.current) return;
      setConfiguration(next);
      markUnknown(false);
    } catch {
      if (gen === generation.current) markUnknown(true);
    } finally {
      if (gen === generation.current) refreshing.current = false;
    }
  }, [id, definition]);

  useEffect(() => {
    const invalidate = () => ++generation.current;
    void read();
    return () => {
      invalidate();
      refreshing.current = false;
    };
  }, [read, attempt]);
  useEffect(() => {
    if (!unconfirmed || busy) return;
    const timer = setTimeout(() => retry((n) => n + 1), 4000);
    return () => clearTimeout(timer);
  }, [unconfirmed, busy, attempt]);
  useEffect(() => {
    if (!menu) return;
    const outside = (event: PointerEvent) => {
      if (!actions.current?.contains(event.target as Node)) toggleMenu(false);
    };
    const escape = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        event.stopPropagation();
        toggleMenu(false);
        more.current?.focus();
      }
    };
    document.addEventListener('pointerdown', outside);
    window.addEventListener('keydown', escape, true);
    return () => {
      document.removeEventListener('pointerdown', outside);
      window.removeEventListener('keydown', escape, true);
    };
  }, [menu]);

  const syncVersion = useCallback(() => {
    void read();
  }, [read]);
  function cancel() {
    show('summary');
    change(manualNotification);
    report('');
    toggleMenu(false);
  }
  function begin() {
    report('');
    change(manualNotification);
    show('edit');
  }
  async function save(clear = false) {
    if (!configuration || saving.current || unconfirmed) return;
    const choice = draft.choice;
    if (!clear && (!choice || choice.revision !== configuration.revision)) return;
    const gen = ++generation.current;
    refreshing.current = false;
    saving.current = true;
    pending(true);
    report('');
    try {
      const next =
        clear || !choice || choice.channel === 'weixin'
          ? await weixinNotificationApi.configure(id, definition, configuration.revision, !clear)
          : await weixinNotificationApi.select(id, definition, choice);
      if (gen !== generation.current) return;
      setConfiguration(next);
      markUnknown(false);
      cancel();
      onChanged?.();
    } catch (e) {
      if (gen !== generation.current) return;
      change(manualNotification);
      report(
        e instanceof Error && /[一-龥]/.test(e.message)
          ? e.message
          : '保存未确认，已重新检查通知设置。请核对当前渠道后再试。'
      );
      try {
        const fresh = await weixinNotificationApi.configuration(id, definition);
        if (gen !== generation.current) return;
        setConfiguration(fresh);
        markUnknown(false);
        if (boundChannel(fresh) !== current || fresh.revision !== configuration.revision)
          onChanged?.();
      } catch {
        if (gen === generation.current) markUnknown(true);
      }
    } finally {
      if (gen === generation.current) {
        saving.current = false;
        pending(false);
      }
    }
  }
  return (
    <section aria-label={'推送设置 ' + id} className="notify-config">
      <div className="notify-overview">
        <div className="notify-binding">
          {current ? <Brand id={current} /> : <Bell size={18} aria-hidden />}
          <div>
            <span>推送渠道</span>
            <strong>
              {unconfirmed ? '正在确认配置…' : configuration ? summary(configuration) : '正在读取…'}
            </strong>
          </div>
        </div>
        {mode === 'summary' && configuration && !unconfirmed && (
          <div className="notify-controls" ref={actions}>
            <button className="notify-secondary" type="button" onClick={begin}>
              {current ? '更换' : '设置推送'}
            </button>
            {current && (
              <button
                ref={more}
                type="button"
                className="notify-more"
                aria-label="更多推送操作"
                aria-expanded={menu}
                onClick={() => toggleMenu(!menu)}
              >
                <Ellipsis size={17} />
              </button>
            )}
            {menu && (
              <div className="notify-menu">
                <button
                  type="button"
                  onClick={() => {
                    show('clear');
                    toggleMenu(false);
                    report('');
                  }}
                >
                  暂停任务并解除通知
                </button>
              </div>
            )}
          </div>
        )}
      </div>
      {recent && (
        <div className="notify-last">
          <span>最近投递</span>
          <WeixinNotificationResult runId={recent.run_id} workspaceId={recent.workspace_id} />
        </div>
      )}
      {mode === 'clear' && (
        <div className="notify-confirm">
          <p>解除通知会暂停此任务。已开始的运行仍会发送到原会话。</p>
          <div className="notify-actions">
            <button type="button" disabled={busy} onClick={cancel} className="notify-secondary">
              取消
            </button>
            <button
              type="button"
              disabled={busy || unconfirmed}
              className="notify-destructive"
              onClick={() => void save(true)}
            >
              确认暂停并解除
            </button>
          </div>
        </div>
      )}
      {editing && configuration && (
        <div className="notify-editor">
          <NotificationPicker
            workspace={task.workspace_id ?? 'global'}
            draft={draft}
            change={change}
            disabled={busy || unconfirmed}
            revision={configuration.revision}
            current={current}
            onVersion={syncVersion}
          />
          <div className="notify-edit-footer">
            <p>
              {draft.channel === 'weixin' && current === 'weixin'
                ? '保存后将重新绑定当前微信会话。'
                : '仅对后续运行生效，暂停的任务需另行启用。'}
            </p>
            <div className="notify-actions">
              <button className="notify-secondary" type="button" disabled={busy} onClick={cancel}>
                取消
              </button>
              <button
                className="notify-primary"
                type="button"
                disabled={
                  busy ||
                  unconfirmed ||
                  !draft.choice ||
                  draft.choice.revision !== configuration.revision
                }
                onClick={() => void save()}
              >
                {busy ? '保存中…' : '保存'}
              </button>
            </div>
          </div>
        </div>
      )}
      {unconfirmed ? (
        <p role="alert">暂时无法确认当前配置，正在自动重试。</p>
      ) : (
        error && <p role="alert">{error}</p>
      )}
    </section>
  );
}

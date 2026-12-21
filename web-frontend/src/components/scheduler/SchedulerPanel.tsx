import { WecomBackgroundNotification } from '../channels/WecomNotification';
import { useEffect, useState, useCallback, useRef } from 'react';
import {
  schedulerApi,
  taskVersion,
  type SchedulerEditInput,
  type SchedulerScheduleInput,
  type SchedulerSchedulePreview,
  type SchedulerTask,
  type SchedulerManualResponse,
} from '../../api/endpoints';
import type { NotificationObservation } from './NotificationReceipt';
import {
  Plus,
  Play,
  Trash2,
  RefreshCw,
  ToggleLeft,
  ToggleRight,
  Clock,
  X,
  CheckCircle2,
  AlertCircle,
  HelpCircle,
} from 'lucide-react';
import { useToastStore } from '../../stores/toastStore';
import { useWorkspaceStore } from '../../stores/workspaceStore';
import { GLOBAL_WORKSPACE_ID } from '../../lib/viewAddress';
import { SchedulerHistory, SchedulerRunLink } from './SchedulerHistory';
import {
  NotificationPicker,
  manualNotification,
  type NotificationDraft,
} from './NotificationPicker';
import { WeixinNotificationConfiguration } from './WeixinNotification';

// ── Cron helpers ───────────────────────────────────────────────────

const CRON_FIELDS = ['分', '时', '日', '月', '周'];

/** 05d：固定间隔仍用原下拉的 cron 选项展示，但提交给后端的是 typed every_minutes。 */
const INTERVAL_MINUTES: Record<string, number> = {
  '*/5 * * * *': 5,
  '*/10 * * * *': 10,
  '*/15 * * * *': 15,
  '*/20 * * * *': 20,
  '*/30 * * * *': 30,
  '0 * * * *': 60,
  '0 */2 * * *': 120,
  '0 */3 * * *': 180,
  '0 */4 * * *': 240,
  '0 */6 * * *': 360,
  '0 */8 * * *': 480,
  '0 */12 * * *': 720,
};

export function intervalMinutes(cron: string): number | null {
  return INTERVAL_MINUTES[cron] ?? null;
}

function scheduleSpecFor(
  mode: 'cron' | 'once' | 'interval',
  cronExpr: string,
  at: string
): SchedulerScheduleInput | null {
  if (mode === 'once') return at ? { at } : null;
  if (mode === 'interval') {
    const minutes = intervalMinutes(cronExpr);
    if (minutes != null) return { every_minutes: minutes };
    return cronExpr.trim() ? { cron_expr: cronExpr } : null;
  }
  return cronExpr.trim() ? { cron_expr: cronExpr } : null;
}

function previewInput(
  mode: 'cron' | 'once' | 'interval',
  cronExpr: string,
  at: string,
  timezone: string
): (SchedulerScheduleInput & { timezone: string }) | null {
  const spec = scheduleSpecFor(mode, cronExpr, at);
  return spec ? { ...spec, timezone } : null;
}

/** 05d：once 任务的 datetime-local 初始值来自原时区的下一次执行时刻。 */
export function originalAtValue(task: SchedulerTask): string {
  if ((task.schedule_kind ?? 'cron') !== 'once') return '';
  return task.next_run_local ? task.next_run_local.slice(0, 16) : '';
}

/** 05d：只发变化字段，timezone 仅在实际改变时发送（避免 timezone-only
 * 重新归一化挡住过期 once 任务的 name/prompt 编辑）。 */
export function editUpdateFor(
  task: SchedulerTask,
  mode: 'cron' | 'once' | 'interval',
  at: string,
  form: { name: string; cron_expr: string; prompt: string; timezone: string }
): SchedulerEditInput | null {
  const originalMode = task.schedule_kind ?? 'cron';
  const update: SchedulerEditInput = { name: form.name, prompt: form.prompt };
  if (form.timezone !== (task.timezone || 'local')) update.timezone = form.timezone;
  let spec: SchedulerScheduleInput | null = null;
  if (mode !== originalMode) {
    spec = scheduleSpecFor(mode, form.cron_expr, at);
    if (!spec) return null;
  } else if (mode === 'cron' && form.cron_expr !== task.cron_expr) {
    spec = form.cron_expr.trim() ? { cron_expr: form.cron_expr } : null;
  } else if (mode === 'once' && at !== originalAtValue(task)) {
    if (!at) return null;
    spec = { at };
  } else if (mode === 'interval' && form.cron_expr !== task.cron_expr) {
    spec = scheduleSpecFor('interval', form.cron_expr, '');
  }
  if (spec) Object.assign(update, spec);
  return update;
}

/** 05d：四类状态彼此独立：待绑定/重新选择/失效、已过期、未启用、发送结果未知。 */
export function schedulerTaskBadges(task: SchedulerTask, notificationUnknown = false): string[] {
  const badges: string[] = [];
  if (task.expired === true) badges.push('已过期');
  if (task.binding?.state === 'unbound') badges.push('待绑定');
  if (task.binding?.state === 'legacy_reselect') badges.push('重新选择通知');
  if (task.binding?.state === 'invalid') badges.push('通知目标失效');
  if (notificationUnknown) badges.push('发送结果未知');
  return badges;
}

// ── Component ──────────────────────────────────────────────────────

export function SchedulerPanel() {
  const [mode, setMode] = useState<'cron' | 'once' | 'interval'>('cron');
  const [at, setAt] = useState('');
  const [tasks, setTasks] = useState<SchedulerTask[]>([]);
  const [loading, setLoading] = useState(true);
  const [refreshing, setRefreshing] = useState(false);
  const [notification, setNotification] = useState<NotificationDraft>(manualNotification);
  const [backgroundOpen, setBackgroundOpen] = useState(false);
  const [showAdd, setShowAdd] = useState(false);
  const [form, setForm] = useState({
    name: '',
    cron_expr: '',
    prompt: '',
    timezone: 'local',
  });
  const [editing, setEditing] = useState<SchedulerTask | null>(null);
  const [saveError, setSaveError] = useState<string | null>(null);
  const [preview, setPreview] = useState<SchedulerSchedulePreview | null>(null);
  const [previewing, setPreviewing] = useState(false);
  const [runResults, setRunResults] = useState<
    Record<string, Partial<SchedulerManualResponse> & { pending: boolean }>
  >({});
  const [confirmDelete, setConfirmDelete] = useState<string | null>(null);
  const [submitting, setSubmitting] = useState(false);
  const [busyTasks, setBusyTasks] = useState<Set<string>>(() => new Set());
  const [unknownRuns, setUnknownRuns] = useState<Record<string, string>>({});
  const pendingTasks = useRef(new Set<string>());
  const observer = useRef({ active: true });
  const listRequest = useRef(0);
  const previewRequest = useRef(0);
  const addToast = useToastStore((s) => s.addToast);
  const currentWorkspace = useWorkspaceStore((state) => state.current);
  const workspaces = useWorkspaceStore((state) => state.workspaces);

  const s = {
    text: 'var(--text-primary)',
    textSec: 'var(--text-secondary)',
    textTer: 'var(--text-tertiary)',
    border: 'var(--border-primary)',
    bg: 'var(--bg-primary)',
    bgHover: 'var(--bg-hover)',
    bgCard: 'var(--bg-secondary)',
    bgInput: 'var(--bg-input)',
    accent: 'var(--accent)',
  };
  const workspaceLabel = (workspaceId: string | null | undefined) => {
    if (!workspaceId) return '未绑定';
    if (workspaceId === GLOBAL_WORKSPACE_ID) return '全局';
    return workspaces.find((workspace) => workspace.id === workspaceId)?.name ?? workspaceId;
  };
  const createWorkspaceId = currentWorkspace?.id ?? GLOBAL_WORKSPACE_ID;
  const editDraft = editing ? editUpdateFor(editing, mode, at, form) : null;
  const createSpec = editing ? null : scheduleSpecFor(mode, form.cron_expr, at);
  const needsPreview = editing
    ? editDraft !== null &&
      ('cron_expr' in editDraft || 'at' in editDraft || 'every_minutes' in editDraft)
    : true;
  useEffect(() => {
    setNotification(manualNotification);
  }, [createWorkspaceId]);

  useEffect(() => {
    const input = showAdd ? previewInput(mode, form.cron_expr, at, form.timezone) : null;
    if (!input) {
      setPreview(null);
      setPreviewing(false);
      previewRequest.current += 1;
      return;
    }
    setPreview(null);
    const request = ++previewRequest.current;
    setPreviewing(true);
    const timer = window.setTimeout(() => {
      void schedulerApi
        .preview(input)
        .then((result) => {
          if (request === previewRequest.current) setPreview(result);
        })
        .catch((error) => {
          if (request !== previewRequest.current) return;
          setPreview({
            valid: false,
            error: error instanceof Error ? error.message : String(error),
            next_run: null,
            next_run_local: null,
            timezone_label: form.timezone,
          });
        })
        .finally(() => {
          if (request === previewRequest.current) setPreviewing(false);
        });
    }, 250);
    return () => {
      window.clearTimeout(timer);
      if (request === previewRequest.current) previewRequest.current += 1;
    };
  }, [showAdd, mode, form.cron_expr, form.timezone, at]);

  const fetchTasks = useCallback(async () => {
    const current = observer.current;
    const request = ++listRequest.current;
    setRefreshing(true);
    try {
      const data = await schedulerApi.list();
      if (current.active && request === listRequest.current) setTasks(data);
    } catch (e) {
      if (!current.active || request !== listRequest.current) return;
      console.error('Failed to fetch scheduler tasks:', e);
      addToast('error', `加载定时任务失败: ${e instanceof Error ? e.message : String(e)}`);
    } finally {
      if (current.active && request === listRequest.current) {
        setLoading(false);
        setRefreshing(false);
      }
    }
  }, [addToast]);

  useEffect(() => {
    const current = { active: true };
    observer.current = current;
    void fetchTasks();
    return () => {
      // 页面只撤销观察；原 scheduler callback 仍由后台 owner 结算。
      current.active = false;
    };
  }, [fetchTasks]);

  const beginTask = (id: string) => {
    // ref 同步拒绝同一 task 的重复点击，React 下一次 render 前也不重复准入。
    if (pendingTasks.current.has(id)) return false;
    pendingTasks.current.add(id);
    setBusyTasks((previous) => new Set(previous).add(id));
    return true;
  };
  const finishTask = (id: string, current: { active: boolean }) => {
    pendingTasks.current.delete(id);
    if (current.active)
      setBusyTasks((previous) => {
        const next = new Set(previous);
        next.delete(id);
        return next;
      });
  };

  const observeNotification = useCallback(
    (taskId: string, observation: NotificationObservation) => {
      setUnknownRuns((previous) => {
        const unknown = observation.configured && observation.outcome === 'outcome_unknown';
        if (unknown) {
          if (previous[taskId] === observation.runId) return previous;
          return { ...previous, [taskId]: observation.runId };
        }
        if (!(taskId in previous)) return previous;
        const next = { ...previous };
        delete next[taskId];
        return next;
      });
    },
    []
  );

  const handleCreate = async () => {
    if (!form.name.trim() || !form.prompt.trim()) return;
    if (!editing && notification.channel !== 'manual' && !notification.choice) return;
    let update: SchedulerEditInput | null = null;
    let spec: SchedulerScheduleInput | null = null;
    if (editing) {
      update = editUpdateFor(editing, mode, at, form);
      if (!update) {
        addToast('warning', mode === 'once' ? '请选择执行时间' : '请填写有效的定时计划');
        return;
      }
    } else {
      spec = scheduleSpecFor(mode, form.cron_expr, at);
      if (!spec) {
        addToast('warning', mode === 'once' ? '请选择执行时间' : '请填写有效的定时计划');
        return;
      }
    }
    const scheduleChange =
      update !== null && ('cron_expr' in update || 'at' in update || 'every_minutes' in update);
    if ((!editing || scheduleChange) && !preview?.valid) {
      addToast('warning', preview?.error ?? '请等待定时计划校验完成');
      return;
    }
    const current = observer.current;
    setSubmitting(true);
    setSaveError(null);
    let createdDisabled = false;
    let createError: string | null = null;
    try {
      if (editing && update) {
        const version = taskVersion(editing);
        if (!version) {
          const message = '任务版本未知，请刷新后重试';
          setSaveError(message);
          addToast('warning', message);
          return;
        }
        const response = await schedulerApi.edit(version, update);
        if (!current.active) return;
        if (!response.success) {
          setSaveError(response.error ?? response.cause ?? '修改未确认');
          addToast(
            response.outcome_unknown ? 'warning' : 'error',
            response.error ?? response.cause ?? '修改未确认'
          );
          if (
            response.outcome_unknown ||
            response.cause === 'definition_conflict' ||
            response.cause === 'refresh_required'
          ) {
            await fetchTasks();
          }
          return;
        }
      } else if (spec) {
        const response = await schedulerApi.create({
          name: form.name,
          prompt: form.prompt,
          timezone: form.timezone,
          workspace_id: createWorkspaceId,
          ...spec,
          ...(notification.channel === 'manual'
            ? {}
            : { notification_choice: notification.choice }),
        });
        if (!current.active) return;
        createdDisabled = response.task?.status === 'disabled';
        createError = response.notification_error ?? null;
      }
      if (!current.active) return;
      if (!editing && createdDisabled) {
        addToast('warning', createError ?? '任务已创建但保持未启用，请先配置 IM 通知目的地');
      } else {
        addToast('success', editing ? '定时任务已修改' : '定时任务已创建');
      }
      setEditing(null);
      setMode('cron');
      setAt('');
      setForm({ name: '', cron_expr: '', prompt: '', timezone: 'local' });
      setShowAdd(false);
      await fetchTasks();
    } catch (e) {
      if (!current.active) return;
      console.error('Failed to create task:', e);
      setSaveError(e instanceof Error ? e.message : String(e));
      addToast('error', `保存定时任务失败: ${e instanceof Error ? e.message : String(e)}`);
    } finally {
      if (current.active) setSubmitting(false);
    }
  };

  const handleToggle = async (task: SchedulerTask) => {
    if (!beginTask(task.id)) return;
    const version = taskVersion(task);
    if (!version) {
      addToast('warning', '任务版本未知，请刷新后重试');
      void fetchTasks();
      return;
    }
    const current = observer.current;
    const nextEnabled = task.status !== 'enabled';
    try {
      const response = await schedulerApi.updateStatus(task.id, nextEnabled, version);
      if (!current.active) return;
      if (!response.success) {
        addToast(
          response.outcome_unknown ? 'warning' : 'error',
          response.error ?? response.cause ?? '状态更新未确认'
        );
        if (response.cause === 'definition_conflict' || response.cause === 'refresh_required') {
          await fetchTasks();
        }
        return;
      }
      addToast('success', nextEnabled ? '定时任务已启用' : '定时任务已禁用');
      await fetchTasks();
    } catch (e) {
      if (!current.active) return;
      console.error('Failed to toggle task:', e);
      addToast('error', `更新定时任务状态失败: ${e instanceof Error ? e.message : String(e)}`);
    } finally {
      finishTask(task.id, current);
    }
  };

  const handleRun = async (task: SchedulerTask) => {
    const id = task.id;
    if (!beginTask(id)) return;
    const version = taskVersion(task);
    if (!version) {
      addToast('warning', '任务版本未知，请刷新后重试');
      void fetchTasks();
      return;
    }
    const current = observer.current;
    setRunResults((previous) => ({ ...previous, [id]: { pending: true } }));
    try {
      const res = await schedulerApi.run(id, version);
      if (!current.active) return;
      setRunResults((previous) => ({ ...previous, [id]: { ...res, pending: false } }));
      if (!res.success) {
        addToast(
          res.outcome_unknown ? 'warning' : 'error',
          `手动运行未确认: ${res.error ?? res.cause}`
        );
      } else {
        addToast('success', '定时任务运行完成');
      }
      await fetchTasks();
    } catch (e) {
      if (!current.active) return;
      const message = e instanceof Error ? e.message : String(e);
      setRunResults((previous) => ({
        ...previous,
        [id]: { pending: false, outcome_unknown: true, error: message },
      }));
      addToast('warning', `手动运行回执未确认: ${message}`);
    } finally {
      finishTask(id, current);
    }
  };

  const handleDelete = async (task: SchedulerTask) => {
    if (!beginTask(task.id)) return;
    const version = taskVersion(task);
    if (!version) {
      addToast('warning', '任务版本未知，请刷新后重试');
      void fetchTasks();
      return;
    }
    const current = observer.current;
    try {
      const response = await schedulerApi.delete(task.id, version);
      if (!current.active) return;
      if (!response.success) {
        addToast(
          response.outcome_unknown ? 'warning' : 'error',
          response.error ?? response.cause ?? '删除未确认'
        );
        if (response.cause === 'definition_conflict' || response.cause === 'refresh_required') {
          await fetchTasks();
        }
        return;
      }
      addToast('success', '定时任务已删除');
      setConfirmDelete(null);
      await fetchTasks();
    } catch (e) {
      if (!current.active) return;
      console.error('Failed to delete task:', e);
      addToast('error', `删除定时任务失败: ${e instanceof Error ? e.message : String(e)}`);
    } finally {
      finishTask(task.id, current);
    }
  };

  if (loading) {
    return (
      <div className="p-3">
        <p className="text-xs" style={{ color: s.textTer }}>
          加载中...
        </p>
      </div>
    );
  }

  return (
    <div className="space-y-4">
      {/* Header */}
      <div className="flex items-center justify-between">
        <h3 className="text-sm font-semibold" style={{ color: s.text }}>
          定时任务 ({tasks.length})
        </h3>
        <div className="flex gap-1">
          <button
            onClick={fetchTasks}
            disabled={refreshing}
            className="rounded-md p-1.5 transition-colors hover:opacity-80"
            style={{ color: s.textTer }}
            title="刷新"
          >
            <RefreshCw size={14} className={refreshing ? 'animate-spin' : ''} />
          </button>
          <button
            onClick={() => {
              setEditing(null);
              setSaveError(null);
              setMode('cron');
              setAt('');
              setForm({ name: '', cron_expr: '', prompt: '', timezone: 'local' });
              setNotification(manualNotification);
              setShowAdd(!showAdd);
            }}
            className="rounded-md p-1.5 transition-colors hover:opacity-80"
            style={{ color: showAdd ? s.accent : s.textTer }}
            title="添加任务"
          >
            {showAdd ? <X size={14} /> : <Plus size={14} />}
          </button>
        </div>
      </div>
      <p className="text-[11px]" style={{ color: s.textTer }}>
        定时任务由 Echo
        在后台执行；应用退出、电脑关机或休眠期间错过的触发不会补执行。新建任务默认使用本机时区，
        由后端计算实际执行时间。
      </p>

      {/* Definition edits carry the original captured task snapshot. */}
      {showAdd && (
        <div
          className="rounded-lg border p-4 space-y-3"
          style={{ borderColor: s.border, background: s.bgCard }}
        >
          {saveError && <p role="alert">{saveError}</p>}
          <p className="text-[11px]" style={{ color: s.textTer }}>
            {editing
              ? `所属工作区：${workspaceLabel(editing.workspace_id)}`
              : `创建到工作区：${workspaceLabel(createWorkspaceId)}`}
            {' · '}时区：{form.timezone === 'local' ? '本机时区' : form.timezone}
            {' · '}
            {editing ? '通知渠道可在任务卡片中单独修改' : '可选择通知渠道'}
          </p>
          <input
            type="text"
            value={form.name}
            onChange={(e) => setForm({ ...form, name: e.target.value })}
            placeholder="任务名称"
            className="w-full rounded-lg border px-3 py-2 text-xs"
            style={{ borderColor: s.border, background: s.bgInput, color: s.text }}
          />

          <div className="space-y-1.5">
            <div className="flex flex-wrap items-center gap-3 text-xs">
              <label>
                执行方式{' '}
                <select
                  aria-label="执行方式"
                  value={mode}
                  onChange={(event) => {
                    const value = event.target.value;
                    const next = value === 'once' || value === 'interval' ? value : 'cron';
                    setMode(next);
                    setAt('');
                    setForm({ ...form, cron_expr: next === 'interval' ? '0 * * * *' : '' });
                  }}
                  className="rounded-md border border-[var(--border-primary)] bg-[var(--bg-primary)] p-2"
                >
                  <option value="cron">周期计划</option>
                  <option value="once">仅一次</option>
                  <option value="interval">固定间隔</option>
                </select>
              </label>
              <label>
                时区{' '}
                <input
                  aria-label="任务时区"
                  value={form.timezone}
                  onChange={(e) => setForm({ ...form, timezone: e.target.value })}
                  list="schedule-timezones"
                  placeholder="local / UTC / +08:00"
                  className="w-40 rounded-md border border-[var(--border-primary)] bg-[var(--bg-primary)] p-2"
                />
              </label>
              <datalist id="schedule-timezones">
                <option value="local" />
                <option value="UTC" />
                <option value="+08:00" />
              </datalist>
            </div>
            {mode === 'once' ? (
              <input
                type="datetime-local"
                aria-label="执行日期和时间"
                className="w-full rounded-md border border-[var(--border-primary)] p-2 text-sm"
                value={at}
                onChange={(e) => {
                  const time = e.target.value;
                  setAt(time);
                  const [year, month, day, hour, minute] = time.split(/[-T:]/).map(Number);
                  setForm({
                    ...form,
                    cron_expr: time ? `0 ${minute} ${hour} ${day} ${month} * ${year}` : '',
                  });
                }}
              />
            ) : mode === 'interval' ? (
              <select
                aria-label="间隔"
                value={form.cron_expr}
                onChange={(e) => setForm({ ...form, cron_expr: e.target.value })}
                className="w-full rounded-md border border-[var(--border-primary)] bg-[var(--bg-primary)] p-2 text-sm"
              >
                {[5, 10, 15, 20, 30].map((n) => (
                  <option key={n} value={`*/${n} * * * *`}>
                    每 {n} 分钟
                  </option>
                ))}
                <option value="0 * * * *">每小时整点</option>
                {[2, 3, 4, 6, 8, 12].map((n) => (
                  <option key={n} value={`0 */${n} * * *`}>
                    每 {n} 小时整点
                  </option>
                ))}
              </select>
            ) : (
              <>
                <input
                  type="text"
                  value={form.cron_expr}
                  onChange={(e) => setForm({ ...form, cron_expr: e.target.value })}
                  placeholder="Cron 表达式，例: */5 * * * *"
                  className="w-full rounded-lg border px-3 py-2 text-xs font-mono"
                  style={{ borderColor: s.border, background: s.bgInput, color: s.text }}
                />
                {/* Cron field labels */}
                <div className="flex gap-0 px-1">
                  {CRON_FIELDS.map((label) => (
                    <span
                      key={label}
                      className="flex-1 text-center text-[10px]"
                      style={{ color: s.textTer }}
                    >
                      {label}
                    </span>
                  ))}
                </div>
              </>
            )}
            {/* The backend owns cron weekday/timezone semantics and preview. */}
            {previewInput(mode, form.cron_expr, at, form.timezone) && (
              <div
                className="flex items-center gap-1.5 rounded-md px-2 py-1 text-[11px]"
                style={{
                  background: preview && !preview.valid ? 'rgba(239,68,68,0.08)' : s.bgHover,
                  color: preview && !preview.valid ? 'var(--color-error, #ef4444)' : s.textSec,
                }}
              >
                {previewing || !preview ? (
                  <>
                    <HelpCircle size={11} />
                    <span>正在校验计划与下次执行时间…</span>
                  </>
                ) : preview.valid ? (
                  <>
                    <Clock size={11} />
                    <span>
                      下次执行：{preview.next_run_local ?? preview.next_run}（
                      {preview.timezone_label}）
                    </span>
                  </>
                ) : (
                  <>
                    <AlertCircle size={11} />
                    <span>{preview.error ?? '无效的定时计划'}</span>
                  </>
                )}
              </div>
            )}
          </div>

          <textarea
            value={form.prompt}
            onChange={(e) => setForm({ ...form, prompt: e.target.value })}
            placeholder="执行的提示词 / Prompt"
            rows={3}
            className="w-full rounded-lg border px-3 py-2 text-xs"
            style={{ borderColor: s.border, background: s.bgInput, color: s.text }}
          />

          {!editing && (
            <NotificationPicker
              key={createWorkspaceId}
              workspace={createWorkspaceId}
              draft={notification}
              change={setNotification}
              disabled={submitting}
            />
          )}
          <button
            onClick={handleCreate}
            disabled={
              submitting ||
              (!editing && notification.channel !== 'manual' && !notification.choice) ||
              previewing ||
              (needsPreview && !preview?.valid) ||
              !form.name.trim() ||
              !form.prompt.trim() ||
              (editing ? editDraft === null : createSpec === null)
            }
            className="flex items-center gap-1.5 rounded-lg px-3 py-2 text-xs font-medium text-white transition-colors disabled:opacity-50"
            style={{ background: s.accent }}
          >
            <Plus size={12} />{' '}
            {submitting
              ? '保存中...'
              : editing
                ? '保存修改'
                : notification.channel === 'manual'
                  ? '保存为暂停任务'
                  : '创建任务'}
          </button>
        </div>
      )}

      {/* Task List */}
      {tasks.length === 0 ? (
        <p className="py-6 text-center text-xs" style={{ color: s.textTer }}>
          暂无定时任务，点击右上角 + 添加
        </p>
      ) : (
        <div className="space-y-2">
          {tasks.map((task) => {
            const enabled = task.status === 'enabled';
            const runResult = runResults[task.id];
            const receiptUnknown =
              task.recent_notification_run?.run_id !== undefined &&
              unknownRuns[task.id] === task.recent_notification_run.run_id;
            const badges = schedulerTaskBadges(task, receiptUnknown);
            return (
              <div
                key={task.id}
                className="rounded-lg border px-4 py-3 space-y-2"
                style={{ borderColor: s.border, background: s.bg }}
              >
                {/* Row 1: name + status badge + toggle */}
                <div className="flex items-center gap-2">
                  <span className="text-xs font-semibold flex-1 truncate" style={{ color: s.text }}>
                    {task.name}
                  </span>
                  <span
                    className="rounded-full px-2 py-0.5 text-[10px] font-medium"
                    style={{
                      background: enabled ? 'rgba(34,197,94,0.12)' : 'rgba(156,163,175,0.15)',
                      color: enabled ? 'var(--color-success, #22c55e)' : s.textTer,
                    }}
                  >
                    {enabled ? '启用' : '未启用'}
                  </span>
                  {badges.map((badge) => (
                    <span
                      key={badge}
                      data-scheduler-state={badge}
                      className="rounded-full px-2 py-0.5 text-[10px] font-medium"
                      style={{
                        background: 'rgba(245,158,11,0.14)',
                        color: 'var(--color-warning, #f59e0b)',
                      }}
                    >
                      {badge}
                    </span>
                  ))}
                  <button
                    onClick={() => handleToggle(task)}
                    disabled={busyTasks.has(task.id)}
                    className="transition-colors"
                    style={{ color: enabled ? 'var(--color-success, #22c55e)' : s.textTer }}
                    title={enabled ? '禁用' : '启用'}
                  >
                    {enabled ? <ToggleRight size={16} /> : <ToggleLeft size={16} />}
                  </button>
                </div>

                {/* Row 2: cron + description */}
                <div className="flex items-center gap-2 text-[11px]" style={{ color: s.textSec }}>
                  <code
                    className="rounded-md px-1.5 py-0.5 font-mono"
                    style={{ background: s.bgHover, color: s.text }}
                  >
                    {task.cron_expr}
                  </code>
                  <span style={{ color: s.textTer }}>→</span>
                  <span>{task.timezone_label}</span>
                </div>

                {/* Row 3: ID + times */}
                <div
                  className="flex flex-wrap items-center gap-x-4 gap-y-1 text-[10px]"
                  style={{ color: s.textTer }}
                >
                  <span>ID: {task.id.slice(0, 8)}</span>
                  <span>工作区: {workspaceLabel(task.workspace_id)}</span>
                  {task.last_run_at && (
                    <span className="flex items-center gap-1">
                      <Clock size={10} /> 上次: {new Date(task.last_run_at).toLocaleString()}
                    </span>
                  )}
                  {(task.next_run_local || task.next_run) && enabled && (
                    <span className="flex items-center gap-1">
                      <Clock size={10} /> 下次:{' '}
                      {task.next_run_local ?? new Date(task.next_run ?? '').toLocaleString()}
                    </span>
                  )}
                </div>

                {/* Row 4: prompt preview */}
                <p
                  className="text-[11px] line-clamp-2"
                  style={{ color: s.textSec }}
                  title={task.prompt}
                >
                  {task.prompt}
                </p>

                {/* Row 5: actions */}
                <div className="flex items-center gap-2 pt-1">
                  <button
                    aria-label={`编辑${task.name}`}
                    onClick={() => {
                      setEditing(task);
                      setMode(task.schedule_kind ?? 'cron');
                      setAt(originalAtValue(task));
                      setForm({
                        name: task.name,
                        cron_expr: task.cron_expr,
                        prompt: task.prompt,
                        timezone: task.timezone || 'local',
                      });
                      setSaveError(null);
                      setShowAdd(true);
                    }}
                  >
                    编辑
                  </button>
                  <button
                    onClick={() => handleRun(task)}
                    disabled={busyTasks.has(task.id)}
                    className="flex items-center gap-1 rounded-md px-2 py-1 text-[11px] font-medium transition-colors"
                    style={{
                      background: 'var(--action-run-bg)',
                      color: 'var(--action-run)',
                    }}
                  >
                    {busyTasks.has(task.id) && runResult?.pending ? (
                      <RefreshCw size={11} className="animate-spin" />
                    ) : (
                      <Play size={11} />
                    )}{' '}
                    手动运行
                  </button>
                  {confirmDelete === task.id ? (
                    <div className="flex items-center gap-1">
                      <span
                        className="text-[10px]"
                        style={{ color: 'var(--color-error, #ef4444)' }}
                      >
                        确认删除?
                      </span>
                      <button
                        onClick={() => handleDelete(task)}
                        disabled={busyTasks.has(task.id)}
                        className="rounded-md p-1 transition-colors"
                        style={{ color: 'var(--color-error, #ef4444)' }}
                      >
                        <CheckCircle2 size={12} />
                      </button>
                      <button
                        onClick={() => setConfirmDelete(null)}
                        className="rounded-md p-1 transition-colors"
                        style={{ color: s.textTer }}
                      >
                        <X size={12} />
                      </button>
                    </div>
                  ) : (
                    <button
                      onClick={() => setConfirmDelete(task.id)}
                      disabled={busyTasks.has(task.id)}
                      className="flex items-center gap-1 rounded-md px-2 py-1 text-[11px] transition-colors"
                      style={{ color: 'var(--color-error, #ef4444)' }}
                    >
                      <Trash2 size={11} /> 删除
                    </button>
                  )}
                </div>

                <WeixinNotificationConfiguration
                  task={task}
                  binding={task.binding}
                  onChanged={() => void fetchTasks()}
                  onObservation={(observation) => observeNotification(task.id, observation)}
                />

                {/* Run result */}
                {runResult && (
                  <div
                    className="mt-1 rounded-lg border p-2 text-[11px]"
                    style={{
                      borderColor: runResult.error ? 'rgba(239,68,68,0.3)' : s.border,
                      background: runResult.error ? 'rgba(239,68,68,0.05)' : s.bgCard,
                    }}
                  >
                    {runResult.pending && (
                      <div className="flex items-center gap-1.5" style={{ color: s.textSec }}>
                        <RefreshCw size={11} className="animate-spin" /> 运行中...
                      </div>
                    )}
                    {runResult.outcome_unknown && (
                      <p role="alert">结算未知；请读取原运行历史，勿直接重试。</p>
                    )}
                    {runResult.occurrence && (
                      <p>
                        执行：{runResult.occurrence.occurrence_id} · 定义{' '}
                        {runResult.occurrence.definition_id} · 尝试 {runResult.attempt_id}
                      </p>
                    )}
                    {runResult.run_lookup?.run && (
                      <SchedulerRunLink run={runResult.run_lookup.run} />
                    )}
                    {!runResult.pending && !runResult.run_lookup?.run && (
                      <p>尚无可定位的 TaskRun</p>
                    )}
                    {runResult.error && (
                      <div
                        className="flex items-start gap-1.5"
                        style={{ color: 'var(--color-error, #ef4444)' }}
                      >
                        <AlertCircle size={11} className="mt-0.5 flex-shrink-0" />
                        <pre className="whitespace-pre-wrap">{runResult.error}</pre>
                      </div>
                    )}
                    {runResult.result != null && (
                      <div className="space-y-1">
                        <div
                          className="flex items-center gap-1 font-medium"
                          style={{
                            color: runResult.success ? 'var(--color-success, #22c55e)' : s.textSec,
                          }}
                        >
                          <CheckCircle2 size={11} />{' '}
                          {runResult.success ? '运行完成' : '已返回执行内容，结算未确认'}
                        </div>
                        <pre
                          className="whitespace-pre-wrap text-[10px]"
                          style={{ color: s.textSec }}
                        >
                          {runResult.result.slice(0, 1000)}
                          {(runResult.result?.length ?? 0) > 1000 && '...'}
                        </pre>
                      </div>
                    )}
                  </div>
                )}

                {/* Last run result from DB */}
                {task.last_result && !runResult && (
                  <details className="text-[11px]">
                    <summary className="cursor-pointer" style={{ color: s.textTer }}>
                      上次运行结果
                    </summary>
                    <pre
                      className="mt-1 whitespace-pre-wrap rounded-md p-2 text-[10px]"
                      style={{ background: s.bgCard, color: s.textSec }}
                    >
                      {task.last_result.slice(0, 500)}
                    </pre>
                  </details>
                )}
              </div>
            );
          })}
        </div>
      )}
      <SchedulerHistory />
      <section
        className="space-y-2 border-t border-[var(--border-secondary)] pt-3"
        aria-label="独立后台任务设置"
      >
        <button
          type="button"
          className="text-xs font-medium"
          aria-expanded={backgroundOpen}
          onClick={() => setBackgroundOpen(!backgroundOpen)}
        >
          {backgroundOpen ? '▾' : '▸'} 后台任务通知
        </button>
        {backgroundOpen && (
          <>
            <p className="text-xs text-[var(--text-secondary)]">
              仅适用于非定时的后台任务。定时任务各自选择接收会话。
            </p>
            <WecomBackgroundNotification />
          </>
        )}
      </section>
    </div>
  );
}

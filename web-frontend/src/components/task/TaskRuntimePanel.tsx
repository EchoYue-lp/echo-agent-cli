//! 轻量运行与Goal呈现，不拥有图、节点或调度器。
import { useEffect, useMemo, useRef, useState } from 'react';
import { RefreshCw, Gauge, X, Play, Edit3, Trash2, AlertTriangle } from 'lucide-react';
import { WeixinNotificationResult } from '../scheduler/NotificationReceipt';
import { Card } from '../common/Card';
import { useTaskRuntimeStore, taskRuntimePresentation } from '../../stores/taskRuntimeStore';
import {
  useSubagentRunStore,
  type ExecutionEvent,
  type SubagentRunState,
} from '../../stores/subagentRunStore';
import type { RunContinuationState } from '../../generated';
import { isCanonicalUsageEvent } from '../compress/subagentUsage';
import { PAUSE_REASON_LABEL, taskRunFollowupNotice } from '../../lib/taskRunPresentation';
import { TODO_STATUS_LABEL } from '../../lib/conversationRuntimePresentation';
import type { TaskRunFollowupReceipt } from '../../api/endpoints';
import './TaskRuntimePanel.css';
export function taskTimestamp(value: string | null): string {
  if (!value) return '未记录';
  const date = new Date(value);
  return Number.isNaN(date.getTime()) ? value : date.toLocaleString();
}
type ContinuationBudget = Pick<
  RunContinuationState,
  'token_budget' | 'time_budget_seconds' | 'tokens_used' | 'time_used_seconds'
>;

function normalizedAmount(value: number): number {
  return Number.isFinite(value) ? Math.max(0, Math.floor(value)) : 0;
}

export function parseContinuationBudgetInput(value: string, label: string): number | null {
  const trimmed = value.trim();
  if (!trimmed) return null;
  const parsed = Number(trimmed);
  if (!Number.isSafeInteger(parsed) || parsed <= 0) {
    throw new Error(`${label}必须是正整数，留空表示不限`);
  }
  return parsed;
}

export function formatDurationSeconds(value: number): string {
  let remaining = normalizedAmount(value);
  const days = Math.floor(remaining / 86_400);
  remaining %= 86_400;
  const hours = Math.floor(remaining / 3_600);
  remaining %= 3_600;
  const minutes = Math.floor(remaining / 60);
  const seconds = remaining % 60;
  const parts: string[] = [];
  if (days > 0) parts.push(`${days} 天`);
  if (hours > 0) parts.push(`${hours} 小时`);
  if (minutes > 0) parts.push(`${minutes} 分钟`);
  if (seconds > 0 || parts.length === 0) parts.push(`${seconds} 秒`);
  return parts.join(' ');
}

function formatTokenCount(value: number): string {
  return normalizedAmount(value).toLocaleString('en-US');
}

function formatBudgetLine(
  label: string,
  used: number,
  budget: number | null | undefined,
  format: (value: number) => string
): string {
  const normalizedUsed = normalizedAmount(used);
  if (budget === null || budget === undefined) {
    return `${label}已用 ${format(normalizedUsed)} · 预算不限 · 剩余不限`;
  }
  const normalizedBudget = normalizedAmount(budget);
  const remaining = Math.max(0, normalizedBudget - normalizedUsed);
  return `${label}已用 ${format(normalizedUsed)} · 预算 ${format(normalizedBudget)} · 剩余 ${format(remaining)}`;
}

function isTaskRunFollowupReceipt(value: unknown): value is TaskRunFollowupReceipt {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return false;
  const receipt = value as Record<string, unknown>;
  if (receipt.kind !== 'followup_queued' || typeof receipt.previous_run_id !== 'string')
    return false;
  const delivery = receipt.delivery;
  if (!delivery || typeof delivery !== 'object' || Array.isArray(delivery)) return false;
  const fields = delivery as Record<string, unknown>;
  const durability = fields.durability;
  if (!durability || typeof durability !== 'object' || Array.isArray(durability)) return false;
  const status = (durability as Record<string, unknown>).status;
  return (
    typeof fields.message_id === 'string' &&
    fields.message_id.trim().length > 0 &&
    typeof fields.phase === 'string' &&
    typeof status === 'string'
  );
}

export function continuationBudgetLabels(continuation: ContinuationBudget): {
  tokens: string;
  time: string;
} {
  return {
    tokens: formatBudgetLine(
      'Token ',
      continuation.tokens_used,
      continuation.token_budget,
      formatTokenCount
    ),
    time: formatBudgetLine(
      '时间',
      continuation.time_used_seconds,
      continuation.time_budget_seconds,
      formatDurationSeconds
    ),
  };
}

function uniqueValues(values: Array<string | null | undefined>): string[] {
  return [...new Set(values.filter((value): value is string => Boolean(value && value.trim())))];
}

function num(value: number | undefined): number {
  return typeof value === 'number' && Number.isFinite(value) ? value : 0;
}

interface CacheUsageSummary {
  calls: number;
  missingUsage: number;
  inputTokens: number;
  outputTokens: number;
  totalTokens: number;
  cachedPromptTokens: number;
  cacheCreationPromptTokens: number;
  models: string[];
}

interface CacheDiagnostic {
  severity: 'good' | 'warn' | 'info';
  label: string;
  detail: string;
}

// Cache diagnostics now read from `usage` events emitted by the framework's
// DispatchLlmUsage (Phase 3a). These carry the full breakdown on the event
// top level — no more payload digging, and no thinking_end fallback needed
// (LlmUsage covers every model call).
function cacheUsageFromEvents(events: ExecutionEvent[]): CacheUsageSummary {
  const seenEventIds = new Set<string>();
  const usageEvents = events.filter((event) => {
    if (!isCanonicalUsageEvent(event)) return false;
    if (!event.usage_event_id) return true;
    if (seenEventIds.has(event.usage_event_id)) return false;
    seenEventIds.add(event.usage_event_id);
    return true;
  });
  const models = uniqueValues(usageEvents.map((e) => e.model));
  return usageEvents.reduce<CacheUsageSummary>(
    (summary, event) => {
      summary.calls += 1;
      if (event.usage_reported === false) {
        summary.missingUsage += 1;
      } else {
        const inputTokens = num(event.prompt_tokens);
        const outputTokens = num(event.completion_tokens);
        const totalTokens = num(event.total_tokens) || inputTokens + outputTokens;
        summary.inputTokens += inputTokens;
        summary.outputTokens += outputTokens;
        summary.totalTokens += totalTokens;
        summary.cachedPromptTokens += num(event.cached_prompt_tokens);
        summary.cacheCreationPromptTokens += num(event.cache_creation_prompt_tokens);
      }
      return summary;
    },
    {
      calls: 0,
      missingUsage: 0,
      inputTokens: 0,
      outputTokens: 0,
      totalTokens: 0,
      cachedPromptTokens: 0,
      cacheCreationPromptTokens: 0,
      models,
    }
  );
}

export function cacheUsageForRuns(runs: SubagentRunState[]): CacheUsageSummary {
  return cacheUsageFromEvents(runs.flatMap((run) => run.usageEvents ?? []));
}

function cacheReadRate(summary: CacheUsageSummary): number | null {
  if (summary.inputTokens <= 0) return null;
  return summary.cachedPromptTokens / summary.inputTokens;
}

function cacheDiagnostics(summary: CacheUsageSummary): CacheDiagnostic[] {
  if (summary.calls === 0) return [];
  const diagnostics: CacheDiagnostic[] = [];
  const rate = cacheReadRate(summary);

  if (summary.missingUsage > 0) {
    diagnostics.push({
      severity: 'warn',
      label: 'provider usage 缺失',
      detail: `${summary.missingUsage} 次 LLM 请求没有返回 usage 元数据，缓存命中率会被低估或无法判断。`,
    });
  }

  if (summary.models.length > 1) {
    diagnostics.push({
      severity: 'warn',
      label: '模型不一致',
      detail: `本次任务使用了 ${summary.models.length} 个模型。不同模型通常不会共享 provider prompt cache。`,
    });
  }

  if (
    rate != null &&
    summary.inputTokens > 0 &&
    summary.cachedPromptTokens === 0 &&
    summary.missingUsage < summary.calls
  ) {
    diagnostics.push({
      severity: 'warn',
      label: '没有 cache read',
      detail:
        'provider 已返回 usage，但 cached prompt tokens 为 0。优先检查 system prefix、tools 定义、subagent prompt 和动态上下文是否每轮变化。',
    });
  } else if (rate != null && rate < 0.2 && summary.inputTokens >= 1000) {
    diagnostics.push({
      severity: 'warn',
      label: 'cache read 偏低',
      detail: `当前 read rate ${(rate * 100).toFixed(1)}%。建议对比同模型同任务下的 system prefix、tools 顺序、cwd/记忆/hook 注入位置。`,
    });
  } else if (rate != null && rate >= 0.8) {
    diagnostics.push({
      severity: 'good',
      label: 'cache read 良好',
      detail: `当前 read rate ${(rate * 100).toFixed(1)}%，说明稳定前缀大概率已被 provider 复用。`,
    });
  }

  if (
    summary.cacheCreationPromptTokens > summary.cachedPromptTokens &&
    summary.cacheCreationPromptTokens > 0
  ) {
    diagnostics.push({
      severity: 'info',
      label: 'cache write 高于 read',
      detail:
        '本轮更多是在创建缓存而非读取缓存。连续重复同类任务时，如果 read 仍不升高，再检查前缀稳定性。',
    });
  }

  if (diagnostics.length === 0 && summary.calls > 0) {
    diagnostics.push({
      severity: 'info',
      label: '数据不足',
      detail:
        '当前 usage 数据不足以判断命中低的原因。重复同模型同提示词任务后再观察 cached tokens 和 read rate。',
    });
  }

  return diagnostics;
}

function diagnosticColor(severity: CacheDiagnostic['severity']): string {
  if (severity === 'good') return 'var(--color-success)';
  if (severity === 'warn') return 'var(--color-warning)';
  return 'var(--text-tertiary)';
}

export function CacheUsageCard({
  summary,
  compact = false,
}: {
  summary: CacheUsageSummary;
  compact?: boolean;
}) {
  if (summary.calls === 0) return null;
  const rate = cacheReadRate(summary);
  const diagnostics = cacheDiagnostics(summary);
  const valueClass = compact ? 'text-[11px]' : 'text-sm';
  const labelClass = compact ? 'text-[9px]' : 'text-[10px]';

  return (
    <Card variant="elevated" className={`bg-[var(--bg-secondary)] ${compact ? 'p-2' : 'p-3'}`}>
      <div className="mb-2 flex items-center justify-between gap-2">
        <div className="flex min-w-0 items-center gap-1.5">
          <Gauge size={compact ? 12 : 14} style={{ color: 'var(--accent)' }} />
          <span
            className={compact ? 'text-[10px] font-medium' : 'text-[12px] font-medium'}
            style={{ color: 'var(--text-primary)' }}
          >
            Token / Cache
          </span>
        </div>
        <span className="shrink-0 text-[9px]" style={{ color: 'var(--text-tertiary)' }}>
          {summary.calls} LLM call{summary.calls > 1 ? 's' : ''}
          {summary.missingUsage > 0 && (
            <span style={{ color: 'var(--color-warning)' }}> ({summary.missingUsage} 未上报)</span>
          )}
        </span>
      </div>
      <div className="grid grid-cols-3 gap-1.5">
        <MetricCell
          label="Input"
          value={summary.inputTokens.toLocaleString()}
          valueClass={valueClass}
          labelClass={labelClass}
        />
        <MetricCell
          label="Output"
          value={summary.outputTokens.toLocaleString()}
          valueClass={valueClass}
          labelClass={labelClass}
        />
        <MetricCell
          label="Cached"
          value={summary.cachedPromptTokens.toLocaleString()}
          valueClass={valueClass}
          labelClass={labelClass}
        />
        <MetricCell
          label="Cache write"
          value={summary.cacheCreationPromptTokens.toLocaleString()}
          valueClass={valueClass}
          labelClass={labelClass}
        />
        <MetricCell
          label="Read rate"
          value={rate == null ? 'unknown' : `${(rate * 100).toFixed(1)}%`}
          valueClass={valueClass}
          labelClass={labelClass}
        />
        <MetricCell
          label="Missing usage"
          value={summary.missingUsage.toLocaleString()}
          valueClass={valueClass}
          labelClass={labelClass}
        />
      </div>
      {summary.models.length > 0 && (
        <div
          className="mt-2 truncate text-[9px]"
          style={{ color: 'var(--text-tertiary)' }}
          title={summary.models.join(', ')}
        >
          model: {summary.models.join(', ')}
        </div>
      )}
      {summary.missingUsage > 0 && (
        <div className="mt-1 text-[9px] leading-snug" style={{ color: 'var(--color-warning)' }}>
          有 {summary.missingUsage} 次请求没有 provider usage 元数据；这些请求不会被计入缓存命中率。
        </div>
      )}
      {!compact && diagnostics.length > 0 && (
        <div className="mt-3 space-y-1.5">
          <div
            className="flex items-center gap-1 text-[10px] font-medium"
            style={{ color: 'var(--text-secondary)' }}
          >
            <AlertTriangle size={11} />
            缓存诊断
          </div>
          {diagnostics.map((diagnostic) => (
            <div
              key={`${diagnostic.label}:${diagnostic.detail}`}
              className="rounded-md px-2 py-1.5 text-[10px] leading-snug"
              style={{ background: 'var(--bg-hover)', color: 'var(--text-secondary)' }}
            >
              <div
                className="mb-0.5 font-medium"
                style={{ color: diagnosticColor(diagnostic.severity) }}
              >
                {diagnostic.label}
              </div>
              <div>{diagnostic.detail}</div>
            </div>
          ))}
        </div>
      )}
    </Card>
  );
}

function MetricCell({
  label,
  value,
  valueClass,
  labelClass,
}: {
  label: string;
  value: string;
  valueClass: string;
  labelClass: string;
}) {
  return (
    <div className="rounded-md px-2 py-1" style={{ background: 'var(--bg-primary)' }}>
      <div className={`${labelClass} truncate`} style={{ color: 'var(--text-tertiary)' }}>
        {label}
      </div>
      <div className={`${valueClass} truncate font-mono`} style={{ color: 'var(--text-primary)' }}>
        {value}
      </div>
    </div>
  );
}

const RUN_STATUS_LABEL: Record<string, string> = {
  pending: '待处理',
  running: '执行中',
  paused: '已暂停',
  interrupted: '已中断',
  cancelled: '已取消',
  failed: '失败',
  completed: '已完成',
};
export function progressWithoutSteps(status: string, reading: boolean): string {
  if (reading) return '正在读取任务记录。';
  return (
    (
      {
        completed: '本次运行已结束，可在对应对话中查看结果。',
        failed: '任务执行失败，可查看对应对话或运行记录。',
        cancelled: '任务已取消，本次运行已结束。',
        paused: '任务已暂停，原运行记录保留。',
        interrupted: '上次运行已中断；接续消息会进入原会话，旧运行保持中断。',
        running: '任务执行中，完成情况以运行记录为准。',
        pending: '等待任务开始执行。',
      } as Record<string, string>
    )[status] ?? '原运行状态待确认。'
  );
}
export function TaskRuntimePanel() {
  const store = useTaskRuntimeStore();
  const view = taskRuntimePresentation(store);
  const run = view.activeRun;
  const [goal, setGoal] = useState('');
  const [reason, setReason] = useState('用户更新目标');
  const [tokenBudget, setTokenBudget] = useState('');
  const [timeBudget, setTimeBudget] = useState('');
  const [notice, setNotice] = useState<string | null>(null);
  const [recoveryReasons, setRecoveryReasons] = useState<Record<string, string>>({});
  const [busy, setBusy] = useState(false);
  const action = useRef<symbol | null>(null);
  useEffect(
    () => () => {
      action.current = null;
    },
    []
  );
  const calls = useSubagentRunStore((state) => state.runs);
  const visibleCalls = useMemo(
    () =>
      Object.values(calls).filter(
        (call) => call.runId === run?.run_id && call.workspaceId === run.workspace_id
      ),
    [calls, run]
  );
  useEffect(() => {
    setGoal(run?.goal ?? '');
    setTokenBudget(view.continuation?.token_budget?.toString() ?? '');
    setTimeBudget(view.continuation?.time_budget_seconds?.toString() ?? '');
    setNotice(null);
    setRecoveryReasons({});
    action.current = null;
    setBusy(false);
  }, [
    run?.run_id,
    run?.goal,
    run?.goal_revision,
    store.taskScope?.workspaceGeneration,
    view.continuation?.token_budget,
    view.continuation?.time_budget_seconds,
  ]);
  if (!run) return null;
  const scope = store.taskScope;
  const target = {
    run_id: run.run_id,
    workspace_id: run.workspace_id,
    workspace_generation: scope?.workspaceId === run.workspace_id ? scope.workspaceGeneration : '',
  };
  const perform = async (work: () => Promise<unknown>) => {
    if (action.current || !target.workspace_generation) return;
    const token = Symbol('run-control');
    action.current = token;
    setBusy(true);
    setNotice(null);
    const owns = () =>
      action.current === token &&
      useTaskRuntimeStore.getState().taskScope?.workspaceId === target.workspace_id &&
      useTaskRuntimeStore.getState().taskScope?.workspaceGeneration ===
        target.workspace_generation &&
      taskRuntimePresentation(useTaskRuntimeStore.getState()).activeRun?.run_id === target.run_id;
    try {
      const result = await work();
      if (owns()) {
        if (result === undefined) {
          setNotice('请求未取得接纳回执，请核对当前运行。');
        } else if (isTaskRunFollowupReceipt(result)) {
          setNotice(taskRunFollowupNotice(result));
        } else {
          setNotice('请求已返回，状态以原运行记录为准。');
        }
      }
    } catch (error) {
      if (owns()) setNotice(error instanceof Error ? error.message : String(error));
    } finally {
      if (owns()) {
        action.current = null;
        setBusy(false);
      }
    }
  };
  const labels = view.continuation ? continuationBudgetLabels(view.continuation) : null;
  return (
    <section aria-label="目标运行" className="eko-task-runtime space-y-3">
      <header className="eko-task-run-summary">
        <h2>{run.goal}</h2>
        <p>
          {RUN_STATUS_LABEL[run.status] ?? run.status} · 更新于 {taskTimestamp(run.updated_at)}
        </p>
        <p className="eko-task-progress-unknown">
          {progressWithoutSteps(run.status, store.loadingRun)}
        </p>
      </header>
      {run.workspace_id === 'global' &&
        run.conversation_id.startsWith('background:') &&
        run.status === 'completed' && (
          <WeixinNotificationResult runId={run.run_id} hideUnconfigured />
        )}
      {view.error && <p role="alert">{view.error}</p>}
      {view.toolReadError && <p role="alert">原子工具摘要读取失败：{view.toolReadError}</p>}
      {notice && <p role="status">{notice}</p>}
      {view.pendingToolDetailKeys.length > 0 && (
        <p role="status">
          {view.pendingToolDetailKeys.length} 个工具调用尚无可读详情；保留原运行事件作为观察记录。
        </p>
      )}
      <div className="flex gap-2">
        {run.status === 'running' && (
          <button disabled={busy} onClick={() => void perform(() => store.pause(target))}>
            暂停
          </button>
        )}
        {run.status === 'paused' && (
          <button
            disabled={busy || view.recoveryBlockers.length > 0}
            onClick={() => void perform(() => store.resumeTaskRun(target))}
          >
            继续执行
          </button>
        )}
        {run.status === 'interrupted' && (
          <button
            disabled={busy || !target.workspace_generation}
            onClick={() => void perform(() => store.resumeTaskRun(target))}
          >
            <Play size={12} />
            在本会话接续
          </button>
        )}
        {['pending', 'running', 'paused'].includes(run.status) && (
          <button disabled={busy} onClick={() => void perform(() => store.cancel(target))}>
            取消
          </button>
        )}
        <button
          disabled={busy}
          onClick={() => void perform(() => store.refresh(run.workspace_id, run.run_id))}
        >
          <RefreshCw size={12} />
          刷新
        </button>
      </div>
      <section aria-label="工作安排">
        <h3>工作安排</h3>
        {view.todos.length ? (
          <ul>
            {view.todos.map((todo) => (
              <li key={todo.todo_id}>
                {TODO_STATUS_LABEL[todo.status]} · {todo.content}
              </li>
            ))}
          </ul>
        ) : (
          <p>当前页没有工作安排。</p>
        )}
        {view.nextTodoAfterId && (
          <button disabled={busy} onClick={() => void store.loadMoreWorkTodos()}>
            继续读取工作安排
          </button>
        )}
      </section>
      <section aria-label="Agent调用">
        <h3>Agent调用</h3>
        {view.invocations.map((call) => (
          <p key={call.execution_id}>
            {call.agent_role} · {call.status}
            {call.outcome ? ` · ${call.outcome}` : ''}
          </p>
        ))}
        {view.nextInvocationAfterId && (
          <button disabled={busy} onClick={() => void store.loadMoreAgentInvocations()}>
            继续读取Agent调用
          </button>
        )}
      </section>
      {view.recoveryBlockers.length > 0 && (
        <section aria-label="恢复阻塞">
          <p>请先检查原执行的实际效果；解除阻塞不会重放工具、继续运行或认定结果成功。</p>
          {view.recoveryBlockers.map((blocker) => {
            const key = JSON.stringify([
              run.run_id,
              blocker.execution_id,
              blocker.call_id,
              blocker.tool_name,
            ]);
            const checkedReason = recoveryReasons[key] ?? '';
            return (
              <div key={key} className="space-y-1">
                <p>
                  {blocker.execution_id ?? '执行身份未记录'} · {blocker.call_id ?? '工具调用未记录'}{' '}
                  · {blocker.tool_name ?? '原执行'} · {blocker.reason}
                </p>
                <label>
                  人工检查说明
                  <textarea
                    value={checkedReason}
                    disabled={busy || !target.workspace_generation}
                    onChange={(event) =>
                      setRecoveryReasons((previous) => ({ ...previous, [key]: event.target.value }))
                    }
                  />
                </label>
                <button
                  type="button"
                  disabled={busy || !target.workspace_generation || !checkedReason.trim()}
                  onClick={() =>
                    void perform(() =>
                      store.resolveRecoveryExecution(
                        blocker.execution_id ?? null,
                        blocker.call_id ?? null,
                        checkedReason,
                        target
                      )
                    )
                  }
                >
                  已检查，解除阻塞
                </button>
              </div>
            );
          })}
        </section>
      )}
      <details>
        <summary>目标与运行控制 · Goal r{run.goal_revision}</summary>
        {run.status === 'paused' && (
          <form
            onSubmit={(event) => {
              event.preventDefault();
              void perform(() => store.updateGoal(target, run.goal_revision, goal, reason));
            }}
          >
            <label>
              任务目标
              <textarea value={goal} onChange={(event) => setGoal(event.target.value)} />
            </label>
            <label>
              变更原因
              <input value={reason} onChange={(event) => setReason(event.target.value)} />
            </label>
            <button disabled={busy || !goal.trim() || !reason.trim()}>保存目标</button>
          </form>
        )}
        {labels && (
          <>
            <p>{labels.tokens}</p>
            <p>{labels.time}</p>
          </>
        )}
        {view.continuation?.pause && (
          <p>
            {PAUSE_REASON_LABEL[view.continuation.pause.reason] ?? view.continuation.pause.reason} ·{' '}
            {view.continuation.pause.detail}
          </p>
        )}
        {view.continuation && (
          <form
            onSubmit={(event) => {
              event.preventDefault();
              void perform(() =>
                store.updateContinuationBudgets(
                  target,
                  parseContinuationBudgetInput(tokenBudget, 'Token预算'),
                  parseContinuationBudgetInput(timeBudget, '时间预算')
                )
              );
            }}
          >
            <label>
              Token预算
              <input value={tokenBudget} onChange={(event) => setTokenBudget(event.target.value)} />
            </label>
            <label>
              时间预算（秒）
              <input value={timeBudget} onChange={(event) => setTimeBudget(event.target.value)} />
            </label>
            <button disabled={busy}>保存预算</button>
          </form>
        )}
        {view.backgroundCells.map((cell) => (
          <p key={cell.cell_id}>
            {cell.cell_id} · {cell.phase}
          </p>
        ))}
        <section aria-label="实际产物">
          {view.artifacts.map((artifact) => (
            <details key={artifact.id}>
              <summary>{artifact.title}</summary>
              <p>{artifact.path}</p>
              <pre>{JSON.stringify(artifact.metadata, null, 2)}</pre>
            </details>
          ))}
        </section>
        {view.hasMoreEvents ? (
          <p>执行记录未读完，用量汇总待确认。</p>
        ) : (
          <CacheUsageCard summary={cacheUsageForRuns(visibleCalls)} compact />
        )}
      </details>
    </section>
  );
}

export function InterruptPromptDialog() {
  const interruptPrompt = useTaskRuntimeStore((s) => s.interruptPrompt);
  const dismiss = useTaskRuntimeStore((s) => s.dismissInterruptPrompt);

  if (!interruptPrompt) return null;

  return (
    <div
      className="fixed inset-0 z-50 flex items-center justify-center"
      style={{ background: 'rgba(0,0,0,0.4)' }}
    >
      <div
        className="mx-4 w-full max-w-sm rounded-lg p-4 shadow-[var(--shadow-lg)]"
        style={{ background: 'var(--bg-primary)', border: '1px solid var(--border-primary)' }}
      >
        <div className="mb-3 flex items-center justify-between">
          <span className="text-sm font-medium" style={{ color: 'var(--text-primary)' }}>
            任务正在执行中
          </span>
          <button onClick={dismiss} className="rounded-md p-1 hover:bg-[var(--bg-hover)]">
            <X size={14} style={{ color: 'var(--text-tertiary)' }} />
          </button>
        </div>
        <p className="mb-1 text-xs" style={{ color: 'var(--text-secondary)' }}>
          当前有一个正在执行的目标运行：
        </p>
        <p className="mb-3 truncate text-xs font-medium" style={{ color: 'var(--text-primary)' }}>
          {interruptPrompt.goal}
        </p>
        <p className="mb-3 text-xs" style={{ color: 'var(--text-secondary)' }}>
          你想怎么处理？
        </p>
        <div className="flex flex-col gap-2">
          <button
            className="flex items-center gap-2 rounded-md px-3 py-2 text-xs hover:bg-[var(--bg-hover)]"
            style={{ border: '1px solid var(--border-primary)', color: 'var(--text-primary)' }}
            onClick={() => {
              void interruptPrompt.resolve('continue');
            }}
          >
            <Play size={12} /> 继续执行原目标
          </button>
          <button
            className="flex items-center gap-2 rounded-md px-3 py-2 text-xs hover:bg-[var(--bg-hover)]"
            style={{ border: '1px solid var(--border-primary)', color: 'var(--text-primary)' }}
            onClick={async () => {
              await interruptPrompt.resolve('edit');
            }}
          >
            <Edit3 size={12} /> 编辑目标后继续
          </button>
          <button
            className="flex items-center gap-2 rounded-md px-3 py-2 text-xs hover:bg-[var(--bg-hover)]"
            style={{ border: '1px solid var(--border-primary)', color: 'var(--color-error)' }}
            onClick={async () => {
              await interruptPrompt.resolve('cancel_and_start');
            }}
          >
            <Trash2 size={12} /> 取消原目标，开始新任务
          </button>
        </div>
      </div>
    </div>
  );
}

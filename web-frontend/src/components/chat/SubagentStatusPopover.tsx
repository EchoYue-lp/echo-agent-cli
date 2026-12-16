import { useEffect, useId, useRef, useState } from 'react';
import {
  AlertTriangle,
  Bot,
  CheckCircle2,
  ChevronDown,
  CircleDot,
  Loader2,
  XCircle,
} from 'lucide-react';
import type { SubagentStatus } from '../../stores/subagentRunStore';
import {
  SUBAGENT_PAGE_SIZE,
  sortSubagentRuns,
  subagentGroupOf,
  subagentHeaderLabel,
  type SubagentGroup,
  type SubagentRuntimeRecord,
  type SubagentScopeSummary,
} from '../../lib/conversationRuntimePresentation';

/**
 * 顶部子智能体摘要与弹层。
 *
 * 只做展示与导航：计数来自 `conversationRuntimePresentation`，点击某行用的也是
 * 既有上下文面板的精确 `(runId, subagentRunId)`，这里不复制任何执行控制。
 */

const GROUP_TITLE: Record<SubagentGroup, string> = {
  running: '运行中',
  attention: '需要关注',
  finished: '已结束',
  unknown: '其它',
};

const STATUS_TEXT: Record<SubagentStatus, string> = {
  accepted: '已接纳',
  paused: '已暂停',
  unknown: '状态待确认',
  interrupted: '已中断',
  rejected: '准入拒绝',

  running: '运行中',
  completed: '已完成',
  failed: '失败',
  cancelled: '已取消',
  timed_out: '超时',
};

function statusIcon(status: SubagentStatus) {
  switch (status) {
    case 'running':
      return <Loader2 size={12} className="animate-spin text-[var(--accent)]" aria-hidden="true" />;
    case 'completed':
      return <CheckCircle2 size={12} className="text-[var(--color-success)]" aria-hidden="true" />;
    case 'failed':
    case 'timed_out':
      return <XCircle size={12} className="text-[var(--color-error)]" aria-hidden="true" />;
    case 'cancelled':
      return <CircleDot size={12} className="text-[var(--text-tertiary)]" aria-hidden="true" />;
    default:
      return <CircleDot size={12} className="text-[var(--text-tertiary)]" aria-hidden="true" />;
  }
}

/** 只使用已有的 started/duration 事实；不为耗时另起计时器。 */
function durationText(record: SubagentRuntimeRecord): string | null {
  if (typeof record.durationMs === 'number' && Number.isFinite(record.durationMs)) {
    const seconds = Math.max(0, Math.round(record.durationMs / 1000));
    if (seconds < 60) return `${seconds} 秒`;
    const minutes = Math.floor(seconds / 60);
    const rest = seconds % 60;
    return rest === 0 ? `${minutes} 分钟` : `${minutes} 分 ${rest} 秒`;
  }
  return null;
}

function SubagentRow({
  record,
  precise,
  onOpen,
}: {
  record: SubagentRuntimeRecord;
  precise: boolean;
  onOpen: () => void;
}) {
  const unconfirmedRunning = record.status === 'running' && !precise;
  return (
    <li>
      <button
        type="button"
        onClick={onOpen}
        className="flex w-full items-start gap-2 rounded-md px-2 py-1.5 text-left transition-colors hover:bg-[var(--bg-hover)] focus-visible:ring-1 focus-visible:ring-[var(--accent)] focus-visible:outline-none"
      >
        <span className="mt-1 shrink-0">
          {unconfirmedRunning ? (
            <AlertTriangle size={12} className="text-[var(--color-warning)]" aria-hidden="true" />
          ) : (
            statusIcon(record.status)
          )}
        </span>
        <span className="min-w-0 flex-1">
          <span className="flex items-center gap-1.5">
            <span className="truncate text-[12px] text-[var(--text-primary)]">
              {record.agent || '子智能体'}
            </span>

            <span className="ml-auto shrink-0 text-[10px] text-[var(--text-tertiary)]">
              {unconfirmedRunning ? '运行状态待确认' : STATUS_TEXT[record.status]}
            </span>
          </span>
          {record.task && (
            <span className="mt-0.5 block truncate text-[11px] text-[var(--text-tertiary)]">
              {record.task}
            </span>
          )}
          {durationText(record) && (
            <span className="mt-0.5 block text-[10px] text-[var(--text-tertiary)]">
              耗时 {durationText(record)}
            </span>
          )}
        </span>
      </button>
    </li>
  );
}

export function SubagentStatusPopover({
  summary,
  runs,
  onOpenSubagent,
  disabled = false,
  history,
}: {
  summary: SubagentScopeSummary;
  runs: readonly SubagentRuntimeRecord[];
  onOpenSubagent: (runId: string, subagentRunId: string) => void;
  disabled?: boolean;
  history?: {
    state: 'idle' | 'loading' | 'failed' | 'loaded';
    hasMore: boolean;
    load: () => void;
  };
}) {
  const [open, setOpen] = useState(false);
  const [visibleCount, setVisibleCount] = useState(SUBAGENT_PAGE_SIZE);
  const rootRef = useRef<HTMLDivElement | null>(null);
  const triggerRef = useRef<HTMLButtonElement | null>(null);
  const panelId = useId();

  useEffect(() => {
    if (!open) return;
    const onPointerDown = (event: MouseEvent) => {
      if (rootRef.current && !rootRef.current.contains(event.target as Node)) setOpen(false);
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== 'Escape') return;
      setOpen(false);
      triggerRef.current?.focus();
    };
    document.addEventListener('mousedown', onPointerDown);
    document.addEventListener('keydown', onKeyDown);
    return () => {
      document.removeEventListener('mousedown', onPointerDown);
      document.removeEventListener('keydown', onKeyDown);
    };
  }, [open]);

  useEffect(() => {
    if (!open) setVisibleCount(SUBAGENT_PAGE_SIZE);
  }, [open]);

  const label =
    history?.state === 'idle'
      ? '子智能体'
      : (subagentHeaderLabel(summary) ?? (history ? '子智能体' : null));
  if (!label) return null;
  const incomplete = summary.readStatus === 'incomplete';
  const ordered = sortSubagentRuns(runs);
  const visible = ordered.slice(0, visibleCount);
  const groups: SubagentGroup[] = ['running', 'attention', 'finished', 'unknown'];

  return (
    <div ref={rootRef} className="relative shrink-0">
      <button
        ref={triggerRef}
        type="button"
        aria-expanded={open}
        aria-controls={open ? panelId : undefined}
        aria-haspopup="dialog"
        disabled={disabled}
        onClick={() => {
          if (!open && (history?.state === 'idle' || history?.state === 'failed')) history.load();
          setOpen(!open);
        }}
        className="flex h-7 max-w-[220px] items-center gap-1 rounded-md px-1.5 text-[11px] text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] focus-visible:ring-1 focus-visible:ring-[var(--accent)] focus-visible:outline-none disabled:opacity-40"
        title={label}
      >
        {incomplete ? (
          <AlertTriangle
            size={13}
            className="shrink-0 text-[var(--color-warning)]"
            aria-hidden="true"
          />
        ) : (
          <Bot size={13} className="shrink-0" aria-hidden="true" />
        )}
        <span className="truncate @max-[560px]:hidden">{label}</span>
        <ChevronDown size={12} className="shrink-0 opacity-70" aria-hidden="true" />
      </button>
      {open && (
        <div
          id={panelId}
          role="dialog"
          aria-label="子智能体运行状态"
          className="absolute right-0 top-full z-40 mt-1 w-[320px] max-w-[calc(100vw-24px)] rounded-lg border border-[var(--border-primary)] bg-[var(--bg-primary)] p-1.5 shadow-lg"
        >
          {(history?.state === 'loading' || (!history && summary.readStatus === 'loading')) && (
            <p className="px-2 py-3 text-center text-[11px] text-[var(--text-tertiary)]">
              正在读取子智能体记录…
            </p>
          )}
          {history?.state === 'failed' && (
            <button
              type="button"
              className="w-full px-2 py-2 text-left text-xs"
              onClick={history.load}
            >
              重试读取子智能体记录
            </button>
          )}
          {incomplete && (!history || history.state === 'loaded') && (
            <p className="mb-1 rounded-md bg-[var(--color-warning-bg)] px-2 py-1 text-[11px] text-[var(--color-warning-text)]">
              子智能体状态不完整，以下为已知记录
              {summary.reasons.length > 0 && `：${summary.reasons.join('；')}`}
            </p>
          )}
          {(history
            ? history.state === 'loaded' && !history.hasMore
            : summary.readStatus !== 'loading') &&
            ordered.length === 0 && (
              <p className="px-2 py-3 text-center text-[11px] text-[var(--text-tertiary)]">
                当前会话还没有子智能体记录
              </p>
            )}
          <div className="max-h-[min(360px,50vh)] overflow-y-auto">
            {groups.map((group) => {
              const rows = visible.filter((record) => subagentGroupOf(record) === group);
              if (rows.length === 0) return null;
              return (
                <section key={group} className="mb-1">
                  <h3 className="px-2 py-1 text-[10px] font-medium text-[var(--text-tertiary)]">
                    {group === 'running' && !summary.precise ? '状态待确认' : GROUP_TITLE[group]}
                  </h3>
                  <ul className="space-y-0.5">
                    {rows.map((record) => (
                      <SubagentRow
                        key={`${record.runId}\u0000${record.subagentRunId}`}
                        record={record}
                        precise={summary.precise}
                        onOpen={() => {
                          setOpen(false);
                          onOpenSubagent(record.runId, record.subagentRunId);
                        }}
                      />
                    ))}
                  </ul>
                </section>
              );
            })}
          </div>
          {ordered.length > visible.length && (
            <button
              type="button"
              onClick={() => setVisibleCount((count) => count + SUBAGENT_PAGE_SIZE)}
              className="mt-1 w-full rounded-md px-2 py-1 text-[11px] text-[var(--text-secondary)] hover:bg-[var(--bg-hover)] focus-visible:ring-1 focus-visible:ring-[var(--accent)] focus-visible:outline-none"
            >
              显示更多（剩余 {ordered.length - visible.length}）
            </button>
          )}
          {history?.state === 'loaded' && history.hasMore && (
            <button
              type="button"
              className="w-full px-2 py-2 text-left text-xs"
              onClick={history.load}
            >
              读取更多子智能体记录
            </button>
          )}
        </div>
      )}
    </div>
  );
}

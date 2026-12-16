import { memo, type ReactNode, useEffect, useState } from 'react';
import { AlertTriangle, ChevronDown, ChevronRight, ListTree } from 'lucide-react';

interface ExecutionProcessGroupProps {
  completed: boolean;
  /** 展示知识：历史覆盖不完整；不代表 TaskRun 未完成或失败。 */
  unrestored?: boolean;
  /** Known failed tool executions remain visible when the process is collapsed. */
  toolFailureCount?: number;
  /** 只统计实际已恢复、可展示的活动行。 */
  activityCount?: number;
  /** 仅在没有活动计数时使用的补充说明。 */
  statusLabel?: string;
  onToggle?: (expanded: boolean) => void;
  children: ReactNode;
}

/**
 * 运行中直接展示逐项活动行；整轮最终正文发布后，才把同一份平铺列表收成一行。
 *
 * 折叠摘要只统计真实已恢复的行，并且不使用勾选图标冒充 TaskRun 成功：
 * “最终结果已发布”不等于整个运行结束。
 */
export const ExecutionProcessGroup = memo(function ExecutionProcessGroup({
  completed,
  unrestored = false,
  toolFailureCount = 0,
  activityCount,
  statusLabel = '已完成',
  onToggle,
  children,
}: ExecutionProcessGroupProps) {
  const [completedExpanded, setCompletedExpanded] = useState(false);

  useEffect(() => {
    if (completed) setCompletedExpanded(false);
  }, [completed]);

  if (!completed) return <>{children}</>;

  const summary = unrestored
    ? activityCount
      ? `已恢复 ${activityCount} 项 · 部分记录未恢复`
      : '历史执行状态未恢复'
    : onToggle && !activityCount
      ? '执行过程'
      : activityCount != null
        ? `执行过程 · ${activityCount} 项活动`
        : `执行过程 ${statusLabel}`;

  return (
    <div className="my-0.5 min-w-0">
      <button
        type="button"
        onClick={() => {
          const expanded = !completedExpanded;
          setCompletedExpanded(expanded);
          onToggle?.(expanded);
        }}
        className="flex min-h-7 w-full min-w-0 items-center gap-1.5 py-0.5 text-left text-[12px] text-[var(--text-tertiary)]"
        aria-expanded={completedExpanded}
        aria-label={completedExpanded ? '折叠执行过程' : '展开执行过程'}
      >
        {completedExpanded ? <ChevronDown size={11} /> : <ChevronRight size={11} />}
        {unrestored || toolFailureCount > 0 ? (
          <AlertTriangle
            size={12}
            className={`shrink-0 ${toolFailureCount > 0 ? 'text-[var(--color-error)]' : 'text-[var(--color-warning)]'}`}
          />
        ) : (
          <ListTree size={12} className="shrink-0" />
        )}
        <span>{summary}</span>
        {toolFailureCount > 0 && (
          <span className="text-[10px] text-[var(--color-error)]">
            {toolFailureCount} 个工具失败
          </span>
        )}
      </button>

      {completedExpanded && <div className="mt-1 min-w-0">{children}</div>}
    </div>
  );
});

import { useEffect, useRef, useState } from 'react';
import { ChevronDown, ChevronRight, ListTodo } from 'lucide-react';
import type { TodoItem, TodoStatus } from '../../generated';
import {
  TASK_PAGE_SIZE,
  TODO_STATUS_LABEL,
  taskProgressSegments,
  type ConversationTaskProgress,
} from '../../lib/conversationRuntimePresentation';
import { useElementWidth } from '../../hooks/useElementWidth';

/**
 * 输入框上方的任务条。
 *
 * 默认折叠，只展示非零统计；展开后仍是同一份 canonical Todo 集合，点击行只是
 * 请求打开既有任务详情，不复制任务编辑、重试或跳过。数量多时按页渲染并在限定
 * 高度内滚动，保证输入框、停止按钮和 HITL 始终可达。
 */

const NARROW_WIDTH = 560;

function statusTone(status: TodoStatus): string {
  switch (status) {
    case 'running':
      return 'text-[var(--accent)]';
    case 'completed':
      return 'text-[var(--color-success)]';
    case 'failed':
    case 'timed_out':
      return 'text-[var(--color-error)]';
    case 'blocked':
      return 'text-[var(--color-warning)]';
    default:
      return 'text-[var(--text-tertiary)]';
  }
}

export function TaskProgressStrip({
  progress,
  todos,
  onLocateTask,
}: {
  progress: ConversationTaskProgress;
  todos: readonly TodoItem[];
  onLocateTask: (taskId: string) => void;
}) {
  const [expanded, setExpanded] = useState(false);
  const [visibleCount, setVisibleCount] = useState(TASK_PAGE_SIZE);
  const sectionRef = useRef<HTMLElement | null>(null);
  const width = useElementWidth(sectionRef);
  const compact = width > 0 && width < NARROW_WIDTH;

  useEffect(() => {
    if (!expanded) setVisibleCount(TASK_PAGE_SIZE);
  }, [expanded]);
  // 版本错配或计划消失时收起，避免展开面板指向已经不存在的计划。
  useEffect(() => {
    if (progress.state !== 'ready') setExpanded(false);
  }, [progress.state]);

  if (progress.state === 'hidden') return null;

  const scopedTodos = todos.slice();
  const visibleTodos = scopedTodos.slice(0, visibleCount);
  const segments = taskProgressSegments(progress.counts, { compact });

  return (
    <section
      ref={sectionRef}
      className="mb-1 w-full text-xs"
      aria-label="当前任务进度"
      data-state={progress.state}
    >
      <div className="flex items-center gap-2">
        <span className="flex shrink-0 items-center gap-1 text-[var(--text-tertiary)]">
          <ListTodo size={12} aria-hidden="true" />
          任务
        </span>
        {progress.state === 'generating' && (
          <span className="min-w-0 flex-1 truncate text-[var(--text-tertiary)]">
            任务计划生成中
          </span>
        )}
        {progress.state === 'stale' && (
          <span className="min-w-0 flex-1 truncate text-[var(--color-warning)]">
            目标已更新，计划待同步
          </span>
        )}
        {progress.state === 'no-plan' && (
          <span className="min-w-0 flex-1 truncate text-[var(--text-tertiary)]">
            当前目标还没有可用计划
          </span>
        )}
        {progress.state === 'ready' && (
          <span className="min-w-0 flex-1 truncate text-[var(--text-secondary)]">
            {segments.map((segment, index) => (
              <span key={segment.status}>
                {index > 0 && <span className="mx-1 text-[var(--text-tertiary)]">·</span>}
                <span
                  className={segment.status === 'attention' ? 'text-[var(--color-warning)]' : ''}
                >
                  {segment.count} {segment.label}
                </span>
              </span>
            ))}
            {segments.length === 0 && '暂无任务'}
          </span>
        )}
        {progress.state === 'ready' && (
          <button
            type="button"
            onClick={() => setExpanded((value) => !value)}
            aria-expanded={expanded}
            aria-controls={expanded ? 'task-progress-list' : undefined}
            className="flex shrink-0 items-center gap-0.5 text-[var(--text-tertiary)] hover:text-[var(--text-primary)] focus-visible:ring-1 focus-visible:ring-[var(--accent)] focus-visible:outline-none"
          >
            {expanded ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
            {expanded ? '收起' : '展开'}
          </button>
        )}
      </div>
      {expanded && progress.state === 'ready' && (
        <div
          id="task-progress-list"
          className="mt-1 overflow-y-auto rounded-md border border-[var(--border-secondary)] bg-[var(--bg-secondary)]"
          style={{ maxHeight: 'min(240px, 30vh)' }}
        >
          <ul className="divide-y divide-[var(--border-secondary)]">
            {visibleTodos.map((todo) => (
              <li key={todo.id}>
                <button
                  type="button"
                  onClick={() => onLocateTask(todo.task_id)}
                  className="flex w-full items-center gap-2 px-2 py-1.5 text-left hover:bg-[var(--bg-hover)] focus-visible:ring-1 focus-visible:ring-[var(--accent)] focus-visible:outline-none"
                >
                  <span className={`shrink-0 ${statusTone(todo.status)}`}>
                    {TODO_STATUS_LABEL[todo.status]}
                  </span>
                  <span className="min-w-0 flex-1 truncate text-[var(--text-secondary)]">
                    {todo.title}
                  </span>
                  {todo.owner_agent && (
                    <span className="max-w-[120px] shrink-0 truncate text-[10px] text-[var(--text-tertiary)]">
                      {todo.owner_agent}
                    </span>
                  )}
                </button>
              </li>
            ))}
          </ul>
          {scopedTodos.length > visibleTodos.length && (
            <button
              type="button"
              onClick={() => setVisibleCount((count) => count + TASK_PAGE_SIZE)}
              className="w-full px-2 py-1 text-[var(--text-tertiary)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
            >
              显示更多（剩余 {scopedTodos.length - visibleTodos.length}）
            </button>
          )}
        </div>
      )}
    </section>
  );
}

import { useEffect, useState } from 'react';
import { ChevronDown, ChevronRight, ListTodo } from 'lucide-react';
import type { WorkTodo } from '../../types/ordinaryWork';
import type { WorkTodoStatus } from '../../lib/workArrangementPresentation';
import {
  TASK_PAGE_SIZE,
  TODO_STATUS_LABEL,
  taskProgressSegments,
  type ConversationTaskProgress,
} from '../../lib/conversationRuntimePresentation';

/**
 * 输入框上方的任务条。
 *
 * 默认折叠，只展示非零统计；展开后仍是同一份 canonical Todo 集合，点击行只是
 * 请求打开既有任务详情，不复制任务编辑、重试或跳过。数量多时按页渲染并在限定
 * 高度内滚动，保证输入框、停止按钮和 HITL 始终可达。
 */

function statusTone(status: WorkTodoStatus): string {
  switch (status) {
    case 'in_progress':
      return 'text-[var(--accent)]';
    case 'completed':
      return 'text-[var(--color-success)]';
    default:
      return 'text-[var(--text-tertiary)]';
  }
}

export function TaskProgressStrip({
  progress,
  todos,
  onMore,
}: {
  progress: ConversationTaskProgress;
  todos: readonly WorkTodo[];
  onMore?: () => void;
}) {
  const [expanded, setExpanded] = useState(false);
  const [visibleCount, setVisibleCount] = useState(TASK_PAGE_SIZE);

  useEffect(() => {
    if (!expanded) setVisibleCount(TASK_PAGE_SIZE);
  }, [expanded]);
  // 来源未就绪时收起，避免展示不属于当前运行的工作安排。
  useEffect(() => {
    if (!['ready', 'incomplete'].includes(progress.state)) setExpanded(false);
  }, [progress.state]);

  if (progress.state === 'hidden') return null;

  const scopedTodos = todos.slice();
  const visibleTodos = scopedTodos.slice(0, visibleCount);
  const segments = taskProgressSegments(progress.counts);

  return (
    <section className="mb-1 w-full text-xs" aria-label="当前工作安排" data-state={progress.state}>
      <div className="flex items-center gap-2">
        <span className="flex shrink-0 items-center gap-1 text-[var(--text-tertiary)]">
          <ListTodo size={12} aria-hidden="true" />
          工作安排
        </span>
        {['ready', 'incomplete'].includes(progress.state) && (
          <span className="min-w-0 flex-1 truncate text-[var(--text-secondary)]">
            {segments.map((segment, index) => (
              <span key={segment.status}>
                {index > 0 && <span className="mx-1 text-[var(--text-tertiary)]">·</span>}
                <span className="">
                  {segment.count} {segment.label}
                </span>
              </span>
            ))}
            {segments.length === 0 && '当前页没有工作项'}
            {progress.state === 'incomplete' && <span> · 仅当前已读页</span>}
          </span>
        )}
        {['ready', 'incomplete'].includes(progress.state) && (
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
      {expanded && ['ready', 'incomplete'].includes(progress.state) && (
        <div
          id="task-progress-list"
          className="mt-1 overflow-y-auto rounded-md border border-[var(--border-secondary)] bg-[var(--bg-secondary)]"
          style={{ maxHeight: 'min(240px, 30vh)' }}
        >
          <ul className="divide-y divide-[var(--border-secondary)]">
            {visibleTodos.map((todo) => (
              <li key={todo.todo_id}>
                <div className="flex w-full items-center gap-2 px-2 py-1.5 text-left hover:bg-[var(--bg-hover)] focus-visible:ring-1 focus-visible:ring-[var(--accent)] focus-visible:outline-none">
                  <span className={`shrink-0 ${statusTone(todo.status)}`}>
                    {TODO_STATUS_LABEL[todo.status]}
                  </span>
                  <span className="min-w-0 flex-1 truncate text-[var(--text-secondary)]">
                    {todo.content}
                  </span>
                </div>
              </li>
            ))}
          </ul>
          {progress.state === 'incomplete' && (
            <button type="button" onClick={onMore}>
              继续读取工作安排
            </button>
          )}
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

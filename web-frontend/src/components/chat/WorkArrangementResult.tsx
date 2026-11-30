import type { ToolExecution } from '../../types/api';
import {
  parseWorkArrangementResult,
  type WorkTodoStatus,
  type WorkArrangementView,
} from '../../lib/workArrangementPresentation';

interface WorkArrangementResultProps {
  tool: ToolExecution;
  json: string | null;
  deferred: boolean;
  loading: boolean;
  error: string | null;
  onRead: () => void;
}

const progressLabels: Record<WorkTodoStatus, string> = {
  pending: '待处理',
  in_progress: '进行中',
  completed: '已勾选完成',
};

/** 工具返回的只读工作安排；没有任务完成、发送就绪或 HITL 的状态写入口。 */
export function WorkArrangementResult({
  tool,
  json,
  deferred,
  loading,
  error,
  onRead,
}: WorkArrangementResultProps) {
  if (!json)
    return (
      <section aria-label="工作安排" className="mb-3 space-y-1 text-[12px]">
        <p className="text-[var(--text-secondary)]">工作安排尚未读取。</p>
        {deferred && (
          <button type="button" disabled={loading} onClick={onRead}>
            {loading ? '正在读取工作安排…' : '读取工作安排'}
          </button>
        )}
        {error && <p role="status">{error}</p>}
      </section>
    );
  let view: WorkArrangementView | null;
  try {
    view = parseWorkArrangementResult(json, tool);
  } catch {
    view = null;
  }
  if (!view) return <p role="status">工作安排结果尚未核对；保留原始工具记录。</p>;
  return (
    <section aria-label="工作安排" className="mb-3 space-y-2 text-[12px]">
      <div className="text-[var(--text-secondary)]">工作安排</div>
      <p className="text-[var(--text-tertiary)]">
        模型维护的工作进度；Agent 调用和正式任务以各自结果为准。
      </p>
      {view.items.length === 0 ? (
        <p>本页没有工作项。</p>
      ) : (
        <ul className="space-y-2">
          {view.items.map((item) => (
            <li key={item.todo_id} className="flex items-start gap-2">
              <span className="shrink-0 text-[var(--text-tertiary)]">
                {progressLabels[item.status]}
              </span>
              <span className="min-w-0 whitespace-pre-wrap break-words text-[var(--text-secondary)]">
                {item.content}
              </span>
            </li>
          ))}
        </ul>
      )}
      {view.nextAfterId !== null && (
        <p className="text-[var(--text-tertiary)]">还有后续工作项，本次仅显示已读取的一页。</p>
      )}
    </section>
  );
}

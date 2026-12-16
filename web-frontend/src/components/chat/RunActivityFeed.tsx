import { useTaskRuntimeStore } from '../../stores/taskRuntimeStore';
import { goalActivities, goalActivitySummary } from '../../lib/runActivityPresentation';
import { ActivityRow } from './ActivityRow';

/**
 * 运行级活动区域。
 *
 * 目标更新由 GUI 运行 API 提交，通常没有聊天 journal cursor。这类事实不能
 * 按时间戳插进“最近一条助手轮次”，因此单独放在同一主栏并明确标注归属的
 * 运行与“轮次位置未记录”，只展示当前已加载且 scope 校验通过的原事件。
 */
export function RunActivityFeed({
  targetScope,
}: {
  targetScope: { workspaceId: string; conversationId: string | null };
}) {
  const run = useTaskRuntimeStore((state) => state.activeRun);
  const projection = useTaskRuntimeStore((state) => state.goalActivityProjection);
  const events = useTaskRuntimeStore((state) => state.events);
  const hasMore = useTaskRuntimeStore((state) => state.hasMoreEvents);
  const error = useTaskRuntimeStore((state) => state.error);
  if (
    !run ||
    run.workspace_id !== targetScope.workspaceId ||
    run.conversation_id !== targetScope.conversationId
  )
    return null;
  const belongs = projection.runId === run.run_id;
  const goals = goalActivities(belongs ? projection.events : events, run.run_id);
  const incomplete = hasMore || (belongs && projection.truncated) || Boolean(error);
  if (goals.length === 0 && !incomplete) return null;
  return (
    <section className="mt-2 min-w-0 space-y-1" aria-label="运行活动 · 轮次位置未记录">
      <p className="break-all text-[11px] leading-5 text-[var(--text-tertiary)]">
        运行活动 · 轮次位置未记录 · 运行 {run.run_id}
      </p>
      {incomplete && (
        <p role="status" className="text-xs text-[var(--color-warning)]">
          {belongs && projection.truncated
            ? '较早目标记录未完整保留'
            : hasMore
              ? '运行活动尚未读取完整'
              : '运行活动读取失败'}
        </p>
      )}
      {hasMore && (
        <button
          type="button"
          className="text-xs underline"
          onClick={() => void useTaskRuntimeStore.getState().refresh(run.workspace_id, run.run_id)}
        >
          加载更多运行活动
        </button>
      )}
      {goals.map((activity) => (
        <ActivityRow
          key={activity.key}
          kind="goal"
          summary={goalActivitySummary(activity)}
          title={[activity.goal, activity.reason].filter(Boolean).join(' · ')}
        />
      ))}
    </section>
  );
}

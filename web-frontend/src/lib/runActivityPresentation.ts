// 运行级活动的纯投影。
//
// 这些事实来自 TaskRuntime 自己的事件序列，和聊天 journal 属于不同序列域：
// 只有事件本身带聊天 cursor 时才能进入对应轮次；否则由调用方放在明确标注
// “轮次位置未记录”的运行活动区域，绝不按时间戳或相邻消息猜位置。
import type { RuntimeTaskEvent } from '../generated';
import { previewText } from './activityPresentation';

export interface GoalActivity {
  key: string;
  /** 原 `new_goal_revision`；缺失时保持 null，不按当前版本补造。 */
  revision: number | null;
  /** 原事件的 reason 原文（有界预览）。 */
  reason: string;
  /** 新目标的公开预览。 */
  goal: string;
  timestamp: string;
}

function text(value: unknown): string {
  return typeof value === 'string' ? value : '';
}

function safeRevision(value: unknown): number | null {
  return typeof value === 'number' && Number.isSafeInteger(value) && value >= 0 ? value : null;
}

/**
 * 只把已记录的 `RunGoalUpdated` 事实投影成目标活动。
 *
 * 本地“更新目标”文字、失败回执或未提交草稿不会出现在这里：唯一来源是
 * 原运行事件，它本身已经代表一次成功提交。
 */
export function goalActivities(events: readonly RuntimeTaskEvent[], runId: string): GoalActivity[] {
  const activities: GoalActivity[] = [];
  for (const event of events) {
    if (event.run_id !== runId) continue;
    if (event.event_type !== 'run_goal_updated') continue;
    const payload =
      event.payload && typeof event.payload === 'object'
        ? (event.payload as Record<string, unknown>)
        : {};
    activities.push({
      key: `goal:${event.run_id}:${event.seq}`,
      revision: safeRevision(payload.new_goal_revision),
      reason: previewText(text(payload.reason), 96),
      goal: previewText(text(payload.new_goal), 96),
      timestamp: event.timestamp,
    });
  }
  return activities;
}

/** 目标活动行的固定描述：版本来自原事件，缺版本时不补造。 */
export function goalActivitySummary(activity: GoalActivity): string {
  return activity.revision == null ? '目标已更新' : `目标已更新 · 第 ${activity.revision} 版`;
}

/** 只保留有界的目标事实，不能用会被普通token/工具事件挤掉的调试尾窗代替。 */
export interface GoalActivityProjection {
  runId: string | null;
  events: RuntimeTaskEvent[];
  truncated: boolean;
}

export function mergeGoalActivityProjection(
  previous: GoalActivityProjection | undefined,
  incoming: readonly RuntimeTaskEvent[],
  runId: string | null
): GoalActivityProjection {
  const sameRun = previous?.runId === runId;
  const known = new Map((sameRun ? previous.events : []).map((event) => [event.seq, event]));
  for (const event of incoming) {
    if (event.run_id === runId && event.event_type === 'run_goal_updated')
      known.set(event.seq, event);
  }
  const events = [...known.values()].sort((a, b) =>
    BigInt(a.seq) < BigInt(b.seq) ? -1 : BigInt(a.seq) > BigInt(b.seq) ? 1 : 0
  );
  return {
    runId,
    events: events.slice(-128),
    truncated: (sameRun && previous.truncated) || events.length > 128,
  };
}

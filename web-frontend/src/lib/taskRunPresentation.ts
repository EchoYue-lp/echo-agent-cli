import type { RunPauseReason, TaskRun } from '../generated';

/** 只读来源标签：命名空间由 EKO 的渠道/occurrence 入口拥有，不改变 Run 状态。 */
export function taskRunSourceLabel(run: Pick<TaskRun, 'conversation_id'>): string {
  if (run.conversation_id.startsWith('channel:')) return 'IM';
  if (run.conversation_id.startsWith('cron:')) return '定时';
  return '对话';
}

/** 暂停原因的单一文案来源；Goal 条与任务面板共用，避免两处口径不同。 */
export const PAUSE_REASON_LABEL: Record<RunPauseReason, string> = {
  user: '用户暂停',
  needs_input: '等待补充信息',
  approval: '等待确认',
  boot_recovery: '启动恢复',
  usage_limit: '用量限制',
  token_budget: 'Token 预算已耗尽',
  time_budget: '时间预算已耗尽',
  repeated_blocker: '连续受阻',
  indeterminate_side_effect: '副作用状态待确认',
  provider_unavailable: '模型服务暂不可用',
};

export interface GoalControlAvailability {
  enabled: boolean;
  /** 不可用时给用户看的原因；可用时为 null。 */
  reason: string | null;
}

/** 暂停只是发出信号：只有原运行确认进入 paused 才能显示"恢复"。 */
export function goalPauseAvailability(run: Pick<TaskRun, 'status'>): GoalControlAvailability {
  switch (run.status) {
    case 'running':
    case 'pending':
      return { enabled: true, reason: null };
    case 'paused':
      return { enabled: false, reason: '当前目标已暂停' };
    case 'failed':
      return { enabled: false, reason: '原运行已失败，请在任务详情中处理' };
    default:
      return { enabled: false, reason: '当前目标已结束' };
  }
}

/**
 * 恢复的可用性。
 *
 * 已知仍在结算的子执行、活动轮次或命令单元先等结算：此时恢复会被原 controller
 * 拒绝，提前放行只会让用户看到无意义的失败。执行配置本身（是否需要计划）不在
 * 前端判断，交由原 resume 分流裁决。
 */
export function goalResumeAvailability(input: {
  status: TaskRun['status'];
  unsettledSubagents: number;
  activeTurn: boolean;
  runningCells: number;
}): GoalControlAvailability {
  if (input.status === 'failed') {
    return { enabled: false, reason: '原运行已失败，请在任务详情中处理' };
  }
  if (input.status !== 'paused') {
    return { enabled: false, reason: '当前目标仍在运行' };
  }
  if (input.unsettledSubagents > 0) {
    return { enabled: false, reason: `等待 ${input.unsettledSubagents} 个子智能体结算` };
  }
  if (input.activeTurn) return { enabled: false, reason: '等待运行结算' };
  if (input.runningCells > 0) return { enabled: false, reason: '等待命令单元结算' };
  return { enabled: true, reason: null };
}

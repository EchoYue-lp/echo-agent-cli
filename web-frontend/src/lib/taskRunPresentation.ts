import type { RunPauseReason, TaskRun } from '../generated';
import type { TaskRunFollowupReceipt } from '../api/endpoints';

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
  reason: string | null;
}

export function goalPauseAvailability(run: Pick<TaskRun, 'status'>): GoalControlAvailability {
  switch (run.status) {
    case 'running':
    case 'pending':
      return { enabled: true, reason: null };
    case 'paused':
    case 'interrupted':
      return { enabled: false, reason: '当前运行已结束或暂停' };
    case 'failed':
      return { enabled: false, reason: '原运行已失败，请在任务详情中处理' };
    default:
      return { enabled: false, reason: '当前运行已结束' };
  }
}

export function goalResumeAvailability(input: {
  status: TaskRun['status'];
  unsettledSubagents: number;
  activeTurn: boolean;
  runningCells: number;
}): GoalControlAvailability {
  if (input.status === 'failed' || input.status === 'interrupted')
    return {
      enabled: false,
      reason:
        input.status === 'interrupted'
          ? '原运行已中断，接续工作将建立新运行'
          : '原运行已失败，请在任务详情中处理',
    };
  if (input.status !== 'paused') return { enabled: false, reason: '当前运行尚未暂停' };
  if (input.unsettledSubagents > 0)
    return { enabled: false, reason: `等待 ${input.unsettledSubagents} 个子智能体结算` };
  if (input.activeTurn) return { enabled: false, reason: '等待当前轮次结束' };
  if (input.runningCells > 0) return { enabled: false, reason: '等待命令单元结束' };
  return { enabled: true, reason: null };
}

export function taskRunFollowupNotice(receipt: TaskRunFollowupReceipt): string {
  const delivery = receipt.delivery;
  const durability = delivery.durability;
  const durabilityLabel =
    durability.status === 'degraded'
      ? `${durability.status}：${durability.error}`
      : durability.status;
  const admission = delivery.duplicate ? '接续消息已存在' : '接续消息已接纳';
  return `${admission}：${delivery.message_id}（阶段 ${delivery.phase}，耐久性 ${durabilityLabel}）。原运行保持中断。`;
}

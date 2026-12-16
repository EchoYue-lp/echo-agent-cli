import type { SubagentStatus } from '../stores/subagentRunStore';

export function statusLabel(status: SubagentStatus): string {
  switch (status) {
    case 'accepted':
      return '已接纳';
    case 'paused':
      return '已暂停';
    case 'unknown':
      return '状态待确认';
    case 'interrupted':
      return '已中断';
    case 'rejected':
      return '准入拒绝';
    case 'running':
      return '运行中';
    case 'completed':
      return '已完成';
    case 'failed':
      return '失败';
    case 'cancelled':
      return '已取消';
    case 'timed_out':
      return '已超时';
  }
}

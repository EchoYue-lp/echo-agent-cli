import { describe, expect, it } from 'vitest';
import {
  PAUSE_REASON_LABEL,
  goalPauseAvailability,
  goalResumeAvailability,
  taskRunFollowupNotice,
} from './taskRunPresentation';

describe('Run pause reason labels', () => {
  it('covers the current pause reasons without deriving run completion or resume eligibility', () => {
    expect(Object.keys(PAUSE_REASON_LABEL).sort()).toEqual(
      [
        'approval',
        'boot_recovery',
        'indeterminate_side_effect',
        'needs_input',
        'provider_unavailable',
        'repeated_blocker',
        'time_budget',
        'token_budget',
        'usage_limit',
        'user',
      ].sort()
    );
    expect(PAUSE_REASON_LABEL.user).toBe('用户暂停');
  });

  it('distinguishes a deduplicated follow-up and preserves its delivery receipt', () => {
    expect(
      taskRunFollowupNotice({
        kind: 'followup_queued',
        previous_run_id: 'old-run',
        delivery: {
          message_id: 'existing-message',
          target: { workspace_id: 'workspace', conversation_id: 'conversation' },
          phase: 'mailbox_accepted',
          outcome: null,
          drained: false,
          reason: null,
          persisted_at: '2026-11-17T10:00:00Z',
          duplicate: true,
          durability: { status: 'degraded', error: 'sync failed' },
        },
      })
    ).toContain(
      '接续消息已存在：existing-message（阶段 mailbox_accepted，耐久性 degraded：sync failed）。原运行保持中断。'
    );
  });

  it('allows resuming only a still-live paused run without active work', () => {
    expect(goalPauseAvailability({ status: 'running' }).enabled).toBe(true);
    expect(goalPauseAvailability({ status: 'interrupted' }).enabled).toBe(false);
    expect(
      goalResumeAvailability({
        status: 'paused',
        unsettledSubagents: 0,
        activeTurn: false,
        runningCells: 0,
      }).enabled
    ).toBe(true);
    expect(
      goalResumeAvailability({
        status: 'failed',
        unsettledSubagents: 0,
        activeTurn: false,
        runningCells: 0,
      })
    ).toEqual({ enabled: false, reason: '原运行已失败，请在任务详情中处理' });
    expect(
      goalResumeAvailability({
        status: 'interrupted',
        unsettledSubagents: 0,
        activeTurn: false,
        runningCells: 0,
      })
    ).toEqual({ enabled: false, reason: '原运行已中断，接续工作将建立新运行' });
  });
});

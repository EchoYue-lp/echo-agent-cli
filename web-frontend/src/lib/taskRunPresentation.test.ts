import { describe, expect, it } from 'vitest';
import {
  PAUSE_REASON_LABEL,
  goalPauseAvailability,
  goalResumeAvailability,
} from './taskRunPresentation';

describe('Goal 控制资格', () => {
  it('运行中可暂停，暂停后不再提供暂停', () => {
    expect(goalPauseAvailability({ status: 'running' })).toEqual({ enabled: true, reason: null });
    expect(goalPauseAvailability({ status: 'pending' }).enabled).toBe(true);
    expect(goalPauseAvailability({ status: 'paused' })).toEqual({
      enabled: false,
      reason: '当前目标已暂停',
    });
  });

  it('失败与已结束的 run 说明原因而不是静默禁用', () => {
    expect(goalPauseAvailability({ status: 'failed' })).toEqual({
      enabled: false,
      reason: '原运行已失败，请在任务详情中处理',
    });
    expect(goalPauseAvailability({ status: 'completed' }).reason).toBe('当前目标已结束');
  });

  it('只有确认暂停且没有未结算执行时才能恢复', () => {
    expect(
      goalResumeAvailability({
        status: 'paused',
        unsettledSubagents: 0,
        activeTurn: false,
        runningCells: 0,
      })
    ).toEqual({ enabled: true, reason: null });
    expect(
      goalResumeAvailability({
        status: 'running',
        unsettledSubagents: 0,
        activeTurn: false,
        runningCells: 0,
      }).reason
    ).toBe('当前目标仍在运行');
  });

  it('未结算的子执行、活动轮次和命令单元分别阻止恢复', () => {
    expect(
      goalResumeAvailability({
        status: 'paused',
        unsettledSubagents: 2,
        activeTurn: false,
        runningCells: 0,
      })
    ).toEqual({ enabled: false, reason: '等待 2 个子智能体结算' });
    expect(
      goalResumeAvailability({
        status: 'paused',
        unsettledSubagents: 0,
        activeTurn: true,
        runningCells: 0,
      }).reason
    ).toBe('等待运行结算');
    expect(
      goalResumeAvailability({
        status: 'paused',
        unsettledSubagents: 0,
        activeTurn: false,
        runningCells: 1,
      }).reason
    ).toBe('等待命令单元结算');
  });

  it('暂停原因文案覆盖全部枚举值', () => {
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
});

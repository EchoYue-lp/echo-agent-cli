import { describe, expect, it } from 'vitest';
import {
  progressWithoutSteps,
  parseContinuationBudgetInput,
  continuationBudgetLabels,
  formatDurationSeconds,
} from './TaskRuntimePanel';
describe('continuation budget presentation', () => {
  it('parses positive budgets and treats blank input as unbounded', () => {
    expect(parseContinuationBudgetInput(' 120000 ', 'Token 预算')).toBe(120_000);
    expect(parseContinuationBudgetInput('', '时间预算')).toBeNull();
    expect(() => parseContinuationBudgetInput('0', '时间预算')).toThrow(
      '时间预算必须是正整数，留空表示不限'
    );
    expect(() => parseContinuationBudgetInput('1.5', 'Token 预算')).toThrow(
      'Token 预算必须是正整数，留空表示不限'
    );
  });

  it('shows used, budget, and remaining values for both limits', () => {
    expect(
      continuationBudgetLabels({
        token_budget: 100_000,
        tokens_used: 12_000,
        time_budget_seconds: 7_200,
        time_used_seconds: 90,
      })
    ).toEqual({
      tokens: 'Token 已用 12,000 · 预算 100,000 · 剩余 88,000',
      time: '时间已用 1 分钟 30 秒 · 预算 2 小时 · 剩余 1 小时 58 分钟 30 秒',
    });
  });

  it('clamps exhausted budgets at zero remaining', () => {
    expect(
      continuationBudgetLabels({
        token_budget: 1_000,
        tokens_used: 1_200,
        time_budget_seconds: 60,
        time_used_seconds: 90,
      })
    ).toEqual({
      tokens: 'Token 已用 1,200 · 预算 1,000 · 剩余 0',
      time: '时间已用 1 分钟 30 秒 · 预算 1 分钟 · 剩余 0 秒',
    });
  });

  it('makes unlimited budgets explicit', () => {
    expect(
      continuationBudgetLabels({
        token_budget: null,
        tokens_used: 42,
        time_budget_seconds: null,
        time_used_seconds: 3_661,
      })
    ).toEqual({
      tokens: 'Token 已用 42 · 预算不限 · 剩余不限',
      time: '时间已用 1 小时 1 分钟 1 秒 · 预算不限 · 剩余不限',
    });
    expect(formatDurationSeconds(Number.NaN)).toBe('0 秒');
  });
});

describe('轻量运行完成表达', () => {
  it.each([
    ['completed', '本次运行已结束，可在对应对话中查看结果。'],
    ['failed', '任务执行失败，可查看对应对话或运行记录。'],
    ['cancelled', '任务已取消，本次运行已结束。'],
    ['paused', '任务已暂停，原运行记录保留。'],
    ['interrupted', '上次运行已中断；接续消息会进入原会话，旧运行保持中断。'],
    ['running', '任务执行中，完成情况以运行记录为准。'],
    ['pending', '等待任务开始执行。'],
  ])('按原%s状态表达结果且不要求计划', (status, text) => {
    expect(progressWithoutSteps(status, false)).toBe(text);
    expect(progressWithoutSteps(status, true)).toBe('正在读取任务记录。');
  });
});

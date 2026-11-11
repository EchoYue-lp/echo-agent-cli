import { describe, expect, it } from 'vitest';
import type { RuntimeTaskEvent } from '../generated';
import {
  goalActivities,
  goalActivitySummary,
  mergeGoalActivityProjection,
} from './runActivityPresentation';

function event(
  seq: string,
  event_type: RuntimeTaskEvent['event_type'],
  payload: unknown,
  run_id = 'run-1'
): RuntimeTaskEvent {
  return {
    seq,
    run_id,
    task_id: null,
    step_id: null,
    event_type,
    payload,
    timestamp: '2026-01-01T00:00:00Z',
  };
}

describe('goalActivities', () => {
  it('projects only recorded RunGoalUpdated facts of the exact run', () => {
    const activities = goalActivities(
      [
        event('1', 'run_goal_updated', {
          new_goal_revision: 2,
          new_goal: '让登录更安全',
          reason: '用户调整范围',
        }),
        event('2', 'run_goal_updated', { new_goal_revision: 9 }, 'other-run'),
        event('3', 'task_completed', { new_goal_revision: 4 }),
        event('4', 'run_goal_updated', null),
      ],
      'run-1'
    );
    expect(activities).toHaveLength(2);
    expect(activities[0]).toMatchObject({
      revision: 2,
      goal: '让登录更安全',
      reason: '用户调整范围',
    });
    // 非对象 payload 不补造版本或正文。
    expect(activities[1]).toMatchObject({ revision: null, goal: '', reason: '' });
  });

  it('keeps a missing revision missing instead of reading the current TaskRun version', () => {
    const [activity] = goalActivities([event('1', 'run_goal_updated', { new_goal: 'x' })], 'run-1');
    expect(activity?.revision).toBeNull();
    expect(goalActivitySummary(activity!)).toBe('目标已更新');
  });

  it('formats the fixed version summary from the original revision', () => {
    expect(
      goalActivitySummary({ key: 'k', revision: 3, reason: '', goal: '', timestamp: '' })
    ).toBe('目标已更新 · 第 3 版');
  });

  it('bounds long goal and reason previews', () => {
    const [activity] = goalActivities(
      [
        event('1', 'run_goal_updated', {
          new_goal_revision: 1,
          new_goal: '目标'.repeat(100),
          reason: '理由'.repeat(100),
        }),
      ],
      'run-1'
    );
    expect(Array.from(activity?.goal ?? '').length).toBe(97);
    expect(activity?.goal.endsWith('…')).toBe(true);
  });
});

it('retains Goal facts across hundreds of ordinary events and deduplicates replay', () => {
  const goal = event('1', 'run_goal_updated', { new_goal_revision: 2 });
  const initial = mergeGoalActivityProjection(undefined, [goal], 'run-1');
  const noise = Array.from({ length: 700 }, (_, i) => event(String(i + 2), 'note', {}));
  const refreshed = mergeGoalActivityProjection(initial, [...noise, goal], 'run-1');
  expect(refreshed.events).toEqual([goal]);
  expect(refreshed.truncated).toBe(false);
  expect(mergeGoalActivityProjection(refreshed, [], 'other-run').events).toEqual([]);
});

it('reports an actual bounded Goal-prefix loss instead of claiming complete history', () => {
  const goals = Array.from({ length: 130 }, (_, i) => event(String(i + 1), 'run_goal_updated', {}));
  const result = mergeGoalActivityProjection(undefined, goals, 'run-1');
  expect(result.events).toHaveLength(128);
  expect(result.truncated).toBe(true);
  expect(mergeGoalActivityProjection(result, [], 'run-1').truncated).toBe(true);
});

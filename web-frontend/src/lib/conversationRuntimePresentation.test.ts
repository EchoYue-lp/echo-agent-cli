import { describe, expect, it } from 'vitest';
import type { PlanRevision, TaskRun, TodoItem, TodoStatus } from '../generated';
import {
  conversationTaskProgress,
  countTodos,
  emptyTodoCounts,
  planMatchesGoal,
  readScopeKey,
  runningSubagentsForRun,
  scopeSubagentRuns,
  sortSubagentRuns,
  subagentGroupOf,
  subagentHeaderLabel,
  summarizeSubagents,
  taskProgressSegments,
  type RuntimePresentationScope,
  type SubagentRuntimeRecord,
} from './conversationRuntimePresentation';

const scope: RuntimePresentationScope = {
  workspaceId: 'ws',
  workspaceGeneration: 'gen-1',
  conversationId: 'conv-1',
};

function run(overrides: Partial<TaskRun> = {}): TaskRun {
  return {
    run_id: 'run-1',
    workspace_id: 'ws',
    conversation_id: 'conv-1',
    root_message_id: 'msg-1',
    domain_profile: 'General',
    domain_binding: null,
    status: 'running',
    goal: '完成本次重构',
    goal_revision: 2,
    goal_sha256: 'sha-goal-2',
    plan_id: 'plan-1',
    route: 'task',
    attended_mode: 'Attended',
    created_at: '2026-11-10T01:00:00Z',
    updated_at: '2026-11-10T01:00:00Z',
    ...overrides,
  } as TaskRun;
}

function plan(overrides: Partial<PlanRevision> = {}): PlanRevision {
  return {
    plan_id: 'plan-1',
    run_id: 'run-1',
    revision: 1,
    domain_profile: 'General',
    domain_binding: null,
    goal_revision: 2,
    goal_sha256: 'sha-goal-2',
    assumptions: [],
    risks: [],
    execution_mode: 'Sequential',
    tasks: [],
    ...overrides,
  } as PlanRevision;
}

function todo(id: string, status: TodoStatus, runId = 'run-1'): TodoItem {
  return {
    id,
    run_id: runId,
    task_id: `task-${id}`,
    title: `任务 ${id}`,
    status,
    retry_count: 0,
    max_retries: 1,
    owner_agent: null,
    started_at: null,
    completed_at: null,
    summary: null,
  };
}

function subagent(overrides: Partial<SubagentRuntimeRecord> = {}): SubagentRuntimeRecord {
  return {
    subagentRunId: 'run-1:task-a:1:1',
    runId: 'run-1',
    workspaceId: 'ws',
    conversationId: 'conv-1',
    status: 'running',
    agent: 'coder',
    startedAt: 1_000,
    ...overrides,
  };
}

describe('读取范围', () => {
  it('只统计当前工作区与当前会话的执行实例', () => {
    const records = [
      subagent(),
      subagent({ subagentRunId: 'other-conv', conversationId: 'conv-2' }),
      subagent({ subagentRunId: 'other-ws', workspaceId: 'ws-2' }),
      // Fork 继承来的记录没有本会话身份，不能计入也不能成为控制对象
      subagent({ subagentRunId: 'fork-import', conversationId: undefined }),
      subagent({ subagentRunId: '' }),
    ];
    expect(scopeSubagentRuns(records, scope).map((item) => item.subagentRunId)).toEqual([
      'run-1:task-a:1:1',
    ]);
  });

  it('没有会话时不统计任何记录', () => {
    expect(scopeSubagentRuns([subagent()], { ...scope, conversationId: null })).toEqual([]);
  });

  it('同一执行实例重复投递只算一次', () => {
    const records = [subagent(), subagent({ startedAt: 2_000 })];
    expect(scopeSubagentRuns(records, scope)).toHaveLength(1);
  });

  it('scope key 区分 generation 与会话', () => {
    expect(readScopeKey(scope)).toBe(JSON.stringify(['ws', 'gen-1', 'conv-1']));
    expect(readScopeKey({ ...scope, conversationId: null })).toBe(
      JSON.stringify(['ws', 'gen-1', null])
    );
  });
});

describe('子智能体摘要', () => {
  it('按执行实例统计运行中，不把重试折叠成一个', () => {
    const records = [
      subagent({ subagentRunId: 'run-1:task-a:1:1', status: 'running', startedAt: 1 }),
      subagent({ subagentRunId: 'run-1:task-a:1:2', status: 'running', startedAt: 2 }),
      subagent({ subagentRunId: 'run-1:task-b:1:1', status: 'completed', startedAt: 3 }),
    ];
    const summary = summarizeSubagents(records, scope, { status: 'complete' });
    expect(summary.running).toBe(2);
    expect(summary.finished).toBe(1);
    expect(summary.total).toBe(3);
    expect(summary.precise).toBe(true);
  });

  it('读取完整且无记录时隐藏入口', () => {
    const summary = summarizeSubagents([], scope, { status: 'complete' });
    expect(subagentHeaderLabel(summary)).toBeNull();
  });

  it('读取中显示同步中，不显示精确数量', () => {
    const summary = summarizeSubagents([subagent()], scope, { status: 'loading' });
    expect(subagentHeaderLabel(summary)).toBe('子智能体同步中');
    expect(summary.precise).toBe(false);
  });

  it('读取不完整时优先报状态不完整，即使本地仍有 running 记录', () => {
    const summary = summarizeSubagents([subagent()], scope, {
      status: 'incomplete',
      reasons: ['历史记录缺少展示补充'],
    });
    expect(subagentHeaderLabel(summary)).toBe('子智能体状态不完整');
    expect(summary.reasons).toEqual(['历史记录缺少展示补充']);
  });

  it('只有已结束记录时显示已结束', () => {
    const records = [subagent({ status: 'completed' })];
    const summary = summarizeSubagents(records, scope, { status: 'complete' });
    expect(subagentHeaderLabel(summary)).toBe('子智能体：已结束');
  });

  it('事件缺口使计数不再精确但仍可见', () => {
    const records = [subagent({ status: 'completed', events: [{ event: 'subagent_stream_gap' }] })];
    const summary = summarizeSubagents(records, scope, { status: 'complete' });
    expect(summary.precise).toBe(false);
    expect(summary.hasStreamGap).toBe(true);
    expect(summary.reasons).toContain('子智能体事件流存在缺口');
  });

  it('按目标 run 统计仍在结算的执行实例', () => {
    const records = [
      subagent({ status: 'running' }),
      subagent({ subagentRunId: 'run-1:task-a:1:1-done', status: 'completed' }),
      subagent({ subagentRunId: 'run-2:x', runId: 'run-2', status: 'running' }),
    ];
    expect(runningSubagentsForRun(records, scope, 'run-1')).toBe(1);
  });

  it('分组与排序把运行中放在最前', () => {
    const records = [
      subagent({ subagentRunId: 'done', status: 'completed', startedAt: 30 }),
      subagent({ subagentRunId: 'fail', status: 'failed', startedAt: 20 }),
      subagent({ subagentRunId: 'live', status: 'running', startedAt: 10 }),
    ];
    expect(records.map(subagentGroupOf)).toEqual(['finished', 'attention', 'running']);
    expect(sortSubagentRuns(records).map((item) => item.subagentRunId)).toEqual([
      'live',
      'fail',
      'done',
    ]);
  });
});

describe('任务进度', () => {
  it('没有运行时隐藏任务条', () => {
    expect(conversationTaskProgress(null, null, []).state).toBe('hidden');
  });

  it('普通对话轮次没有正式计划时不伪造任务列表', () => {
    const conversationRun = run({ route: 'conversation', plan_id: null });
    expect(conversationTaskProgress(conversationRun, null, []).state).toBe('hidden');
  });

  it('正式任务尚无计划时显示计划生成中', () => {
    const taskRun = run({ plan_id: null });
    expect(conversationTaskProgress(taskRun, null, []).state).toBe('generating');
  });

  it('计划与 Goal 版本不一致时不给旧完成率', () => {
    const stale = conversationTaskProgress(run(), plan({ goal_revision: 1 }), [
      todo('a', 'completed'),
    ]);
    expect(stale.state).toBe('stale');
    expect(stale.total).toBe(0);
    expect(stale.counts.completed).toBe(0);
  });

  it('其余运行时统计本 run 的 canonical Todo', () => {
    const progress = conversationTaskProgress(run(), plan(), [
      todo('a', 'completed'),
      todo('b', 'running'),
      todo('c', 'blocked'),
      todo('d', 'pending'),
      todo('other-run', 'completed', 'run-2'),
    ]);
    expect(progress.state).toBe('ready');
    expect(progress.total).toBe(4);
    expect(progress.counts).toEqual({
      ...emptyTodoCounts(),
      completed: 1,
      running: 1,
      blocked: 1,
      pending: 1,
    });
  });

  it('已结束的 run 不显示任务条', () => {
    expect(conversationTaskProgress(run({ status: 'completed' }), plan(), []).state).toBe('hidden');
  });

  it('Goal 三个版本字段同时参与匹配', () => {
    const taskRun = run();
    expect(planMatchesGoal(taskRun, plan())).toBe(true);
    expect(planMatchesGoal(taskRun, plan({ goal_sha256: 'other' }))).toBe(false);
    expect(planMatchesGoal(taskRun, plan({ run_id: 'run-2' }))).toBe(false);
    expect(planMatchesGoal(null, plan())).toBe(false);
  });

  it('折叠统计只列非零项，窄屏把异常合并为需关注', () => {
    const counts = { ...emptyTodoCounts(), completed: 2, running: 2, blocked: 1, failed: 1 };
    expect(taskProgressSegments(counts)).toEqual([
      { status: 'completed', label: '已完成', count: 2 },
      { status: 'running', label: '进行中', count: 2 },
      { status: 'blocked', label: '阻塞', count: 1 },
      { status: 'failed', label: '失败', count: 1 },
    ]);
    expect(taskProgressSegments(counts, { compact: true })).toEqual([
      { status: 'completed', label: '已完成', count: 2 },
      { status: 'running', label: '进行中', count: 2 },
      { status: 'attention', label: '需关注', count: 2 },
    ]);
  });

  it('异常状态永远不计入已完成', () => {
    const counts = countTodos([
      todo('a', 'completed'),
      todo('b', 'failed'),
      todo('c', 'timed_out'),
      todo('d', 'skipped'),
    ]);
    expect(counts.completed).toBe(1);
    expect(counts.failed + counts.timed_out + counts.skipped).toBe(3);
    expect(taskProgressSegments(counts, { compact: true })).toEqual([
      { status: 'completed', label: '已完成', count: 1 },
      { status: 'skipped', label: '已跳过', count: 1 },
      { status: 'attention', label: '需关注', count: 2 },
    ]);
  });
});

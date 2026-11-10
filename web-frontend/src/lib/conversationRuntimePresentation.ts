/**
 * 当前会话运行状态的唯一展示口径。
 *
 * 顶部子智能体摘要与底部任务条都从这里取数，避免两个组件各自解析 store 后
 * 出现"同一会话两个数字"。本文件只做纯计算，不持有状态、不订阅、不发请求：
 *
 * - 范围：只认当前 ProductDataScope（workspace + product_data_generation）与
 *   当前会话 id；右栏正在查看的历史 run（historySnapshot）不改变这里。
 * - 子智能体按执行实例计数（`run_id + subagent_run_id`）。重试会产生新的
 *   attempt，因此不能套用"按 task 取 latest"的详情 helper，否则仍在结算的
 *   旧 attempt 会被隐藏。
 * - 任务统计只认与当前 Goal 版本一致的 plan；版本不一致时给出"待同步"而不是
 *   展示旧计划的完成率。
 * - 读取完整性由冷恢复的展示补充决定，不完整时只能报"状态不完整"，不允许
 *   退化成精确 0 或把未见到记录说成从未启动。
 */

import type { PlanRevision, SubagentStatus, TaskRun, TodoItem, TodoStatus } from '../generated';

/** 当前会话的展示范围；conversationId 为 null 表示尚未落在任何会话上。 */
export interface RuntimePresentationScope {
  workspaceId: string;
  workspaceGeneration: string;
  conversationId: string | null;
}

/**
 * 读取完整性。`loading` 表示首次读取尚未准入；`incomplete` 表示来源冲突、
 * 补充缺失或前缀不完整，此时计数只能当作"已知记录"。
 */
export type RuntimeReadStatus = 'loading' | 'complete' | 'incomplete';

/** 读取范围身份：冷恢复绑定与组件订阅共用的唯一 key。 */
export function readScopeKey(scope: RuntimePresentationScope): string {
  return JSON.stringify([scope.workspaceId, scope.workspaceGeneration, scope.conversationId]);
}

/** 子智能体展示所需的最小字段集；SubagentRunState 结构上满足它。 */
export interface SubagentRuntimeRecord {
  subagentRunId: string;
  runId: string;
  workspaceId?: string;
  conversationId?: string;
  status: SubagentStatus;
  taskId?: string;
  /** 父侧任务摘要；弹层用它说明这次执行在做什么。 */
  task?: string;
  agent?: string;
  attempt?: number;
  startedAt: number;
  durationMs?: number;
  /** 已观测的缺口不能因有界事件列表截断而被遗忘。 */
  hasStreamGap?: boolean;
  events?: readonly { event: string }[];
}

/** Todo 状态的中文口径，与设计文档"任务条"一节逐项对应。 */
export const TODO_STATUS_LABEL: Record<TodoStatus, string> = {
  pending: '待处理',
  running: '进行中',
  blocked: '阻塞',
  completed: '已完成',
  failed: '失败',
  cancelled: '已取消',
  timed_out: '超时',
  skipped: '已跳过',
};

/** 异常状态：不参与"已完成"，窄屏可合并为"需关注"。 */
const ATTENTION_TODO_STATUSES: TodoStatus[] = ['blocked', 'failed', 'timed_out'];

export type TodoCounts = Record<TodoStatus, number>;

export function emptyTodoCounts(): TodoCounts {
  return {
    pending: 0,
    running: 0,
    blocked: 0,
    completed: 0,
    failed: 0,
    cancelled: 0,
    timed_out: 0,
    skipped: 0,
  };
}

/**
 * 只统计 canonical Todo 状态。子智能体成功结束或最终回答出现都不改变任务状态，
 * 因此这里不接受执行侧信号。
 */
export function countTodos(todos: readonly TodoItem[]): TodoCounts {
  const counts = emptyTodoCounts();
  for (const todo of todos) {
    counts[todo.status] += 1;
  }
  return counts;
}

/**
 * plan 是否仍对应当前 Goal。三个版本字段必须同时一致：只要 goal 被编辑过，
 * 旧计划就不再描述用户当前目标。
 */
export function planMatchesGoal(
  run: Pick<TaskRun, 'run_id' | 'goal_revision' | 'goal_sha256'> | null,
  plan: PlanRevision | null
): boolean {
  if (!run || !plan) return false;
  return (
    plan.run_id === run.run_id &&
    plan.goal_revision === run.goal_revision &&
    plan.goal_sha256 === run.goal_sha256
  );
}

export type ConversationTaskState = 'hidden' | 'generating' | 'stale' | 'no-plan' | 'ready';

export interface ConversationTaskProgress {
  state: ConversationTaskState;
  counts: TodoCounts;
  total: number;
}

const EMPTY_PROGRESS: ConversationTaskProgress = {
  state: 'hidden',
  counts: emptyTodoCounts(),
  total: 0,
};

/**
 * 底部任务条的取数规则。
 *
 * - 没有 run、run 已结束、或普通对话轮次（route=conversation）且从未有过计划时
 *   都不显示任务条：普通对话不应该被伪造出一份任务列表。
 * - 正式任务 run（route=task 等）尚无计划时显示"计划生成中"。
 * - 有计划但与当前 Goal 版本不一致时显示"待同步"，不展示旧完成率。
 */
export function conversationTaskProgress(
  run: TaskRun | null,
  plan: PlanRevision | null,
  todos: readonly TodoItem[]
): ConversationTaskProgress {
  if (!run) return EMPTY_PROGRESS;
  if (run.status === 'completed' || run.status === 'cancelled') return EMPTY_PROGRESS;
  if (!plan) {
    if (run.plan_id === null && run.route === 'conversation') return EMPTY_PROGRESS;
    return { state: 'generating', counts: emptyTodoCounts(), total: 0 };
  }
  if (plan.run_id !== run.run_id) return { state: 'no-plan', counts: emptyTodoCounts(), total: 0 };
  if (!planMatchesGoal(run, plan)) {
    return { state: 'stale', counts: emptyTodoCounts(), total: 0 };
  }
  const scoped = todos.filter((todo) => todo.run_id === run.run_id);
  return { state: 'ready', counts: countTodos(scoped), total: scoped.length };
}

export interface TaskProgressSegment {
  status: TodoStatus | 'attention';
  label: string;
  count: number;
}

const SEGMENT_ORDER: TodoStatus[] = [
  'completed',
  'running',
  'pending',
  'blocked',
  'failed',
  'timed_out',
  'cancelled',
  'skipped',
];

/**
 * 折叠态只展示非零统计。`compact` 用于主栏变窄时：异常状态合并成"需关注"，
 * 展开后仍保留具体状态，且异常计数永远不会算进"已完成"。
 */
export function taskProgressSegments(
  counts: TodoCounts,
  options: { compact?: boolean } = {}
): TaskProgressSegment[] {
  const segments: TaskProgressSegment[] = [];
  let attention = 0;
  for (const status of SEGMENT_ORDER) {
    const count = counts[status];
    if (count <= 0) continue;
    if (options.compact && ATTENTION_TODO_STATUSES.includes(status)) {
      attention += count;
      continue;
    }
    segments.push({ status, label: TODO_STATUS_LABEL[status], count });
  }
  if (attention > 0) segments.push({ status: 'attention', label: '需关注', count: attention });
  return segments;
}

export interface SubagentScopeSummary {
  readStatus: RuntimeReadStatus;
  /** readStatus 为 incomplete 时给出的人类可读原因，用于弹层说明。 */
  reasons: string[];
  /** 执行实例数，按 subagent_run_id 去重后的当前会话记录。 */
  total: number;
  running: number;
  /** failed / timed_out，需要用户关注。 */
  attention: number;
  /** completed / cancelled，已结束。 */
  finished: number;
  /** 是否可以把计数当作精确值：读取完整且没有事件缺口。 */
  precise: boolean;
  /** 是否存在任何已知记录（含已结束）。 */
  hasRecords: boolean;
  /** 读取范围内是否出现 subagent_stream_gap。 */
  hasStreamGap: boolean;
}

export interface SubagentReadInput {
  status: RuntimeReadStatus;
  reasons?: readonly string[];
}

function scopeMatches(record: SubagentRuntimeRecord, scope: RuntimePresentationScope): boolean {
  const conversationId = scope.conversationId;
  if (!conversationId) return false;
  return record.workspaceId === scope.workspaceId && record.conversationId === conversationId;
}

function hasCompleteIdentity(record: SubagentRuntimeRecord): boolean {
  return record.runId.length > 0 && record.subagentRunId.length > 0;
}

/**
 * 当前会话范围内的子智能体执行实例。
 *
 * 去重键是 `run_id + subagent_run_id`：同一执行实例的 live/replay 事件在 store
 * 内已经合并，这里再兜一次底，防止上游历史补件重复投递。缺失 workspace 或会话
 * 身份的记录（例如 Fork 继承来的其它会话记录）不计入当前会话，也不成为控制对象。
 */
export function scopeSubagentRuns(
  records: readonly SubagentRuntimeRecord[],
  scope: RuntimePresentationScope
): SubagentRuntimeRecord[] {
  const seen = new Set<string>();
  const scoped: SubagentRuntimeRecord[] = [];
  for (const record of records) {
    if (!hasCompleteIdentity(record) || !scopeMatches(record, scope)) continue;
    const key = `${record.runId}\u0000${record.subagentRunId}`;
    if (seen.has(key)) continue;
    seen.add(key);
    scoped.push(record);
  }
  return scoped;
}

/** 目标 run 内仍在运行的执行实例数；Goal 恢复按钮据此等待结算。 */
export function runningSubagentsForRun(
  records: readonly SubagentRuntimeRecord[],
  scope: RuntimePresentationScope,
  runId: string
): number {
  return scopeSubagentRuns(records, scope).filter(
    (record) => record.runId === runId && record.status === 'running'
  ).length;
}

export function summarizeSubagents(
  records: readonly SubagentRuntimeRecord[],
  scope: RuntimePresentationScope,
  read: SubagentReadInput
): SubagentScopeSummary {
  const scoped = scopeSubagentRuns(records, scope);
  const reasons = [...(read.reasons ?? [])];
  const hasStreamGap = scoped.some(
    (record) =>
      record.hasStreamGap ||
      (record.events ?? []).some((event) => event.event === 'subagent_stream_gap')
  );
  if (hasStreamGap) reasons.push('子智能体事件流存在缺口');
  const readStatus = read.status === 'complete' && hasStreamGap ? 'incomplete' : read.status;
  let running = 0;
  let attention = 0;
  let finished = 0;
  for (const record of scoped) {
    if (record.status === 'running') running += 1;
    else if (record.status === 'failed' || record.status === 'timed_out') attention += 1;
    else finished += 1;
  }
  return {
    readStatus,
    reasons: [...new Set(reasons)],
    total: scoped.length,
    running,
    attention,
    finished,
    precise: readStatus === 'complete',
    hasRecords: scoped.length > 0,
    hasStreamGap,
  };
}

/**
 * 顶部入口文案。null 表示隐藏入口：完整读取且从未有过记录时，不显示空入口。
 * 读取不完整时绝不显示精确运行数，也不把"旧 started 没见过 terminal"直接
 * 说成当前仍在运行。
 */
export function subagentHeaderLabel(summary: SubagentScopeSummary): string | null {
  if (summary.readStatus === 'loading') return '子智能体同步中';
  if (summary.readStatus === 'incomplete') return '子智能体状态不完整';
  if (summary.running > 0) return `子智能体：${summary.running} 运行中`;
  if (summary.hasRecords) return '子智能体：已结束';
  return null;
}

export type SubagentGroup = 'running' | 'attention' | 'finished' | 'unknown';

/**
 * 弹层的结构分组。消费方必须结合 precise，把不完整读取中的 running 记录
 * 展示为"状态待确认"，不能把缺少终态的旧记录称为当前运行中。
 */
export function subagentGroupOf(record: SubagentRuntimeRecord): SubagentGroup {
  if (record.status === 'running') return 'running';
  if (record.status === 'failed' || record.status === 'timed_out') return 'attention';
  if (record.status === 'completed' || record.status === 'cancelled') return 'finished';
  return 'unknown';
}

/** 弹层与任务条共用的稳定排序：运行中的最新在前，其余按开始时间倒序。 */
export function sortSubagentRuns(
  records: readonly SubagentRuntimeRecord[]
): SubagentRuntimeRecord[] {
  const rank: Record<SubagentGroup, number> = { running: 0, attention: 1, unknown: 2, finished: 3 };
  return [...records].sort((left, right) => {
    const byGroup = rank[subagentGroupOf(left)] - rank[subagentGroupOf(right)];
    if (byGroup !== 0) return byGroup;
    return right.startedAt - left.startedAt;
  });
}

/** 弹层每次最多渲染的行数；更大的集合靠滚动继续显示已加载记录。 */
export const SUBAGENT_PAGE_SIZE = 20;
/** 任务条展开后每次渲染的任务行数。 */
export const TASK_PAGE_SIZE = 20;

import type { WorkTodo, AgentInvocation } from '../types/ordinaryWork';
//! TaskRuntime store — the GUI's view of lightweight persisted runs.
//!
//! Holds the active run, conversation Todo page, results, and event feed, keyed by
//! run_id. Loading an active conversation owns the polling lifecycle so every
//! surface observes the persisted terminal snapshot.
//!
//! This is deliberately separate from `chatStore` (which is a per-message
//! streaming store) — a TaskRuntime run outlives any single chat turn and
//! survives page refresh via the original SQLite owner on the backend.

/// 普通执行明细仅保留有界尾窗；目标活动另保留只读事实，不能被工具/token噪声挤掉。
const MAX_EVENTS = 500;

/// P1-7: 防止 polling 的 refresh 重叠。模块级而非 state 字段, 避免触发渲染。
let refreshInFlight = false;
let loadGeneration = 0;
let refreshRequestGeneration = 0;
let inventoryRequestGeneration = 0;
let historyRequestGeneration = 0;
let historyRefreshRequestGeneration = 0;
let eventRequestGeneration = 0;
let pollingTickInFlight = false;

import { create } from 'zustand';
import {
  mergeGoalActivityProjection,
  type GoalActivityProjection,
} from '../lib/runActivityPresentation';
import {
  taskRuntimeApi,
  toolExecutionApi,
  type ProductDataScope,
  type TaskEventPage,
} from '../api/endpoints';
import { productDataScope, sameProductDataScope } from '../lib/productDataScope';
import { captureConversationView, useConversationStore } from './conversationStore';
import { useWorkspaceStore } from './workspaceStore';
import { useChatPreviewStore } from './chatPreviewStore';
import { viewAddress, type ViewAddress } from '../lib/viewAddress';
import type { ToolExecution } from '../types/api';
import {
  ingestTaskRuntimeSubagentEvents,
  ingestOrdinaryInvocations,
  ordinaryInvocationMatchesParent,
} from './subagentRunStore';
import { ingestTaskRuntimeToolExecutions, taskRuntimeToolExecutions } from './toolExecutionStore';
import type {
  TaskRun,
  RuntimeTaskEvent,
  RuntimeArtifact,
  RecoveryBlocker,
  RunContinuationState,
  BackgroundCellState,
  TaskRunControlReceipt,
} from '../generated';
import type { TaskRunResumeResult } from '../api/endpoints';

type RunSnapshot = {
  todos: WorkTodo[];
  nextTodoAfterId: string | null;
  invocations: AgentInvocation[];
  nextInvocationAfterId: string | null;
  artifacts: RuntimeArtifact[];
  recoveryBlockers: RecoveryBlocker[];
  continuation: RunContinuationState | null;
  backgroundCells: BackgroundCellState[];
};

type ToolDatabaseOwner = {
  run_id: string;
  workspace_id: string;
  workspace_generation: string;
  database_id: string;
  product_data_generation: string;
};

type ToolSummaryBatch = {
  persistedTools: ToolExecution[];
  pendingToolDetailKeys: string[];
};

type ToolSummaryObservation = ToolSummaryBatch & {
  childConversations: Map<string, string>;
  toolReadError: string | null;
};

const DELIVERY_PHASES = new Set([
  'persisted',
  'claimed',
  'effect_started',
  'mailbox_accepted',
  'drained',
  'deferred',
  'turn_settled',
]);

function validateResumeReceipt(
  receipt: TaskRunResumeResult,
  address: RunAddress,
  conversationId: string | undefined
): void {
  if (!receipt || typeof receipt !== 'object') throw new Error('恢复接口未返回有效回执');
  if ('previous_run_id' in receipt) {
    const delivery = receipt.delivery;
    if (
      receipt.kind !== 'followup_queued' ||
      receipt.previous_run_id !== address.run_id ||
      !delivery ||
      typeof delivery !== 'object' ||
      typeof delivery.message_id !== 'string' ||
      !delivery.message_id.trim() ||
      delivery.target?.workspace_id !== address.workspace_id ||
      delivery.target?.conversation_id !== conversationId ||
      !DELIVERY_PHASES.has(delivery.phase) ||
      typeof delivery.duplicate !== 'boolean' ||
      typeof delivery.drained !== 'boolean' ||
      typeof delivery.persisted_at !== 'string' ||
      (delivery.reason !== null && typeof delivery.reason !== 'string') ||
      (delivery.outcome !== null &&
        !['completed', 'failed', 'cancelled', 'dropped', 'outcome_unknown'].includes(
          delivery.outcome
        )) ||
      !delivery.durability ||
      !['unconfirmed', 'confirmed', 'degraded'].includes(delivery.durability.status) ||
      (delivery.durability.status === 'degraded' && typeof delivery.durability.error !== 'string')
    )
      throw new Error('接续消息回执不属于原工作空间、会话或运行');
    return;
  }
  if (
    !['resumed', 'continuation_resumed'].includes(receipt.kind) ||
    receipt.run_id !== address.run_id ||
    (receipt.turn_id !== null && typeof receipt.turn_id !== 'string')
  )
    throw new Error('恢复回执不属于原运行');
}

function toolDetailKey(runId: string, executionId: string, callId: string): string {
  return JSON.stringify([runId, executionId, callId]);
}

function pendingToolIdentities(
  runId: string,
  keys: readonly string[]
): Array<{ executionId: string; callId: string }> {
  return keys.map((key) => {
    let identity: unknown;
    try {
      identity = JSON.parse(key);
    } catch {
      throw new Error('工具详情待补身份格式无效');
    }
    if (
      !Array.isArray(identity) ||
      identity.length !== 3 ||
      identity[0] !== runId ||
      typeof identity[1] !== 'string' ||
      typeof identity[2] !== 'string'
    )
      throw new Error('工具详情待补身份不属于原运行');
    return { executionId: identity[1], callId: identity[2] };
  });
}

function applyToolSummaryBatch(
  previous: readonly string[],
  batch: ToolSummaryBatch,
  run: TaskRun
): string[] {
  const pending = new Set(previous);
  for (const tool of batch.persistedTools) {
    if (tool.owner.kind === 'subagent')
      pending.delete(toolDetailKey(run.run_id, tool.owner.subagent_run_id, tool.call_id));
  }
  for (const key of batch.pendingToolDetailKeys) pending.add(key);
  return [...pending];
}

function pendingToolDetailKeysForPage(
  run: TaskRun,
  events: readonly RuntimeTaskEvent[],
  previous: readonly string[]
): string[] {
  const pending = new Set(previous);
  for (const tool of taskRuntimeToolExecutions(run, events))
    if (tool.owner.kind === 'subagent')
      pending.add(toolDetailKey(run.run_id, tool.owner.subagent_run_id, tool.call_id));
  return [...pending];
}

function bindToolDatabaseOwner(
  current: ToolDatabaseOwner | null,
  run: TaskRun,
  page: TaskEventPage,
  generation: string
): ToolDatabaseOwner {
  const database = recordDatabase(page);
  if (!generation.trim()) throw new Error('工具摘要缺少原工作空间代际或数据库身份');
  const next = {
    run_id: run.run_id,
    workspace_id: run.workspace_id,
    workspace_generation: generation,
    ...database,
  };
  if (
    current?.run_id === run.run_id &&
    (current.workspace_id !== next.workspace_id ||
      current.workspace_generation !== next.workspace_generation ||
      current.database_id !== next.database_id ||
      current.product_data_generation !== next.product_data_generation)
  )
    throw new Error('同一运行的工具数据库或原工作空间代际发生变化');
  return next;
}

async function loadRunSnapshot(
  workspaceId: string,
  run: TaskRun,
  generation?: string
): Promise<RunSnapshot> {
  if (!generation) throw new Error('运行读取缺少原工作空间代际');
  const scope = { workspaceId, workspaceGeneration: generation };
  const [todoPage, callPage, artifacts, recoveryBlockers, continuation, backgroundCells] =
    await Promise.all([
      taskRuntimeApi.listWorkTodos(scope, run.run_id),
      taskRuntimeApi.listAgentInvocations(scope, run.run_id),
      taskRuntimeApi.listArtifacts(workspaceId, run.run_id, generation),
      taskRuntimeApi.listRecoveryBlockers(workspaceId, run.run_id, generation),
      taskRuntimeApi.getContinuation(workspaceId, run.run_id, generation),
      taskRuntimeApi.listBackgroundCells(workspaceId, run.run_id, generation),
    ]);
  if (todoPage.items.length > 100 || callPage.items.length > 100)
    throw new Error('普通工作/调用当前页超出读取上限');
  return {
    todos: todoPage.items,
    nextTodoAfterId: todoPage.next_after_id,
    invocations: callPage.items,
    nextInvocationAfterId: callPage.next_after_id,
    artifacts,
    recoveryBlockers,
    continuation,
    backgroundCells,
  };
}

function recordDatabase(page: TaskEventPage) {
  if (
    typeof page.tool_database_id !== 'string' ||
    !page.tool_database_id.trim() ||
    typeof page.tool_product_data_generation !== 'string' ||
    !page.tool_product_data_generation.trim()
  )
    throw new Error('普通工作/调用读取缺少原数据库或产品代际');
  return {
    database_id: page.tool_database_id,
    product_data_generation: page.tool_product_data_generation,
  };
}

function validateRunRecords(
  run: TaskRun,
  todos: readonly WorkTodo[],
  invocations: readonly AgentInvocation[],
  database: { database_id: string; product_data_generation: string }
): void {
  if (
    todos.some(
      (todo) =>
        todo.owner.owner_run_id !== run.run_id ||
        todo.owner.owner_conversation_id !== run.conversation_id ||
        todo.owner.scope_id !== run.workspace_id ||
        todo.owner.database_id !== database.database_id ||
        todo.owner.scope_generation !== database.product_data_generation ||
        todo.owner.product_data_generation !== database.product_data_generation
    ) ||
    invocations.some((call) => !ordinaryInvocationMatchesParent(call, run, database))
  )
    throw new Error('普通工作/调用当前页不属于原父运行、数据库或产品代际');
}

function checkEventPage(page: TaskEventPage, runId: string, after: string): TaskEventPage {
  if (!/^\d+$/.test(after) || page.events.length > 256)
    throw new Error('执行记录分页位置或大小无效');
  let sequence = BigInt(after);
  for (const event of page.events) {
    sequence += 1n;
    if (event.run_id !== runId || !/^\d+$/.test(event.seq) || BigInt(event.seq) !== sequence) {
      throw new Error('执行记录存在缺口或属于其它运行，请刷新');
    }
  }
  if (
    page.next_after_sequence !== sequence.toString() ||
    (page.has_more && page.events.length === 0)
  ) {
    throw new Error('执行记录分页未提供有效的后续位置');
  }
  return page;
}

function childConversationsForRun(
  run: TaskRun,
  invocations: readonly AgentInvocation[],
  database: { database_id: string; product_data_generation: string }
): Map<string, string> {
  const children = new Map<string, string>();
  for (const call of invocations) {
    if (!ordinaryInvocationMatchesParent(call, run, database) || !call.conversation_id.trim())
      throw new Error('子调用不属于原父运行或缺少子会话身份');
    const previous = children.get(call.execution_id);
    if (previous && previous !== call.conversation_id) throw new Error('同一子调用对应多个子会话');
    children.set(call.execution_id, call.conversation_id);
  }
  return children;
}

async function childConversationsForToolPage(
  scope: ProductDataScope,
  run: TaskRun,
  events: readonly RuntimeTaskEvent[],
  firstPage: readonly AgentInvocation[],
  nextAfterId: string | null,
  database: { database_id: string; product_data_generation: string },
  additionalExecutionIds: readonly string[] = []
): Promise<Map<string, string>> {
  const needed = new Set([
    ...additionalExecutionIds,
    ...taskRuntimeToolExecutions(run, events).map((tool) => {
      if (tool.owner.kind !== 'subagent') throw new Error('TaskRun工具边界缺少子调用身份');
      return tool.owner.subagent_run_id;
    }),
  ]);
  const invocations = [...firstPage];
  let children = childConversationsForRun(run, invocations, database);
  let after = nextAfterId;
  const cursors = new Set<string>();
  while ([...needed].some((executionId) => !children.has(executionId)) && after) {
    if (cursors.has(after)) throw new Error('子调用分页游标未推进');
    cursors.add(after);
    const page = await taskRuntimeApi.listAgentInvocations(
      scope,
      run.run_id,
      undefined,
      after,
      100
    );
    if (page.items.length > 100 || (page.items.length === 0 && page.next_after_id))
      throw new Error('子调用分页返回了无效记录或进度');
    invocations.push(...page.items);
    children = childConversationsForRun(run, invocations, database);
    if (page.next_after_id === after) throw new Error('子调用分页游标未推进');
    after = page.next_after_id;
  }
  for (const executionId of needed)
    if (!children.has(executionId)) throw new Error('子工具事件缺少已保存的原子调用');
  return children;
}

async function loadToolSummariesForPage(
  workspaceId: string,
  generation: string,
  run: TaskRun,
  page: TaskEventPage,
  childConversations: ReadonlyMap<string, string>,
  priorPendingKeys: readonly string[] = []
): Promise<ToolSummaryBatch> {
  const lookupByKey = new Map<
    string,
    {
      childConversationId: string;
      owner: Extract<ToolExecution['owner'], { kind: 'subagent' }>;
      call_id: string;
    }
  >();
  for (const tool of taskRuntimeToolExecutions(run, page.events)) {
    if (tool.owner.kind !== 'subagent') throw new Error('TaskRun工具边界缺少子调用身份');
    const childConversationId = childConversations.get(tool.owner.subagent_run_id);
    if (!childConversationId) throw new Error('子工具事件缺少原子调用与子会话的绑定');
    lookupByKey.set(JSON.stringify([tool.owner.subagent_run_id, tool.call_id]), {
      childConversationId,
      owner: tool.owner,
      call_id: tool.call_id,
    });
  }
  for (const pendingKey of priorPendingKeys) {
    const identity = pendingToolIdentities(run.run_id, [pendingKey])[0];
    if (!identity) throw new Error('工具详情待补身份缺少字段');
    const { executionId, callId } = identity;
    const childConversationId = childConversations.get(executionId);
    if (!childConversationId) throw new Error('待补工具详情缺少原子调用与子会话绑定');
    lookupByKey.set(JSON.stringify([executionId, callId]), {
      childConversationId,
      owner: { kind: 'subagent', subagent_run_id: executionId },
      call_id: callId,
    });
  }
  const lookups = [...lookupByKey.values()];
  if (lookups.length === 0) return { persistedTools: [], pendingToolDetailKeys: [] };
  if (!generation.trim() || !page.tool_database_id.trim())
    throw new Error('子工具读取缺少原工作空间或数据库');

  const groups = new Map<string, typeof lookups>();
  for (const lookup of lookups) {
    const group = groups.get(lookup.childConversationId) ?? [];
    group.push(lookup);
    groups.set(lookup.childConversationId, group);
  }
  const responses = await Promise.all(
    [...groups].map(async ([conversationId, group]) => ({
      conversationId,
      group,
      result: await toolExecutionApi.list(
        {
          workspaceId,
          workspaceGeneration: generation,
          conversationId,
          databaseId: page.tool_database_id,
        },
        group.map(({ owner, call_id }) => ({ owner, call_id }))
      ),
    }))
  );

  const persistedTools: ToolExecution[] = [];
  const pendingToolDetailKeys: string[] = [];
  for (const { conversationId, group, result } of responses) {
    if (result.summaries.length + result.pending_detail_count !== group.length)
      throw new Error('子工具摘要读取数量与原调用不匹配');
    const expected = new Map(
      group.map((lookup) => [
        JSON.stringify([lookup.owner.subagent_run_id, lookup.call_id]),
        lookup.childConversationId,
      ])
    );
    const seen = new Set<string>();
    for (const tool of result.summaries) {
      const executionId = tool.owner.kind === 'subagent' ? tool.owner.subagent_run_id : '';
      const key = JSON.stringify([executionId, tool.call_id]);
      if (
        tool.owner.kind !== 'subagent' ||
        expected.get(key) !== conversationId ||
        seen.has(key) ||
        tool.workspace_id !== workspaceId ||
        tool.conversation_id !== conversationId ||
        tool.run_id !== run.run_id ||
        tool.database_id !== page.tool_database_id
      )
        throw new Error('子工具摘要不属于原运行、调用、子会话或物理数据库');
      seen.add(key);
      persistedTools.push({ ...tool, workspace_generation: generation });
    }
    if (seen.size + result.pending_detail_count !== group.length)
      throw new Error('子工具摘要缺少原调用或存在重复身份');
    for (const lookup of group) {
      if (!seen.has(JSON.stringify([lookup.owner.subagent_run_id, lookup.call_id])))
        pendingToolDetailKeys.push(
          toolDetailKey(run.run_id, lookup.owner.subagent_run_id, lookup.call_id)
        );
    }
  }
  return { persistedTools, pendingToolDetailKeys };
}

async function observeToolSummariesForPage(
  scope: ProductDataScope,
  run: TaskRun,
  page: TaskEventPage,
  invocations: readonly AgentInvocation[],
  nextInvocationAfterId: string | null,
  previousPendingKeys: readonly string[] = []
): Promise<ToolSummaryObservation> {
  const pendingToolDetailKeys = pendingToolDetailKeysForPage(run, page.events, previousPendingKeys);
  let childConversations = new Map<string, string>();
  try {
    childConversations = await childConversationsForToolPage(
      scope,
      run,
      page.events,
      [...invocations],
      nextInvocationAfterId,
      recordDatabase(page),
      pendingToolIdentities(run.run_id, pendingToolDetailKeys).map(
        (identity) => identity.executionId
      )
    );
    const batch = await loadToolSummariesForPage(
      scope.workspaceId,
      scope.workspaceGeneration,
      run,
      page,
      childConversations,
      previousPendingKeys
    );
    return { ...batch, childConversations, toolReadError: null };
  } catch (error) {
    return {
      persistedTools: [],
      pendingToolDetailKeys,
      childConversations,
      toolReadError: error instanceof Error ? error.message : String(error),
    };
  }
}

async function initialRunData(
  workspaceId: string,
  run: TaskRun,
  generation: string,
  previousOwner: ToolDatabaseOwner | null
) {
  const [snapshot, response] = await Promise.all([
    loadRunSnapshot(workspaceId, run, generation),
    taskRuntimeApi.listEvents(workspaceId, run.run_id, '0', generation),
  ]);
  const page = checkEventPage(response, run.run_id, '0');
  validateRunRecords(run, snapshot.todos, snapshot.invocations, recordDatabase(page));
  const toolDatabaseOwner = bindToolDatabaseOwner(previousOwner, run, page, generation);
  const toolObservation = await observeToolSummariesForPage(
    { workspaceId, workspaceGeneration: generation },
    run,
    page,
    snapshot.invocations,
    snapshot.nextInvocationAfterId
  );
  return {
    snapshot,
    page,
    toolDatabaseOwner,
    ...toolObservation,
  };
}

export type TaskRuntimeView = Pick<
  TaskRuntimeState,
  | 'activeRun'
  | 'todos'
  | 'nextTodoAfterId'
  | 'invocations'
  | 'nextInvocationAfterId'
  | 'events'
  | 'goalActivityProjection'
  | 'artifacts'
  | 'recoveryBlockers'
  | 'continuation'
  | 'backgroundCells'
  | 'pendingToolDetailKeys'
  | 'toolDatabaseOwner'
  | 'toolReadError'
  | 'lastSeq'
  | 'hasMoreEvents'
  | 'error'
>;

export type RunAddress = Pick<TaskRun, 'workspace_id' | 'run_id'> & {
  workspace_generation: string;
};

/** One bounded historical presentation cache; ordinary chat consumers retain activeRun. */
export function taskRuntimePresentation(state: TaskRuntimeState): TaskRuntimeView {
  if (state.selectedRunId === state.activeRun?.run_id) return state;
  return state.historySnapshot && state.selectedRunId === state.historySnapshot.activeRun?.run_id
    ? state.historySnapshot
    : state;
}

function viewForRun(state: TaskRuntimeState, runId?: string): TaskRuntimeView | null {
  if (!runId || state.activeRun?.run_id === runId) return state;
  return state.historySnapshot?.activeRun?.run_id === runId ? state.historySnapshot : null;
}

/** 同一作用域/run的两份现有投影以後端版本拒绝回退，不用时间戳推断新旧。 */
function hasNewerRunProjection(state: TaskRuntimeState, run: TaskRun) {
  return [state, state.historySnapshot].some(
    (view) =>
      view?.activeRun?.run_id === run.run_id &&
      view.activeRun.workspace_id === run.workspace_id &&
      view.activeRun.goal_revision > run.goal_revision
  );
}

/** Select/refresh a presentation after the original API settles; this owns no execution. */
async function runAction<T>(
  get: () => TaskRuntimeState,
  set: (patch: Partial<TaskRuntimeState>) => void,
  target: string | RunAddress | undefined,
  operation: (address: RunAddress, view: TaskRuntimeView | null) => Promise<T>,
  refreshOnError = false,
  apply?: (result: T, current: TaskRuntimeView) => Partial<TaskRuntimeView>,
  throwOnError = false,
  canonicalGoalReceipt = false,
  refreshOnSuccess: (result: T) => boolean = () => true
): Promise<T | undefined> {
  const before = get();
  const view = viewForRun(before, typeof target === 'string' ? target : target?.run_id);
  const run = typeof target === 'object' ? target : view?.activeRun;
  if (!run) return undefined;
  const capturedScope =
    typeof target === 'object'
      ? { workspaceId: target.workspace_id, workspaceGeneration: target.workspace_generation }
      : before.taskScope;
  if (
    !capturedScope ||
    capturedScope.workspaceId !== run.workspace_id ||
    !capturedScope.workspaceGeneration
  ) {
    set({ error: '任务范围已失效，请重新载入后重试' });
    return undefined;
  }
  const address: RunAddress = { ...run, workspace_generation: capturedScope.workspaceGeneration };
  const chatVersion = loadGeneration;
  const historyVersion = historyRequestGeneration;
  let appliedGoalReceipt = false;
  const stillOwned = (acceptedGoal = false) => {
    const state = get();
    return (
      !!state.taskScope &&
      sameProductDataScope(state.taskScope, capturedScope) &&
      ((state.activeRun?.run_id === address.run_id &&
        state.activeRun.workspace_id === address.workspace_id &&
        loadGeneration === chatVersion &&
        (historyRequestGeneration === historyVersion || acceptedGoal)) ||
        (state.historySnapshot?.activeRun?.run_id === address.run_id &&
          state.historySnapshot.activeRun.workspace_id === address.workspace_id &&
          (historyRequestGeneration === historyVersion || acceptedGoal)))
    );
  };
  const errorForTarget = (error: string | null) => {
    if (!stillOwned(appliedGoalReceipt)) return;
    const state = get();
    if (
      state.activeRun?.run_id === address.run_id &&
      state.activeRun.workspace_id === address.workspace_id
    )
      set({
        error,
        ...(appliedGoalReceipt &&
        error &&
        state.historySnapshot?.activeRun?.run_id === address.run_id &&
        state.historySnapshot.activeRun.workspace_id === address.workspace_id
          ? { historySnapshot: { ...state.historySnapshot, error } }
          : {}),
      });
    else if (state.historySnapshot) set({ historySnapshot: { ...state.historySnapshot, error } });
  };
  errorForTarget(null);
  try {
    const result = await operation(address, view);
    if (
      result &&
      typeof result === 'object' &&
      ('run_id' in result
        ? result.run_id !== address.run_id
        : 'previous_run_id' in result && result.previous_run_id !== address.run_id)
    ) {
      throw new Error('后端回执不属于原运行');
    }
    // 浏览切换退役旧操作的呈现owner。
    if (stillOwned(canonicalGoalReceipt)) {
      if (apply) {
        const state = get();
        const isChat =
          state.activeRun?.run_id === address.run_id &&
          state.activeRun.workspace_id === address.workspace_id;
        const current = isChat ? state : state.historySnapshot;
        if (!current) return result;
        const patch = apply(result, current);
        appliedGoalReceipt = !!patch.activeRun;
        if (appliedGoalReceipt) {
          const history =
            state.historySnapshot?.activeRun?.run_id === address.run_id &&
            state.historySnapshot.activeRun.workspace_id === address.workspace_id
              ? state.historySnapshot
              : isChat && state.selectedRunId === address.run_id
                ? {
                    activeRun: state.activeRun,
                    todos: state.todos,
                    nextTodoAfterId: state.nextTodoAfterId,
                    invocations: state.invocations,
                    nextInvocationAfterId: state.nextInvocationAfterId,
                    events: state.events,
                    goalActivityProjection: state.goalActivityProjection,
                    artifacts: state.artifacts,
                    recoveryBlockers: state.recoveryBlockers,
                    continuation: state.continuation,
                    backgroundCells: state.backgroundCells,
                    pendingToolDetailKeys: state.pendingToolDetailKeys,
                    toolDatabaseOwner: state.toolDatabaseOwner,
                    toolReadError: state.toolReadError,
                    lastSeq: state.lastSeq,
                    hasMoreEvents: state.hasMoreEvents,
                    error: state.error,
                  }
                : null;
          // Goal CAS 的真实回执不因后续读取失败而失效；两份匹配视图仍保留各自事件游标。
          set({
            ...(isChat ? patch : {}),
            ...(history ? { historySnapshot: { ...history, ...apply(result, history) } } : {}),
            ...(state.selectedRunId === address.run_id ? { loadingRun: false } : {}),
          });
          const committed = viewForRun(get(), address.run_id)?.activeRun;
          if (committed && ['pending', 'running', 'paused'].includes(committed.status))
            get().startPolling(committed.workspace_id, committed.run_id);
        } else if (isChat) set(patch);
        else if (state.historySnapshot)
          set({ historySnapshot: { ...state.historySnapshot, ...patch } });
      }
      if (refreshOnSuccess(result)) {
        await get().refresh(address.workspace_id, address.run_id);
        const refreshed = viewForRun(get(), address.run_id);
        if (appliedGoalReceipt && refreshed?.error) errorForTarget(refreshed.error);
      }
    }
    return result;
  } catch (error) {
    if (refreshOnError && stillOwned(appliedGoalReceipt))
      await get().refresh(address.workspace_id, address.run_id);
    const message = error instanceof Error ? error.message : String(error);
    errorForTarget(message);
    if (throwOnError) throw error instanceof Error ? error : new Error(message);
    return undefined;
  }
}

export interface TaskRuntimeState {
  taskScope: ProductDataScope | null;
  historySnapshot: TaskRuntimeView | null;
  historyError: string | null;
  refreshHistory: () => Promise<void>;
  selectedRunId: string | null;
  runPage: TaskRun[];
  runStatuses: TaskRun['status'][];
  nextRunContinuation: string | null;
  loadingRuns: boolean;
  runListError: string | null;
  loadingRun: boolean;
  hasMoreEvents: boolean;
  loadingEvents: boolean;
  bindScope: (scope: ProductDataScope) => void;
  loadRuns: (
    scope: ProductDataScope,
    statuses?: TaskRun['status'][],
    more?: boolean
  ) => Promise<void>;
  loadByRun: (scope: ProductDataScope, runId: string) => Promise<void>;
  loadMoreEvents: () => Promise<void>;
  loadMoreWorkTodos: () => Promise<void>;
  loadMoreAgentInvocations: () => Promise<void>;
  followConversation: (workspaceId: string, conversationId: string) => Promise<void>;
  focusedAddress: ViewAddress | null;
  /// The run the right rail is currently focused on (latest for the active
  /// conversation). Null when the conversation has no persisted run.
  activeRun: TaskRun | null;
  todos: WorkTodo[];
  nextTodoAfterId: string | null;
  invocations: AgentInvocation[];
  nextInvocationAfterId: string | null;
  events: RuntimeTaskEvent[];
  goalActivityProjection: GoalActivityProjection;
  artifacts: RuntimeArtifact[];
  recoveryBlockers: RecoveryBlocker[];
  continuation: RunContinuationState | null;
  backgroundCells: BackgroundCellState[];
  pendingToolDetailKeys: string[];
  toolDatabaseOwner: ToolDatabaseOwner | null;
  toolReadError: string | null;
  /// Highest event seq we've already ingested (string per the seq-as-string
  /// transport contract). Used for incremental polling.
  lastSeq: string;
  ///Transient error surfaced as a toast/banner.
  error: string | null;
  /// Interrupt prompt: set when a new message arrives while a run is
  /// in-progress. The GUI shows a dialog letting the user choose:
  /// resume / edit-and-resume / abandon.
  interruptPrompt: {
    runId: string;
    goal: string;
    newMessage: string;
    resolve: (action: 'continue' | 'edit' | 'cancel_and_start') => Promise<void>;
  } | null;

  /// Polling interval ID — non-null while actively polling a running run.
  pollingInterval: ReturnType<typeof setInterval> | null;

  // ── Actions ───────────────────────────────────────────────────────────
  startPolling: (workspaceId: string, runId: string) => void;
  stopPolling: () => void;
  refresh: (workspaceId: string, runId: string) => Promise<void>;
  loadByConversation: (workspaceId: string, conversationId: string) => Promise<void>;
  cancel: (runId: string | RunAddress) => Promise<TaskRunControlReceipt | undefined>;
  pause: (runId: string | RunAddress) => Promise<TaskRunControlReceipt | undefined>;
  updateGoal: (
    runId: string | RunAddress,
    expectedRevision: number,
    goal: string,
    reason: string
  ) => Promise<boolean>;
  updateContinuationBudgets: (
    runId: string | RunAddress,
    tokenBudget: number | null,
    timeBudgetSeconds: number | null
  ) => Promise<void>;
  openInterruptPrompt: (data: {
    runId: string;
    goal: string;
    newMessage: string;
    resolve: (action: 'continue' | 'edit' | 'cancel_and_start') => Promise<void>;
  }) => void;
  dismissInterruptPrompt: () => void;
  resumeTaskRun: (target?: RunAddress) => Promise<TaskRunResumeResult | undefined>;
  resolveRecoveryExecution: (
    executionId: string | null,
    callId: string | null,
    reason: string,
    targetRunId?: string | RunAddress
  ) => Promise<boolean>;
  reset: () => void;
}

export const useTaskRuntimeStore = create<TaskRuntimeState>((set, get) => ({
  taskScope: null,
  historySnapshot: null,
  historyError: null,
  selectedRunId: null,
  runPage: [],
  runStatuses: [],
  nextRunContinuation: null,
  loadingRuns: false,
  runListError: null,
  loadingRun: false,
  hasMoreEvents: false,
  loadingEvents: false,
  focusedAddress: null,
  activeRun: null,

  todos: [],
  nextTodoAfterId: null,
  invocations: [],
  nextInvocationAfterId: null,
  events: [],
  goalActivityProjection: mergeGoalActivityProjection(undefined, [], null),
  artifacts: [],
  recoveryBlockers: [],
  continuation: null,
  backgroundCells: [],
  pendingToolDetailKeys: [],
  toolDatabaseOwner: null,
  toolReadError: null,
  lastSeq: '0',
  error: null,
  interruptPrompt: null,
  pollingInterval: null,

  startPolling: (workspaceId: string, runId: string) => {
    if (!workspaceId || !runId || get().pollingInterval !== null) return;
    const active = (run: TaskRun | null | undefined) =>
      !!run && ['pending', 'running', 'paused'].includes(run.status);
    const interval = setInterval(() => {
      if (refreshInFlight || pollingTickInFlight) return;
      pollingTickInFlight = true;
      void (async () => {
        const chat = get().activeRun;
        if (active(chat) && chat) await get().refresh(chat.workspace_id, chat.run_id);
        const history = get().historySnapshot?.activeRun;
        if (active(history)) await get().refreshHistory();
        if (!active(get().activeRun) && !active(get().historySnapshot?.activeRun))
          get().stopPolling();
      })()
        .catch((error) => console.warn('[TaskRuntime] Poll observation failed:', error))
        .finally(() => {
          pollingTickInFlight = false;
        });
    }, 2000);
    set({ pollingInterval: interval });
  },

  stopPolling: () => {
    const { pollingInterval } = get();
    if (pollingInterval !== null) {
      clearInterval(pollingInterval);
      set({ pollingInterval: null });
    }
  },

  bindScope: (scope) => {
    const previous = get().taskScope;
    if (previous && sameProductDataScope(previous, scope)) return;
    if (
      (previous && !sameProductDataScope(previous, scope)) ||
      (get().activeRun && get().activeRun?.workspace_id !== scope.workspaceId)
    ) {
      get().reset();
    }
    historyRequestGeneration += 1;
    set({
      taskScope: { ...scope },
      historySnapshot: null,
      historyError: null,
      selectedRunId: null,
    });
  },

  loadRuns: async (scope, statuses = [], more = false) => {
    if (!get().taskScope || !sameProductDataScope(get().taskScope as ProductDataScope, scope))
      get().bindScope(scope);
    const filters = more ? get().runStatuses : statuses;
    const cursor = more ? get().nextRunContinuation : null;
    // 没有后续位置就是无操作，不能退役正在读取的第一页及其busy owner。
    if (more && !cursor) return;
    const request = ++inventoryRequestGeneration;
    set({ loadingRuns: true, runListError: null });
    try {
      const page = await taskRuntimeApi.listRuns(scope, filters, cursor);
      if (
        request !== inventoryRequestGeneration ||
        !get().taskScope ||
        !sameProductDataScope(get().taskScope as ProductDataScope, scope)
      )
        return;
      if (
        page.items.length > 20 ||
        page.items.some((run) => run.workspace_id !== scope.workspaceId) ||
        (cursor !== null && page.next_continuation === cursor)
      )
        throw new Error('运行列表返回了无效目标或分页位置');
      set({
        runPage: page.items,
        nextRunContinuation: page.next_continuation,
        runStatuses: filters,
      });
    } catch (error) {
      if (request === inventoryRequestGeneration)
        set({ runListError: error instanceof Error ? error.message : String(error) });
    } finally {
      if (request === inventoryRequestGeneration) set({ loadingRuns: false });
    }
  },

  loadByRun: async (scope, runId) => {
    if (!get().taskScope || !sameProductDataScope(get().taskScope as ProductDataScope, scope))
      get().bindScope(scope);
    const generation = ++historyRequestGeneration;
    eventRequestGeneration += 1;
    const previousSelection = get().selectedRunId;
    const previousView = get().historySnapshot;
    // 只有待载入同run的规范提交会退役旧快照；其它run刷新不吞掉本次选中的目标。
    const ownsInitialData = () => {
      const state = get();
      const current = state.historySnapshot;
      return (
        generation === historyRequestGeneration &&
        !!state.taskScope &&
        sameProductDataScope(state.taskScope, scope) &&
        (current?.activeRun?.run_id !== runId ||
          (current?.activeRun === previousView?.activeRun &&
            current?.events === previousView?.events))
      );
    };
    set({ selectedRunId: runId, loadingRun: true, loadingEvents: false, historyError: null });
    try {
      // Explicit history keeps its single snapshot even when this is also the live chat run.
      // A subsequent chat turn may select another run without changing this inspector's target.
      const run = await taskRuntimeApi.getRun(scope.workspaceId, runId, scope.workspaceGeneration);
      if (!ownsInitialData()) return;
      if (!run || run.run_id !== runId || run.workspace_id !== scope.workspaceId)
        throw new Error('所选运行已不可用或不属于此工作空间');
      const {
        snapshot,
        page,
        childConversations,
        persistedTools,
        pendingToolDetailKeys,
        toolReadError,
        toolDatabaseOwner,
      } = await initialRunData(
        scope.workspaceId,
        run,
        scope.workspaceGeneration,
        previousView?.toolDatabaseOwner ??
          (get().activeRun?.run_id === run.run_id ? get().toolDatabaseOwner : null)
      );
      if (!ownsInitialData() || hasNewerRunProjection(get(), run)) return;
      ingestTaskRuntimeSubagentEvents(run, page.events);
      ingestOrdinaryInvocations(
        snapshot.invocations,
        {
          workspaceId: run.workspace_id,
          workspaceGeneration: scope?.workspaceGeneration ?? '',
        },
        run
      );
      ingestTaskRuntimeToolExecutions(run, page.events, childConversations, persistedTools);
      set({
        historySnapshot: {
          ...snapshot,
          activeRun: run,
          pendingToolDetailKeys,
          toolDatabaseOwner,
          toolReadError,
          events: page.events,
          goalActivityProjection: mergeGoalActivityProjection(undefined, page.events, run.run_id),
          lastSeq: page.next_after_sequence,
          hasMoreEvents: page.has_more,
          error: null,
        },
        historyError: null,
      });
      if (['pending', 'running', 'paused'].includes(run.status))
        get().startPolling(scope.workspaceId, runId);
    } catch (error) {
      if (ownsInitialData())
        set({
          selectedRunId: previousSelection,
          historyError: error instanceof Error ? error.message : String(error),
        });
    } finally {
      if (generation === historyRequestGeneration) set({ loadingRun: false });
    }
  },

  refreshHistory: async () => {
    const view = get().historySnapshot;
    const run = view?.activeRun;
    const scope = get().taskScope;
    if (!view || !run || !scope || get().selectedRunId !== run.run_id) return;
    const generation = historyRequestGeneration;
    const chatGeneration = loadGeneration;
    const requestGeneration = ++historyRefreshRequestGeneration;
    const after = view.lastSeq;
    refreshInFlight = true;
    try {
      const [updated, rawPage] = await Promise.all([
        taskRuntimeApi.getRun(scope.workspaceId, run.run_id, scope.workspaceGeneration),
        taskRuntimeApi.listEvents(scope.workspaceId, run.run_id, after, scope.workspaceGeneration),
      ]);
      if (
        generation !== historyRequestGeneration ||
        requestGeneration !== historyRefreshRequestGeneration ||
        get().historySnapshot?.activeRun?.run_id !== run.run_id ||
        get().historySnapshot?.lastSeq !== after
      )
        return;
      if (!updated || updated.run_id !== run.run_id || updated.workspace_id !== scope.workspaceId)
        throw new Error('历史运行已不可用或目标不匹配');
      const page = checkEventPage(rawPage, run.run_id, after);
      const snapshot = await loadRunSnapshot(scope.workspaceId, updated, scope.workspaceGeneration);
      validateRunRecords(updated, snapshot.todos, snapshot.invocations, recordDatabase(page));
      if (
        generation !== historyRequestGeneration ||
        requestGeneration !== historyRefreshRequestGeneration ||
        get().historySnapshot?.activeRun?.run_id !== run.run_id ||
        get().historySnapshot?.lastSeq !== after
      )
        return;
      if (hasNewerRunProjection(get(), updated)) return;
      const historyToolDatabaseOwner = bindToolDatabaseOwner(
        view.toolDatabaseOwner,
        updated,
        page,
        scope.workspaceGeneration
      );
      const isCurrentChatRun =
        chatGeneration === loadGeneration &&
        get().activeRun?.run_id === updated.run_id &&
        get().activeRun?.workspace_id === updated.workspace_id;
      const toolDatabaseOwner = isCurrentChatRun
        ? bindToolDatabaseOwner(get().toolDatabaseOwner, updated, page, scope.workspaceGeneration)
        : get().toolDatabaseOwner;
      const toolObservation = await observeToolSummariesForPage(
        scope,
        updated,
        page,
        snapshot.invocations,
        snapshot.nextInvocationAfterId,
        get().historySnapshot?.pendingToolDetailKeys ?? []
      );
      if (
        generation !== historyRequestGeneration ||
        requestGeneration !== historyRefreshRequestGeneration ||
        get().historySnapshot?.activeRun?.run_id !== run.run_id ||
        get().historySnapshot?.lastSeq !== after
      )
        return;
      ingestTaskRuntimeSubagentEvents(updated, page.events);
      ingestOrdinaryInvocations(
        snapshot.invocations,
        {
          workspaceId: run.workspace_id,
          workspaceGeneration: scope?.workspaceGeneration ?? '',
        },
        updated
      );
      const pendingToolDetailKeys = applyToolSummaryBatch(
        get().historySnapshot?.pendingToolDetailKeys ?? [],
        toolObservation,
        updated
      );
      ingestTaskRuntimeToolExecutions(
        updated,
        page.events,
        toolObservation.childConversations,
        toolObservation.persistedTools
      );
      const toolReadError = toolObservation.toolReadError;
      set({
        historySnapshot: {
          ...snapshot,
          activeRun: updated,
          pendingToolDetailKeys,
          toolDatabaseOwner: historyToolDatabaseOwner,
          toolReadError,
          events: [...(get().historySnapshot?.events ?? []), ...page.events].slice(-MAX_EVENTS),
          goalActivityProjection: mergeGoalActivityProjection(
            get().historySnapshot?.goalActivityProjection,
            page.events,
            run.run_id
          ),
          lastSeq: page.next_after_sequence,
          hasMoreEvents: page.has_more,
          error: null,
        },
        loadingRun: false,
        ...(isCurrentChatRun
          ? {
              ...snapshot,
              activeRun: updated,
              pendingToolDetailKeys,
              toolDatabaseOwner,
              toolReadError,
              error: null,
            }
          : {}),
      });
      if (['pending', 'running', 'paused'].includes(updated.status))
        get().startPolling(updated.workspace_id, updated.run_id);
    } catch (error) {
      if (
        generation === historyRequestGeneration &&
        requestGeneration === historyRefreshRequestGeneration &&
        get().historySnapshot?.activeRun?.run_id === run.run_id
      )
        set({
          historySnapshot: {
            ...(get().historySnapshot as TaskRuntimeView),
            error: error instanceof Error ? error.message : String(error),
          },
        });
    } finally {
      if (requestGeneration === historyRefreshRequestGeneration) refreshInFlight = false;
    }
  },

  followConversation: async (workspaceId, conversationId) => {
    historyRequestGeneration += 1;
    historyRefreshRequestGeneration += 1;
    eventRequestGeneration += 1;
    refreshInFlight = false;
    set({
      selectedRunId: null,
      historySnapshot: null,
      historyError: null,
      loadingRun: false,
      loadingEvents: false,
    });
    await get().loadByConversation(workspaceId, conversationId);
  },

  refresh: async (workspaceId: string, runId: string) => {
    if (get().historySnapshot?.activeRun?.run_id === runId && get().activeRun?.run_id !== runId) {
      await get().refreshHistory();
      return;
    }
    const generation = loadGeneration;
    const historyGeneration = historyRequestGeneration;
    const requestGeneration = ++refreshRequestGeneration;
    const scope = get().taskScope;
    if (scope && scope.workspaceId !== workspaceId) return;
    const after = get().lastSeq;
    refreshInFlight = true;
    try {
      const [run, rawPage] = await Promise.all([
        taskRuntimeApi.getRun(workspaceId, runId, scope?.workspaceGeneration),
        taskRuntimeApi.listEvents(workspaceId, runId, after, scope?.workspaceGeneration),
      ]);
      if (generation !== loadGeneration || requestGeneration !== refreshRequestGeneration) return;
      if (!run || run.run_id !== runId || run.workspace_id !== workspaceId)
        throw new Error(`TaskRuntime run ${runId} 暂时不可用或目标不匹配`);
      const page = checkEventPage(rawPage, runId, after);
      const snapshot = await loadRunSnapshot(workspaceId, run, scope?.workspaceGeneration);
      validateRunRecords(run, snapshot.todos, snapshot.invocations, recordDatabase(page));
      if (
        generation !== loadGeneration ||
        requestGeneration !== refreshRequestGeneration ||
        get().lastSeq !== after
      )
        return;
      if (hasNewerRunProjection(get(), run)) return;
      if (!scope?.workspaceGeneration) throw new Error('工具运行刷新缺少原工作空间代际');
      const toolDatabaseOwner = bindToolDatabaseOwner(
        get().toolDatabaseOwner,
        run,
        page,
        scope.workspaceGeneration
      );
      const toolObservation = await observeToolSummariesForPage(
        scope,
        run,
        page,
        snapshot.invocations,
        snapshot.nextInvocationAfterId,
        get().pendingToolDetailKeys
      );
      if (
        generation !== loadGeneration ||
        requestGeneration !== refreshRequestGeneration ||
        get().lastSeq !== after
      )
        return;
      ingestTaskRuntimeSubagentEvents(run, page.events);
      ingestOrdinaryInvocations(
        snapshot.invocations,
        {
          workspaceId: run.workspace_id,
          workspaceGeneration: scope?.workspaceGeneration ?? '',
        },
        run
      );
      const pendingToolDetailKeys = applyToolSummaryBatch(
        get().pendingToolDetailKeys,
        toolObservation,
        run
      );
      ingestTaskRuntimeToolExecutions(
        run,
        page.events,
        toolObservation.childConversations,
        toolObservation.persistedTools
      );
      const current: TaskRuntimeView = {
        ...snapshot,
        activeRun: run,
        pendingToolDetailKeys,
        toolDatabaseOwner,
        toolReadError: toolObservation.toolReadError,
        events: [...get().events, ...page.events].slice(-MAX_EVENTS),
        goalActivityProjection: mergeGoalActivityProjection(
          get().goalActivityProjection,
          page.events,
          run.run_id
        ),
        lastSeq: page.next_after_sequence,
        hasMoreEvents: page.has_more,
        error: null,
      };
      const history = get().historySnapshot;
      set({
        ...current,
        ...(historyGeneration === historyRequestGeneration && get().selectedRunId === runId
          ? {
              historySnapshot:
                history?.activeRun?.run_id === runId &&
                history.activeRun.workspace_id === workspaceId
                  ? {
                      ...history,
                      ...snapshot,
                      activeRun: run,
                      pendingToolDetailKeys,
                      toolDatabaseOwner,
                      toolReadError: toolObservation.toolReadError,
                      error: null,
                    }
                  : current,
              loadingRun: false,
            }
          : {}),
      });
      if (['pending', 'running', 'paused'].includes(run.status))
        get().startPolling(workspaceId, runId);
    } catch (error) {
      if (generation === loadGeneration && requestGeneration === refreshRequestGeneration)
        set({ error: error instanceof Error ? error.message : String(error) });
    } finally {
      if (requestGeneration === refreshRequestGeneration) refreshInFlight = false;
    }
  },

  loadMoreWorkTodos: async () => {
    const before = taskRuntimePresentation(get());
    const run = before.activeRun;
    const scope = get().taskScope;
    const cursor = before.nextTodoAfterId;
    const generation = historyRequestGeneration;
    const chatGeneration = loadGeneration;
    if (!run || !scope || !cursor) return;
    const page = await taskRuntimeApi.listWorkTodos(scope, run.run_id, cursor);
    if (
      generation !== historyRequestGeneration ||
      chatGeneration !== loadGeneration ||
      !sameProductDataScope(
        get().taskScope ?? { workspaceId: '', workspaceGeneration: '' },
        scope
      ) ||
      taskRuntimePresentation(get()) !== before
    )
      return;
    if (page.next_after_id === cursor || page.items.length > 100 || !before.toolDatabaseOwner)
      throw new Error('工作安排后续页不属于原运行或未前进');
    validateRunRecords(run, page.items, [], before.toolDatabaseOwner);
    const patch = { todos: page.items, nextTodoAfterId: page.next_after_id };
    if (get().selectedRunId && get().historySnapshot)
      set({ historySnapshot: { ...get().historySnapshot!, ...patch } });
    else set(patch);
  },
  loadMoreAgentInvocations: async () => {
    const before = taskRuntimePresentation(get());
    const run = before.activeRun;
    const scope = get().taskScope;
    const cursor = before.nextInvocationAfterId;
    const generation = historyRequestGeneration;
    const chatGeneration = loadGeneration;
    if (!run || !scope || !cursor) return;
    const page = await taskRuntimeApi.listAgentInvocations(scope, run.run_id, undefined, cursor);
    if (
      generation !== historyRequestGeneration ||
      chatGeneration !== loadGeneration ||
      !sameProductDataScope(
        get().taskScope ?? { workspaceId: '', workspaceGeneration: '' },
        scope
      ) ||
      taskRuntimePresentation(get()) !== before
    )
      return;
    if (page.next_after_id === cursor || page.items.length > 100 || !before.toolDatabaseOwner)
      throw new Error('调用后续页不属于原运行或未前进');
    validateRunRecords(run, [], page.items, before.toolDatabaseOwner);
    ingestOrdinaryInvocations(page.items, scope, run);
    const patch = { invocations: page.items, nextInvocationAfterId: page.next_after_id };
    if (get().selectedRunId && get().historySnapshot)
      set({ historySnapshot: { ...get().historySnapshot!, ...patch } });
    else set(patch);
  },

  loadMoreEvents: async () => {
    const view = taskRuntimePresentation(get());
    const run = view.activeRun;
    if (!run || get().loadingEvents || !view.hasMoreEvents) return;
    const generation = ++eventRequestGeneration;
    set({ loadingEvents: true });
    try {
      await get().refresh(run.workspace_id, run.run_id);
    } finally {
      if (generation === eventRequestGeneration) set({ loadingEvents: false });
    }
  },

  loadByConversation: async (workspaceId: string, conversationId: string) => {
    const generation = ++loadGeneration;
    if (!get().selectedRunId) {
      eventRequestGeneration += 1;
      set({ loadingEvents: false });
    }
    refreshRequestGeneration += 1;
    refreshInFlight = false;
    get().stopPolling();
    const previousView = get();
    const scope = previousView.taskScope;
    let targetRunId: string | undefined;
    // 确认目标后只受同run规范提交退役；旧run刷新不能吞掉同会话的新run载入。
    const ownsInitialData = () => {
      const current = get();
      return (
        generation === loadGeneration &&
        (scope
          ? !!current.taskScope && sameProductDataScope(current.taskScope, scope)
          : !current.taskScope) &&
        ((targetRunId !== undefined && current.activeRun?.run_id !== targetRunId) ||
          (current.activeRun === previousView.activeRun && current.events === previousView.events))
      );
    };
    const token = scope?.workspaceId === workspaceId ? scope.workspaceGeneration : undefined;
    set({ focusedAddress: viewAddress(workspaceId, conversationId), toolReadError: null });
    try {
      const run = await taskRuntimeApi.latestRunForConversation(workspaceId, conversationId, token);
      targetRunId = run?.run_id;
      if (!ownsInitialData()) return;
      if (run) {
        if (run.workspace_id !== workspaceId || run.conversation_id !== conversationId)
          throw new Error('TaskRuntime 返回了不属于当前会话的运行');
        if (!token) throw new Error('运行读取缺少原工作空间代际');
        const {
          snapshot,
          page,
          childConversations,
          persistedTools,
          pendingToolDetailKeys,
          toolReadError,
          toolDatabaseOwner,
        } = await initialRunData(workspaceId, run, token, get().toolDatabaseOwner);
        if (!ownsInitialData() || hasNewerRunProjection(get(), run)) return;
        ingestTaskRuntimeSubagentEvents(run, page.events);
        ingestOrdinaryInvocations(
          snapshot.invocations,
          {
            workspaceId: run.workspace_id,
            workspaceGeneration: scope?.workspaceGeneration ?? '',
          },
          run
        );
        ingestTaskRuntimeToolExecutions(run, page.events, childConversations, persistedTools);
        set({
          ...snapshot,
          activeRun: run,
          pendingToolDetailKeys,
          toolDatabaseOwner,
          toolReadError,
          events: page.events,
          goalActivityProjection: mergeGoalActivityProjection(undefined, page.events, run.run_id),
          lastSeq: page.next_after_sequence,
          hasMoreEvents: page.has_more,
          error: null,
        });
        if (['pending', 'running', 'paused'].includes(run.status))
          get().startPolling(workspaceId, run.run_id);
      } else {
        set({
          activeRun: null,
          toolDatabaseOwner: null,
          toolReadError: null,

          todos: [],
          nextTodoAfterId: null,
          invocations: [],
          nextInvocationAfterId: null,
          events: [],
          goalActivityProjection: mergeGoalActivityProjection(undefined, [], null),
          artifacts: [],
          recoveryBlockers: [],
          continuation: null,
          backgroundCells: [],
          pendingToolDetailKeys: [],
          lastSeq: '0',
          hasMoreEvents: false,
          error: null,
        });
      }
    } catch (error) {
      if (ownsInitialData()) set({ error: error instanceof Error ? error.message : String(error) });
    } finally {
      if (generation === loadGeneration) {
        const current = get().activeRun;
        const history = get().historySnapshot?.activeRun;
        const pending = [current, history].find(
          (run) => run && ['pending', 'running', 'paused'].includes(run.status)
        );
        if (pending) get().startPolling(pending.workspace_id, pending.run_id);
      }
    }
  },

  cancel: (runId) =>
    runAction(
      get,
      set,
      runId,
      (address, view) => {
        const scope = productDataScope(useWorkspaceStore.getState().current);
        if (
          get().activeRun?.run_id === address.run_id &&
          view?.activeRun?.conversation_id === useConversationStore.getState().activeId &&
          scope.workspaceId === address.workspace_id &&
          scope.workspaceGeneration === address.workspace_generation
        )
          useChatPreviewStore.getState().close();
        return taskRuntimeApi.cancelRun(
          address.workspace_id,
          address.run_id,
          address.workspace_generation
        );
      },
      false,
      undefined,
      true
    ),

  pause: (runId) =>
    runAction(get, set, runId, (address) =>
      taskRuntimeApi.pauseRun(address.workspace_id, address.run_id, address.workspace_generation)
    ),

  updateGoal: async (runId, expectedRevision, goal, reason) => {
    const result = await runAction(
      get,
      set,
      runId,
      (address) =>
        taskRuntimeApi.updateGoal(
          address.workspace_id,
          address.run_id,
          expectedRevision,
          goal,
          reason,
          address.workspace_generation
        ),
      true,
      (updated, current) => {
        const previous = current.activeRun;
        if (
          !previous ||
          updated.run_id !== previous.run_id ||
          updated.workspace_id !== previous.workspace_id
        )
          throw new Error('目标更新回执不属于原工作空间或运行');
        const candidates = [get().activeRun, get().historySnapshot?.activeRun, updated].filter(
          (run): run is TaskRun =>
            !!run && run.run_id === updated.run_id && run.workspace_id === updated.workspace_id
        );
        const canonical = candidates.reduce((latest, run) =>
          run.goal_revision > latest.goal_revision ? run : latest
        );
        return {
          activeRun: canonical.goal_revision > previous.goal_revision ? canonical : previous,
        };
      },
      true,
      true
    );
    return result !== undefined;
  },

  updateContinuationBudgets: async (runId, tokenBudget, timeBudgetSeconds) => {
    await runAction(get, set, runId, (address) =>
      taskRuntimeApi.configureContinuation(
        address.workspace_id,
        address.run_id,
        tokenBudget,
        timeBudgetSeconds,
        address.workspace_generation
      )
    );
  },

  openInterruptPrompt: (data) => set({ interruptPrompt: data }),
  dismissInterruptPrompt: () => set({ interruptPrompt: null }),

  resumeTaskRun: (target) => {
    const prompt = get().interruptPrompt;
    const ownsView = captureConversationView();
    const previewEpoch = useChatPreviewStore.getState().activation;
    return runAction(
      get,
      set,
      target,
      async (address, view) => {
        const receipt = await taskRuntimeApi.resumeRun(
          address.workspace_id,
          address.run_id,
          address.workspace_generation
        );
        validateResumeReceipt(receipt, address, view?.activeRun?.conversation_id);
        const conversationId = view?.activeRun?.conversation_id;
        const scope = productDataScope(useWorkspaceStore.getState().current);
        if (
          receipt.kind === 'continuation_resumed' &&
          receipt.turn_id &&
          conversationId &&
          ownsView() &&
          useChatPreviewStore.getState().activation === previewEpoch &&
          !useWorkspaceStore.getState().isLoading &&
          !useConversationStore.getState().isLoading &&
          scope.workspaceId === address.workspace_id &&
          scope.workspaceGeneration === address.workspace_generation &&
          useConversationStore.getState().activeId === conversationId &&
          get().activeRun?.run_id === address.run_id &&
          get().taskScope?.workspaceId === address.workspace_id &&
          get().taskScope?.workspaceGeneration === address.workspace_generation
        )
          useChatPreviewStore.getState().arm({
            workspace_id: address.workspace_id,
            workspace_generation: address.workspace_generation,
            conversation_id: conversationId,
            turn_id: receipt.turn_id,
            message_id: receipt.turn_id,
          });
        if (
          !('previous_run_id' in receipt) &&
          prompt?.runId === address.run_id &&
          get().interruptPrompt === prompt &&
          get().taskScope?.workspaceGeneration === address.workspace_generation &&
          get().taskScope?.workspaceId === address.workspace_id
        )
          set({ interruptPrompt: null });
        return receipt;
      },
      false,
      undefined,
      false,
      false,
      (receipt) => !('previous_run_id' in receipt)
    );
  },
  resolveRecoveryExecution: async (executionId, callId, reason, targetRunId) => {
    const checkedReason = reason.trim();
    if (!checkedReason) throw new Error('解除阻塞前必须填写人工检查说明');
    const result = await runAction(
      get,
      set,
      targetRunId,
      async (address, view) => {
        const original = view?.recoveryBlockers.some(
          (blocker) =>
            blocker.run_id === address.run_id &&
            (blocker.execution_id ?? null) === executionId &&
            (blocker.call_id ?? null) === callId
        );
        if (!original) throw new Error('原执行恢复阻塞已变化，请重新读取');
        await taskRuntimeApi.resolveRecoveryExecution(
          address.workspace_id,
          address.workspace_generation,
          address.run_id,
          executionId,
          callId,
          checkedReason
        );
        return true;
      },
      false,
      undefined,
      true
    );
    return result === true;
  },

  reset: () => {
    loadGeneration += 1;
    inventoryRequestGeneration += 1;
    historyRequestGeneration += 1;
    eventRequestGeneration += 1;
    refreshRequestGeneration += 1;
    refreshInFlight = false;
    get().stopPolling();
    set({
      taskScope: null,
      historySnapshot: null,
      historyError: null,
      selectedRunId: null,
      runPage: [],
      runStatuses: [],
      nextRunContinuation: null,
      loadingRuns: false,
      runListError: null,
      loadingRun: false,
      hasMoreEvents: false,
      loadingEvents: false,
      focusedAddress: null,
      activeRun: null,

      todos: [],
      nextTodoAfterId: null,
      invocations: [],
      nextInvocationAfterId: null,
      events: [],
      goalActivityProjection: mergeGoalActivityProjection(undefined, [], null),
      artifacts: [],
      recoveryBlockers: [],
      continuation: null,
      backgroundCells: [],
      pendingToolDetailKeys: [],
      toolDatabaseOwner: null,
      toolReadError: null,
      lastSeq: '0',
      error: null,
      interruptPrompt: null,
    });
  },
}));

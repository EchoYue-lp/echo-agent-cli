// @vitest-environment jsdom
import { createHash, webcrypto } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import type {
  ToolExecution,
  ToolExecutionDetailManifest,
  ToolExecutionDetailPage,
} from '../../types/api';
import type { AgentInvocationPage, WorkTodo, WorkTodoPage } from '../../types/ordinaryWork';
import type { TaskEventPage } from '../../api/endpoints';
import type {
  BackgroundCellState,
  RecoveryBlocker,
  RunContinuationState,
  RuntimeArtifact,
  TaskRun,
} from '../../generated';
import { bindToolExecutionScope } from '../../lib/toolExecutionScope';
import { useToolExecutionStore } from '../../stores/toolExecutionStore';
import { useTaskRuntimeStore } from '../../stores/taskRuntimeStore';
import { useChatStore } from '../../stores/chatStore';
import { ingestOrdinaryInvocations, useSubagentRunStore } from '../../stores/subagentRunStore';
import { InlineToolCall } from './InlineToolCall';
import { SubagentStreamBlock } from './SubagentStreamBlock';

// The coordinator must supply all three real producer documents. Missing current
// evidence fails collection instead of silently excluding a functional case.
const directory = resolve(
  process.env.ECHO_ORDINARY_WORK_CURRENT_WIRE_DIR ??
    resolve(process.cwd(), 'src/fixtures/ordinary-work-current')
);
const workspaceRoot = resolve(process.cwd(), '../..');
const originalScenarios = ['coordinator-todo', 'ordinary-multiple-calls'] as const;
const scenarios = [...originalScenarios, 'ordinary-new-parent-continuation'] as const;
type Scenario = (typeof scenarios)[number];
interface CapturedTool {
  summary: ToolExecution;
  manifest: ToolExecutionDetailManifest;
  output_pages: { cursor: string | null; response: ToolExecutionDetailPage }[];
}
interface CapturedWork {
  scenario: Scenario;
  workspace_generation: string;
  tools: CapturedTool[];
  invocation_page: AgentInvocationPage;
}
interface CapturedContinuationWork extends CapturedWork {
  database: { database_id: string; product_data_generation: string };
  parent_run: TaskRun;
  stable_owner_run: TaskRun;
  todo_page: WorkTodoPage;
  previous_invocation_page: AgentInvocationPage;
  stable_session: {
    owner: WorkTodo['owner'];
    revision: string;
    session_id: string;
    agent_id: string;
    agent_role: string;
    conversation_id: string;
  };
  query_snapshot: {
    latest_run: TaskRun;
    event_page: TaskEventPage;
    artifacts: RuntimeArtifact[];
    recovery_blockers: RecoveryBlocker[];
    continuation: RunContinuationState | null;
    background_cells: BackgroundCellState[];
  };
}
interface CurrentProvenance {
  schema: 'echo-ordinary-work-current-ipc-provenance-v1';
  captures: Record<
    Scenario,
    { bytes: number; sha256: string; export_receipt: string; export_receipt_sha256: string }
  >;
  producer_executable_sha256: string;
  producer_binding: string;
  producer_binding_sha256: string;
  producer_source_freeze: string;
  producer_source_freeze_sha256: string;
  not_exercised: string[];
}
const provenance = JSON.parse(
  readFileSync(resolve(directory, 'provenance.json'), 'utf8')
) as CurrentProvenance;
const bytes = Object.fromEntries(
  scenarios.map((scenario) => [scenario, readFileSync(resolve(directory, `${scenario}.json`))])
) as Record<Scenario, Buffer>;
const captures = Object.fromEntries(
  scenarios.map((scenario) => [scenario, JSON.parse(bytes[scenario].toString('utf8'))])
) as Record<Scenario, CapturedWork>;
const continuedCapture = captures['ordinary-new-parent-continuation'] as CapturedContinuationWork;
const hash = (value: string | Uint8Array) => createHash('sha256').update(value).digest('hex');
const transport = vi.hoisted(() => ({ apiInvoke: vi.fn(), isTauri: () => true }));
vi.mock('../../lib/tauri-bridge', () => ({
  ...transport,
  errorMessage: (error: unknown) => (error instanceof Error ? error.message : String(error)),
}));

function boundTool(capture: CapturedWork, tool: CapturedTool): ToolExecution {
  if (!tool.summary.conversation_id || !tool.summary.database_id)
    throw new Error('current Rust tool summary lost its original physical scope');
  return bindToolExecutionScope(
    [tool.summary],
    {
      workspaceId: tool.summary.workspace_id,
      workspaceGeneration: capture.workspace_generation,
    },
    tool.summary.conversation_id,
    tool.summary.database_id
  )[0]!;
}

function requestScope(capture: CapturedWork, tool: CapturedTool) {
  return {
    workspaceId: tool.summary.workspace_id,
    workspaceGeneration: capture.workspace_generation,
    databaseId: tool.summary.database_id,
    conversationId: tool.summary.conversation_id,
    detailRef: tool.summary.detail_ref,
  };
}
function sameRequest(left: unknown, right: unknown) {
  const ordered = (value: unknown): unknown => {
    if (Array.isArray(value)) return value.map(ordered);
    if (value && typeof value === 'object')
      return Object.fromEntries(
        Object.entries(value)
          .filter(([, item]) => item !== undefined)
          .sort(([a], [b]) => a.localeCompare(b))
          .map(([key, item]) => [key, ordered(item)])
      );
    return value;
  };
  return JSON.stringify(ordered(left)) === JSON.stringify(ordered(right));
}
const missing: { command: string; args: unknown }[] = [];

beforeEach(() => {
  vi.stubGlobal('crypto', webcrypto);
  useToolExecutionStore.getState().clear();
  useTaskRuntimeStore.getState().reset();
  useChatStore.getState().clearMessages();
  useSubagentRunStore.getState().clear();
  missing.length = 0;
  transport.apiInvoke.mockReset();
  // Mock only the bridge. Every response is an original repository read;
  // no output, successful result, invocation or empty page is fabricated.
  transport.apiInvoke.mockImplementation(async (command: string, args: unknown) => {
    const continuation = continuedCapture;
    const runScope = {
      workspaceId: continuation.parent_run.workspace_id,
      workspaceGeneration: continuation.workspace_generation,
      runId: continuation.parent_run.run_id,
    };
    if (
      command === 'latest_task_run_for_conversation' &&
      sameRequest(args, {
        workspaceId: runScope.workspaceId,
        workspaceGeneration: runScope.workspaceGeneration,
        conversationId: continuation.parent_run.conversation_id,
      })
    )
      return structuredClone(continuation.query_snapshot.latest_run);
    if (
      command === 'list_work_todos' &&
      sameRequest(args, { ...runScope, afterId: null, limit: 100 })
    )
      return structuredClone(continuation.todo_page);
    if (
      command === 'list_agent_invocations' &&
      sameRequest(args, { ...runScope, afterId: null, limit: 100 })
    )
      return structuredClone(continuation.invocation_page);
    if (
      command === 'list_task_events' &&
      sameRequest(args, { ...runScope, sinceSeq: '0', limit: 256 })
    )
      return structuredClone(continuation.query_snapshot.event_page);
    if (sameRequest(args, runScope)) {
      if (command === 'list_task_artifacts')
        return structuredClone(continuation.query_snapshot.artifacts);
      if (command === 'list_recovery_blockers')
        return structuredClone(continuation.query_snapshot.recovery_blockers);
      if (command === 'get_task_continuation')
        return structuredClone(continuation.query_snapshot.continuation);
      if (command === 'list_task_background_cells')
        return structuredClone(continuation.query_snapshot.background_cells);
    }
    for (const capture of Object.values(captures)) {
      for (const tool of capture.tools) {
        const scope = requestScope(capture, tool);
        if (command === 'get_tool_execution_detail' && sameRequest(args, scope))
          return structuredClone(tool.manifest);
        if (command === 'read_tool_execution_output')
          for (const page of tool.output_pages)
            if (sameRequest(args, { ...scope, cursor: page.cursor, limit: 64 * 1024 }))
              return structuredClone(page.response);
      }
    }
    missing.push({ command, args });
    throw new Error(`current Rust producer did not capture the exact ${command} request`);
  });
});
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  expect(missing).toEqual([]);
});

it('binds all actual current work captures to natural producer exits, the retained program and unchanged compiled source', () => {
  expect(provenance.schema).toBe('echo-ordinary-work-current-ipc-provenance-v1');
  expect(Object.keys(provenance.captures).sort()).toEqual([...scenarios].sort());
  for (const scenario of scenarios) {
    const original = provenance.captures[scenario];
    const capture = captures[scenario];
    expect(capture.scenario).toBe(scenario);
    expect(bytes[scenario].length).toBe(original.bytes);
    expect(hash(bytes[scenario])).toBe(original.sha256);
    const receiptBytes = readFileSync(resolve(workspaceRoot, original.export_receipt));
    expect(hash(receiptBytes)).toBe(original.export_receipt_sha256);
    const receipt = JSON.parse(receiptBytes.toString('utf8')) as {
      exitCode: number;
      signal: string | null;
    };
    expect(receipt.exitCode).toBe(0);
    expect(receipt.signal).toBeNull();
    expect(capture.tools.length).toBeGreaterThan(0);
    for (const tool of capture.tools) {
      expect(tool.summary.status).toBe('succeeded');
      expect(tool.manifest.id).toBe(tool.summary.id);
      expect(tool.manifest.status).toBe(tool.summary.status);
      expect(tool.output_pages.length).toBeGreaterThan(0);
      expect(tool.output_pages[0]!.cursor).toBeNull();
      for (let index = 1; index < tool.output_pages.length; index++) {
        const previous = tool.output_pages[index - 1]!.response;
        expect(previous.complete).toBe(false);
        expect(previous.next_cursor).toBeTruthy();
        expect(tool.output_pages[index]!.cursor).toBe(previous.next_cursor);
      }
      expect(tool.output_pages.at(-1)!.response.complete).toBe(true);
    }
  }
  const bindingBytes = readFileSync(resolve(workspaceRoot, provenance.producer_binding));
  expect(hash(bindingBytes)).toBe(provenance.producer_binding_sha256);
  const binding = JSON.parse(bindingBytes.toString('utf8')) as {
    artifacts: { retained: string; sha256: string }[];
    source_manifest_sha256: string;
    source_drift: string[];
    unexpected_missing_dependencies: string[];
  };
  expect(binding.source_drift).toEqual([]);
  expect(binding.unexpected_missing_dependencies).toEqual([]);
  const program = binding.artifacts.find(
    (row) => !row.retained.endsWith('.d') && row.sha256 === provenance.producer_executable_sha256
  );
  expect(program).toBeDefined();
  if (!program) throw new Error('current producer executable is absent from its original binding');
  expect(hash(readFileSync(resolve(workspaceRoot, program.retained)))).toBe(program.sha256);
  const freezeBytes = readFileSync(resolve(workspaceRoot, provenance.producer_source_freeze));
  expect(hash(freezeBytes)).toBe(provenance.producer_source_freeze_sha256);
  expect(binding.source_manifest_sha256).toBe(provenance.producer_source_freeze_sha256);
  const freeze = JSON.parse(freezeBytes.toString('utf8')) as {
    files: { path: string; sha256: string }[];
  };
  expect(freeze.files.length).toBeGreaterThan(0);
  for (const row of freeze.files)
    expect(hash(readFileSync(resolve(workspaceRoot, row.path)))).toBe(row.sha256);
  expect(provenance.not_exercised).toContain('actual_OS_GUI');
  expect(provenance.not_exercised).toContain('AppHandle_IPC');
});

async function openOriginalTool(capture: CapturedWork, original: CapturedTool) {
  const tool = boundTool(capture, original);
  useToolExecutionStore.getState().ingest(tool);
  const view = render(<InlineToolCall toolId={tool.id} />);
  fireEvent.click(view.getByRole('button'));
  await view.findByText('参数');
  const outputCalls = () =>
    transport.apiInvoke.mock.calls.filter(
      ([command, args]) =>
        command === 'read_tool_execution_output' &&
        (args as { detailRef?: string }).detailRef === tool.detail_ref
    );
  await waitFor(() => expect(outputCalls()).toHaveLength(1));
  for (let index = 1; index < original.output_pages.length; index++) {
    await waitFor(() =>
      expect((view.getByRole('button', { name: '加载更多' }) as HTMLButtonElement).disabled).toBe(
        false
      )
    );
    fireEvent.click(view.getByRole('button', { name: '加载更多' }));
    await waitFor(() => expect(outputCalls()).toHaveLength(index + 1));
    await waitFor(() => {
      for (const chunk of original.output_pages[index]!.response.chunks)
        if (chunk.text)
          expect(
            view.getAllByText(chunk.text, { exact: true, normalizer: (value) => value }).length
          ).toBeGreaterThan(0);
    });
  }
  for (const page of original.output_pages)
    for (const chunk of page.response.chunks)
      if (chunk.text)
        expect(
          view.getAllByText(chunk.text, { exact: true, normalizer: (value) => value }).length
        ).toBeGreaterThan(0);
  expect(transport.apiInvoke).toHaveBeenCalledWith(
    'get_tool_execution_detail',
    requestScope(capture, original)
  );
  return { view, tool };
}

it.each(originalScenarios)(
  'consumes every original Todo result in %s through endpoints, store and React without settling another authority',
  async (scenario) => {
    const capture = captures[scenario];
    const taskBefore = useTaskRuntimeStore.getState();
    const chatBefore = useChatStore.getState();
    const callsBefore = useSubagentRunStore.getState();
    const todos = capture.tools.filter((tool) =>
      ['todo_update', 'todo_list'].includes(tool.summary.name)
    );
    expect(todos.length).toBeGreaterThan(0);
    let completed = 0;
    for (const original of todos) {
      const result = original.manifest.result;
      expect(result?.success).toBe(true);
      expect(result?.data_deferred).toBe(false);
      if (!result?.data_json) throw new Error('original complete Todo data is absent');
      const raw = JSON.parse(result.data_json) as WorkTodo | WorkTodoPage;
      const items = 'items' in raw ? raw.items : [raw];
      expect(items).toHaveLength(1);
      const { view, tool } = await openOriginalTool(capture, original);
      expect(view.getByRole('region', { name: '工作安排' })).toBeTruthy();
      expect(view.getByText(/Agent 调用和正式任务以各自结果为准/)).toBeTruthy();
      for (const item of items) {
        expect(view.getAllByText(item.content, { exact: true }).length).toBeGreaterThan(0);
        expect(item.owner.database_id).toBe(tool.database_id);
        expect(item.owner.owner_run_id).toBe(tool.run_id);
        expect(item.owner.scope_id).toBe(tool.workspace_id);
        expect(item.owner.scope_generation).toBe(item.owner.product_data_generation);
        expect(BigInt(item.revision)).toBeGreaterThan(0n);
        for (const field of ['task_id', 'dependencies', 'executor', 'claim', 'subagent_run_id'])
          expect(item).not.toHaveProperty(field);
        if (item.status === 'completed') {
          expect(view.getByText('已勾选完成')).toBeTruthy();
          completed++;
        }
      }
      expect(view.queryByRole('checkbox')).toBeNull();
      expect(useTaskRuntimeStore.getState()).toBe(taskBefore);
      expect(useChatStore.getState()).toBe(chatBefore);
      expect(useSubagentRunStore.getState()).toBe(callsBefore);
      view.unmount();
    }
    expect(completed).toBeGreaterThan(0);
  }
);

it('retains three actual executions in two child sessions and consumes their original tool outputs without merging or inventing a Goal result', async () => {
  const capture = captures['ordinary-multiple-calls'];
  const calls = capture.invocation_page;
  expect(calls.next_after_id).toBeNull();
  expect(calls.items).toHaveLength(3);
  expect(new Set(calls.items.map((call) => call.execution_id)).size).toBe(3);
  const sessionCounts = new Map<string, number>();
  for (const call of calls.items) {
    expect(call.status).toBe('settled');
    expect(call.outcome).toBe('completed');
    expect(call.result?.source_execution_id).toBe(call.execution_id);
    expect(call.result?.sha256).toMatch(/^[0-9a-f]{64}$/);
    expect(BigInt(call.result!.byte_length)).toBeGreaterThan(0n);
    expect(call.owner.owner_run_id).toBe(call.parent_run_id);
    sessionCounts.set(call.session_id, (sessionCounts.get(call.session_id) ?? 0) + 1);
  }
  expect([...sessionCounts.values()].sort()).toEqual([1, 2]);
  const tools = capture.tools.filter((tool) => tool.summary.name === 'agent_tool');
  expect(tools).toHaveLength(3);
  for (const original of tools) {
    const resultText = original.output_pages
      .flatMap((page) => page.response.chunks)
      .filter((chunk) => chunk.channel === 'result')
      .map((chunk) => chunk.text)
      .join('');
    const reply = JSON.parse(resultText) as {
      status: string;
      execution_id: string;
      session_id: string;
    };
    const call = calls.items.find((row) => row.execution_id === reply.execution_id);
    expect(call).toBeDefined();
    expect(reply.status).toBe('completed');
    expect(reply.session_id).toBe(call!.session_id);
    const { view } = await openOriginalTool(capture, original);
    expect(view.container.textContent).toContain(reply.execution_id);
    expect(view.container.textContent).toContain(reply.session_id);
    view.unmount();
  }
  const scope = {
    workspaceId: calls.items[0]!.owner.scope_id,
    workspaceGeneration: capture.workspace_generation,
  };
  const taskBefore = useTaskRuntimeStore.getState();
  const chatBefore = useChatStore.getState();
  ingestOrdinaryInvocations(calls.items, scope);
  ingestOrdinaryInvocations(calls.items, scope);
  const projected = Object.values(useSubagentRunStore.getState().runs);
  expect(projected).toHaveLength(3);
  for (const call of calls.items) {
    const row = projected.find((item) => item.subagentRunId === call.execution_id)!;
    expect(row.invocation).toEqual(call);
    expect(row.agentSessionId).toBe(call.session_id);
    expect(row.status).toBe(call.outcome);
    expect(row.controlScope).toEqual(scope);
  }
  render(
    <>
      {projected.map((row) => (
        <SubagentStreamBlock key={row.subagentRunId} run={row} readOnlySource />
      ))}
    </>
  );
  expect(screen.getAllByText('已完成', { exact: true })).toHaveLength(3);
  expect(useTaskRuntimeStore.getState()).toBe(taskBefore);
  expect(useChatStore.getState()).toBe(chatBefore);
});

it('loads the real new parent through the API while retaining the stable session owner, previous results and conversation Todo', async () => {
  const capture = continuedCapture;
  const previous = captures['ordinary-multiple-calls'];
  const parent = capture.parent_run;
  const stableOwner = capture.stable_owner_run;
  const snapshot = capture.query_snapshot;
  expect(parent.run_id).not.toBe(stableOwner.run_id);
  expect(parent.conversation_id).toBe(stableOwner.conversation_id);
  expect(parent.workspace_id).toBe(stableOwner.workspace_id);
  expect(snapshot.latest_run).toEqual(parent);
  expect(parent.status).toBe('completed');
  expect(stableOwner.status).toBe('completed');
  expect(snapshot.event_page.has_more).toBe(false);
  expect(snapshot.event_page.tool_database_id).toBe(capture.database.database_id);
  expect(snapshot.event_page.tool_product_data_generation).toBe(
    capture.database.product_data_generation
  );
  expect(capture.invocation_page.next_after_id).toBeNull();
  expect(capture.invocation_page.items).toHaveLength(1);
  expect(capture.previous_invocation_page).toEqual(previous.invocation_page);
  const call = capture.invocation_page.items[0]!;
  const session = capture.stable_session;
  const earlierCalls = capture.previous_invocation_page.items;
  const sameSession = earlierCalls.filter((row) => row.session_id === session.session_id);
  expect(earlierCalls).toHaveLength(3);
  expect(sameSession).toHaveLength(2);
  expect(new Set([...earlierCalls, call].map((row) => row.execution_id)).size).toBe(4);
  expect(new Set([...earlierCalls, call].map((row) => row.session_id)).size).toBe(2);
  expect(call.parent_run_id).toBe(parent.run_id);
  expect(call.owner.owner_run_id).toBe(stableOwner.run_id);
  expect(call.owner.owner_conversation_id).toBe(stableOwner.conversation_id);
  expect(call.owner).toEqual(session.owner);
  expect(call.owner.database_id).toBe(capture.database.database_id);
  expect(call.owner.scope_id).toBe(parent.workspace_id);
  expect(call.owner.product_data_generation).toBe(capture.database.product_data_generation);
  expect(call.owner.scope_generation).toBe(capture.database.product_data_generation);
  expect(call.session_id).toBe(session.session_id);
  expect(call.agent_id).toBe(session.agent_id);
  expect(call.agent_role).toBe(session.agent_role);
  expect(call.conversation_id).toBe(session.conversation_id);
  expect(call.status).toBe('settled');
  expect(call.outcome).toBe('completed');
  expect(call.result?.source_execution_id).toBe(call.execution_id);
  expect(call.result?.sha256).toMatch(/^[0-9a-f]{64}$/);
  expect(BigInt(call.result!.byte_length)).toBeGreaterThan(0n);
  for (const old of sameSession) {
    expect(old.owner).toEqual(call.owner);
    expect(old.parent_run_id).toBe(stableOwner.run_id);
    expect(old.conversation_id).toBe(call.conversation_id);
    expect(old.agent_id).toBe(call.agent_id);
    expect(old.result?.source_execution_id).toBe(old.execution_id);
    expect(old.result?.sha256).toMatch(/^[0-9a-f]{64}$/);
  }

  const scope = {
    workspaceId: parent.workspace_id,
    workspaceGeneration: capture.workspace_generation,
  };
  const chatBefore = useChatStore.getState();
  const originalOwnerRun = JSON.stringify(stableOwner);
  const originalOldResults = JSON.stringify(capture.previous_invocation_page);
  ingestOrdinaryInvocations(earlierCalls, scope, stableOwner);
  for (const tool of previous.tools)
    useToolExecutionStore.getState().ingest(boundTool(previous, tool));
  const previousTools = { ...useToolExecutionStore.getState().tools };

  useTaskRuntimeStore.getState().bindScope(scope);
  await useTaskRuntimeStore
    .getState()
    .loadByConversation(parent.workspace_id, parent.conversation_id);

  const state = useTaskRuntimeStore.getState();
  expect(state.error).toBeNull();
  expect(state.toolReadError).toBeNull();
  expect(state.activeRun).toEqual(parent);
  expect(state.toolDatabaseOwner).toEqual({
    run_id: parent.run_id,
    workspace_id: parent.workspace_id,
    workspace_generation: capture.workspace_generation,
    database_id: capture.database.database_id,
    product_data_generation: capture.database.product_data_generation,
  });
  expect(state.invocations).toEqual(capture.invocation_page.items);
  expect(state.todos).toEqual(capture.todo_page.items);
  expect(state.nextInvocationAfterId).toBeNull();
  expect(state.nextTodoAfterId).toBeNull();
  expect(state.events).toEqual(snapshot.event_page.events);
  expect(state.lastSeq).toBe(snapshot.event_page.next_after_sequence);
  expect(state.hasMoreEvents).toBe(false);
  expect(state.pollingInterval).toBeNull();
  expect(transport.apiInvoke).toHaveBeenCalledWith('latest_task_run_for_conversation', {
    workspaceId: scope.workspaceId,
    workspaceGeneration: scope.workspaceGeneration,
    conversationId: parent.conversation_id,
  });
  expect(transport.apiInvoke).toHaveBeenCalledWith('list_agent_invocations', {
    ...scope,
    runId: parent.run_id,
    sessionId: undefined,
    afterId: null,
    limit: 100,
  });

  const originalTodo = previous.tools
    .filter((tool) => ['todo_update', 'todo_list'].includes(tool.summary.name))
    .flatMap((tool) => {
      const data = tool.manifest.result?.data_json;
      if (!data) throw new Error('previous actual Todo data is absent');
      const value = JSON.parse(data) as WorkTodo | WorkTodoPage;
      return 'items' in value ? value.items : [value];
    })
    .filter((todo) => todo.status === 'completed')
    .at(-1);
  expect(originalTodo).toBeDefined();
  expect(capture.todo_page.items).toHaveLength(1);
  const todo = capture.todo_page.items[0]!;
  expect(todo.todo_id).toBe(originalTodo!.todo_id);
  expect(todo.content).toBe(originalTodo!.content);
  expect(todo.revision).toBe(originalTodo!.revision);
  expect(todo.status).toBe(originalTodo!.status);
  expect(todo.owner.owner_run_id).toBe(parent.run_id);
  expect(todo.owner.owner_conversation_id).toBe(parent.conversation_id);
  expect(todo.owner.database_id).toBe(capture.database.database_id);

  expect(capture.tools.filter((tool) => tool.summary.name === 'agent_tool')).toHaveLength(1);
  expect(capture.tools.some((tool) => tool.summary.name === 'todo_list')).toBe(true);
  for (const original of capture.tools) {
    expect(original.summary.run_id).toBe(parent.run_id);
    const { view } = await openOriginalTool(capture, original);
    if (original.summary.name === 'todo_list') {
      expect(view.getByRole('region', { name: '工作安排' })).toBeTruthy();
      expect(view.getByText(todo.content, { exact: true })).toBeTruthy();
      expect(view.getByText('已勾选完成')).toBeTruthy();
    } else if (original.summary.name === 'agent_tool') {
      const raw = original.output_pages
        .flatMap((page) => page.response.chunks)
        .filter((chunk) => chunk.channel === 'result')
        .map((chunk) => chunk.text)
        .join('');
      const reply = JSON.parse(raw) as {
        status: string;
        execution_id: string;
        session_id: string;
      };
      expect(reply.status).toBe(call.outcome);
      expect(reply.execution_id).toBe(call.execution_id);
      expect(reply.session_id).toBe(session.session_id);
      expect(view.container.textContent).toContain(call.execution_id);
      expect(view.container.textContent).toContain(session.session_id);
    }
    view.unmount();
  }
  const projected = Object.values(useSubagentRunStore.getState().runs);
  expect(projected).toHaveLength(4);
  const current = projected.find((row) => row.subagentRunId === call.execution_id)!;
  expect(current).toMatchObject({
    runId: parent.run_id,
    conversationId: parent.conversation_id,
    childConversationId: session.conversation_id,
    agentSessionId: session.session_id,
    status: call.outcome,
    invocation: call,
    controlScope: scope,
  });
  for (const old of earlierCalls)
    expect(projected.find((row) => row.subagentRunId === old.execution_id)?.invocation).toEqual(
      old
    );
  for (const [id, tool] of Object.entries(previousTools))
    expect(useToolExecutionStore.getState().tools[id]).toEqual(tool);
  render(
    <>
      {projected.map((row) => (
        <SubagentStreamBlock key={`${row.runId}:${row.subagentRunId}`} run={row} readOnlySource />
      ))}
    </>
  );
  expect(screen.getAllByText('已完成', { exact: true })).toHaveLength(4);
  expect(JSON.stringify(stableOwner)).toBe(originalOwnerRun);
  expect(JSON.stringify(capture.previous_invocation_page)).toBe(originalOldResults);
  expect(useTaskRuntimeStore.getState().activeRun).toEqual(parent);
  expect(useChatStore.getState()).toBe(chatBefore);
});

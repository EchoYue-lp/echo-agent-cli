// @vitest-environment jsdom
import { createHash, webcrypto } from 'node:crypto';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import type { DiagnosticRunSummary, RunDiagnostics, RunDiagnosticsPage } from '../../api/endpoints';
const api = vi.hoisted(() => ({ list: vi.fn(), get: vi.fn(), full: vi.fn(), readEvent: vi.fn() }));
vi.mock('../../api/endpoints', () => ({ runDiagnosticsApi: api }));
import { useWorkspaceStore } from '../../stores/workspaceStore';
import { historyDomainWorkspace } from '../../testing/historyDomainFixture';
import { ObservabilityPanel } from './ObservabilityPanel';

function diagnostics(id = 'diagnostic-A', tokens = 111): RunDiagnostics {
  return {
    diagnostic_id: id,
    traces: [],
    usage: {
      provider_reported_calls: 1,
      calls_missing_usage: 0,
      total_input_tokens: tokens,
      total_output_tokens: 2,
      total_cached_input_tokens: 0,
      total_cache_creation_input_tokens: 0,
    },
    cache: {
      read_rate: null,
      system_prefix_hash_changes: 0,
      tools_schema_hash_changes: 0,
      stable_prefix_hash_changes: 0,
    },
    context: {
      latest_estimated_context_tokens: 0,
      latest_context_limit_tokens: 10000,
      latest_breakdown: {
        system_tokens: 0,
        user_tokens: 0,
        assistant_tokens: 0,
        tool_tokens: 0,
        summary_tokens: 0,
        memory_tokens: 0,
      },
      max_protected_context_tokens: 0,
      max_protected_message_count: 0,
    },
    compressions: [],
    issues: [],
  };
}
function summary(id: string): DiagnosticRunSummary {
  return {
    diagnostic_id: id,
    trace_count: 1,
    status: 'completed',
    input_preview: id,
    started_at: '2026-11-14T00:00:00Z',
    agents: [],
    models: [],
    total_input_tokens: 999,
    total_output_tokens: 2,
    total_cached_input_tokens: 0,
    llm_calls: 1,
    calls_missing_usage: 0,
  };
}
function page(
  id = 'diagnostic-A',
  tokens = 111,
  next: string | null = 'opaque-next'
): RunDiagnosticsPage {
  return {
    diagnostics: diagnostics(id, tokens),
    diagnostics_complete: true,
    aggregation_scope: 'event_page',
    next_cursor: next,
    complete: next === null,
    deferred_events: [],
  };
}
const scope = {
  workspaceId: 'global',
  workspaceGeneration: 'global',
  databaseId: 'original-trace-db',
};
function list(id: string = scope.workspaceId, generation = scope.workspaceGeneration) {
  return {
    workspace_id: id,
    workspace_generation: generation,
    database_id: scope.databaseId,
    runs: [summary('diagnostic-A'), summary('diagnostic-B')],
  };
}
beforeEach(() => {
  useWorkspaceStore.setState({ current: null });
  vi.resetAllMocks();
  vi.stubGlobal('crypto', webcrypto);
  api.list.mockResolvedValue(list());
  api.get.mockImplementation(async (_scope, id: string) => page(id));
  api.full.mockImplementation(async (_scope, id: string) => diagnostics(id, 333));
});
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

it('labels page statistics and replaces the next page without claiming aggregate totals', async () => {
  render(<ObservabilityPanel />);
  await screen.findByText('本页统计 · 部分诊断；指标仅表示当前事件页');
  expect(api.full).not.toHaveBeenCalled();
  api.get.mockResolvedValueOnce(page('diagnostic-A', 222, null));
  fireEvent.click(screen.getByRole('button', { name: '下一页诊断' }));
  await screen.findByTitle('222');
  expect(screen.queryByTitle('111')).toBeNull();
  expect(api.get).toHaveBeenLastCalledWith(scope, 'diagnostic-A', 'opaque-next');
  fireEvent.click(screen.getByRole('button', { name: '显式读取完整运行诊断' }));
  await screen.findByText('已显式读取完整运行诊断');
  expect(api.full).toHaveBeenCalledExactlyOnceWith(scope, 'diagnostic-A');
});

it('ignores a late page after another diagnostic run is selected', async () => {
  let resolve: (value: RunDiagnosticsPage) => void = () => undefined;
  api.get.mockImplementation((_scope, id: string) =>
    id === 'diagnostic-A'
      ? new Promise<RunDiagnosticsPage>((next) => {
          resolve = next;
        })
      : Promise.resolve(page(id, 444, null))
  );
  render(<ObservabilityPanel />);
  await waitFor(() => expect(api.get).toHaveBeenCalledWith(scope, 'diagnostic-A'));
  fireEvent.click(screen.getByRole('button', { name: /diagnostic-B/ }));
  await screen.findByTitle('444');
  resolve(page('diagnostic-A', 555));
  await new Promise((next) => setTimeout(next, 0));
  expect(screen.queryByTitle('555')).toBeNull();
  expect(screen.getByTitle('444')).toBeDefined();
});

it('reads deferred UTF-8 bytes with exact hash before showing original large integers', async () => {
  const json = '{"sequence":9007199254740993,"text":"中文🧭"}';
  const bytes = new TextEncoder().encode(json);
  const reference = {
    snapshot: {
      store_id: 'original',
      scope_id: 'scope',
      run_id: 'run',
      history_epoch: '1',
      event_count: '2',
    },
    position: '9007199254740993',
    content_id: 'original-event',
    byte_length: String(bytes.length),
    sha256: createHash('sha256').update(json).digest('hex'),
  };
  api.get.mockResolvedValueOnce({
    ...page('diagnostic-A', 111, null),
    diagnostics_complete: false,
    deferred_events: [reference],
  });
  api.readEvent
    .mockResolvedValueOnce({
      bytes: [...bytes.slice(0, bytes.length - 2)],
      complete: false,
      next_offset: 'last-bytes',
    })
    .mockResolvedValueOnce({
      bytes: [...bytes.slice(bytes.length - 2)],
      complete: true,
      next_offset: null,
    });
  render(<ObservabilityPanel />);
  fireEvent.click(await screen.findByRole('button', { name: '读取原事件' }));
  await screen.findByText(json);
  expect(api.readEvent).toHaveBeenLastCalledWith(scope, reference, 'last-bytes');
  expect(api.full).not.toHaveBeenCalled();
});

it('keeps a late previous generation diagnostic out after the same workspace ID is replaced', async () => {
  const old = historyDomainWorkspace('same-workspace', 'generation-old');
  const replacement = historyDomainWorkspace('same-workspace', 'generation-new');
  useWorkspaceStore.setState({ current: old });
  api.list.mockImplementation(async (request) =>
    list(request.workspaceId, request.workspaceGeneration)
  );
  let resolve: (value: RunDiagnosticsPage) => void = () => undefined;
  api.get.mockImplementation((request, id) =>
    request.workspaceGeneration === 'generation-old'
      ? new Promise<RunDiagnosticsPage>((done) => {
          resolve = done;
        })
      : Promise.resolve(page(id, 777, null))
  );
  render(<ObservabilityPanel />);
  await waitFor(() =>
    expect(api.get).toHaveBeenCalledWith(
      {
        workspaceId: old.id,
        workspaceGeneration: old.product_data_generation,
        databaseId: scope.databaseId,
      },
      'diagnostic-A'
    )
  );
  useWorkspaceStore.setState({ current: replacement });
  await screen.findByTitle('777');
  resolve(page('diagnostic-A', 888));
  await new Promise((done) => setTimeout(done, 0));
  expect(screen.queryByTitle('888')).toBeNull();
  expect(api.get).toHaveBeenLastCalledWith(
    {
      workspaceId: replacement.id,
      workspaceGeneration: replacement.product_data_generation,
      databaseId: scope.databaseId,
    },
    'diagnostic-A'
  );
});

import { beforeEach, expect, it, vi } from 'vitest';
const bridge = vi.hoisted(() => ({ apiInvoke: vi.fn(), isTauri: vi.fn(() => true) }));
vi.mock('../lib/tauri-bridge', () => bridge);
import { conversationApi, runDiagnosticsApi, toolExecutionApi } from './endpoints';

const toolScope = {
  workspaceId: 'workspace',
  workspaceGeneration: 'original-generation',
  databaseId: 'original-tool-db',
  conversationId: 'conversation',
};
const traceScope = {
  workspaceId: 'workspace',
  workspaceGeneration: 'original-generation',
  databaseId: 'original-trace-db',
};
beforeEach(() => {
  bridge.apiInvoke.mockReset();
  bridge.apiInvoke.mockResolvedValue({});
});

it('preserves the required original generation, snapshot, stable ID and opaque cursor on native reads', async () => {
  const scope = { workspaceId: 'workspace', workspaceGeneration: 'original-generation' };
  const controller = new AbortController();
  await conversationApi.nativeDisplayPage(
    scope,
    'conversation',
    {
      snapshotId: 'snapshot',
      historyMessageId: '9007199254740993',
      displayRef: 'original-ref',
      cursor: 'opaque-cursor',
    },
    controller.signal
  );
  expect(bridge.apiInvoke).toHaveBeenLastCalledWith(
    'get_conversation_native_display_page',
    {
      ...scope,
      id: 'conversation',
      snapshotId: 'snapshot',
      historyMessageId: '9007199254740993',
      displayRef: 'original-ref',
      cursor: 'opaque-cursor',
    },
    controller.signal
  );
  await conversationApi.nativeActivityBody(
    scope,
    'conversation',
    {
      snapshotId: 'snapshot',
      historyMessageId: '9007199254740993',
      displayRef: 'original-ref',
      reference: 'original-activity',
      cursor: 'opaque-body',
    },
    controller.signal
  );
  expect(bridge.apiInvoke).toHaveBeenLastCalledWith(
    'read_conversation_native_activity_body',
    {
      ...scope,
      id: 'conversation',
      snapshotId: 'snapshot',
      historyMessageId: '9007199254740993',
      displayRef: 'original-ref',
      reference: 'original-activity',
      cursor: 'opaque-body',
    },
    controller.signal
  );
  await conversationApi.restore(scope, 'conversation', 'snapshot');
  expect(bridge.apiInvoke).toHaveBeenLastCalledWith('restore_conversation', {
    ...scope,
    id: 'conversation',
    snapshotId: 'snapshot',
  });
  await conversationApi.historyPage(scope, 'conversation', {
    snapshotId: 'snapshot',
    before: 'hb2-original-opaque',
    limit: 50,
  });
  expect(bridge.apiInvoke).toHaveBeenLastCalledWith('get_conversation_history_page', {
    ...scope,
    conversationId: 'conversation',
    snapshotId: 'snapshot',
    before: 'hb2-original-opaque',
    limit: 50,
  });
});

it('keeps bounded tool display, exact JSON parts and explicit canonical export as separate operations', async () => {
  await toolExecutionApi.detail(toolScope, 'detail');
  expect(bridge.apiInvoke).toHaveBeenLastCalledWith('get_tool_execution_detail', {
    ...toolScope,
    detailRef: 'detail',
  });
  await toolExecutionApi.readMetadata(toolScope, 'detail', 'result_data', 'opaque-json');
  expect(bridge.apiInvoke).toHaveBeenLastCalledWith('read_tool_execution_metadata', {
    ...toolScope,
    detailRef: 'detail',
    part: 'result_data',
    cursor: 'opaque-json',
    limit: 65536,
  });
  bridge.apiInvoke.mockResolvedValueOnce('{"result":{"data":9007199254740993}}');
  expect(await toolExecutionApi.canonicalDetail(toolScope, 'detail')).toBe(
    '{"result":{"data":9007199254740993}}'
  );
  expect(bridge.apiInvoke).toHaveBeenLastCalledWith('get_tool_execution_canonical_detail', {
    ...toolScope,
    detailRef: 'detail',
  });
});

it('binds diagnostic page and explicit full reads to their distinct commands', async () => {
  await runDiagnosticsApi.get(traceScope, 'diagnostic', 'next-opaque');
  expect(bridge.apiInvoke).toHaveBeenLastCalledWith('get_run_diagnostics', {
    ...traceScope,
    diagnosticId: 'diagnostic',
    cursor: 'next-opaque',
  });
  await runDiagnosticsApi.full(traceScope, 'diagnostic');
  expect(bridge.apiInvoke).toHaveBeenLastCalledWith('get_run_diagnostics_full', {
    ...traceScope,
    diagnosticId: 'diagnostic',
  });
});

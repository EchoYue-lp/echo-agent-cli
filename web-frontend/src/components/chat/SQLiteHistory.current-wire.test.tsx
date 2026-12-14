// @vitest-environment jsdom
import { createHash, webcrypto } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
// Current captures are mandatory: the coordinator supplies the raw producer
// document and its actual receipts/binding. Missing evidence is a test failure.
const workspaceRoot = resolve(process.cwd(), '../..');
const capturePath = resolve(
  process.env.ECHO_HISTORY_CURRENT_WIRE_PATH ??
    resolve(process.cwd(), 'src/fixtures/sqlite-history-current-ipc.json')
);
const provenancePath = resolve(
  process.env.ECHO_HISTORY_CURRENT_PROVENANCE_PATH ??
    resolve(process.cwd(), 'src/fixtures/sqlite-history-current-ipc.provenance.json')
);
const capturedBytes = readFileSync(capturePath);
const originalText = capturedBytes.toString('utf8');
interface CurrentProvenance {
  schema: 'echo-history-current-ipc-provenance-v1';
  bytes: number;
  sha256: string;
  producer_sha256: Record<string, string>;
  export_receipt: string;
  export_receipt_sha256: string;
  producer_executable_sha256: string;
  producer_binding: string;
  producer_binding_sha256: string;
  producer_source_freeze: string;
  producer_source_freeze_sha256: string;
  not_exercised: string[];
}
const provenance = JSON.parse(readFileSync(provenancePath, 'utf8')) as CurrentProvenance;
import { transcriptToolExecution } from '../../types/api';
import type {
  ConversationRecord,
  NativeHistoryDisplayPage,
  ConversationHistoryMessageRef,
  ToolExecution,
} from '../../types/api';

interface OriginalCapture {
  case_id: string;
  command: string;
  args: Record<string, unknown>;
  response: unknown;
}
interface OriginalCase {
  conversation_id: string;
  first_page: ConversationRecord;
  native_display_pages: NativeHistoryDisplayPage[];
  restore: {
    workspace_id: string;
    workspace_generation: string;
    conversation_id: string;
    snapshot_id: string;
    readiness: 'active' | 'ready';
    success: boolean;
  } | null;
  body_expectations: {
    reference: ConversationHistoryMessageRef;
    pages: number;
    bytes: string;
    sha256: string;
  }[];
  activity_body_expectations: {
    reference: { reference: string; bytes: string; sha256: string };
    pages: number;
  }[];
  upload_expectation?: { source: string; original_bytes: string; original_sha256: string };
  original_source_and_target_collision?: {
    source_database_id: string;
    target_database_id: string;
    collision_detail_ref: string;
    original_arguments: string;
    carrier: string;
  };
}
interface OriginalWire {
  schema: string;
  synthetic: boolean;
  source_sha256: Record<string, string>;
  cases: Record<string, OriginalCase>;
  transport: OriginalCapture[];
  tool_summary_request: {
    workspace_id: string;
    workspace_generation: string;
    database_id: string;
    conversation_id: string;
    lookups: Parameters<typeof toolExecutionApi.list>[1];
  };
  tool_summary_response: { summaries: ToolExecution[]; pending_detail_count: number };
}
// Parse as raw JSON rather than inferring a 17 MB TypeScript literal type.
const original = JSON.parse(originalText) as OriginalWire;
const caseNames = [
  'native',
  'plain_user',
  'resource_unknown',
  'resource_upload',
  'deferred_activity',
  'local_tools',
  'imported_tools',
  'independent_display_receipt',
  'independent_activity_receipt',
];
const transport = vi.hoisted(() => ({ apiInvoke: vi.fn(), isTauri: () => true }));
vi.hoisted(() =>
  Object.defineProperty(window, 'matchMedia', {
    configurable: true,
    value: () => ({ matches: false }),
  })
);
vi.mock('../../lib/tauri-bridge', () => ({
  ...transport,
  errorMessage: (error: unknown) => (error instanceof Error ? error.message : String(error)),
}));
vi.mock('vega-embed', () => ({ default: vi.fn(async () => ({ finalize: vi.fn() })) }));
vi.mock('vega-interpreter', () => ({ expressionInterpreter: {} }));
import { toolExecutionApi } from '../../api/endpoints';
import { ensureConversationReady, useConversationStore } from '../../stores/conversationStore';
import { useWorkspaceStore } from '../../stores/workspaceStore';
import { useChatStore } from '../../stores/chatStore';
import { useSubagentRunStore } from '../../stores/subagentRunStore';
import { useToolExecutionStore } from '../../stores/toolExecutionStore';
import { useTaskRuntimeStore } from '../../stores/taskRuntimeStore';
import { prepareHistoryResend } from '../../lib/prepareHistoryResend';
import { ConversationTimeline } from './ConversationTimeline';
import { InlineToolCall } from './InlineToolCall';

function ordered(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(ordered);
  if (typeof value === 'object' && value !== null)
    return Object.fromEntries(
      Object.entries(value)
        .sort(([a], [b]) => a.localeCompare(b))
        .filter(([, item]) => item !== undefined)
        .map(([key, item]) => [key, ordered(item)])
    );
  return value;
}
const requestKey = (command: string, args: Record<string, unknown>) =>
  JSON.stringify([command, ordered(args)]);
const actualResponses = new Map<string, OriginalCapture>();
for (const capture of original.transport) {
  const key = requestKey(capture.command, capture.args);
  const previous = actualResponses.get(key);
  if (
    previous &&
    JSON.stringify(ordered(previous.response)) !== JSON.stringify(ordered(capture.response))
  )
    throw new Error('same exact original Rust request has inconsistent captured responses');
  actualResponses.set(key, capture);
}
const missing: { command: string; args: Record<string, unknown> }[] = [];
function View() {
  const messages = useChatStore((state) => state.messages);
  const conversationId = useConversationStore((state) => state.activeId);
  return (
    <ConversationTimeline
      messages={messages}
      containerKey={conversationId ?? 'none'}
      targetScope={{ workspaceId: 'global', conversationId }}
    />
  );
}

beforeEach(() => {
  vi.clearAllMocks();
  vi.stubGlobal('crypto', webcrypto);
  missing.length = 0;
  useChatStore.getState().clearMessages();
  useTaskRuntimeStore.getState().reset();
  useSubagentRunStore.getState().clear();
  useToolExecutionStore.getState().clear();
  useWorkspaceStore.setState({ current: null, isLoading: false });
  useConversationStore.setState({
    workspaceId: 'global',
    activeId: null,
    isLoading: false,
    newConversationEpoch: 0,
  });
  // Only the transport is mocked. Responses are never filled from case oracles.
  transport.apiInvoke.mockImplementation(async (command: string, args: Record<string, unknown>) => {
    const capture = actualResponses.get(requestKey(command, args));
    if (capture) return structuredClone(capture.response);
    missing.push({ command, args });
    throw new Error(`not_exercised: original Rust response was not captured for ${command}`);
  });
});
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  // Store-only tool/import cases have no captured restore. They stay readonly.
  for (const call of missing) {
    expect(call.command).toBe('restore_conversation');
    const capturedCase = Object.values(original.cases).find(
      (item) => item.conversation_id === call.args.id
    );
    expect(capturedCase?.restore).toBeNull();
  }
});

async function loadCase(name: string) {
  const captured = original.cases[name]!;
  await act(async () =>
    expect(
      await useConversationStore
        .getState()
        .loadConversation(captured.conversation_id, undefined, false, undefined, false)
    ).toBe(true)
  );
  await waitFor(() =>
    expect(
      useChatStore
        .getState()
        .messages.every(
          (message) =>
            !message.nativeHistory || !['loading', 'unloaded'].includes(message.nativeHistory.state)
        )
    ).toBe(true)
  );
  for (const message of useChatStore.getState().messages)
    if (message.nativeHistory?.hasMore)
      await act(async () =>
        expect(
          await useConversationStore.getState().loadNativeHistoryMessage(message.id, true)
        ).toBe(true)
      );
  expect(useConversationStore.getState().history.restore).toBe('idle');
  expect(useChatStore.getState().isHistoryView).toBe(true);
  await act(async () =>
    expect(
      await ensureConversationReady({
        workspaceId: captured.first_page.workspace_id,
        workspaceGeneration: captured.first_page.workspace_generation,
      })
    ).toBe(Boolean(captured.restore))
  );
  if (captured.restore) {
    expect(useConversationStore.getState().history.restore).toBe('ready');
    expect(useChatStore.getState().isHistoryView).toBe(false);
  } else {
    expect(useConversationStore.getState().history.restore).toBe('failed');
    expect(useChatStore.getState().isHistoryView).toBe(true);
  }
  return captured;
}
const hash = (bytes: string | Uint8Array) => createHash('sha256').update(bytes).digest('hex');

it('binds all nine actual current captures to their naturally successful producer and unchanged compiled sources', () => {
  expect(provenance.schema).toBe('echo-history-current-ipc-provenance-v1');
  expect(capturedBytes.length).toBe(provenance.bytes);
  expect(hash(capturedBytes)).toBe(provenance.sha256);
  expect(original.schema).toBe('echo-history-ipc-v2');
  expect(original.synthetic).toBe(true);
  expect(Object.keys(original.cases).sort()).toEqual([...caseNames].sort());
  expect(original.source_sha256).toEqual(provenance.producer_sha256);
  const producerFiles: Record<string, string> = {
    conversations: 'echo-agent-cli/src/tauri/commands/conversations.rs',
    history: 'echo-agent-cli/src/tauri/commands/conversations_history.rs',
    display: 'echo-agent-cli/src/tauri/commands/conversations_history_display.rs',
    native_fields: 'echo-agent-cli/src/tauri/commands/conversations_history_native.rs',
    content: 'echo-agent-cli/src/tauri/commands/conversations_history_content.rs',
    tools: 'echo-agent-cli/src/tauri/commands/tool_executions.rs',
    attachment_producer: 'echo-agent-cli/echo-agent-app-core/src/attachments.rs',
    prepared_turn_producer: 'echo-agent-cli/echo-agent-app-core/src/prepared_turn.rs',
    resource_projection: 'echo-agent-cli/echo-agent-app-core/src/conversation_resource_display.rs',
    activity_projection:
      'echo-agent-cli/echo-agent-app-core/src/chat_event_log/native_display_activity.rs',
    synthetic_fixture: 'echo-agent-cli/src/tauri/commands/conversations_history_app_tests.rs',
  };
  expect(Object.keys(original.source_sha256).sort()).toEqual(Object.keys(producerFiles).sort());
  for (const [key, path] of Object.entries(producerFiles))
    expect(hash(readFileSync(resolve(workspaceRoot, path)))).toBe(original.source_sha256[key]);
  const receiptBytes = readFileSync(resolve(workspaceRoot, provenance.export_receipt));
  expect(hash(receiptBytes)).toBe(provenance.export_receipt_sha256);
  const receipt = JSON.parse(receiptBytes.toString('utf8')) as {
    exitCode: number;
    signal: string | null;
  };
  expect(receipt.exitCode).toBe(0);
  expect(receipt.signal).toBeNull();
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
  for (const item of Object.values(original.cases)) {
    expect(item.first_page.database_id).toBeTruthy();
    if (item.restore) {
      expect(item.first_page.history).toBeTruthy();
      expect(item.restore.snapshot_id).toBe(item.first_page.history!.snapshot_id);
      expect(item.restore.workspace_generation).toBe(item.first_page.workspace_generation);
    }
  }
});

it('consumes actual native get/display/active restore through endpoints, store and React with exact u64 and approved activity', async () => {
  const captured = await loadCase('native');
  const fragments = captured.native_display_pages.flatMap((page) => page.fragments);
  const final = fragments.find(
    (fragment) => fragment.display_fragment.kind === 'final_content'
  )!.message;
  const approved = fragments.find((fragment) => fragment.display_fragment.kind === 'approved_part')!
    .message.assistant_blocks![0]!;
  const message = useChatStore.getState().messages.find((row) => row.role === 'assistant')!;
  expect(message.content).toBe(final.content);
  expect(message.finalAnswerConfirmed).toBe(true);
  expect(message.finalAnswerSource).toEqual(final.final_answer_source);
  expect(message.executionStatus).toEqual(final.execution_status);
  expect(message.assistantBlocks?.[0]).toEqual(approved);
  expect(message.assistantBlocks![0]!.block.sequence).toBe('18446744073709551614');
  expect(BigInt(message.assistantBlocks![0]!.block.sequence)).toBeGreaterThan(
    BigInt(Number.MAX_SAFE_INTEGER)
  );
  const activity = fragments.find((fragment) => fragment.activity_page)!.activity_page!;
  expect(message.presentationRecords).toEqual(
    activity.items.flatMap((item) => (item.state === 'inline' ? [item.record] : []))
  );
  expect(
    transport.apiInvoke.mock.calls.filter(([command]) => command === 'list_tool_executions')
  ).toEqual([]);
  render(<View />);
  expect(screen.getAllByText(final.content!, { exact: true })).toHaveLength(1);
  expect(screen.getAllByRole('group', { name: '图表' })).toHaveLength(1);
  expect(document.body.textContent).not.toContain('RAW-MUST-NEVER-BECOME-DISPLAY');
  expect(document.body.textContent).not.toContain('UNAPPROVED-CANDIDATE');
});

it('reads actual scoped tool summaries and bounded detail/output using the original database identity', async () => {
  const request = original.tool_summary_request;
  const scope = {
    workspaceId: request.workspace_id,
    workspaceGeneration: request.workspace_generation,
    databaseId: request.database_id,
    conversationId: request.conversation_id,
  };
  expect(request.database_id).toBeTruthy();
  const summaries = await toolExecutionApi.list(scope, request.lookups);
  expect(summaries).toEqual(original.tool_summary_response);
  const tool = summaries.summaries[0]!;
  expect(tool.database_id).toBe(request.database_id);
  const detail = await toolExecutionApi.detail(scope, tool.detail_ref);
  const output = await toolExecutionApi.readOutput(scope, tool.detail_ref, null);
  expect(detail.id).toBe(tool.id);
  expect(detail.canonical_invocation_json).toBeTruthy();
  expect(output.complete).toBe(true);
  expect(output.chunks.map((chunk) => chunk.text).join('')).toBe('sanitized synthetic tool result');
});

it('restores actual ordinary user display and Ready without native-assistant permission', async () => {
  const captured = await loadCase('plain_user');
  const message = useChatStore.getState().messages[0]!;
  expect(message.content).toBe(captured.first_page.messages[0]!.content);
  expect(message.role).toBe('user');
  render(<View />);
  expect(screen.getByText(message.content)).toBeTruthy();
});

it('keeps actual unknown attachment source unresendable while its large original URL is explicitly readable', async () => {
  await loadCase('resource_unknown');
  const message = useChatStore.getState().messages[0]!;
  expect(message.content).toBe('合成资源说明🙂');
  const resource = message.nativeHistory!.resources!.find((row) => row.page.attachments.length)!;
  const attachment = resource.page.attachments[0]!;
  expect(attachment.fields.mime_type?.value).toBe('image/png');
  expect(attachment.fields.source?.value).toBe('sanitized-synthetic');
  expect(attachment.fields.url?.state).toBe('deferred');
  const ref = attachment.fields.url!.reference!;
  expect(ref.bytes).toBe('400022');
  await expect(prepareHistoryResend(message.id)).rejects.toThrow('来源');
  render(<View />);
  expect(screen.getByText('历史资源详情')).toBeTruthy();
  expect(
    screen.getAllByRole('button', { name: '读取原字段', hidden: true }).length
  ).toBeGreaterThan(0);
  await act(async () =>
    expect(
      await useConversationStore.getState().loadHistoryResource(message.id, resource.key, {
        collection: 'attachments',
        position: attachment.position,
        name: 'url',
      })
    ).toBe(true)
  );
  const loaded = useChatStore
    .getState()
    .messages.find((row) => row.id === message.id)!
    .nativeHistory!.resources!.find((row) => row.key === resource.key)!.page.attachments[0]!.fields
    .url!;
  expect(loaded.state).toBe('loaded');
  if (typeof loaded.value !== 'string') throw new Error('original URL field did not load as text');
  expect(String(new TextEncoder().encode(loaded.value).byteLength)).toBe(ref.bytes);
  expect(hash(loaded.value)).toBe(ref.sha256);
  await expect(prepareHistoryResend(message.id)).rejects.toThrow('来源');
  expect(
    transport.apiInvoke.mock.calls.some(
      ([command]) => command === 'branch_conversation' || command === 'send_chat_message'
    )
  ).toBe(false);
});

it('reconstructs actual typed Upload bytes through complete original field pages without source coercion or model send', async () => {
  const captured = await loadCase('resource_upload');
  const message = useChatStore.getState().messages[0]!;
  let prepared = message;
  await act(async () => {
    prepared = await prepareHistoryResend(message.id);
  });
  expect(prepared.attachments).toHaveLength(1);
  const attachment = prepared.attachments![0]!;
  expect(attachment.source).toBe(captured.upload_expectation!.source);
  expect(attachment.source).toBe('upload');
  const bytes = Buffer.from(attachment.url.split(';base64,')[1]!, 'base64');
  expect(String(bytes.length)).toBe(captured.upload_expectation!.original_bytes);
  expect(hash(bytes)).toBe(captured.upload_expectation!.original_sha256);
  expect(
    transport.apiInvoke.mock.calls.some(
      ([command]) => command === 'read_conversation_history_content'
    )
  ).toBe(true);
  expect(
    transport.apiInvoke.mock.calls.some(
      ([command]) => command === 'branch_conversation' || command === 'send_chat_message'
    )
  ).toBe(false);
});

it('loads actual Deferred activity only on demand and closes bytes/SHA before its original record reaches React', async () => {
  const captured = await loadCase('deferred_activity');
  const message = useChatStore.getState().messages.find((row) => row.role === 'assistant')!;
  const activity = message.nativeHistory!.activities![0]!;
  expect(activity.state).toBe('unloaded');
  expect(
    message.presentationRecords?.some((row) => row.event_id === activity.header.event_id) ?? false
  ).toBe(false);
  expect(
    transport.apiInvoke.mock.calls.some(
      ([command]) => command === 'read_conversation_native_activity_body'
    )
  ).toBe(false);
  await act(async () =>
    expect(
      await useConversationStore
        .getState()
        .loadNativeHistoryActivity(message.id, activity.body_ref.reference)
    ).toBe(true)
  );
  const latest = useChatStore.getState().messages.find((row) => row.id === message.id)!;
  expect(latest.nativeHistory!.activities![0]!.state).toBe('loaded');
  const record = latest.presentationRecords!.find(
    (row) => row.event_id === activity.header.event_id
  )!;
  expect(record.scope).toEqual(activity.header.scope);
  expect(record.cursor).toEqual(activity.header.cursor);
  expect(record.content_hash).toBe(activity.header.content_hash);
  expect(record.payload.kind).toBe(activity.header.payload_kind);
  const calls = transport.apiInvoke.mock.calls.filter(
    ([command]) => command === 'read_conversation_native_activity_body'
  );
  expect(calls).toHaveLength(captured.activity_body_expectations[0]!.pages);
  render(<View />);
  expect(screen.getAllByRole('group', { name: '图表' })).toHaveLength(1);
});

it('hydrates actual first-page local summaries with captured DB and exact u64 argument text', async () => {
  const captured = await loadCase('local_tools');
  expect(captured.first_page.tool_summaries).toHaveLength(1);
  const originalTool = captured.first_page.tool_summaries[0]!;
  const stored = useToolExecutionStore.getState().tools[originalTool.id]!;
  expect(stored.database_id).toBe(captured.first_page.database_id);
  expect(stored.workspace_generation).toBe(captured.first_page.workspace_generation);
  // This actual producer exports a summary and native publication witness,
  // with tool_calls:null. Do not invent a transcript argument record for it.
  expect(stored.args_preview).toBe(originalTool.args_preview);
  expect(stored.args_preview).toContain('18446744073709551615');
  const witness = useChatStore
    .getState()
    .messages.flatMap((row) => row.presentationRecords ?? [])
    .find((row) => row.payload.kind === 'tool_call');
  if (!witness || witness.payload.kind !== 'tool_call' || stored.owner.kind !== 'chat')
    throw new Error('actual original local publication witness missing');
  expect(witness.payload.data.call_id).toBe(stored.call_id);
  expect(witness.payload.data.name).toBe(stored.name);
  expect(witness.scope.message_id).toBe(stored.owner.message_id);
  render(<InlineToolCall toolId={stored.id} />);
  expect(document.body.textContent).toContain('LOCAL-FIRST-PAGE-ORIGINAL');
  expect(
    transport.apiInvoke.mock.calls.filter(([command]) => command === 'list_tool_executions')
  ).toEqual([]);
});

it.each(['imported_tools', 'independent_display_receipt', 'independent_activity_receipt'])(
  'retains original provenance and denies target canonical detail for actual %s',
  async (name) => {
    const captured = await loadCase(name);
    const oracle = captured.original_source_and_target_collision!;
    expect(oracle.source_database_id).not.toBe(oracle.target_database_id);
    expect(oracle.target_database_id).toBe(captured.first_page.database_id);
    expect(captured.first_page.tool_summaries).toEqual([]);
    const message = useChatStore.getState().messages.find((row) => row.role === 'assistant')!;
    expect(message.canonicalDetailAvailable).toBe(false);
    const record = message.transcriptTools!.find((row) => row.requestedArguments)!;
    expect(record.canonicalDetailAvailable).toBe(false);
    expect(record.requestedArguments).toBe(oracle.original_arguments);
    expect(record.requestedArguments).toContain('18446744073709551615');
    expect(record.sourceKind).toBe(
      name === 'imported_tools' ? 'imported_declaration' : 'invocation'
    );
    expect(message.presentationRecords?.some((row) => row.payload.kind === 'tool_call')).toBe(true);
    expect(transcriptToolExecution(record, useToolExecutionStore.getState().tools)).toBeUndefined();
    render(<InlineToolCall toolId={record.id} transcript={record} />);
    fireEvent.click(screen.getByRole('button'));
    expect(screen.getByText(oracle.original_arguments, { exact: true })).toBeTruthy();
    expect(screen.getByText('状态未恢复；以下仅为原始请求与会话记录。')).toBeTruthy();
    expect(
      transport.apiInvoke.mock.calls.some(
        ([command]) =>
          command === 'get_tool_execution_detail' ||
          command === 'get_tool_execution_canonical_detail' ||
          command === 'read_tool_execution_output'
      )
    ).toBe(false);
    expect(useToolExecutionStore.getState().tools[oracle.collision_detail_ref]).toBeUndefined();
  }
);

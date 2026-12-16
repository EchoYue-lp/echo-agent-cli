// @vitest-environment jsdom
// Headless correctness only. Original capture bytes are mandatory, never a
// synthetic measurement dataset. API/OS GUI/AppHandle/timing are not exercised.
import { createHash, webcrypto } from 'node:crypto';
import {
  closeSync,
  lstatSync,
  openSync,
  readFileSync,
  readSync,
  readdirSync,
  realpathSync,
} from 'node:fs';
import { isAbsolute, relative, resolve, sep } from 'node:path';
import { act, cleanup, render, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import type {
  ChatEventEnvelope,
  NativeExecutionStatus,
  SavedMessage,
  ToolExecution,
} from '../../types/api';

const transport = vi.hoisted(() => ({ invoke: vi.fn(), unexpected: [] as string[] }));
vi.hoisted(() =>
  Object.defineProperty(window, 'matchMedia', {
    configurable: true,
    value: () => ({ matches: false }),
  })
);
vi.mock('../../lib/tauri-bridge', () => ({
  apiInvoke: transport.invoke,
  isTauri: () => true,
  errorMessage: String,
}));
import { handleChatEventEnvelope } from '../../hooks/chatEventHandler';
import { resetChatEventCursorsForTest } from '../../hooks/chatEventSequencer';
import { useChatStore } from '../../stores/chatStore';
import { useToolExecutionStore } from '../../stores/toolExecutionStore';
import { useConversationStore } from '../../stores/conversationStore';
import { useTaskRuntimeStore } from '../../stores/taskRuntimeStore';
import { useSubagentRunStore } from '../../stores/subagentRunStore';
import { useWorkspaceStore } from '../../stores/workspaceStore';
import { MessageBubble } from './MessageBubble';

type FileReceipt = { path: string; bytes: number; sha256: string };
type Case = {
  case_id: string;
  workspace_id: string;
  conversation_id: string;
  root_turn_id: string;
  execution_id: string;
  guard_transform?: boolean;
  envelopes: FileReceipt;
  source_get_message: FileReceipt;
  actual_terminal: FileReceipt;
  canonical_message: FileReceipt;
  target_get_message?: FileReceipt;
  delivery_trace?: FileReceipt;
  [key: string]: unknown;
};
type Index = {
  schema_version: 1;
  producer_test: 'native_unknown_actual_backend_replay_capture';
  compiled_source_sha256: Record<string, string>;
  cases: Case[];
};
type Provenance = {
  schema: 'echo-native-backend-current-capture-provenance-v1';
  index: FileReceipt;
  stdout: FileReceipt;
  export_receipt: string;
  export_receipt_sha256: string;
  producer_executable_sha256: string;
  producer_binding: string;
  producer_binding_sha256: string;
  producer_source_freeze: string;
  producer_source_freeze_sha256: string;
  not_exercised: string[];
};
type Delivery =
  | { kind: 'agent'; envelope: ChatEventEnvelope }
  | { kind: 'tool'; event: 'started' | 'finished'; summary: ToolExecution };
const selector =
  'tauri::commands::conversations::native_history_tests::native_timeline_actual_backend_capture::native_unknown_actual_backend_replay_capture';
const workspaceRoot = resolve(process.cwd(), '../..');
function required(name: string) {
  const value = process.env[name];
  if (!value || !isAbsolute(value))
    throw new Error(`${name}: actual absolute current capture is required`);
  return value;
}
function fact(condition: unknown, message: string): asserts condition {
  if (!condition) throw new Error(message);
}
function inside(parent: string, child: string) {
  const path = relative(parent, child);
  return !isAbsolute(path) && path !== '..' && !path.startsWith(`..${sep}`);
}
function regular(path: string) {
  fact(lstatSync(path).isFile(), `not an original regular file: ${path}`);
  fact(realpathSync.native(path) === path, `noncanonical original path: ${path}`);
  return path;
}
const hashBuffer = Buffer.alloc(1024 * 1024);

function hashFile(verifiedPath: string) {
  const hash = createHash('sha256');
  const fd = openSync(verifiedPath, 'r');
  try {
    let count: number;
    while ((count = readSync(fd, hashBuffer, 0, hashBuffer.length, null)) > 0)
      hash.update(hashBuffer.subarray(0, count));
    return hash.digest('hex');
  } finally {
    closeSync(fd);
  }
}
function projectPath(path: string) {
  const value = resolve(workspaceRoot, path);
  fact(inside(workspaceRoot, value), 'provenance escaped the only workspace');
  return regular(value);
}
function original<T>(descriptor: FileReceipt): T {
  fact(
    isAbsolute(descriptor.path) && inside(directory, descriptor.path),
    'capture member escaped original root'
  );
  const path = regular(descriptor.path);
  const bytes = readFileSync(path);
  fact(
    bytes.length === descriptor.bytes &&
      createHash('sha256').update(bytes).digest('hex') === descriptor.sha256,
    'original member bytes/SHA changed'
  );
  return JSON.parse(bytes.toString('utf8')) as T;
}
function members(item: Case) {
  return Object.values(item).filter((value): value is FileReceipt => {
    if (!value || typeof value !== 'object') return false;
    const row = value as Partial<FileReceipt>;
    return (
      typeof row.path === 'string' &&
      typeof row.bytes === 'number' &&
      typeof row.sha256 === 'string'
    );
  });
}
function files(path: string): string[] {
  return readdirSync(path).flatMap((name) => {
    const child = resolve(path, name);
    fact(!lstatSync(child).isSymbolicLink(), 'capture contains a symlink');
    return lstatSync(child).isDirectory() ? files(child) : [regular(child)];
  });
}
const directory = realpathSync(required('ECHO_NATIVE_TIMELINE_CURRENT_CAPTURE_DIR'));
fact(
  inside(resolve(workspaceRoot, '.echo-semantic/local'), directory),
  'capture must belong to this task evidence root'
);
const provenancePath = projectPath(required('ECHO_NATIVE_TIMELINE_CURRENT_PROVENANCE_PATH'));
const provenance = JSON.parse(readFileSync(provenancePath, 'utf8')) as Provenance;
fact(
  provenance.schema === 'echo-native-backend-current-capture-provenance-v1',
  'missing actual capture provenance'
);
const index = original<Index>(provenance.index);
fact(
  index.schema_version === 1 &&
    index.producer_test === 'native_unknown_actual_backend_replay_capture',
  'not the original Rust producer'
);
const cases = [
  'normal-unknown-1',
  'normal-unknown-2',
  'guard-unknown-1',
  'guard-unknown-2',
  'tool-progress-signed',
];
fact(
  JSON.stringify(index.cases.map((item) => item.case_id)) === JSON.stringify(cases),
  'original five cases are missing or reordered'
);
const sourceFiles: Record<string, string> = {
  helper: 'echo-agent-cli/src/tauri/commands/conversations_native_history_tests.rs',
  capture_module: 'echo-agent-cli/src/tauri/commands/native_timeline_actual_backend_capture.rs',
  tool_capture: 'echo-agent-cli/src/tauri/commands/native_timeline_tool_backend_capture.rs',
  get_projection: 'echo-agent-cli/src/tauri/commands/conversations.rs',
  native_publication_projection:
    'echo-agent-cli/echo-agent-app-core/src/conversation_projection.rs',
};

beforeEach(() => {
  vi.stubGlobal('crypto', webcrypto);
  transport.unexpected.length = 0;
  transport.invoke.mockReset();
  transport.invoke.mockImplementation(async (command: string) => {
    transport.unexpected.push(command);
    throw new Error(`not_exercised: actual native capture has no RPC response for ${command}`);
  });
  resetChatEventCursorsForTest();
  useChatStore.setState(useChatStore.getInitialState(), true);
  useToolExecutionStore.getState().clear();
  useTaskRuntimeStore.getState().reset();
  useSubagentRunStore.getState().clear();
  useConversationStore.setState(
    { ...useConversationStore.getInitialState(), activeId: null },
    true
  );
  useWorkspaceStore.setState({ current: null, isLoading: false });
});
afterEach(() => {
  cleanup();
  expect(transport.unexpected).toEqual([]);
  vi.unstubAllGlobals();
});

let provenanceVerified = false;
it('binds all41 actual files, five cases, markers, natural producer exit, program and unchanged sources; API is not exercised here', () => {
  const receiptPath = projectPath(provenance.export_receipt);
  expect(hashFile(receiptPath)).toBe(provenance.export_receipt_sha256);
  const receipt = JSON.parse(readFileSync(receiptPath, 'utf8')) as {
    exitCode: number;
    signal: string | null;
    command: string[];
    logPath: string;
    truncated: boolean;
  };
  expect(receipt.exitCode).toBe(0);
  expect(receipt.signal).toBeNull();
  expect(receipt.truncated).toBe(false);
  expect(receipt.command.slice(1)).toEqual([
    selector,
    '--exact',
    '--ignored',
    '--nocapture',
    '--test-threads=1',
  ]);
  const bindingPath = projectPath(provenance.producer_binding);
  expect(hashFile(bindingPath)).toBe(provenance.producer_binding_sha256);
  const binding = JSON.parse(readFileSync(bindingPath, 'utf8')) as {
    source_drift: string[];
    unexpected_missing_dependencies: string[];
    source_manifest_sha256: string;
    artifacts: { retained: string; sha256: string }[];
  };
  expect(binding.source_drift).toEqual([]);
  expect(binding.unexpected_missing_dependencies).toEqual([]);
  const program = binding.artifacts.find(
    (row) =>
      row.retained === receipt.command[0] && row.sha256 === provenance.producer_executable_sha256
  );
  expect(program).toBeDefined();
  if (!program) throw new Error('actual producer program is absent from binding');
  expect(hashFile(projectPath(program.retained))).toBe(program.sha256);
  const freezePath = projectPath(provenance.producer_source_freeze);
  expect(hashFile(freezePath)).toBe(provenance.producer_source_freeze_sha256);
  expect(binding.source_manifest_sha256).toBe(provenance.producer_source_freeze_sha256);
  const freeze = JSON.parse(readFileSync(freezePath, 'utf8')) as {
    files: { path: string; sha256: string }[];
  };
  expect(freeze.files.length).toBeGreaterThan(0);
  for (const row of freeze.files) {
    const actual = hashFile(projectPath(row.path));
    if (actual !== row.sha256)
      throw new Error(`Frozen source changed: ${row.path} (expected ${row.sha256}, got ${actual})`);
  }
  expect(Object.keys(index.compiled_source_sha256).sort()).toEqual(Object.keys(sourceFiles).sort());
  for (const [key, path] of Object.entries(sourceFiles))
    expect(hashFile(projectPath(path))).toBe(index.compiled_source_sha256[key]);
  const log = projectPath(provenance.stdout.path);
  expect(log).toBe(receipt.logPath);
  expect(lstatSync(log).size).toBe(provenance.stdout.bytes);
  expect(hashFile(log)).toBe(provenance.stdout.sha256);
  const text = readFileSync(log, 'utf8');
  expect(text).toMatch(/test result: ok\. 1 passed; 0 failed; 0 ignored;/);
  const markers = (prefix: string) =>
    text
      .split('\n')
      .filter((line) => line.includes(prefix))
      .map((line) => JSON.parse(line.slice(line.indexOf(prefix) + prefix.length)) as FileReceipt);
  const marked = markers('EKO_NATIVE_TIMELINE_CAPTURE_FILE:');
  expect(marked).toHaveLength(41);
  expect(markers('EKO_NATIVE_TIMELINE_CAPTURE_INDEX:')).toEqual([provenance.index]);
  const descriptors = [
    provenance.index,
    ...index.cases.flatMap((item) => {
      const rows = members(item);
      expect(rows).toHaveLength(8);
      return rows;
    }),
  ];
  expect(new Set(descriptors.map((row) => row.path)).size).toBe(41);
  expect(marked.slice().sort((a, b) => a.path.localeCompare(b.path))).toEqual(
    descriptors.slice().sort((a, b) => a.path.localeCompare(b.path))
  );
  expect(files(directory).sort()).toEqual(descriptors.map((row) => row.path).sort());
  for (const row of descriptors) original<unknown>(row);
  expect(provenance.not_exercised).toEqual(
    expect.arrayContaining([
      'current_conversation_API',
      'AppHandle_command_invocation',
      'actual_OS_GUI',
      'real_provider',
      'performance_timing',
    ])
  );
  provenanceVerified = true;
});

function View({ id }: { id: string }) {
  const message = useChatStore((state) => state.messages.find((row) => row.id === id));
  return message ? <MessageBubble message={message} /> : null;
}
function privateReasoning(value: unknown): string[] {
  if (Array.isArray(value)) return value.flatMap(privateReasoning);
  if (!value || typeof value !== 'object') return [];
  const object = value as Record<string, unknown>;
  const privateValues = typeof object.signature === 'string' ? [object.signature] : [];
  if (['redacted', 'opaque'].includes(String(object.type ?? object.kind))) {
    for (const key of ['data', 'id'])
      if (typeof object[key] === 'string') privateValues.push(object[key] as string);
  }
  return [...privateValues, ...Object.values(object).flatMap(privateReasoning)];
}

for (const item of index.cases)
  it(`consumes actual ${item.case_id} through original handlers/stores/MessageBubble without measurements or fabricated API DTOs`, async () => {
    fact(
      provenanceVerified,
      'original producer provenance did not pass; no case may qualify on unverified bytes'
    );
    const envelopes = original<ChatEventEnvelope[]>(item.envelopes);
    const source = original<SavedMessage>(item.source_get_message);
    const terminal = original<NativeExecutionStatus>(item.actual_terminal);
    const canonical = original<Record<string, unknown>>(item.canonical_message);
    const first = envelopes.find((envelope) => envelope.payload.source === 'agent');
    fact(
      first && first.conversation_id && first.payload.source === 'agent',
      'actual Agent envelope is absent'
    );
    expect(first.workspace_id).toBe(item.workspace_id);
    expect(first.conversation_id).toBe(item.conversation_id);
    expect(first.root_turn_id).toBe(item.root_turn_id);
    expect(first.payload.event.execution_id).toBe(item.execution_id);
    const id = first.message_id;
    fact(Boolean(id) && first.root_turn_id === id, 'capture lacks its original root message owner');
    const refs = {
      assistantIdRef: { current: id as string | null },
      currentMessageKeyRef: { current: first.root_turn_id as string | null },
      currentMessageIdRef: { current: id as string | null },
      isCancelledRef: { current: false },
      currentThinkingIdRef: { current: null as string | null },
    };
    useChatStore.getState().startAssistantMessage(id);
    const rendered = render(<View id={id} />);
    const trace: Delivery[] = item.delivery_trace
      ? original<Delivery[]>(item.delivery_trace)
      : envelopes.map((envelope) => ({ kind: 'agent' as const, envelope }));
    if (item.delivery_trace)
      expect(trace.filter((row) => row.kind === 'agent').map((row) => row.envelope)).toEqual(
        envelopes.filter((envelope) => envelope.payload.source === 'agent')
      );
    const privateValues = privateReasoning(canonical);
    const rawBlocks = canonical.assistant_blocks;
    const guardedRaw =
      item.guard_transform && Array.isArray(rawBlocks)
        ? rawBlocks.map((block: { delta: string }) => block.delta).join('')
        : null;
    if (item.guard_transform)
      fact(
        guardedRaw && guardedRaw !== source.content,
        'Guard case lacks its actual distinct raw body'
      );
    if (item.case_id === 'tool-progress-signed') expect(privateValues.length).toBeGreaterThan(0);
    for (const row of trace) {
      await act(async () => {
        if (row.kind === 'agent') handleChatEventEnvelope(row.envelope, refs);
        else {
          expect(row.summary.workspace_id).toBe(item.workspace_id);
          expect(row.summary.conversation_id).toBe(item.conversation_id);
          expect(row.summary.database_id).toBeTruthy();
          expect(row.summary.owner).toEqual({ kind: 'chat', message_id: id });
          useToolExecutionStore.getState().ingest(row.summary);
          if (row.event === 'started') useChatStore.getState().recordToolStart(id, row.summary.id);
        }
      });
      for (const value of privateValues)
        expect(rendered.container.textContent).not.toContain(value);
      if (guardedRaw) expect(rendered.container.textContent).not.toContain(guardedRaw);
    }
    expect(source.final_answer_confirmed).toBe(true);
    expect(source.execution_status).toEqual(terminal);
    fact(
      source.final_answer_source && typeof source.content === 'string',
      'capture lacks original final publication DTO or full text'
    );
    await act(async () =>
      useChatStore.getState().applyFinalAnswerSource(id, source.final_answer_source!)
    );
    await waitFor(() => {
      const message = useChatStore.getState().messages.find((row) => row.id === id);
      expect(message?.content).toBe(source.content);
      expect(message?.finalAnswerConfirmed).toBe(true);
      expect(message?.executionStatus).toEqual(terminal);
      expect(message?.finalAnswerSource).toEqual(source.final_answer_source);
    });
    // Store text stays exact; whitespace normalization is only a DOM readability assertion.
    expect(rendered.container.textContent?.replace(/\s+/g, ' ')).toContain(
      source.content.replace(/\s+/g, ' ')
    );
    if (item.target_get_message) {
      const target = original<SavedMessage>(item.target_get_message);
      expect(target.content).toBe(source.content);
      expect(target.assistant_blocks).toEqual(source.assistant_blocks);
      expect(target.final_answer_source).toEqual(source.final_answer_source);
    }
    if (guardedRaw) expect(rendered.container.textContent).not.toContain(guardedRaw);
    const finishes = trace.filter(
      (row): row is Extract<Delivery, { kind: 'tool' }> =>
        row.kind === 'tool' && row.event === 'finished'
    );
    for (const finish of finishes)
      expect(useToolExecutionStore.getState().tools[finish.summary.id]).toEqual(finish.summary);
    if (item.case_id !== 'tool-progress-signed')
      expect(Object.keys(useToolExecutionStore.getState().tools)).toHaveLength(0);
    // This file does not call conversationApi or construct a ConversationRecord;
    // complete current API coverage belongs to SQLiteHistory.current-wire.test.tsx.
    expect(transport.invoke).not.toHaveBeenCalled();
  });

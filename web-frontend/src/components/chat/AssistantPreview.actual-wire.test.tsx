// @vitest-environment jsdom
import { createHash, webcrypto } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { act, cleanup, render, renderHook, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import fixtureText from '../../fixtures/preview-tauri-ipc.json?raw';
import provenance from '../../fixtures/preview-tauri-ipc.provenance.json';
import type { ChatEventEnvelope } from '../../types/api';
import { isChatPreviewEnvelope, type ChatPreviewEnvelope } from '../../types/chatPreview';
const transport = vi.hoisted(() => ({
  invoke: vi.fn(),
  listeners: new Map<string, (event: { payload: unknown }) => void>(),
}));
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
vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(async (name, callback) => {
    transport.listeners.set(name, callback);
    return () => transport.listeners.delete(name);
  }),
}));
import { useTauriChat } from '../../hooks/useTauriChat';
import { handleChatEventEnvelope } from '../../hooks/chatEventHandler';
import { resetChatEventCursorsForTest } from '../../hooks/chatEventSequencer';
import { useChatPreviewStore } from '../../stores/chatPreviewStore';
import { useChatStore } from '../../stores/chatStore';
import { useConversationStore } from '../../stores/conversationStore';
import { useWorkspaceStore } from '../../stores/workspaceStore';
import { useTaskRuntimeStore } from '../../stores/taskRuntimeStore';
import { MessageBubble } from './MessageBubble';
interface ActualPreviewWire {
  schema_version: 1;
  captured_scope: {
    workspace_id: string;
    workspace_generation: string;
    database_id: string;
    conversation_id: string;
  };
  expected_text: string;
  before_eof_wire_count: number;
  before_critic_release_wire_count: number;
  packets: Array<
    | { channel: 'chat://preview'; payload: ChatPreviewEnvelope }
    | { channel: 'chat://event'; payload: ChatEventEnvelope }
  >;
  input_terminal: { drained: boolean; outcome: string; phase: string; turn_id: string };
  input_terminal_settle_calls: number;
  input_frontier: { items: unknown[] };
  task_terminal: string;
}
const original = JSON.parse(fixtureText) as ActualPreviewWire;
const firstPreview = original.packets.find((packet) => packet.channel === 'chat://preview');
if (!firstPreview || firstPreview.channel !== 'chat://preview')
  throw new Error('original preview Begin absent');
const identity = firstPreview.payload.identity;
if (!identity.message_id) throw new Error('original foreground message identity absent');
const messageId = identity.message_id;

beforeEach(() => {
  vi.stubGlobal('crypto', webcrypto);
  resetChatEventCursorsForTest();
  transport.invoke.mockReset();
  transport.listeners.clear();
  // The export has no read/send/resume RPC response. Explicitly reject them;
  // frontend-local setup below is not a fabricated backend admission receipt.
  transport.invoke.mockRejectedValue(
    new Error('not_exercised: no original RPC response in preview capture')
  );
  useChatStore.getState().clearMessages();
  useTaskRuntimeStore.getState().reset();
  useChatPreviewStore.setState(useChatPreviewStore.getInitialState(), true);
  useWorkspaceStore.setState({ current: null, isLoading: false });
  useConversationStore.setState({
    workspaceId: original.captured_scope.workspace_id,
    activeId: original.captured_scope.conversation_id,
    isLoading: false,
    newConversationEpoch: 0,
  });
});
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

function MessageView() {
  const message = useChatStore((state) => state.messages.find((row) => row.id === messageId));
  return message ? <MessageBubble message={message} /> : null;
}
async function attachOriginalConsumer() {
  renderHook(() => useTauriChat());
  await waitFor(() => expect(transport.listeners.has('chat://preview')).toBe(true));
  // The capture begins at canonical seq4 and omits 5/6. Do not invent a replay
  // response or renumber those packets to pass through the canonical sequencer.
  // This local owner setup exercises the real preview listener and rendering.
  act(() => {
    useChatPreviewStore.getState().arm({
      workspace_id: original.captured_scope.workspace_id,
      workspace_generation: original.captured_scope.workspace_generation,
      conversation_id: original.captured_scope.conversation_id,
      turn_id: identity.turn_id,
      message_id: messageId,
    });
    useChatStore.getState().startAssistantMessage(messageId);
  });
  render(<MessageView />);
  return {
    assistantIdRef: { current: messageId as string | null },
    currentMessageKeyRef: { current: messageId as string | null },
    currentMessageIdRef: { current: messageId as string | null },
    isCancelledRef: { current: false },
    currentThinkingIdRef: { current: null as string | null },
  };
}

it('binds all original r80 bytes, immutable identities, two real producer barriers and once-only completed input receipt', () => {
  const bytes = readFileSync(resolve(process.cwd(), 'src/fixtures/preview-tauri-ipc.json'));
  expect(bytes.length).toBe(22887);
  expect(bytes.length).toBe(provenance.bytes);
  expect(createHash('sha256').update(bytes).digest('hex')).toBe(
    'fa375a56cf8fb9a1b82fd94f6fb31da91b69fe8cfca13d0313d27cdc659fda27'
  );
  expect(createHash('sha256').update(bytes).digest('hex')).toBe(provenance.sha256);
  expect(provenance.producer_executable_sha256).toBe(
    '4b105a500fb1e4d0161b45ca3bac11b180c109a73a81a570b957925eed89892e'
  );
  expect(original.packets).toHaveLength(14);
  expect(original.before_eof_wire_count).toBe(5);
  expect(original.before_critic_release_wire_count).toBe(6);
  for (const packet of original.packets.filter((row) => row.channel === 'chat://preview')) {
    if (packet.channel !== 'chat://preview') throw new Error('original typed preview absent');
    expect(isChatPreviewEnvelope(packet.payload)).toBe(true);
    expect(packet.payload.identity).toEqual(identity);
    expect(packet.payload.database_id).toBe(original.captured_scope.database_id);
    expect(packet.payload.workspace_generation).toBe(original.captured_scope.workspace_generation);
  }
  for (const barrier of [
    original.before_eof_wire_count,
    original.before_critic_release_wire_count,
  ]) {
    const before = original.packets.slice(0, barrier);
    expect(
      before.some(
        (packet) => packet.channel === 'chat://preview' && packet.payload.preview.kind === 'text'
      )
    ).toBe(true);
    expect(
      before.some(
        (packet) =>
          packet.channel === 'chat://event' &&
          packet.payload.payload.source === 'agent' &&
          ['assistant_message', 'final_answer'].includes(packet.payload.payload.event.payload.type)
      )
    ).toBe(false);
  }
  expect(original.input_terminal.drained).toBe(true);
  expect(original.input_terminal.outcome).toBe('completed');
  expect(original.input_terminal.phase).toBe('turn_settled');
  expect(original.input_terminal.turn_id).toBe(identity.turn_id);
  expect(original.input_terminal_settle_calls).toBe(1);
  expect(original.input_frontier.items).toEqual([]);
  expect(original.task_terminal).toBe('completed');
  expect(provenance.not_exercised).toContain('canonical_sequencer_gap_recovery');
});

it('shows actual pre-EOF and pre-critic plaintext through the real preview hook/store/MessageBubble, then replaces it through original canonical handlers', async () => {
  const context = await attachOriginalConsumer();
  const deliver = (packet: ActualPreviewWire['packets'][number]) =>
    act(() => {
      if (packet.channel === 'chat://preview')
        transport.listeners.get(packet.channel)?.({ payload: packet.payload });
      else {
        // Separate production canonical projection seam, not a claim that this
        // sparse capture exercises complete canonical live-sequence recovery.
        useChatPreviewStore.getState().canonical(packet.payload);
        handleChatEventEnvelope(packet.payload, context);
      }
    });
  for (const packet of original.packets.slice(0, original.before_eof_wire_count)) deliver(packet);
  expect(screen.getByText('生成中 · 尚未确认')).toBeTruthy();
  expect(screen.getAllByText(original.expected_text, { exact: true })).toHaveLength(1);
  expect(useChatPreviewStore.getState().boundIdentity).toEqual(identity);
  expect(
    useChatStore.getState().messages.find((message) => message.id === messageId)?.content
  ).toBe('');
  expect(
    useChatStore.getState().messages.find((message) => message.id === messageId)
      ?.finalAnswerConfirmed
  ).toBe(false);
  expect(useChatStore.getState().pendingHitlRequests).toEqual([]);
  expect(useTaskRuntimeStore.getState().activeRun?.status).not.toBe('completed');
  for (const packet of original.packets.slice(
    original.before_eof_wire_count,
    original.before_critic_release_wire_count
  ))
    deliver(packet);
  expect(screen.getAllByText(original.expected_text, { exact: true })).toHaveLength(1);
  expect(
    useChatStore.getState().messages.find((message) => message.id === messageId)?.assistantBlocks
  ).toBeUndefined();
  for (const packet of original.packets.slice(original.before_critic_release_wire_count))
    deliver(packet);
  const message = useChatStore.getState().messages.find((row) => row.id === messageId)!;
  expect(useChatPreviewStore.getState().closed).toBe(true);
  expect(useChatPreviewStore.getState().blocks).toEqual([]);
  expect(screen.queryByLabelText('正在生成的临时回复')).toBeNull();
  expect(message.content).toBe(original.expected_text);
  expect(message.finalAnswerConfirmed).toBe(true);
  expect(message.assistantBlocks?.[0]?.content).toBe(original.expected_text);
  const originalText = original.packets.find(
    (packet) => packet.channel === 'chat://preview' && packet.payload.preview.kind === 'text'
  );
  if (
    !originalText ||
    originalText.channel !== 'chat://preview' ||
    originalText.payload.preview.kind !== 'text'
  )
    throw new Error('original typed plaintext packet absent');
  expect(message.assistantBlocks?.[0]?.block.block_id).toBe(originalText.payload.preview.block_id);
  expect(
    transport.invoke.mock.calls.some(
      ([command]) => command === 'send_chat_message' || command === 'resume_task_run'
    )
  ).toBe(false);
});

it('ignores the exact captured late Begin/Text after the original observation finished without reopening from the same execution', async () => {
  await attachOriginalConsumer();
  for (const packet of original.packets)
    if (packet.channel === 'chat://preview')
      act(() => transport.listeners.get(packet.channel)?.({ payload: packet.payload }));
  expect(useChatPreviewStore.getState().closed).toBe(true);
  for (const packet of original.packets.slice(0, original.before_eof_wire_count))
    if (packet.channel === 'chat://preview')
      act(() => transport.listeners.get(packet.channel)?.({ payload: packet.payload }));
  expect(useChatPreviewStore.getState().closed).toBe(true);
  expect(useChatPreviewStore.getState().blocks).toEqual([]);
  expect(screen.queryByText(original.expected_text, { exact: true })).toBeNull();
  expect(
    useChatStore.getState().messages.find((row) => row.id === messageId)?.finalAnswerConfirmed
  ).toBe(false);
});

// @vitest-environment jsdom
import { createHash, webcrypto } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { act, cleanup, render, renderHook, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { Workspace } from '../../api/endpoints';
import { productDataScope } from '../../lib/productDataScope';
import type {
  ChatEventEnvelope,
  ChatEventReplay,
  ConversationInputFrontier,
  ConversationInputReceipt,
  CurrentGuiHitlPage,
} from '../../types/api';
import type { ForegroundTurnSnapshot } from '../../generated';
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
import { resetChatEventCursorsForTest } from '../../hooks/chatEventSequencer';
import { useChatPreviewStore } from '../../stores/chatPreviewStore';
import { useChatStore } from '../../stores/chatStore';
import { useConversationStore } from '../../stores/conversationStore';
import { useWorkspaceStore } from '../../stores/workspaceStore';
import { useTaskRuntimeStore } from '../../stores/taskRuntimeStore';
import { MessageBubble } from './MessageBubble';

interface CurrentPreviewWire {
  schema_version: 2;
  workspace: Workspace | null;
  captured_scope: {
    workspace_id: string;
    workspace_generation: string;
    database_id: string;
    conversation_id: string;
  };
  expected_text: string;
  input_text: string;
  admitted_response: {
    kind: 'started';
    success: true;
    workspace_id: string;
    conversation_id: string;
    input_id: string;
    message_key: string;
    root_turn_id: string;
    active_turn_id: string;
  };
  admitted_foreground: ForegroundTurnSnapshot;
  inactive_foreground: null;
  settled_foreground: null;
  input_admission: ConversationInputReceipt;
  before_eof_wire_count: number;
  before_critic_release_wire_count: number;
  packets: Array<
    | { channel: 'chat://preview'; payload: ChatPreviewEnvelope }
    | { channel: 'chat://event'; payload: ChatEventEnvelope }
  >;
  replay_before_eof: ChatEventReplay;
  replay_before_critic_release: ChatEventReplay;
  replay_final: ChatEventReplay;
  replay_reads_before_admission: Record<string, ChatEventReplay>;
  replay_reads_before_eof: Record<string, ChatEventReplay>;
  replay_reads_before_critic_release: Record<string, ChatEventReplay>;
  replay_reads_final: Record<string, ChatEventReplay>;
  frontier_before_admission: ConversationInputFrontier;
  frontier_before_eof: ConversationInputFrontier;
  frontier_before_critic_release: ConversationInputFrontier;
  input_frontier: ConversationInputFrontier;
  hitl_before_admission: CurrentGuiHitlPage;
  hitl_before_eof: CurrentGuiHitlPage;
  hitl_before_critic_release: CurrentGuiHitlPage;
  hitl_final: CurrentGuiHitlPage;
  input_terminal: ConversationInputReceipt;
  input_terminal_settle_calls: number;
  task_terminal: string;
}
interface Provenance {
  schema: 'echo-preview-current-wire-provenance-v1';
  bytes: number;
  sha256: string;
  producer_executable_sha256: string;
  producer_source_sha256: { chat: string; chat_preview_tests: string };
  not_exercised: string[];
}

describe.each([
  ['global', 'preview-tauri-ipc-current'],
  ['workspace', 'preview-tauri-ipc-workspace-current'],
] as const)('%s current Rust wire', (caseName, fixtureName) => {
  const captureDirectory = process.env.ECHO_PREVIEW_CURRENT_CAPTURE_DIR;
  const fixtureBase = captureDirectory
    ? resolve(captureDirectory, `preview-${caseName}`)
    : resolve(process.cwd(), `src/fixtures/${fixtureName}`);
  const bytes = readFileSync(`${fixtureBase}.json`);
  const original = JSON.parse(bytes.toString('utf8')) as CurrentPreviewWire;
  const provenance = JSON.parse(
    readFileSync(`${fixtureBase}.provenance.json`, 'utf8')
  ) as Provenance;
  const firstPreview = original.packets.find((packet) => packet.channel === 'chat://preview');
  if (!firstPreview || firstPreview.channel !== 'chat://preview')
    throw new Error('current original preview Begin absent');
  const identity = firstPreview.payload.identity;
  if (!identity.message_id) throw new Error('current original foreground message identity absent');
  const messageId = identity.message_id;
  type Phase = 'before_admission' | 'before_eof' | 'before_critic_release' | 'final';
  let phase: Phase;

  function fixtureReads() {
    return {
      before_admission: {
        replay: original.replay_reads_before_admission,
        frontier: original.frontier_before_admission,
        hitl: original.hitl_before_admission,
        foreground: original.inactive_foreground,
      },
      before_eof: {
        replay: original.replay_reads_before_eof,
        frontier: original.frontier_before_eof,
        hitl: original.hitl_before_eof,
        foreground: original.admitted_foreground,
      },
      before_critic_release: {
        replay: original.replay_reads_before_critic_release,
        frontier: original.frontier_before_critic_release,
        hitl: original.hitl_before_critic_release,
        foreground: original.admitted_foreground,
      },
      final: {
        replay: original.replay_reads_final,
        frontier: original.input_frontier,
        hitl: original.hitl_final,
        foreground: original.settled_foreground,
      },
    }[phase];
  }

  beforeEach(() => {
    vi.stubGlobal('crypto', webcrypto);
    resetChatEventCursorsForTest();
    transport.invoke.mockReset();
    transport.listeners.clear();
    phase = 'before_admission';
    useChatStore.setState(useChatStore.getInitialState(), true);
    useTaskRuntimeStore.getState().reset();
    useChatPreviewStore.setState(useChatPreviewStore.getInitialState(), true);
    useWorkspaceStore.setState({ current: original.workspace, isLoading: false });
    expect(productDataScope(useWorkspaceStore.getState().current)).toEqual({
      workspaceId: original.captured_scope.workspace_id,
      workspaceGeneration: original.captured_scope.workspace_generation,
    });
    useConversationStore.setState(
      {
        ...useConversationStore.getInitialState(),
        workspaceId: original.captured_scope.workspace_id,
        activeId: original.captured_scope.conversation_id,
        isLoading: false,
        newConversationEpoch: 0,
      },
      true
    );
    transport.invoke.mockImplementation(async (command: string, args: Record<string, unknown>) => {
      if (command === 'send_chat_message') {
        expect(phase).toBe('before_admission');
        expect(args.request).toEqual({
          workspaceId: original.captured_scope.workspace_id,
          message: original.input_text,
          conversationId: original.captured_scope.conversation_id,
          messageKey: messageId,
          attachments: undefined,
          inputIdentity: undefined,
          expectedQueueRevision: undefined,
        });
        phase = 'before_eof';
        return structuredClone(original.admitted_response);
      }
      if (command === 'get_active_chat_turn') {
        expect(args.workspaceId).toBe(original.captured_scope.workspace_id);
        expect(args.conversationId).toBe(original.captured_scope.conversation_id);
        return structuredClone(fixtureReads().foreground);
      }
      if (command === 'replay_chat_events') {
        expect(args.workspaceId).toBe(original.captured_scope.workspace_id);
        expect(args.conversationId).toBe(original.captured_scope.conversation_id);
        const after = String(args.afterCursor ?? 0);
        const replay = fixtureReads().replay[after];
        if (!replay) throw new Error(`No original Rust replay response for ${phase}/${after}`);
        return structuredClone(replay);
      }
      if (command === 'list_queued_chat_inputs') {
        expect(args.workspaceId).toBe(original.captured_scope.workspace_id);
        expect(args.conversationId).toBe(original.captured_scope.conversation_id);
        return structuredClone(fixtureReads().frontier);
      }
      if (command === 'get_current_gui_hitl_requests') {
        expect(args.workspaceId).toBe(original.captured_scope.workspace_id);
        expect(args.workspaceGeneration).toBe(original.captured_scope.workspace_generation);
        expect(args.conversationId).toBe(original.captured_scope.conversation_id);
        expect(args.afterCursor).toBeNull();
        expect(args.limit).toBe(50);
        return structuredClone(fixtureReads().hitl);
      }
      throw new Error(`not_exercised: no original current Rust response for ${command}`);
    });
  });
  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  function MessageView() {
    const message = useChatStore((state) => state.messages.find((row) => row.id === messageId));
    return message ? <MessageBubble message={message} /> : null;
  }
  async function admitOriginal() {
    const hook = renderHook(() => useTauriChat());
    await waitFor(() => expect(transport.listeners.has('chat://preview')).toBe(true));
    await waitFor(() =>
      expect(transport.invoke.mock.calls.some(([name]) => name === 'list_queued_chat_inputs')).toBe(
        true
      )
    );
    expect(useChatPreviewStore.getState().owner).toBeNull();
    expect(useChatStore.getState().messages).toEqual([]);
    // Deterministic original request identity, consumed by the real dispatch.
    vi.spyOn(globalThis.crypto, 'randomUUID').mockReturnValueOnce(
      messageId as ReturnType<typeof crypto.randomUUID>
    );
    let accepted: boolean | undefined;
    await act(async () => {
      accepted = await hook.result.current.sendMessage(original.input_text);
    });
    expect(accepted).toBe(true);
    expect(useChatPreviewStore.getState().owner).toEqual({
      workspace_id: original.captured_scope.workspace_id,
      workspace_generation: original.captured_scope.workspace_generation,
      conversation_id: original.captured_scope.conversation_id,
      turn_id: original.admitted_response.active_turn_id,
      message_id: original.admitted_response.root_turn_id,
    });
    render(<MessageView />);
    return hook;
  }
  async function deliver(packets: CurrentPreviewWire['packets']) {
    await act(async () => {
      for (const packet of packets) {
        const listener = transport.listeners.get(packet.channel);
        if (!listener) throw new Error(`Original consumer did not subscribe ${packet.channel}`);
        listener({ payload: structuredClone(packet.payload) });
      }
    });
  }
  function approved() {
    return useChatStore.getState().messages.find((row) => row.id === messageId);
  }

  it('binds current Rust bytes/source/program, original admission, contiguous replay, and both publication barriers', () => {
    expect(provenance.schema).toBe('echo-preview-current-wire-provenance-v1');
    expect(original.schema_version).toBe(2);
    if (caseName === 'workspace') {
      expect(original.workspace?.id).toBe(original.captured_scope.workspace_id);
      expect(original.workspace?.product_data_generation).toBe(
        original.captured_scope.workspace_generation
      );
      expect(original.captured_scope.workspace_id).not.toBe('global');
    } else {
      expect(original.workspace).toBeNull();
      expect(original.captured_scope.workspace_id).toBe('global');
      expect(original.captured_scope.workspace_generation).toBe('global');
    }
    expect(bytes.length).toBe(provenance.bytes);
    expect(createHash('sha256').update(bytes).digest('hex')).toBe(provenance.sha256);
    expect(provenance.producer_executable_sha256).toMatch(/^[0-9a-f]{64}$/);
    for (const [name, path] of [
      ['chat', '../src/tauri/commands/chat.rs'],
      ['chat_preview_tests', '../src/tauri/commands/chat_preview_tests.rs'],
    ] as const) {
      expect(
        createHash('sha256')
          .update(readFileSync(resolve(process.cwd(), path)))
          .digest('hex')
      ).toBe(provenance.producer_source_sha256[name]);
    }
    expect(original.admitted_response.input_id).toBe(original.input_admission.identity.input_id);
    expect(original.admitted_response.root_turn_id).toBe(identity.message_id);
    expect(original.admitted_response.active_turn_id).toBe(identity.turn_id);
    for (const replay of [
      original.replay_before_eof,
      original.replay_before_critic_release,
      original.replay_final,
    ]) {
      expect(replay.truncated).toBe(false);
      expect(replay.journal_generation).toEqual(expect.stringMatching(/\S/));
      expect(replay.journal_generation).toBe(original.replay_final.journal_generation);
      expect(replay.stream_id).toBe(original.replay_final.stream_id);
      for (const event of replay.events) {
        expect(event.stream_id).toBe(replay.stream_id);
        expect(event).not.toHaveProperty('journal_generation');
      }
      expect(replay.events.map((event) => event.sequence)).toEqual(
        Array.from({ length: replay.events.length }, (_, index) => index + 1)
      );
    }
    for (const replay of [original.replay_before_eof, original.replay_before_critic_release]) {
      expect(
        replay.events.some(
          (event) =>
            event.payload.source === 'agent' &&
            ['assistant_message', 'final_answer'].includes(event.payload.event.payload.type)
        )
      ).toBe(false);
    }
    for (const packet of original.packets.filter((packet) => packet.channel === 'chat://event')) {
      // 原日志正文的摘要不含传输代次。回放整页与实时封包必须绑定同一个流和代次。
      const page = original.replay_final;
      const stored = page.events.find((event) => event.event_id === packet.payload.event_id);
      expect(stored).toBeDefined();
      expect(packet.payload.stream_id).toBe(page.stream_id);
      expect(packet.payload.journal_generation).toBe(page.journal_generation);
      expect({ ...stored, journal_generation: page.journal_generation }).toEqual(packet.payload);
    }
    for (const packet of original.packets.filter((packet) => packet.channel === 'chat://preview')) {
      expect(isChatPreviewEnvelope(packet.payload)).toBe(true);
      expect(packet.payload.identity).toEqual(identity);
      expect(packet.payload.database_id).toBe(original.captured_scope.database_id);
    }
    expect(original.input_terminal.phase).toBe('turn_settled');
    expect(original.input_terminal.drained).toBe(true);
    expect(original.input_terminal.outcome).toBe('completed');
    expect(original.input_terminal_settle_calls).toBe(1);
    expect(original.input_frontier.items).toEqual([]);
    expect(original.task_terminal).toBe('completed');
    expect(provenance.not_exercised).toContain('AppHandle_command_invocation');
  });

  it('uses real dispatch and sequenced replay to show pre-EOF/pre-critic preview, then exactly one approved body and terminal', async () => {
    await admitOriginal();
    await deliver(original.packets.slice(0, original.before_eof_wire_count));
    await waitFor(() => expect(screen.getByText('生成中 · 尚未确认')).toBeTruthy());
    expect(screen.getAllByText(original.expected_text, { exact: true })).toHaveLength(1);
    expect(approved()?.content).toBe('');
    expect(approved()?.finalAnswerConfirmed).toBe(false);
    expect(useChatPreviewStore.getState().boundIdentity).toEqual(identity);
    expect(useChatStore.getState().pendingHitlRequests).toEqual([]);
    expect(useTaskRuntimeStore.getState().activeRun?.status).not.toBe('completed');
    phase = 'before_critic_release';
    await deliver(
      original.packets.slice(
        original.before_eof_wire_count,
        original.before_critic_release_wire_count
      )
    );
    expect(screen.getAllByText(original.expected_text, { exact: true })).toHaveLength(1);
    expect(approved()?.content).toBe('');
    expect(approved()?.assistantBlocks).toBeUndefined();
    phase = 'final';
    await deliver(original.packets.slice(original.before_critic_release_wire_count));
    await waitFor(() => expect(approved()?.finalAnswerConfirmed).toBe(true));
    expect(approved()?.content).toBe(original.expected_text);
    expect(approved()?.assistantBlocks?.[0]?.content).toBe(original.expected_text);
    expect(screen.getAllByText(original.expected_text, { exact: true })).toHaveLength(1);
    expect(useChatStore.getState().isStreaming).toBe(false);
    expect(useChatPreviewStore.getState().closed).toBe(true);
    expect(useChatPreviewStore.getState().blocks).toEqual([]);
    expect(screen.queryByLabelText('正在生成的临时回复')).toBeNull();
    expect(
      transport.invoke.mock.calls.filter(([name]) => name === 'send_chat_message')
    ).toHaveLength(1);
    expect(
      transport.invoke.mock.calls.some(
        ([name, args]) => name === 'replay_chat_events' && Number(args.afterCursor) > 0
      )
    ).toBe(true);
  });

  it('retains closed original observation and once-only approved body across duplicate canonical/replay and late original preview packets', async () => {
    await admitOriginal();
    phase = 'final';
    await deliver(original.packets);
    await waitFor(() => expect(approved()?.finalAnswerConfirmed).toBe(true));
    const message = structuredClone(approved());
    await deliver(original.packets);
    await deliver(original.packets.slice(0, original.before_eof_wire_count));
    expect(approved()).toEqual(message);
    expect(useChatPreviewStore.getState().closed).toBe(true);
    expect(useChatPreviewStore.getState().blocks).toEqual([]);
    expect(screen.getAllByText(original.expected_text, { exact: true })).toHaveLength(1);
    expect(
      transport.invoke.mock.calls.filter(([name]) => name === 'send_chat_message')
    ).toHaveLength(1);
  });

  it('rejects the exact other captured product scope despite identical conversation and turn strings', async () => {
    await admitOriginal();
    await deliver(original.packets.slice(0, original.before_eof_wire_count));
    await waitFor(() => expect(useChatPreviewStore.getState().boundIdentity).toEqual(identity));
    const beforePreview = structuredClone(useChatPreviewStore.getState().blocks);
    const beforeMessage = structuredClone(approved());
    const otherName =
      caseName === 'global' ? 'preview-tauri-ipc-workspace-current' : 'preview-tauri-ipc-current';
    const other = JSON.parse(
      readFileSync(resolve(process.cwd(), `src/fixtures/${otherName}.json`), 'utf8')
    ) as CurrentPreviewWire;
    expect(other.captured_scope.workspace_id).not.toBe(original.captured_scope.workspace_id);
    expect(other.captured_scope.conversation_id).toBe(original.captured_scope.conversation_id);
    await deliver(other.packets);
    expect(approved()).toEqual(beforeMessage);
    expect(useChatPreviewStore.getState().blocks).toEqual(beforePreview);
    expect(useChatPreviewStore.getState().boundIdentity).toEqual(identity);
    expect(
      transport.invoke.mock.calls.filter(([name]) => name === 'send_chat_message')
    ).toHaveLength(1);
  });
});

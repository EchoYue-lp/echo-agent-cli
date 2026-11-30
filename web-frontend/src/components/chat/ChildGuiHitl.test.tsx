// @vitest-environment jsdom
// 合成consumer控制；真实Rust producer原件由主协调器另行捕获。
import { StrictMode } from 'react';
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { useChatStore } from '../../stores/chatStore';
import type { SubagentRunState } from '../../stores/subagentRunStore';
import type {
  ChatEventEnvelope,
  CurrentGuiHitlPage,
  CurrentGuiHitlSource,
  HitlRequestIdentity,
} from '../../types/api';
import { currentGuiHitlBinding } from '../../hooks/currentGuiHitl';
import { SubagentStreamBlock } from './SubagentStreamBlock';
import { HitlDialog } from './HitlDialog';

const transport = vi.hoisted(() => ({
  invoke: vi.fn(),
  listeners: new Set<(event: { payload: ChatEventEnvelope }) => void>(),
  release: vi.fn(),
}));
vi.mock('../../lib/tauri-bridge', () => ({
  apiInvoke: transport.invoke,
  isTauri: () => true,
  errorMessage: String,
}));
vi.mock('@tauri-apps/api/event', () => ({
  listen: vi.fn(async (_channel, callback) => {
    transport.listeners.add(callback);
    return () => {
      transport.listeners.delete(callback);
      transport.release();
    };
  }),
}));
const parentScope = {
  workspace_id: 'workspace',
  workspace_generation: 'original-host-view',
  conversation_id: 'parent-conversation',
};
const run: SubagentRunState = {
  subagentRunId: 'child-execution',
  runId: 'parent-run',
  workspaceId: 'workspace',
  conversationId: 'parent-conversation',
  agent: 'explorer',
  status: 'running',
  startedAt: 1,
  events: [],
  agentSessionId: 'session',
  childConversationId: 'child-conversation',
  childTurnId: 'child-turn',
  childMessageId: 'child-message',
};
const identity: HitlRequestIdentity = {
  request_id: 'request',
  response_target: 'child-original-target',
  kind: 'input',
  scope: {
    workspace_id: 'workspace',
    conversation_id: 'child-conversation',
    host_generation: 'original-provider-host',
    root_turn_id: 'child-execution',
    turn_id: 'child-turn',
  },
};
function page(eligible = true): CurrentGuiHitlPage {
  return {
    ...parentScope,
    conversation_id: 'child-conversation',
    items: [
      {
        identity,
        status: 'pending',
        outcome: null,
        revision: 'original-revision',
        gui_eligible: eligible,
      },
    ],
    next_cursor: null,
    has_more: false,
  };
}
function source(): CurrentGuiHitlSource {
  return {
    ...parentScope,
    conversation_id: 'child-conversation',
    identity,
    revision: 'original-revision',
    event_id: 'original-hitl-event',
    content_hash: 'original-hitl-hash',
    payload_json: JSON.stringify({
      source: 'input_request',
      event: { identity, request_id: 'request', prompt: '子会话仍在等待真实回答' },
    }),
  };
}
function bindParent(
  generation = parentScope.workspace_generation,
  observationId = 'original-parent-view'
) {
  const scope = { ...parentScope, workspace_generation: generation };
  useChatStore.setState({
    currentGuiHitl: {
      binding: currentGuiHitlBinding(scope),
      scope,
      observationId,
      items: [],
      reading: false,
      error: null,
      nextCursor: null,
      hasMore: false,
      loadingIdentity: null,
      detailError: null,
    },
  });
}
function invalidate(): ChatEventEnvelope {
  return {
    schema_version: 1,
    workspace_id: 'workspace',
    conversation_id: 'child-conversation',
    root_turn_id: 'child-execution',
    turn_id: 'child-turn',
    message_id: 'child-message',
    event_id: 'child-request-event',
    stream_id: 'child-own-stream',
    content_hash: 'hash',
    sequence: 1,
    timestamp: '2026-11-16T10:00:00Z',
    payload: {
      source: 'input_request',
      event: { identity, request_id: 'request', prompt: '子会话仍在等待真实回答' },
    },
  };
}
beforeEach(() => {
  transport.invoke.mockReset();
  transport.release.mockReset();
  transport.listeners.clear();
  useChatStore.getState().clearMessages();
  bindParent();
  transport.invoke.mockImplementation(async (command) =>
    command === 'get_current_gui_hitl_requests'
      ? page()
      : command === 'get_current_gui_hitl_request'
        ? source()
        : { submitted: true, response_target: identity.response_target }
  );
});
afterEach(cleanup);

describe('child HITL reachable from the collapsed subagent row', () => {
  it('loads and answers its own request while keeping the parent queue and event state untouched', async () => {
    const parent = useChatStore.getState();
    render(<SubagentStreamBlock run={run} />);
    expect(screen.getByRole('button', { name: '展开结果摘要' })).toBeDefined();
    expect(await screen.findByRole('button', { name: '载入原请求' })).toBeDefined();
    expect(transport.invoke).toHaveBeenCalledWith('get_current_gui_hitl_requests', {
      workspaceId: 'workspace',
      workspaceGeneration: 'original-host-view',
      conversationId: 'child-conversation',
      afterCursor: null,
      limit: 50,
    });
    fireEvent.click(screen.getByRole('button', { name: '载入原请求' }));
    const answer = await screen.findByLabelText('你的回答');
    fireEvent.change(answer, { target: { value: '给原子会话的回答' } });
    fireEvent.click(screen.getByRole('button', { name: '提交回答' }));
    await waitFor(() =>
      expect(transport.invoke).toHaveBeenCalledWith(
        'send_input_response',
        expect.objectContaining({
          conversationId: 'child-conversation',
          responseTarget: 'child-original-target',
          requestScope: identity.scope,
          text: '给原子会话的回答',
        })
      )
    );
    expect(useChatStore.getState()).toBe(parent);
    expect(screen.queryByText('正在执行，点击标题行查看实时过程')).toBeNull();
  });

  it.each(['imported', 'same-conversation', 'missing-target'] as const)(
    'keeps %s readonly and never calls child SQL or a reply RPC',
    async (kind) => {
      const data =
        kind === 'same-conversation'
          ? { ...run, childConversationId: run.conversationId }
          : kind === 'missing-target'
            ? { ...run, childTurnId: undefined }
            : run;
      render(<SubagentStreamBlock run={data} readOnlySource={kind === 'imported'} />);
      await act(async () => Promise.resolve());
      expect(transport.invoke).not.toHaveBeenCalled();
      expect(screen.queryByRole('button', { name: '查看子会话待处理请求' })).toBeNull();
    }
  );

  it('uses child events only to invalidate child SQL and never ingests their canonical body into the parent', async () => {
    render(<SubagentStreamBlock run={run} />);
    await screen.findByRole('button', { name: '载入原请求' });
    const parent = useChatStore.getState();
    const before = transport.invoke.mock.calls.length;
    await act(async () => {
      for (const listener of transport.listeners) listener({ payload: invalidate() });
    });
    await waitFor(() => expect(transport.invoke.mock.calls.length).toBeGreaterThan(before));
    expect(useChatStore.getState()).toBe(parent);
    expect(useChatStore.getState().pendingHitlRequests).toEqual([]);
  });

  it('keeps a cold current request with no live sender unavailable', async () => {
    transport.invoke.mockResolvedValue(page(false));
    render(<SubagentStreamBlock run={{ ...run, status: 'failed' }} />);
    await screen.findByText('请求仍在等待，当前界面没有可用的回复入口。');
    expect(screen.queryByRole('button', { name: '载入原请求' })).toBeNull();
    expect(
      transport.invoke.mock.calls.every(([command]) => command === 'get_current_gui_hitl_requests')
    ).toBe(true);
  });

  it('ignores a late source after the parent receipt generation changes', async () => {
    let finish: (value: CurrentGuiHitlSource) => void = () => undefined;
    const late = new Promise<CurrentGuiHitlSource>((resolve) => {
      finish = resolve;
    });
    transport.invoke.mockImplementation(async (command) =>
      command === 'get_current_gui_hitl_requests'
        ? page()
        : command === 'get_current_gui_hitl_request'
          ? late
          : { submitted: true, response_target: identity.response_target }
    );
    render(<SubagentStreamBlock run={run} />);
    await screen.findByRole('button', { name: '载入原请求' });
    fireEvent.click(screen.getByRole('button', { name: '载入原请求' }));
    await waitFor(() =>
      expect(transport.invoke).toHaveBeenCalledWith(
        'get_current_gui_hitl_request',
        expect.anything()
      )
    );
    transport.invoke.mockResolvedValue({
      ...page(false),
      workspace_generation: 'replacement-view',
    });
    act(() => bindParent('replacement-view'));
    await act(async () => finish(source()));
    expect(screen.queryByLabelText('你的回答')).toBeNull();
    expect(transport.invoke.mock.calls.some(([command]) => command === 'send_input_response')).toBe(
      false
    );
  });

  it('rejects an old body after the same conversation and generation reopen in a new parent view', async () => {
    let finish: (value: CurrentGuiHitlSource) => void = () => undefined;
    const late = new Promise<CurrentGuiHitlSource>((resolve) => {
      finish = resolve;
    });
    transport.invoke.mockImplementation(async (command) =>
      command === 'get_current_gui_hitl_requests' ? page() : late
    );
    render(<SubagentStreamBlock run={run} />);
    await screen.findByRole('button', { name: '载入原请求' });
    fireEvent.click(screen.getByRole('button', { name: '载入原请求' }));
    await waitFor(() =>
      expect(transport.invoke).toHaveBeenCalledWith(
        'get_current_gui_hitl_request',
        expect.anything()
      )
    );
    transport.invoke.mockResolvedValue(page(false));
    act(() => bindParent(parentScope.workspace_generation, 'replacement-parent-view'));
    await act(async () => finish(source()));
    expect(screen.queryByLabelText('你的回答')).toBeNull();
    expect(transport.invoke.mock.calls.some(([command]) => command === 'send_input_response')).toBe(
      false
    );
  });

  it('survives StrictMode effect re-entry with a live isolated controller and cleans up subscriptions', async () => {
    const { unmount } = render(
      <StrictMode>
        <SubagentStreamBlock run={run} />
      </StrictMode>
    );
    await screen.findByRole('button', { name: '载入原请求' });
    fireEvent.click(screen.getByRole('button', { name: '载入原请求' }));
    await screen.findByLabelText('你的回答');
    unmount();
    await act(async () => Promise.resolve());
    expect(transport.listeners.size).toBe(0);
    expect(transport.release).toHaveBeenCalled();
  });
});

it('keeps labels and selection groups isolated when parent and child dialogs coexist', () => {
  const parentIdentity = {
    ...identity,
    response_target: 'parent-target',
    kind: 'selection' as const,
    scope: { ...identity.scope, conversation_id: 'parent-conversation' },
  };
  const childIdentity = { ...identity, kind: 'selection' as const };
  const common = {
    onApproval: vi.fn(async () => true),
    onInput: vi.fn(async () => true),
    onSelection: vi.fn(async () => true),
  };
  render(
    <>
      <HitlDialog
        {...common}
        requests={[
          {
            kind: 'selection',
            identity: parentIdentity,
            requestId: 'request',
            prompt: '父选择',
            options: ['父选项'],
          },
        ]}
      />
      <HitlDialog
        {...common}
        requests={[
          {
            kind: 'selection',
            identity: childIdentity,
            requestId: 'request',
            prompt: '子选择',
            options: ['子选项'],
          },
        ]}
      />
    </>
  );
  const textareas = document.querySelectorAll<HTMLTextAreaElement>('textarea');
  const radios = document.querySelectorAll<HTMLInputElement>('input[type="radio"]');
  expect(textareas.length).toBe(2);
  expect(new Set(Array.from(textareas, (element) => element.id)).size).toBe(2);
  expect(new Set(Array.from(radios, (element) => element.name)).size).toBe(2);
  for (const textarea of textareas)
    expect(document.querySelector(`label[for="${textarea.id}"]`)).not.toBeNull();
});

import { beforeEach, describe, expect, it, vi } from 'vitest';
import { useChatStore } from '../stores/chatStore';
import type { SubagentRunState } from '../stores/subagentRunStore';
import type { CurrentGuiHitlPage, CurrentGuiHitlSource, HitlRequestIdentity } from '../types/api';
import { CurrentGuiHitlController } from './currentGuiHitl';
import {
  childGuiHitlTarget,
  createChildGuiHitlViewStore,
  submitChildGuiHitlReply,
} from './childGuiHitl';

const invoke = vi.hoisted(() => vi.fn());
vi.mock('../lib/tauri-bridge', () => ({ apiInvoke: invoke }));
const parent = {
  workspace_id: 'workspace',
  workspace_generation: 'product-generation',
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
  agentSessionId: 'stable-session',
  childConversationId: 'child-conversation',
  childTurnId: 'child-turn',
  childMessageId: 'child-message',
};
const identity: HitlRequestIdentity = {
  request_id: 'original-request',
  response_target: 'child-live-target',
  kind: 'input',
  scope: {
    workspace_id: 'workspace',
    conversation_id: 'child-conversation',
    host_generation: 'child-host',
    root_turn_id: 'child-execution',
    turn_id: 'child-turn',
  },
};
const page = (change: Partial<CurrentGuiHitlPage> = {}): CurrentGuiHitlPage => ({
  ...parent,
  conversation_id: 'child-conversation',
  items: [
    {
      identity,
      status: 'pending',
      outcome: null,
      revision: '9007199254740993',
      gui_eligible: true,
    },
  ],
  next_cursor: null,
  has_more: false,
  ...change,
});
function source(target = identity): CurrentGuiHitlSource {
  const event = {
    identity: target,
    request_id: target.request_id,
    prompt: '子会话原始问题',
    ...(target.kind === 'approval'
      ? { tool_name: 'original_tool', args: { unchanged: true } }
      : {}),
    ...(target.kind === 'selection' ? { options: ['继续', '暂停'], context: null } : {}),
  };
  return {
    ...parent,
    conversation_id: 'child-conversation',
    identity: target,
    revision: '9007199254740993',
    event_id: 'child-original-event',
    content_hash: 'child-original-hash',
    payload_json: JSON.stringify({ source: `${target.kind}_request`, event }),
  };
}
function isolated() {
  const view = createChildGuiHitlViewStore();
  const target = childGuiHitlTarget(run, parent, false);
  if (!target) throw new Error('missing fixture child target');
  const controller = new CurrentGuiHitlController(
    target.scope,
    () => true,
    view,
    (value) =>
      value.scope.turn_id === target.turnId && value.scope.root_turn_id === target.executionId
  );
  return { view, controller };
}
beforeEach(() => {
  invoke.mockReset();
  useChatStore.getState().clearMessages();
});

describe('child GUI HITL ownership', () => {
  it('derives a child scope only from the parent receipt and explicit child metadata', () => {
    expect(childGuiHitlTarget(run, parent, false)?.scope).toEqual({
      ...parent,
      conversation_id: 'child-conversation',
    });
    expect(childGuiHitlTarget(run, parent, true)).toBeUndefined();
    expect(childGuiHitlTarget(run, undefined, false)).toBeUndefined();
    expect(childGuiHitlTarget({ ...run, childTurnId: undefined }, parent, false)).toBeUndefined();
    expect(
      childGuiHitlTarget({ ...run, childTargetConflict: true }, parent, false)
    ).toBeUndefined();
    expect(
      childGuiHitlTarget({ ...run, childConversationId: parent.conversation_id }, parent, false)
    ).toBeUndefined();
    expect(
      childGuiHitlTarget(run, { ...parent, conversation_id: 'another-parent' }, false)
    ).toBeUndefined();
    expect(
      childGuiHitlTarget(run, { ...parent, workspace_id: 'another-workspace' }, false)
    ).toBeUndefined();
  });

  it.each(['approval', 'input', 'selection'] as const)(
    'answers %s with original child identity and leaves parent state untouched',
    async (kind) => {
      const target = { ...identity, kind };
      const observation = page();
      observation.items[0]!.identity = target;
      invoke.mockImplementation(async (command) =>
        command === 'get_current_gui_hitl_requests'
          ? observation
          : command === 'get_current_gui_hitl_request'
            ? source(target)
            : { submitted: true, response_target: target.response_target }
      );
      const parentState = useChatStore.getState();
      const { view, controller } = isolated();
      await controller.refresh();
      expect(controller.canSubmit(target)).toBe(false);
      expect(await controller.load(target)).toBe(true);
      expect(controller.canSubmit(target)).toBe(true);
      const reply =
        kind === 'approval'
          ? { kind, approved: true, scope: 'original-scope' }
          : kind === 'input'
            ? { kind, text: '原子会话的回答' }
            : { kind, selection: '继续', instructions: '保留原身份' };
      expect(await submitChildGuiHitlReply(controller, view, target, reply)).toBe(true);
      expect(invoke).toHaveBeenCalledWith(
        `send_${kind}_response`,
        expect.objectContaining({
          workspaceId: 'workspace',
          conversationId: 'child-conversation',
          requestId: target.request_id,
          responseTarget: target.response_target,
          requestScope: target.scope,
          requestKind: kind,
          expectedRootTurnId: 'child-execution',
          expectedActiveTurnId: 'child-turn',
        })
      );
      expect(view.getState().submittedHitlIdentities).toEqual([target]);
      expect(view.getState().pendingHitlRequests).toEqual([]);
      expect(useChatStore.getState()).toBe(parentState);
    }
  );

  it('never offers another turn in the same session or an unavailable cold sender', async () => {
    const other = {
      ...identity,
      response_target: 'other-turn-target',
      scope: { ...identity.scope, turn_id: 'previous-child-turn' },
    };
    const unavailable = { ...page().items[0]!, gui_eligible: false };
    invoke.mockResolvedValue(
      page({ items: [{ ...page().items[0]!, identity: other }, unavailable] })
    );
    const { view, controller } = isolated();
    await controller.refresh();
    expect(view.getState().currentGuiHitl?.items).toHaveLength(1);
    expect(await controller.load(identity)).toBe(false);
    expect(controller.canSubmit(identity)).toBe(false);
    expect(
      await submitChildGuiHitlReply(controller, view, identity, { kind: 'input', text: '不可误送' })
    ).toBe(false);
    expect(invoke).toHaveBeenCalledTimes(1);
  });

  it('keeps a rejected submission pending and refuses a mismatched acknowledgement', async () => {
    invoke.mockImplementation(async (command) =>
      command === 'get_current_gui_hitl_requests'
        ? page()
        : command === 'get_current_gui_hitl_request'
          ? source()
          : { submitted: true, response_target: 'another-child-target' }
    );
    const { view, controller } = isolated();
    await controller.refresh();
    await controller.load(identity);
    await expect(
      submitChildGuiHitlReply(controller, view, identity, { kind: 'input', text: '回答' })
    ).rejects.toThrow(/原接纳回执/);
    expect(view.getState().submittedHitlIdentities).toEqual([]);
    expect(view.getState().pendingHitlRequests).toHaveLength(1);
  });

  it('does not publish a late body or submit after the child controller is disposed', async () => {
    let resolve: (value: CurrentGuiHitlSource) => void = () => undefined;
    const late = new Promise<CurrentGuiHitlSource>((done) => {
      resolve = done;
    });
    invoke.mockImplementation(async (command) =>
      command === 'get_current_gui_hitl_requests' ? page() : late
    );
    const { view, controller } = isolated();
    await controller.refresh();
    const loading = controller.load(identity);
    controller.dispose();
    resolve(source());
    expect(await loading).toBe(false);
    expect(view.getState().pendingHitlRequests).toEqual([]);
    expect(
      await submitChildGuiHitlReply(controller, view, identity, { kind: 'input', text: '迟到回答' })
    ).toBe(false);
    expect(invoke).toHaveBeenCalledTimes(2);
  });
});

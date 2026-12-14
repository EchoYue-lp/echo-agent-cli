import { beforeEach, describe, expect, it, vi } from 'vitest';
import { useChatStore } from '../stores/chatStore';
import type {
  CurrentGuiHitlItem,
  CurrentGuiHitlPage,
  CurrentGuiHitlSource,
  HitlRequestIdentity,
} from '../types/api';
import { CurrentGuiHitlController, currentGuiHitlRequest } from './currentGuiHitl';

const invoke = vi.hoisted(() => vi.fn());
vi.mock('../lib/tauri-bridge', () => ({ apiInvoke: invoke }));

const scope = {
  workspace_id: 'workspace',
  workspace_generation: '17',
  conversation_id: 'conversation',
};
const identity: HitlRequestIdentity = {
  request_id: 'request',
  response_target: 'original-target',
  kind: 'input',
  scope: {
    workspace_id: scope.workspace_id,
    conversation_id: scope.conversation_id,
    host_generation: 'original-host',
    root_turn_id: 'root',
    turn_id: 'child-turn',
  },
};
const item = (change: Partial<CurrentGuiHitlItem> = {}): CurrentGuiHitlItem => ({
  identity,
  status: 'pending',
  outcome: null,
  revision: '9007199254740993',
  gui_eligible: true,
  ...change,
});
const page = (items = [item()], change: Partial<CurrentGuiHitlPage> = {}): CurrentGuiHitlPage => ({
  ...scope,
  items,
  next_cursor: null,
  has_more: false,
  ...change,
});
const source = (change: Partial<CurrentGuiHitlSource> = {}): CurrentGuiHitlSource => ({
  ...scope,
  identity,
  revision: item().revision,
  event_id: 'original-event',
  content_hash: 'original-envelope-hash',
  payload_json: JSON.stringify({
    source: 'input_request',
    event: { identity, request_id: identity.request_id, prompt: '历史页已裁掉的原始问题🙂' },
  }),
  ...change,
});
function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((complete) => {
    resolve = complete;
  });
  return { promise, resolve };
}

beforeEach(() => {
  invoke.mockReset();
  useChatStore.getState().clearMessages();
});

describe('current GUI HITL projection', () => {
  it('restores a live child-turn request through current proof and explicit source, without history replay', async () => {
    invoke.mockImplementation(async (command) =>
      command === 'get_current_gui_hitl_requests' ? page() : source()
    );
    const controller = new CurrentGuiHitlController(scope, () => true);
    await controller.refresh();
    expect(useChatStore.getState().pendingHitlRequests).toEqual([]);
    expect(invoke).toHaveBeenCalledTimes(1);
    expect(controller.canSubmit(identity)).toBe(false);
    expect(await controller.load(identity)).toBe(true);
    expect(invoke).toHaveBeenLastCalledWith('get_current_gui_hitl_request', {
      workspaceId: 'workspace',
      workspaceGeneration: '17',
      conversationId: 'conversation',
      identity,
      expectedRevision: '9007199254740993',
    });
    expect(useChatStore.getState().pendingHitlRequests.at(0)?.prompt).toBe(
      '历史页已裁掉的原始问题🙂'
    );
    expect(controller.canSubmit(identity)).toBe(true);
  });

  it.each([
    item({ status: 'unknown' }),
    item({ gui_eligible: false }),
    item({ status: 'settled', outcome: 'answered' }),
  ])('does not load or grant a non-eligible current observation: %j', async (observation) => {
    invoke.mockResolvedValue(page([observation]));
    const controller = new CurrentGuiHitlController(scope, () => true);
    await controller.refresh();
    expect(await controller.load(identity)).toBe(false);
    expect(controller.canSubmit(identity)).toBe(false);
    expect(useChatStore.getState().pendingHitlRequests).toEqual([]);
    expect(invoke).toHaveBeenCalledTimes(1);
  });

  it('disables an already loaded reply immediately and rejects a late body after reservation cleanup', async () => {
    const body = deferred<CurrentGuiHitlSource>();
    invoke.mockImplementation(async (command) =>
      command === 'get_current_gui_hitl_requests' ? page() : body.promise
    );
    const controller = new CurrentGuiHitlController(scope, () => true);
    await controller.refresh();
    const loading = controller.load(identity);
    invoke.mockResolvedValue(page([item({ gui_eligible: false })]));
    const refresh = controller.refresh();
    expect(controller.canSubmit(identity)).toBe(false);
    await refresh;
    body.resolve(source());
    expect(await loading).toBe(false);
    expect(useChatStore.getState().pendingHitlRequests).toEqual([]);
    expect(useChatStore.getState().currentGuiHitl?.items.at(0)?.status).toBe('pending');
  });

  it('rejects a source revision or exact target mismatch without inventing an empty request', async () => {
    invoke.mockImplementation(async (command) =>
      command === 'get_current_gui_hitl_requests'
        ? page()
        : source({ revision: '9007199254740994' })
    );
    const controller = new CurrentGuiHitlController(scope, () => true);
    await controller.refresh();
    expect(await controller.load(identity)).toBe(false);
    expect(useChatStore.getState().pendingHitlRequests).toEqual([]);
    expect(useChatStore.getState().currentGuiHitl?.detailError?.message).toMatch(/资格不一致/);
    invoke.mockResolvedValue(
      source({ payload_json: source().payload_json.replace('original-target', 'replaced-target') })
    );
    expect(await controller.load(identity)).toBe(false);
    expect(useChatStore.getState().currentGuiHitl?.detailError?.message).toMatch(/身份不一致/);
  });

  it.each([
    item({ status: 'unknown', revision: 'new-observation' }),
    item({ gui_eligible: false, revision: 'new-observation' }),
  ])(
    'does not enqueue a late source after an explicit next page replaces its eligibility: %j',
    async (updated) => {
      const body = deferred<CurrentGuiHitlSource>();
      invoke.mockImplementation(async (command, args) => {
        if (command === 'get_current_gui_hitl_request') return body.promise;
        return args.afterCursor
          ? page([updated])
          : page([item()], { has_more: true, next_cursor: 'original-current-page' });
      });
      const controller = new CurrentGuiHitlController(scope, () => true);
      await controller.refresh();
      const loading = controller.load(identity);
      await controller.more();
      expect(useChatStore.getState().currentGuiHitl?.items.at(0)).toEqual(updated);
      body.resolve(source());
      expect(await loading).toBe(false);
      expect(useChatStore.getState().pendingHitlRequests).toEqual([]);
      expect(controller.canSubmit(identity)).toBe(false);
      expect(useChatStore.getState().currentGuiHitl?.loadingIdentity).toBeNull();
    }
  );

  it('retains the source error and prevents submitting an old body when current lookup fails', async () => {
    invoke.mockImplementation(async (command) =>
      command === 'get_current_gui_hitl_requests' ? page() : source()
    );
    const controller = new CurrentGuiHitlController(scope, () => true);
    await controller.refresh();
    await controller.load(identity);
    invoke.mockRejectedValue(new Error('current SQL unavailable'));
    await controller.refresh();
    expect(controller.canSubmit(identity)).toBe(false);
    expect(useChatStore.getState().pendingHitlRequests.at(0)?.prompt).toBe(
      '历史页已裁掉的原始问题🙂'
    );
    expect(useChatStore.getState().currentGuiHitl?.error).toBe('current SQL unavailable');
  });

  it('does not let a same-ID scope replacement or an old disposed controller overwrite the new view', async () => {
    const oldPage = deferred<CurrentGuiHitlPage>();
    invoke.mockReturnValueOnce(oldPage.promise);
    const old = new CurrentGuiHitlController(scope, () => true);
    const first = old.refresh();
    old.dispose();
    const replacementScope = { ...scope, workspace_generation: '18' };
    invoke.mockResolvedValueOnce({ ...page([]), ...replacementScope });
    const replacement = new CurrentGuiHitlController(replacementScope, () => true);
    await replacement.refresh();
    oldPage.resolve(page());
    await first;
    expect(useChatStore.getState().currentGuiHitl?.items).toEqual([]);
    expect(useChatStore.getState().currentGuiHitl?.binding).toContain('18');
    invoke.mockResolvedValue(page());
    await replacement.refresh();
    expect(useChatStore.getState().currentGuiHitl?.error).toMatch(/身份/);
    expect(replacement.canSubmit(identity)).toBe(false);
  });

  it('coalesces event invalidations and never applies the stale page which preceded a newer observation', async () => {
    const firstPage = deferred<CurrentGuiHitlPage>();
    invoke
      .mockReturnValueOnce(firstPage.promise)
      .mockResolvedValueOnce(page([item({ status: 'unknown' })]));
    const controller = new CurrentGuiHitlController(scope, () => true);
    const first = controller.refresh();
    const second = controller.refresh();
    firstPage.resolve(page());
    await Promise.all([first, second]);
    expect(invoke).toHaveBeenCalledTimes(2);
    expect(useChatStore.getState().currentGuiHitl?.items.at(0)?.status).toBe('unknown');
    expect(controller.canSubmit(identity)).toBe(false);
  });

  it.each([[[]], [[item()]]])(
    'follows an empty live page to the current requests: %j',
    async (items) => {
      invoke
        .mockResolvedValueOnce(page([], { has_more: true, next_cursor: 'opaque-next-phase' }))
        .mockResolvedValueOnce(page(items));
      const controller = new CurrentGuiHitlController(scope, () => true);
      await controller.refresh();
      expect(invoke).toHaveBeenCalledTimes(2);
      expect(invoke).toHaveBeenLastCalledWith(
        'get_current_gui_hitl_requests',
        expect.objectContaining({ afterCursor: 'opaque-next-phase', limit: 50 })
      );
      expect(useChatStore.getState().currentGuiHitl).toMatchObject({
        items,
        reading: false,
        hasMore: false,
      });
    }
  );

  it('reads one bounded live-first page, only continues on demand, and deduplicates the original identity', async () => {
    invoke
      .mockResolvedValueOnce(
        page([item()], { has_more: true, next_cursor: 'opaque-live-to-current' })
      )
      .mockResolvedValueOnce(
        page([
          item(),
          item({ identity: { ...identity, response_target: 'second' }, status: 'unknown' }),
        ])
      );
    const controller = new CurrentGuiHitlController(scope, () => true);
    await controller.refresh();
    expect(invoke).toHaveBeenCalledTimes(1);
    expect(useChatStore.getState().currentGuiHitl?.hasMore).toBe(true);
    await controller.more();
    expect(invoke).toHaveBeenLastCalledWith('get_current_gui_hitl_requests', {
      workspaceId: 'workspace',
      workspaceGeneration: '17',
      conversationId: 'conversation',
      afterCursor: 'opaque-live-to-current',
      limit: 50,
    });
    expect(useChatStore.getState().currentGuiHitl?.items).toHaveLength(2);
  });

  it('does not revive a request after its original submission was acknowledged during detail loading', async () => {
    const body = deferred<CurrentGuiHitlSource>();
    invoke.mockImplementation(async (command) =>
      command === 'get_current_gui_hitl_requests' ? page() : body.promise
    );
    const controller = new CurrentGuiHitlController(scope, () => true);
    await controller.refresh();
    const loading = controller.load(identity);
    useChatStore.getState().markHitlSubmitted(identity);
    body.resolve(source());
    expect(await loading).toBe(false);
    expect(controller.canSubmit(identity)).toBe(false);
    expect(useChatStore.getState().pendingHitlRequests).toEqual([]);
  });

  it('publishes one original scope receipt and stable observation identity per controller lifecycle', async () => {
    invoke.mockResolvedValue(page([]));
    const controller = new CurrentGuiHitlController(scope, () => true);
    await controller.refresh();
    const first = useChatStore.getState().currentGuiHitl;
    expect(first?.scope).toEqual(scope);
    expect(first?.observationId).toBe(controller.observationId);
    await controller.refresh();
    expect(useChatStore.getState().currentGuiHitl?.observationId).toBe(first?.observationId);
    controller.dispose();
    const replacement = new CurrentGuiHitlController(scope, () => true);
    await replacement.refresh();
    expect(replacement.observationId).not.toBe(controller.observationId);
    expect(useChatStore.getState().currentGuiHitl?.scope).toEqual(scope);
  });

  it('keeps approval arguments and selection context as exact original JSON text', () => {
    const approvalIdentity = { ...identity, kind: 'approval' as const };
    const prefix = JSON.stringify({
      source: 'approval_request',
      event: {
        identity: approvalIdentity,
        request_id: identity.request_id,
        prompt: '确认',
        tool_name: 'original_tool',
      },
    });
    const raw =
      prefix.slice(0, -2) + ',"args":{"escaped":"a\\"b","id":9007199254740993,"nested":[{},1]}}}';
    const request = currentGuiHitlRequest(
      source({ identity: approvalIdentity, payload_json: raw })
    );
    expect(request.canonicalArgsJson).toBe(
      '{"escaped":"a\\"b","id":9007199254740993,"nested":[{},1]}'
    );
    expect(request.sourcePayloadJson).toBe(raw);
    const selectionIdentity = { ...identity, kind: 'selection' as const };
    const selection = JSON.stringify({
      source: 'selection_request',
      event: {
        identity: selectionIdentity,
        request_id: identity.request_id,
        prompt: '选择',
        options: [],
        context: null,
      },
    }).replace('"context":null', '"context":{"n":9007199254740995}');
    expect(
      currentGuiHitlRequest(source({ identity: selectionIdentity, payload_json: selection }))
        .canonicalContextJson
    ).toBe('{"n":9007199254740995}');
  });
});

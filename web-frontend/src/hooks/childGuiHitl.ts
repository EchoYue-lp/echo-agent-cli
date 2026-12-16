import { createStore } from 'zustand/vanilla';
import { apiInvoke } from '../lib/tauri-bridge';
import type { SubagentRunState } from '../stores/subagentRunStore';
import { isHitlRequestIdentity, sameHitlIdentity } from '../types/api';
import type { CurrentGuiHitlScope, HitlRequestIdentity } from '../types/api';
import { CurrentGuiHitlController, type CurrentGuiHitlViewState } from './currentGuiHitl';

/** 子HITL只有本地呈现队列；不包含父聊天runStatus/Ready/投递等业务状态。 */
export function createChildGuiHitlViewStore() {
  return createStore<CurrentGuiHitlViewState>((set) => ({
    currentGuiHitl: null,
    pendingHitlRequests: [],
    submittedHitlIdentities: [],
    enqueueHitlRequest: (request) =>
      set((state) => {
        if (
          !isHitlRequestIdentity(request.identity) ||
          request.identity.request_id !== request.requestId ||
          request.identity.kind !== request.kind ||
          state.pendingHitlRequests.some((value) =>
            sameHitlIdentity(value.identity, request.identity)
          )
        )
          return state;
        return { pendingHitlRequests: [...state.pendingHitlRequests, request] };
      }),
    removeHitlRequest: (identity) =>
      set((state) => ({
        pendingHitlRequests: state.pendingHitlRequests.filter(
          (value) => !sameHitlIdentity(value.identity, identity)
        ),
      })),
    markHitlSubmitted: (identity) =>
      set((state) => {
        if (
          !isHitlRequestIdentity(identity) ||
          state.submittedHitlIdentities.some((value) => sameHitlIdentity(value, identity))
        )
          return state;
        return { submittedHitlIdentities: [...state.submittedHitlIdentities, identity] };
      }),
  }));
}

export interface ChildGuiHitlTarget {
  scope: CurrentGuiHitlScope;
  agentSessionId: string;
  executionId: string;
  turnId: string;
  messageId: string;
}

/** 只从原父receipt和已投影的Framework子身份派生，不从焦点或ID格式猜测。 */
export function childGuiHitlTarget(
  run: SubagentRunState,
  parentScope: CurrentGuiHitlScope | undefined,
  readOnlySource: boolean
): ChildGuiHitlTarget | undefined {
  if (
    readOnlySource ||
    run.childTargetConflict ||
    !parentScope ||
    run.workspaceId !== parentScope.workspace_id ||
    run.conversationId !== parentScope.conversation_id ||
    !run.agentSessionId?.trim() ||
    !run.childConversationId?.trim() ||
    !run.childTurnId?.trim() ||
    !run.childMessageId?.trim() ||
    run.childConversationId === parentScope.conversation_id
  )
    return;
  return {
    scope: { ...parentScope, conversation_id: run.childConversationId },
    agentSessionId: run.agentSessionId,
    executionId: run.subagentRunId,
    turnId: run.childTurnId,
    messageId: run.childMessageId,
  };
}

export type ChildGuiHitlReply =
  | { kind: 'approval'; approved: boolean; reason?: string; scope?: string }
  | { kind: 'input'; text: string }
  | { kind: 'selection'; selection: string; instructions?: string };

/** 使用子controller的当前SQL资格和原identity；从不调用父useTauriChat闭包。 */
export async function submitChildGuiHitlReply(
  controller: CurrentGuiHitlController,
  view: ReturnType<typeof createChildGuiHitlViewStore>,
  identity: HitlRequestIdentity,
  reply: ChildGuiHitlReply
): Promise<boolean> {
  if (reply.kind !== identity.kind || !controller.canSubmit(identity)) return false;
  const { kind, ...answer } = reply;
  const command =
    kind === 'approval'
      ? 'send_approval_response'
      : kind === 'input'
        ? 'send_input_response'
        : 'send_selection_response';
  const receipt = await apiInvoke<{ submitted: boolean; response_target: string }>(command, {
    workspaceId: identity.scope.workspace_id,
    conversationId: identity.scope.conversation_id,
    expectedRootTurnId: identity.scope.root_turn_id,
    expectedActiveTurnId: identity.scope.turn_id,
    requestId: identity.request_id,
    responseTarget: identity.response_target,
    requestScope: identity.scope,
    requestKind: identity.kind,
    ...answer,
  });
  if (receipt?.submitted !== true || receipt.response_target !== identity.response_target)
    throw new Error('子会话回复尚未取得原接纳回执');
  // 原请求确已接纳；晚回执不能更新换代/卸载后的呈现，也不宣称已经回答完成。
  if (controller.canSubmit(identity)) {
    view.getState().markHitlSubmitted(identity);
    view.getState().removeHitlRequest(identity, true);
    void controller.refresh();
  }
  return true;
}

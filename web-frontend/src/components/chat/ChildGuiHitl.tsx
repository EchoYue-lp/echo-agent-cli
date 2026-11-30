import { useEffect, useRef, useState } from 'react';
import { useStore } from 'zustand';
import { listen } from '@tauri-apps/api/event';
import { isTauri } from '../../lib/tauri-bridge';
import { useChatStore } from '../../stores/chatStore';
import type { SubagentRunState } from '../../stores/subagentRunStore';
import type { ChatEventEnvelope } from '../../types/api';
import { currentGuiHitlEventIdentity } from '../../hooks/chatEventHandler';
import { CurrentGuiHitlController, currentGuiHitlBinding } from '../../hooks/currentGuiHitl';
import {
  childGuiHitlTarget,
  createChildGuiHitlViewStore,
  submitChildGuiHitlReply,
  type ChildGuiHitlTarget,
} from '../../hooks/childGuiHitl';
import { HitlDialog } from './HitlDialog';

interface Props {
  run: SubagentRunState;
  readOnlySource: boolean;
}

/** 放在ActivityRow折叠槽之外；等待回复时仍有可见入口。 */
export function ChildGuiHitl({ run, readOnlySource }: Props) {
  const parentReceipt = useChatStore((state) => state.currentGuiHitl);
  if (!parentReceipt?.scope || !parentReceipt.observationId) return null;
  const parentScope = parentReceipt.scope;
  const target =
    parentReceipt.binding === currentGuiHitlBinding(parentScope)
      ? childGuiHitlTarget(run, parentScope, readOnlySource)
      : undefined;
  if (!target) return null;
  return (
    <BoundChildGuiHitl
      key={JSON.stringify([parentReceipt.binding, parentReceipt.observationId, target])}
      target={target}
      parentBinding={parentReceipt.binding}
      parentObservationId={parentReceipt.observationId}
      agent={run.agent}
    />
  );
}

function BoundChildGuiHitl({
  target,
  parentBinding,
  parentObservationId,
  agent,
}: {
  target: ChildGuiHitlTarget;
  parentBinding: string;
  parentObservationId: string;
  agent: string;
}) {
  const [view] = useState(createChildGuiHitlViewStore);
  const controllerRef = useRef<CurrentGuiHitlController | null>(null);
  const [notificationsUnavailable, setNotificationsUnavailable] = useState(false);
  const state = useStore(view);
  const { workspace_id, workspace_generation, conversation_id } = target.scope;
  const turnId = target.turnId;
  const rootTurnId = target.executionId;
  useEffect(() => {
    if (!isTauri()) return;
    const controller = new CurrentGuiHitlController(
      { workspace_id, workspace_generation, conversation_id },
      () => {
        const parent = useChatStore.getState().currentGuiHitl;
        return parent?.binding === parentBinding && parent.observationId === parentObservationId;
      },
      view,
      (identity) => identity.scope.turn_id === turnId && identity.scope.root_turn_id === rootTurnId
    );
    controllerRef.current = controller;
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void controller.refresh();
    void listen<ChatEventEnvelope>('chat://event', ({ payload }) => {
      if (disposed) return;
      const identity = currentGuiHitlEventIdentity(payload);
      if (
        identity?.scope.workspace_id === workspace_id &&
        identity.scope.conversation_id === conversation_id &&
        identity.scope.turn_id === turnId &&
        identity.scope.root_turn_id === rootTurnId
      )
        void controller.refresh();
    })
      .then((release) => {
        if (disposed) release();
        else {
          unlisten = release;
          // 登记listener期间可能发布过原请求；SQL再读闭合该窗口，不重放child journal。
          void controller.refresh();
        }
      })
      .catch(() => {
        // 当前SQL仍可显式读取；监听不可用不伪造回复资格。
        if (!disposed) setNotificationsUnavailable(true);
      });
    return () => {
      disposed = true;
      unlisten?.();
      controller.dispose();
      if (controllerRef.current === controller) controllerRef.current = null;
    };
  }, [
    parentBinding,
    parentObservationId,
    view,
    workspace_id,
    workspace_generation,
    conversation_id,
    turnId,
    rootTurnId,
  ]);
  if (!isTauri()) return null;
  return (
    <section aria-label={`${agent} 子会话待处理请求`} className="min-w-0 py-1 text-[12px]">
      <button
        type="button"
        onClick={() => void controllerRef.current?.refresh()}
        disabled={state.currentGuiHitl?.reading}
      >
        查看子会话待处理请求
      </button>
      {notificationsUnavailable && <p role="status">子会话通知暂不可用，可重新查看待处理请求。</p>}
      <HitlDialog
        requests={state.pendingHitlRequests}
        current={state.currentGuiHitl}
        conversationLabel={`${agent} 子会话`}
        onLoadRequest={(identity) =>
          controllerRef.current?.load(identity) ?? Promise.resolve(false)
        }
        onRefreshRequests={() => controllerRef.current?.refresh() ?? Promise.resolve()}
        onMoreRequests={() => controllerRef.current?.more() ?? Promise.resolve()}
        onApproval={(request, approved, reason, scope) =>
          controllerRef.current
            ? submitChildGuiHitlReply(controllerRef.current, view, request.identity, {
                kind: 'approval',
                approved,
                reason,
                scope,
              })
            : Promise.resolve(false)
        }
        onInput={(request, text) =>
          controllerRef.current
            ? submitChildGuiHitlReply(controllerRef.current, view, request.identity, {
                kind: 'input',
                text,
              })
            : Promise.resolve(false)
        }
        onSelection={(request, selection, instructions) =>
          controllerRef.current
            ? submitChildGuiHitlReply(controllerRef.current, view, request.identity, {
                kind: 'selection',
                selection,
                instructions,
              })
            : Promise.resolve(false)
        }
      />
    </section>
  );
}

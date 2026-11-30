import { useChatPreviewStore } from '../../stores/chatPreviewStore';
import { useWorkspaceStore } from '../../stores/workspaceStore';
import { useConversationStore } from '../../stores/conversationStore';
import { productDataScope } from '../../lib/productDataScope';

/** Temporary plaintext only. It never becomes a ChatMessage or a final-answer action target. */
export function AssistantPreview({ messageIds }: { messageIds: readonly string[] }) {
  const preview = useChatPreviewStore((state) => state);
  const workspace = useWorkspaceStore((state) => state.current);
  const workspaceLoading = useWorkspaceStore((state) => state.isLoading);
  const conversationId = useConversationStore((state) => state.activeId);
  const conversationLoading = useConversationStore((state) => state.isLoading);
  const scope = productDataScope(workspace);
  const owner = preview.owner;
  if (
    !owner ||
    workspaceLoading ||
    conversationLoading ||
    preview.closed ||
    !preview.observation ||
    !messageIds.includes(owner.message_id) ||
    owner.workspace_id !== scope.workspaceId ||
    owner.workspace_generation !== scope.workspaceGeneration ||
    owner.conversation_id !== conversationId ||
    !preview.blocks.some((block) => block.text)
  )
    return null;
  return (
    <div className="space-y-1 py-1" aria-label="正在生成的临时回复">
      <p role="status" className="text-xs text-[var(--text-tertiary)]">
        生成中 · 尚未确认
      </p>
      {preview.blocks.map((block) => (
        <div
          key={block.key}
          className="whitespace-pre-wrap break-words text-sm leading-normal text-[var(--text-assistant-msg)]"
        >
          {block.text}
        </div>
      ))}
    </div>
  );
}

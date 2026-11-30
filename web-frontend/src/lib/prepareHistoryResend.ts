import { useChatStore } from '../stores/chatStore';
import { captureConversationView, useConversationStore } from '../stores/conversationStore';
import { useWorkspaceStore } from '../stores/workspaceStore';
import type { ChatMessage } from '../types/api';
import { productDataScope, sameProductDataScope } from './productDataScope';

/** Explicit edit/regenerate reconstructs original attachments before creating a branch. */
export async function prepareHistoryResend(messageId: string): Promise<ChatMessage> {
  const original = useChatStore.getState().messages.find((message) => message.id === messageId);
  if (!original || original.role !== 'user' || original.internalAgent)
    throw new Error('原用户消息已离开当前视图');
  const ownsView = captureConversationView();
  const scope = productDataScope(useWorkspaceStore.getState().current);
  const current = () => {
    const message = useChatStore.getState().messages.find((item) => item.id === messageId);
    if (
      !ownsView() ||
      !sameProductDataScope(scope, productDataScope(useWorkspaceStore.getState().current)) ||
      !message ||
      message.isStreaming ||
      message.role !== 'user' ||
      message.internalAgent ||
      message.historyMessageId !== original.historyMessageId ||
      message.historySnapshotId !== original.historySnapshotId ||
      message.historyWorkspaceGeneration !== original.historyWorkspaceGeneration
    )
      throw new Error('历史消息或工作区来源已变化，未创建分支或重发');
    return message;
  };
  if (
    original.historyMessageId &&
    (!original.historySnapshotId ||
      original.historyWorkspaceGeneration !== scope.workspaceGeneration)
  )
    throw new Error('原历史消息缺少可核对的快照，请重新打开');
  let message = current();
  const history = message.nativeHistory;
  if (history && (history.hasMore || ['unloaded', 'loading', 'failed'].includes(history.state))) {
    if (history.state === 'loading')
      useConversationStore.getState().cancelNativeHistoryMessage(messageId);
    if (!(await useConversationStore.getState().loadNativeHistoryMessage(messageId, true)))
      throw new Error('原资源详情尚未读取完整，未创建分支或重发');
    message = current();
    if (message.nativeHistory?.hasMore || message.nativeHistory?.state === 'failed')
      throw new Error('原资源详情尚未读取完整，未创建分支或重发');
  }
  assertOriginalResourceSources(message);
  const canonicalRef = message.deferredHistoryFields?.attachments_json;
  if (canonicalRef) {
    const raw = await useConversationStore
      .getState()
      .readHistoryMetadataValue(messageId, canonicalRef);
    message = current();
    if (raw === null) throw new Error('读取原附件失败，未创建分支或重发');
    const payload: unknown = JSON.parse(raw);
    if (!payload || typeof payload !== 'object' || Array.isArray(payload))
      throw new Error('原附件载荷无效，未创建分支或重发');
    const attachments = (payload as { attachments?: unknown }).attachments;
    if (attachments !== undefined) {
      if (
        !Array.isArray(attachments) ||
        attachments.some(
          (attachment) =>
            !attachment ||
            typeof attachment !== 'object' ||
            typeof attachment.name !== 'string' ||
            typeof attachment.mime_type !== 'string' ||
            typeof attachment.url !== 'string' ||
            !Number.isSafeInteger(attachment.size) ||
            attachment.size < 0 ||
            (attachment.source != null &&
              !['upload', 'paste', 'channel', 'message'].includes(attachment.source))
        )
      )
        throw new Error('原附件字段不可完整恢复，未创建分支或重发');
      const prepared = { ...current(), attachments: attachments as ChatMessage['attachments'] };
      assertResendAttachments(prepared);
      return prepared;
    }
  }
  for (const resource of message.nativeHistory?.resources ?? []) {
    for (const attachment of resource.page.attachments) {
      for (const [name, value] of Object.entries(attachment.fields))
        if (value.state === 'deferred') {
          if (
            !(await useConversationStore.getState().loadHistoryResource(messageId, resource.key, {
              collection: 'attachments',
              position: attachment.position,
              name,
            }))
          )
            throw new Error('读取原附件字段失败，未创建分支或重发');
          current();
        }
    }
  }
  message = current();
  assertOriginalResourceSources(message);
  const originalAttachments =
    message.nativeHistory?.resources?.flatMap((resource) => resource.page.attachments) ?? [];
  if (
    originalAttachments.some((attachment) =>
      ['name', 'mime_type', 'url', 'size'].some(
        (name) => attachment.fields[name]?.state !== 'loaded'
      )
    ) ||
    (originalAttachments.length > 0 &&
      (message.attachments?.length ?? 0) < originalAttachments.length)
  )
    throw new Error('原附件字段不可完整恢复，未创建分支或重发');
  assertResendAttachments(message);
  return message;
}

function assertOriginalResourceSources(message: ChatMessage): void {
  for (const resource of message.nativeHistory?.resources ?? []) {
    for (const attachment of resource.page.attachments) {
      const source = attachment.fields.source;
      if (
        source?.state === 'loaded' &&
        source.value != null &&
        (typeof source.value !== 'string' ||
          !['upload', 'paste', 'channel', 'message'].includes(source.value))
      )
        throw new Error('原附件来源不受支持，未创建分支或重发');
    }
  }
}

function assertResendAttachments(message: ChatMessage): void {
  if ((message.attachments ?? []).some((attachment) => !attachment.url.includes(';base64,')))
    throw new Error('该历史消息的附件已转为文件引用，无法自动重建');
}

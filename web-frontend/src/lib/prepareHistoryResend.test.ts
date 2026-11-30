// @vitest-environment jsdom
import { beforeEach, expect, it, vi } from 'vitest';
vi.hoisted(() =>
  Object.defineProperty(window, 'matchMedia', {
    configurable: true,
    value: () => ({ matches: false }),
  })
);
import { useChatStore } from '../stores/chatStore';
import { useConversationStore } from '../stores/conversationStore';
import { useWorkspaceStore } from '../stores/workspaceStore';
import type { ChatMessage, NativeHistoryResourcePage } from '../types/api';
import { mergeResourceHistoryPage } from './resourceHistoryRead';
import { prepareHistoryResend } from './prepareHistoryResend';

beforeEach(() => {
  useWorkspaceStore.setState({ current: null });
  useConversationStore.setState({
    workspaceId: 'global',
    activeId: 'original',
    newConversationEpoch: 1,
  });
  useChatStore.getState().clearMessages();
});

function originalResource(source: string): ChatMessage {
  const message: ChatMessage = {
    id: 'original-user',
    role: 'user',
    content: '原问题',
    timestamp: 1,
    historyMessageId: '9',
    historySnapshotId: 'original-snapshot',
    historyWorkspaceGeneration: 'global',
    nativeHistory: {
      displayRef: 'original-display',
      cursor: null,
      state: 'pending',
      hasMore: false,
      error: null,
      pendingDetailCount: 0,
      parts: [],
      info: {
        native: false,
        canonical_ordinal: '0',
        metadata_complete: false,
        raw_blocks: null,
        approved_blocks: null,
        execution_status: { state: 'absent' },
        publication_pending: false,
        provenance_pending: true,
      },
    },
  };
  const page: NativeHistoryResourcePage = {
    history_message_id: '9',
    version_id: 'original-version',
    display_content_kind: 'absent',
    text_joiner: '',
    display_content: null,
    content_ref: null,
    parts: [],
    attachments: [
      {
        position: '0',
        original_node: {
          kind: 'object',
          path: '/attachments/0',
          position: '0',
          name: null,
          child_count: '5',
          value: null,
          reference: { view_ref: 'original-attachment' },
        },
        fields: {
          name: { state: 'loaded', value: '原图片.png' },
          mime_type: { state: 'loaded', value: 'image/png' },
          size: { state: 'loaded', value: '6' },
          url: { state: 'loaded', value: 'data:image/png;base64,5Y6f5paH' },
          source: { state: 'loaded', value: source },
        },
      },
    ],
    has_more: false,
    next_after: null,
    complete: true,
    pending_detail_count: 0,
  };
  return mergeResourceHistoryPage(message, page);
}

it('rejects an unknown original resource-only attachment source instead of coercing it to an absent/default upload source', async () => {
  const message = originalResource('sanitized-synthetic');
  expect(message.attachments?.[0]?.source).toBeUndefined();
  expect(message.nativeHistory?.resources?.[0]?.page.attachments[0]?.fields.source?.value).toBe(
    'sanitized-synthetic'
  );
  useChatStore.setState({ messages: [message] });
  await expect(prepareHistoryResend(message.id)).rejects.toThrow('来源');
});

it('keeps a supported original resource-only attachment available for resend', async () => {
  const message = originalResource('upload');
  useChatStore.setState({ messages: [message] });
  const result = await prepareHistoryResend(message.id);
  expect(result.attachments).toEqual([
    {
      name: '原图片.png',
      mime_type: 'image/png',
      size: 6,
      url: 'data:image/png;base64,5Y6f5paH',
      source: 'upload',
    },
  ]);
});

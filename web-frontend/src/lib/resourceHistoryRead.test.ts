import { expect, it } from 'vitest';
import type { ChatMessage, NativeHistoryResourcePage } from '../types/api';
import { mergeResourceHistoryPage } from './resourceHistoryRead';

const message: ChatMessage = {
  id: 'row',
  role: 'user',
  content: '',
  timestamp: 1,
  historyMessageId: '1',
  nativeHistory: {
    displayRef: 'scope',
    cursor: null,
    state: 'unloaded',
    hasMore: true,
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
function resource(position: string, text: string | null): NativeHistoryResourcePage {
  return {
    history_message_id: '1',
    version_id: 'original-version',
    display_content_kind: 'parts',
    text_joiner: '\n',
    display_content: text,
    content_ref: null,
    parts: [
      {
        position,
        kind: 'text',
        original_node: {
          kind: 'text',
          path: `/parts/${position}`,
          position,
          name: null,
          child_count: null,
          value: null,
          reference: { view_ref: `original-part-${position}` },
        },
        fields: {},
        owned_resource: false,
        complete: true,
      },
    ],
    attachments: [],
    has_more: false,
    next_after: null,
    complete: true,
    pending_detail_count: 0,
  };
}
it('preserves explicit empty contributions and uses the exact Rust separator', () => {
  const first = mergeResourceHistoryPage(message, resource('0', ''));
  const next = mergeResourceHistoryPage(first, resource('1', '原第二段'));
  expect(next.content).toBe('\n原第二段');
  expect(mergeResourceHistoryPage(next, resource('1', '原第二段')).content).toBe('\n原第二段');
});
it('keeps a deferred earlier part as an unread gap until exact original text is loaded', () => {
  const first = resource('0', null);
  first.content_ref = { ref: 'original-large-text', bytes: '6', sha256: 'original' };
  const next = mergeResourceHistoryPage(
    mergeResourceHistoryPage(message, first),
    resource('1', '后段')
  );
  expect(next.content).toBe('');
  expect(next.nativeHistory?.resources?.[0]?.state).toBe('unloaded');
  expect(mergeResourceHistoryPage(next, first, '原文').content).toBe('原文\n后段');
});
it('does not invent an attachment from a deferred URL or imprecise size', () => {
  const page = resource('0', '正文');
  const original = page.parts[0]!;
  page.attachments = [
    {
      ...original,
      fields: {
        name: { state: 'loaded', value: '原图.png' },
        mime_type: { state: 'loaded', value: 'image/png' },
        size: { state: 'loaded', value: '12' },
        url: { state: 'deferred', reference: { ref: 'original-url', bytes: '12' } },
      },
    },
  ];
  const first = mergeResourceHistoryPage(message, page);
  expect(first.attachments).toBeUndefined();
  const loaded = {
    ...page,
    attachments: page.attachments.map((item) => ({
      ...item,
      fields: {
        ...item.fields,
        url: { state: 'loaded' as const, value: 'data:image/png;base64,原值' },
      },
    })),
  };
  const next = mergeResourceHistoryPage(first, loaded);
  expect(next.attachments).toEqual([
    {
      name: '原图.png',
      mime_type: 'image/png',
      url: 'data:image/png;base64,原值',
      size: 12,
      source: undefined,
    },
  ]);
  expect(mergeResourceHistoryPage(next, loaded).attachments).toHaveLength(1);
});

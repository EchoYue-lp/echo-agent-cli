import type {
  ChatMessage,
  NativeHistoryResourcePage,
  NativeHistoryResourceItem,
} from '../types/api';

export function resourcePageKey(page: NativeHistoryResourcePage): string {
  return JSON.stringify([
    page.version_id,
    page.display_content_kind,
    page.parts.map((part) => part.position),
    page.attachments.map((attachment) => attachment.position),
  ]);
}

function loaded(item: NativeHistoryResourceItem, key: string): unknown {
  const field = item.fields[key];
  return field?.state === 'loaded' ? field.value : undefined;
}

function attachmentFromOriginalFields(
  item: NativeHistoryResourceItem
): NonNullable<ChatMessage['attachments']>[number] | null {
  const name = loaded(item, 'name'),
    mimeType = loaded(item, 'mime_type'),
    url = loaded(item, 'url'),
    size = loaded(item, 'size');
  const decimal =
    typeof size === 'string' && /^(0|[1-9]\d*)$/.test(size)
      ? BigInt(size)
      : typeof size === 'number' && Number.isSafeInteger(size) && size >= 0
        ? BigInt(size)
        : undefined;
  if (
    typeof name !== 'string' ||
    typeof mimeType !== 'string' ||
    typeof url !== 'string' ||
    decimal === undefined ||
    decimal > BigInt(Number.MAX_SAFE_INTEGER)
  )
    return null;
  const source = loaded(item, 'source');
  return {
    name,
    mime_type: mimeType,
    url,
    size: Number(decimal),
    source:
      source === 'upload' || source === 'paste' || source === 'channel' || source === 'message'
        ? source
        : undefined,
  };
}

/** Rust owns visibility and separators. An unread original field is never an empty contribution. */
export function mergeResourceHistoryPage(
  message: ChatMessage,
  page: NativeHistoryResourcePage,
  body?: string
): ChatMessage {
  if (!message.nativeHistory || page.history_message_id !== message.historyMessageId)
    throw new Error('资源页不属于原历史消息');
  const key = resourcePageKey(page);
  const resources = [...(message.nativeHistory.resources ?? [])];
  const previous = resources.findIndex((item) => item.key === key);
  const existing = previous < 0 ? undefined : resources[previous];
  const receivedBody = body ?? existing?.body;
  const entry = {
    key,
    page,
    body: receivedBody,
    state:
      page.content_ref && receivedBody === undefined ? ('unloaded' as const) : ('loaded' as const),
    error: null,
  };
  if (previous < 0) resources.push(entry);
  else resources[previous] = entry;
  const authority = resources.find((item) => item.page.display_content_kind === 'authoritative');
  const next: ChatMessage = { ...message, nativeHistory: { ...message.nativeHistory, resources } };
  if (authority) {
    const content =
      authority.page.content_ref && authority.body === undefined
        ? null
        : (authority.body ?? authority.page.display_content);
    if (typeof content === 'string') next.content = content;
    if (authority.page.content_ref) {
      next.contentRef = authority.page.content_ref;
      next.contentLoadState = authority.body === undefined ? 'unloaded' : 'loaded';
    }
  } else {
    const contributions = resources.filter((item) => item.page.display_content_kind === 'parts');
    const joiner = contributions[0]?.page.text_joiner;
    if (contributions.some((item) => item.page.text_joiner !== joiner))
      throw new Error('原资源文本分隔策略发生变化');
    // A deferred earlier contribution must stay a gap until read; later parts
    // remain available in their original resource details instead of reordering.
    const values: string[] = [];
    for (const contribution of contributions) {
      if (contribution.page.content_ref && contribution.body === undefined) break;
      const text = contribution.body ?? contribution.page.display_content;
      if (typeof text === 'string') values.push(text);
    }
    if (contributions.length) next.content = values.join(joiner ?? '');
  }
  {
    const seen = new Set<string>();
    const attachments = resources.flatMap((resource) =>
      resource.page.attachments.flatMap((item) => {
        if (seen.has(item.position)) return [];
        seen.add(item.position);
        const original = attachmentFromOriginalFields(item);
        return original ? [original] : [];
      })
    );
    const previousAttachments = message.nativeHistory.resourceAttachments ?? [];
    if (attachments.length || previousAttachments.length)
      next.attachments = [
        ...(message.attachments ?? []).filter((item) => !previousAttachments.includes(item)),
        ...attachments,
      ];
    next.nativeHistory!.resourceAttachments = attachments;
  }
  return next;
}

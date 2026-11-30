/**
 * 历史向前分页的滚动锚点。
 *
 * 向前插入旧页会让所有已显示内容整体下移。这里不接管滚动容器的布局，
 * 只记住上一次渲染的首条消息在视口里的位置，插入后用同一元素的位移
 * 反向补偿 scrollTop，因此用户视线停在原消息上，而不是被推走。
 *
 * 依赖约束：只读 DOM 几何，不修改消息、顺序或 store；找不到可滚动祖先
 * 或原锚点元素已被替换时不做任何滚动（让它保持普通文档流行为）。
 */

export interface HistoryScrollAnchor {
  messageId: string;
  /** 捕获时该消息相对视口顶部的距离。 */
  top: number;
}

const SCROLLABLE_OVERFLOW = new Set(['auto', 'scroll', 'overlay']);

/** 从给定元素向上寻找真实滚动容器；`overflow: hidden` 不算。 */
export function findScrollableAncestor(element: Element | null): HTMLElement | null {
  let node = element?.parentElement ?? null;
  while (node) {
    const { overflowY } = window.getComputedStyle(node);
    if (SCROLLABLE_OVERFLOW.has(overflowY)) return node;
    node = node.parentElement;
  }
  return null;
}

/** 按后端消息身份定位该消息在本次渲染中的行容器。 */
export function historyMessageElement(
  root: HTMLElement | null,
  messageId: string
): HTMLElement | null {
  if (!root) return null;
  const items = root.querySelectorAll<HTMLElement>('[data-history-message-id]');
  for (const item of items) {
    if (item.dataset.historyMessageId === messageId) return item;
  }
  return null;
}

export function captureHistoryAnchor(
  root: HTMLElement | null,
  messageId: string
): HistoryScrollAnchor | null {
  const element = historyMessageElement(root, messageId);
  if (!element) return null;
  return { messageId, top: element.getBoundingClientRect().top };
}

/**
 * 恢复锚点并返回实际应用的滚动增量（像素）。
 * 增量为 0 表示无需补偿（没有插入内容或元素已不在）。
 */
export function restoreHistoryAnchor(
  root: HTMLElement | null,
  anchor: HistoryScrollAnchor
): number {
  const element = historyMessageElement(root, anchor.messageId);
  if (!element) return 0;
  const container = findScrollableAncestor(root);
  if (!container) return 0;
  const delta = element.getBoundingClientRect().top - anchor.top;
  if (!Number.isFinite(delta) || delta === 0) return 0;
  container.scrollTop += delta;
  return delta;
}

/** 是否已接近滚动容器顶部；用于触发向前读取而无需用户点按钮。 */
export function isNearScrollTop(container: HTMLElement | null, threshold = 120): boolean {
  return Boolean(container && container.scrollTop <= threshold);
}

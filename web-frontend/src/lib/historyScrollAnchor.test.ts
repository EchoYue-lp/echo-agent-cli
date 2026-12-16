// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  captureHistoryAnchor,
  findScrollableAncestor,
  historyMessageElement,
  isNearScrollTop,
  restoreHistoryAnchor,
} from './historyScrollAnchor';

function row(id: string): HTMLElement {
  const element = document.createElement('div');
  element.dataset.historyMessageId = id;
  return element;
}

afterEach(() => {
  document.body.innerHTML = '';
  vi.restoreAllMocks();
});

describe('历史分页滚动锚点', () => {
  it('向上寻找真实滚动容器并跳过不可滚动祖先', () => {
    const outer = document.createElement('div');
    outer.style.overflowY = 'auto';
    const hidden = document.createElement('div');
    hidden.style.overflowY = 'hidden';
    const root = document.createElement('div');
    outer.append(hidden);
    hidden.append(root);
    document.body.append(outer);

    expect(findScrollableAncestor(root)).toBe(outer);
    expect(findScrollableAncestor(document.body)).toBeNull();
  });

  it('按后端消息身份定位行，不依赖位置索引', () => {
    const root = document.createElement('div');
    root.append(row('newest'), row('older'));
    document.body.append(root);

    expect(historyMessageElement(root, 'older')).toBe(root.children[1]);
    expect(historyMessageElement(root, 'missing')).toBeNull();
  });

  it('插入更早内容后按原元素位移补偿 scrollTop', () => {
    const container = document.createElement('div');
    container.style.overflowY = 'auto';
    const root = document.createElement('div');
    const anchorRow = row('anchor');
    root.append(anchorRow);
    container.append(root);
    document.body.append(container);

    vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockImplementation(function (
      this: HTMLElement
    ) {
      const top =
        this.dataset.historyMessageId === 'anchor'
          ? root.querySelector('[data-history-message-id="older"]')
            ? 240
            : 40
          : 0;
      return { top, bottom: top, left: 0, right: 0, width: 0, height: 0, x: 0, y: top } as DOMRect;
    });
    container.scrollTop = 0;
    const anchor = captureHistoryAnchor(root, 'anchor');
    expect(anchor).toEqual({ messageId: 'anchor', top: 40 });

    // 旧页插入到锚点之前：锚点元素下移 200px。
    root.prepend(row('older'));
    expect(restoreHistoryAnchor(root, anchor!)).toBe(200);
    expect(container.scrollTop).toBe(200);

    // 重复调用不重复补偿（锚点已重算）。
    expect(restoreHistoryAnchor(root, { messageId: 'anchor', top: 240 })).toBe(0);
  });

  it('锚点或滚动容器缺失时不做任何滚动', () => {
    const root = document.createElement('div');
    document.body.append(root);
    expect(restoreHistoryAnchor(root, { messageId: 'gone', top: 10 })).toBe(0);

    const rowElement = row('anchor');
    root.append(rowElement);
    expect(restoreHistoryAnchor(root, { messageId: 'anchor', top: 10 })).toBe(0);
  });

  it('接近顶部才触发向前读取', () => {
    const container = document.createElement('div');
    container.scrollTop = 30;
    expect(isNearScrollTop(container)).toBe(true);
    container.scrollTop = 400;
    expect(isNearScrollTop(container)).toBe(false);
    expect(isNearScrollTop(null)).toBe(false);
  });
});

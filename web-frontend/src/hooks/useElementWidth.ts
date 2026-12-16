import { useEffect, useState, type RefObject } from 'react';

/**
 * 观察元素自身宽度，而不是整个窗口。
 *
 * 右栏展开会压缩主栏，只用 `window.innerWidth` 判断会漏掉"主栏已经变窄"的情况。
 * 元素还没有布局（首帧、测试环境）时返回 0，调用方据此保持完整标签。
 */
export function useElementWidth(ref: RefObject<HTMLElement | null>): number {
  const [width, setWidth] = useState(0);

  useEffect(() => {
    const element = ref.current;
    if (!element) return;
    const measure = () => setWidth(Math.round(element.getBoundingClientRect().width));
    measure();
    if (typeof ResizeObserver === 'undefined') {
      window.addEventListener('resize', measure);
      return () => window.removeEventListener('resize', measure);
    }
    const observer = new ResizeObserver(measure);
    observer.observe(element);
    return () => observer.disconnect();
  }, [ref]);

  return width;
}

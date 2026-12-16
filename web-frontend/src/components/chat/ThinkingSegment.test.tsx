import { renderToStaticMarkup } from 'react-dom/server';
import { describe, expect, it } from 'vitest';
import { ThinkingSegment } from './ThinkingSegment';

describe('ThinkingSegment', () => {
  it('starts collapsed and shows only the preview, not the rendered markdown', () => {
    const markup = renderToStaticMarkup(
      <ThinkingSegment
        index={1}
        total={1}
        content={'**内部思考详情**\n\n第二段正文'}
        isStreaming={false}
      />
    );

    expect(markup).toContain('aria-expanded="false"');
    expect(markup).toContain('内部思考详情');
    // 预览去掉了 Markdown 标记，完整正文的渲染结果只在展开后出现。
    expect(markup).not.toContain('<strong>');
    expect(markup).not.toContain('第二段正文');
    expect(markup).toContain('data-activity-kind="reasoning"');
  });

  it('stays collapsed while streaming but keeps the live preview and status', () => {
    const markup = renderToStaticMarkup(
      <ThinkingSegment index={1} total={1} content="正在分析当前配置" isStreaming />
    );

    expect(markup).toContain('aria-expanded="false"');
    expect(markup).toContain('正在分析当前配置');
    expect(markup).toContain('进行中');
  });

  it('never claims public text when the block has none', () => {
    const markup = renderToStaticMarkup(
      <ThinkingSegment index={1} total={1} content="   " isStreaming={false} />
    );
    expect(markup).toContain('内容未公开');
  });

  it('labels historical execution records without calling them model thinking', () => {
    const markup = renderToStaticMarkup(
      <ThinkingSegment
        index={2}
        total={3}
        content="历史执行说明"
        kind="historical_execution"
        isStreaming={false}
      />
    );
    expect(markup).toContain('历史执行');
    expect(markup).toContain('2/3');
  });
});

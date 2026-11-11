import { renderToStaticMarkup } from 'react-dom/server';
import { describe, expect, it } from 'vitest';
import MarkdownContent from './MarkdownContent';

describe('MarkdownContent', () => {
  it('renders user JSON and Result examples without internal filtering', () => {
    const content =
      '```json\n{"contract_version":1,"status":"completed","summary":"user example"}\n```\n\n## Result\n\nThis is the user-facing measured result.';
    const html = renderToStaticMarkup(<MarkdownContent content={content} />);

    expect(html).toContain('contract_version');
    expect(html).toContain('user example');
    expect(html).toContain('user-facing measured result');
  });
});

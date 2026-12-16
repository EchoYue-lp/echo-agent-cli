import { memo, useId, useState } from 'react';
import { reasoningPreview } from '../../lib/activityPresentation';
import MarkdownContent from '../common/MarkdownContent';
import { ActivityRow } from './ActivityRow';

interface ThinkingSegmentProps {
  /** 1-based index among thinking segments in this message */
  index: number;
  /** Total thinking segments in this message (shown as 1/3 when > 1) */
  total: number;
  content: string;
  kind?: 'reasoning' | 'historical_execution';
  /** True while the parent message is still streaming */
  isStreaming?: boolean;
}

/**
 * One "thinking" activity row.
 *
 * 行内只显示公开原文的首个文本片段（96 字符以内），完整 Markdown 默认收起。
 * 运行中同样收起，但预览随同一块流式更新，不会为每个 token 新建一行。
 */
export const ThinkingSegment = memo(function ThinkingSegment({
  index,
  total,
  content,
  kind,
  isStreaming,
}: ThinkingSegmentProps) {
  const [expanded, setExpanded] = useState(false);
  const detailId = useId();
  const preview = reasoningPreview(content);
  const label = kind === 'historical_execution' ? '历史执行' : '思考';
  const summary = preview || (isStreaming ? '思考中' : '内容未公开');

  return (
    <ActivityRow
      kind="reasoning"
      label={label}
      summary={summary}
      status={isStreaming ? { text: '进行中', tone: 'running' } : undefined}
      trailing={
        total > 1 ? (
          <span className="shrink-0 tabular-nums text-[11px] text-[var(--text-tertiary)]">
            {index}/{total}
          </span>
        ) : null
      }
      expanded={expanded}
      onToggle={() => setExpanded((value) => !value)}
      detailId={detailId}
      toggleLabel={`${expanded ? '折叠' : '展开'}${label}${total > 1 ? ` ${index}/${total}` : ''}`}
    >
      <div className="min-w-0 leading-relaxed text-[var(--text-secondary)]">
        <MarkdownContent content={content} className="text-sm" />
      </div>
    </ActivityRow>
  );
});

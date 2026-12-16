import { memo, useId, useState } from 'react';
import { ChevronDown, ChevronRight, Loader2 } from 'lucide-react';
import type { SubagentRunState, SubagentStatus } from '../../stores/subagentRunStore';
import {
  toolExecutionIdsForOwner,
  toolExecutionOwnerKey,
  useToolExecutionStore,
} from '../../stores/toolExecutionStore';
import { useContextPaneStore } from '../../stores/contextPaneStore';
import { SubagentOutcomeView } from '../subagent/SubagentOutcomeView';
import { statusLabel } from '../../utils/subagentProgress';
import { subagentOutcomePresentation } from '../../utils/subagentOutcome';
import { previewText, type ActivityStatusTone } from '../../lib/activityPresentation';
import { ActivityRow } from './ActivityRow';
import { ChildGuiHitl } from './ChildGuiHitl';

const SUBAGENT_STATUS_TONES: Record<SubagentStatus, ActivityStatusTone> = {
  accepted: 'neutral',
  paused: 'warning',
  unknown: 'warning',
  interrupted: 'warning',
  rejected: 'error',
  running: 'running',
  completed: 'success',
  failed: 'error',
  cancelled: 'neutral',
  timed_out: 'error',
};

interface SubagentStreamBlockProps {
  run: SubagentRunState;
  taskTitle?: string;
  /** 继承来源只读呈现，不把源run当作目标会话的操作owner。 */
  readOnlySource?: boolean;
}

/**
 * One-line subagent row in the main chat stream (Claude Code Task-tool shape).
 *
 * The row itself is a status line; clicking it opens the full timeline —
 * task prompt + tool calls + result, rendered with the same components as the
 * main agent — in the right workspace panel. The chevron only toggles an
 * inline result peek, so the chat stream stays a flat timeline.
 */
export const SubagentStreamBlock = memo(function SubagentStreamBlock({
  run,
  taskTitle,
  readOnlySource = false,
}: SubagentStreamBlockProps) {
  const [expanded, setExpanded] = useState(false);
  const detailId = useId();
  const ownerKey = toolExecutionOwnerKey(
    {
      kind: 'subagent',
      subagent_run_id: run.subagentRunId,
    },
    run.runId
  );
  const toolIds = useToolExecutionStore((state) =>
    toolExecutionIdsForOwner(state.idsByOwner, ownerKey)
  );
  const toolSummary = toolIds.length > 0 ? `${toolIds.length} 工具` : '';
  const presentation = subagentOutcomePresentation(run);
  // 任务标题优先取原派发标题；没有时用实际 agent 身份，不根据输出内容起名。
  const rowTitle = previewText(taskTitle ?? run.task ?? '', 96);

  const openDetail = () => {
    useContextPaneStore.getState().openSubagent(run.runId, run.subagentRunId);
  };

  return (
    <>
      <ActivityRow
        kind="subagent"
        summary={rowTitle ? `${rowTitle} · ${run.agent}` : run.agent}
        status={{ text: statusLabel(run.status), tone: SUBAGENT_STATUS_TONES[run.status] }}
        title={
          readOnlySource ? '查看来源结果摘要；完整日志请打开来源会话' : '在右侧边栏查看完整执行过程'
        }
        trailing={
          <span className="inline-flex shrink-0 items-center gap-1.5 text-[10px] text-[var(--text-tertiary)]">
            {toolSummary && <span>{toolSummary}</span>}
          </span>
        }
        expanded={expanded}
        detailId={detailId}
        leading={
          <button
            type="button"
            onClick={() => setExpanded((value) => !value)}
            className="text-[var(--text-tertiary)]"
            aria-label={expanded ? '折叠结果摘要' : '展开结果摘要'}
          >
            {expanded ? <ChevronDown size={10} /> : <ChevronRight size={10} />}
          </button>
        }
        onActivate={readOnlySource ? () => setExpanded((value) => !value) : openDetail}
      >
        <div className="min-w-0">
          {run.outcome || presentation.text ? (
            <SubagentOutcomeView
              outcome={run.outcome}
              content={presentation.text}
              envelope={presentation.envelope}
              unrecognizedEnvelope={presentation.unrecognizedEnvelope}
              maxHeight={200}
            />
          ) : (
            <div className="flex items-center gap-1.5 py-0.5 text-[11px] text-[var(--text-tertiary)]">
              {run.status === 'running' && <Loader2 size={11} className="animate-spin" />}
              {run.status === 'running' ? '正在执行，点击标题行查看实时过程' : '暂无结果'}
            </div>
          )}
        </div>
      </ActivityRow>
      <ChildGuiHitl run={run} readOnlySource={readOnlySource} />
    </>
  );
});

import { type ComponentProps, useEffect, useId, useRef, useState } from 'react';
import type { Workspace } from '../../api/endpoints';
import { professionalModeFor, type ProfessionalModePresentation } from '../../lib/workspaceKinds';
import type {
  SubagentRuntimeRecord,
  SubagentScopeSummary,
} from '../../lib/conversationRuntimePresentation';
import { SubagentStatusPopover } from './SubagentStatusPopover';

/**
 * 主会话顶部：标题 + 专业模式 + 子智能体摘要 + 既有操作。
 *
 * 模式文案来自当前工作区配置（`workspaceStore.current.kind`），不读右栏正在查看
 * 的历史 run。切换未完成时只显示"正在切换"，避免短暂显示上一个工作区的专业模式。
 * 点击模式只展开简短说明：标签表示配置来源，不代表相关 Skill 已经安装或执行成功。
 */

/** 工作区 kind 是带标签的联合值；历史数据里也可能是裸字符串。 */
function workspaceKindValue(workspace: Workspace | null): string | null {
  if (!workspace) return 'general';
  const kind = workspace.kind as unknown;
  if (typeof kind === 'string') return kind;
  if (kind && typeof kind === 'object' && typeof (kind as { type?: unknown }).type === 'string')
    return (kind as { type: string }).type;
  return null;
}

function modeIcon(presentation: ProfessionalModePresentation) {
  const Icon = presentation.meta.icon;
  return <Icon size={13} style={{ color: presentation.meta.color }} aria-hidden="true" />;
}

function ProfessionalModeChip({
  workspace,
  switching,
}: {
  workspace: Workspace | null;
  switching: boolean;
}) {
  const [open, setOpen] = useState(false);
  const rootRef = useRef<HTMLDivElement | null>(null);
  const triggerRef = useRef<HTMLButtonElement | null>(null);
  const panelId = useId();
  const presentation = switching ? null : professionalModeFor(workspaceKindValue(workspace));

  useEffect(() => {
    if (!open) return;
    const onPointerDown = (event: MouseEvent) => {
      if (rootRef.current && !rootRef.current.contains(event.target as Node)) setOpen(false);
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== 'Escape') return;
      setOpen(false);
      triggerRef.current?.focus();
    };
    document.addEventListener('mousedown', onPointerDown);
    document.addEventListener('keydown', onKeyDown);
    return () => {
      document.removeEventListener('mousedown', onPointerDown);
      document.removeEventListener('keydown', onKeyDown);
    };
  }, [open]);

  if (!switching && !presentation) return null;

  const label = switching ? '正在切换' : (presentation?.label ?? '模式待识别');
  return (
    <div ref={rootRef} className="relative shrink-0">
      <button
        ref={triggerRef}
        type="button"
        aria-expanded={open}
        aria-controls={open ? panelId : undefined}
        onClick={() => setOpen((value) => !value)}
        disabled={switching}
        title={label}
        className="flex h-7 items-center gap-1 rounded-md border border-[var(--border-secondary)] px-1.5 text-[11px] text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] focus-visible:ring-1 focus-visible:ring-[var(--accent)] focus-visible:outline-none disabled:opacity-60"
      >
        {presentation ? (
          modeIcon(presentation)
        ) : (
          <span
            className="h-2 w-2 animate-pulse rounded-full bg-[var(--accent)]"
            aria-hidden="true"
          />
        )}
        <span className="truncate @max-[620px]:hidden">{label}</span>
      </button>
      {open && presentation && (
        <div
          id={panelId}
          role="dialog"
          aria-label="专业模式说明"
          className="absolute left-0 top-full z-40 mt-1 w-[260px] rounded-lg border border-[var(--border-primary)] bg-[var(--bg-primary)] p-2 shadow-lg"
        >
          <p className="text-[12px] font-medium text-[var(--text-primary)]">{presentation.label}</p>
          <p className="mt-1 text-[11px] leading-4 text-[var(--text-secondary)]">
            {presentation.known
              ? presentation.meta.desc
              : '当前工作区类型无法识别为已知专业模式，请检查工作区配置。'}
          </p>
          <p className="mt-1 text-[10px] leading-4 text-[var(--text-tertiary)]">
            模式只表示当前工作区的专业配置；相关 Skill
            是否已安装、启用或执行成功需在各技能页面确认。
          </p>
        </div>
      )}
    </div>
  );
}

export function ConversationRuntimeHeader({
  workspace,
  switching = false,
  summary,
  runs,
  onOpenSubagent,
  history,
}: {
  workspace: Workspace | null;
  switching?: boolean;
  summary: SubagentScopeSummary;
  runs: readonly SubagentRuntimeRecord[];
  onOpenSubagent: (runId: string, subagentRunId: string) => void;
  history?: ComponentProps<typeof SubagentStatusPopover>['history'];
}) {
  return (
    <div className="flex min-w-0 shrink items-center gap-1">
      <ProfessionalModeChip workspace={workspace} switching={switching} />
      <SubagentStatusPopover
        summary={summary}
        runs={runs}
        onOpenSubagent={onOpenSubagent}
        history={history}
      />
    </div>
  );
}

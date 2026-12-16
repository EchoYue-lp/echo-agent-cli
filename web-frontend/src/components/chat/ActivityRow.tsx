import { memo, type ReactNode } from 'react';
import {
  AlertTriangle,
  Brain,
  Bot,
  Check,
  ChevronDown,
  ChevronRight,
  CircleStop,
  Clock3,
  ListChecks,
  LoaderCircle,
  MessageCircle,
  MessageCircleQuestion,
  Target,
  Wrench,
  FilePenLine,
  FileText,
  Search,
  X,
} from 'lucide-react';
import {
  ACTIVITY_KIND_LABELS,
  type ActivityKind,
  type ActivityStatusTone,
  type ActivityStatusView,
} from '../../lib/activityPresentation';

const KIND_ICONS: Record<ActivityKind, typeof Brain> = {
  reasoning: Brain,
  tool: Wrench,
  task: ListChecks,
  goal: Target,
  subagent: Bot,
  question: MessageCircleQuestion,
  edit: FilePenLine,
  read: FileText,
  search: Search,
  wait: Clock3,
  message: MessageCircle,
};

const STATUS_COLORS: Record<ActivityStatusTone, string> = {
  running: 'text-[var(--accent)]',
  success: 'text-[var(--color-success)]',
  error: 'text-[var(--color-error)]',
  warning: 'text-[var(--color-warning)]',
  neutral: 'text-[var(--text-tertiary)]',
};

function StatusIcon({ tone }: { tone: ActivityStatusTone }) {
  const className = `shrink-0 ${STATUS_COLORS[tone]}`;
  if (tone === 'running') return <LoaderCircle size={11} className={`${className} animate-spin`} />;
  if (tone === 'success') return <Check size={11} className={className} />;
  if (tone === 'error') return <X size={11} className={className} />;
  if (tone === 'warning') return <AlertTriangle size={11} className={className} />;
  return <CircleStop size={11} className={className} />;
}

export interface ActivityRowProps {
  kind: ActivityKind;
  /** 已格式化的事实摘要（固定词汇 + 原文字段），不是模型生成的总结。 */
  summary: string;
  /** 真实状态；缺省表示该活动没有独立状态可展示。 */
  status?: ActivityStatusView;
  /** 覆盖默认短标签，例如历史记录需要更精确的说明。 */
  label?: string;
  title?: string;
  /** 右侧附加信息，例如耗时、序号或尝试次数；不参与摘要截断。 */
  trailing?: ReactNode;
  expanded?: boolean;
  onToggle?: () => void;
  /** 整行点击执行的动作（例如打开右侧详情）；与 onToggle 二选一。 */
  onActivate?: () => void;
  /** 展开槽位里的独立操作（例如子智能体的结果预览按钮）。 */
  leading?: ReactNode;
  detailId?: string;
  toggleLabel?: string;
  children?: ReactNode;
}

/**
 * 一条平铺活动行。
 *
 * 图标、短标签和摘要共用同一左边界；展开只产生一次统一的内容偏移，
 * 不随嵌套层数继续右移。窄栏允许摘要换行，但标签、状态和展开入口保持可达。
 */
export const ActivityRow = memo(function ActivityRow({
  kind,
  summary,
  status,
  label,
  title,
  trailing,
  expanded = false,
  onToggle,
  onActivate,
  leading,
  detailId,
  toggleLabel,
  children,
}: ActivityRowProps) {
  const Icon = KIND_ICONS[kind];
  const labelText = label ?? ACTIVITY_KIND_LABELS[kind];
  const chevron = onToggle ? (
    expanded ? (
      <ChevronDown size={12} className="text-[var(--text-tertiary)]" />
    ) : (
      <ChevronRight size={12} className="text-[var(--text-tertiary)]" />
    )
  ) : null;
  const content = (
    <>
      <Icon size={12} className="shrink-0 text-[var(--text-tertiary)]" aria-hidden="true" />
      <span className="w-14 shrink-0 text-[12px] leading-5 text-[var(--text-tertiary)]">
        {labelText}
      </span>
      <span className="min-w-0 flex-1 break-words text-[13px] leading-5 text-[var(--text-primary)] sm:truncate">
        {summary}
      </span>
      {status && (
        <span
          className={`inline-flex shrink-0 items-center gap-1 text-[12px] ${STATUS_COLORS[status.tone]}`}
        >
          <StatusIcon tone={status.tone} />
          {status.text}
        </span>
      )}
      {trailing}
    </>
  );

  let body: ReactNode;
  if (onToggle) {
    body = (
      <button
        type="button"
        onClick={onToggle}
        className="flex min-h-6 w-full min-w-0 items-center gap-1.5 py-0.5 text-left"
        aria-expanded={expanded}
        aria-controls={expanded ? detailId : undefined}
        aria-label={toggleLabel}
        title={title ?? summary}
      >
        <span className="flex w-3 shrink-0 justify-center">{leading ?? chevron}</span>
        {content}
      </button>
    );
  } else if (onActivate) {
    body = (
      <div className="flex min-h-6 w-full min-w-0 items-center gap-1.5 py-0.5">
        <span className="flex w-3 shrink-0 justify-center">{leading}</span>
        <button
          type="button"
          onClick={onActivate}
          className="flex min-w-0 flex-1 items-center gap-1.5 text-left"
          title={title ?? summary}
        >
          {content}
        </button>
      </div>
    );
  } else {
    body = (
      <div
        className="flex min-h-6 w-full min-w-0 items-center gap-1.5 py-0.5 text-left"
        title={title ?? summary}
      >
        <span className="w-3 shrink-0" />
        {content}
      </div>
    );
  }

  return (
    <div className="min-w-0" data-activity-kind={kind}>
      {body}
      {expanded && children ? (
        <div id={detailId} className="mt-1 min-w-0 pl-6 sm:pl-[5.75rem]">
          {children}
        </div>
      ) : null}
    </div>
  );
});

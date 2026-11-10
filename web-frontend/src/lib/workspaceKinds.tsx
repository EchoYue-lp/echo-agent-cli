import {
  Code,
  BarChart3,
  GraduationCap,
  HeartPulse,
  MoreHorizontal,
  type LucideIcon,
} from 'lucide-react';

/**
 * Workspace kind → visual identity (icon + color + label).
 *
 * Single source of truth shared by LeftSidebar and NewTaskDialog. Previously
 * each file hand-rolled its own map with slightly different coverage
 * (LeftSidebar had 4 kinds, NewTaskDialog had 5) and duplicated the same
 * hex colors. Colors here are semantic kind identifiers (not theme chrome),
 * so they stay as literal hex rather than CSS tokens — a "code" workspace is
 * always indigo regardless of light/dark.
 */
export interface WorkspaceKindMeta {
  value: string;
  label: string;
  icon: LucideIcon;
  desc: string;
  color: string;
}

export const WORKSPACE_KINDS: WorkspaceKindMeta[] = [
  {
    value: 'code',
    label: '代码项目',
    icon: Code,
    desc: '注入代码项目行为；已启用 git-workflow 时自动激活',
    color: '#6366f1',
  },
  {
    value: 'data_analysis',
    label: '数据分析',
    icon: BarChart3,
    desc: '已启用时自动激活 data-wrangling、statistical-analysis、data-visualization',
    color: '#f59e0b',
  },
  {
    value: 'research',
    label: '学术研究',
    icon: GraduationCap,
    desc: '已启用时自动激活 paper-search、paper-reader',
    color: '#10b981',
  },
  {
    value: 'medical',
    label: '医学研究',
    icon: HeartPulse,
    desc: '已启用时自动激活 evidence-medicine、paper-search、paper-reader',
    color: '#ef4444',
  },
  {
    value: 'general',
    label: '其他',
    icon: MoreHorizontal,
    desc: '不自动激活特定技能，所有工具可用',
    color: '#6b7280',
  },
];

const KIND_MAP: Record<string, WorkspaceKindMeta> = Object.fromEntries(
  WORKSPACE_KINDS.map((k) => [k.value, k])
);

const DEFAULT_KIND = KIND_MAP['general'];

/** Resolve a kind string (from backend) to its visual meta, falling back to general. */
export function getWorkspaceKind(kind: string): WorkspaceKindMeta {
  const normalized = kind === 'data' ? 'data_analysis' : kind;
  return KIND_MAP[normalized] ?? DEFAULT_KIND;
}

/**
 * 会话顶部"专业模式"文案。
 *
 * 与工作区名称分开：侧栏说的是用户建的"代码项目"，顶部说的是当前运行的专业
 * 配置。未知 kind 不静默落回标准模式，否则用户会以为专业配置生效了。
 */
const PROFESSIONAL_MODE_LABEL: Record<string, string> = {
  general: '标准模式',
  code: '代码模式',
  data_analysis: '数据分析模式',
  research: '学术研究模式',
  medical: '医学研究模式',
};

export interface ProfessionalModePresentation {
  /** 展示文案：已知类型用确认名称，未知类型给出明确提示。 */
  label: string;
  /** 未知类型时沿用通用图标，但不冒用标准模式的语义。 */
  meta: WorkspaceKindMeta;
  known: boolean;
}

export function professionalModeFor(
  kind: string | null | undefined
): ProfessionalModePresentation | null {
  if (!kind) return null;
  const normalized = kind === 'data' ? 'data_analysis' : kind;
  const label = PROFESSIONAL_MODE_LABEL[normalized];
  const meta = KIND_MAP[normalized];
  if (!label || !meta) return { label: '模式待识别', meta: DEFAULT_KIND, known: false };
  return { label, meta, known: true };
}

import {
  Code,
  BarChart3,
  GraduationCap,
  HeartPulse,
  MoreHorizontal,
  type LucideIcon,
} from 'lucide-react';
import type { BuiltinTaskMode } from '../generated/BuiltinTaskMode';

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

// 模式名称需要与运行时的 BuiltinTaskMode 对应，工作空间名称与图标沿用原配置。
const profiles = {
  general: { label: '标准模式', description: '通用问答、写作和日常任务' },
  code: { label: '代码模式', description: '阅读代码、实现功能并验证改动' },
  data_analysis: { label: '数据分析模式', description: '核对数据口径、分析指标并验证结果' },
  research: { label: '学术研究模式', description: '检索文献、比较研究并核实引用' },
  medical: { label: '医学研究模式', description: '梳理临床证据、适用范围和局限' },
} satisfies Record<BuiltinTaskMode, { label: string; description: string }>;

export const BUILTIN_MODES = (Object.keys(profiles) as BuiltinTaskMode[]).map((builtin) => ({
  builtin,
  ...profiles[builtin],
  meta: getWorkspaceKind(builtin),
}));

import { lazy, Suspense, useEffect, useRef, useState } from 'react';
import type { CSSProperties } from 'react';
import {
  X,
  Settings,
  Archive,
  ShieldCheck,
  Wrench,
  Layers3,
  Globe,
  BookOpen,
  Brain,
  Cpu,
  Activity,
  Package,
  HardDrive,
  Webhook,
  Timer,
  GitBranch,
  ChevronDown,
  ChevronRight,
} from 'lucide-react';
import { resolveSettingsTabId, useUiStore, type SettingsTabId } from '../../stores/uiStore';
import { Modal } from '../common/Modal';
import { ErrorBoundary } from '../common/ErrorBoundary';
import './SettingsDialog.css';

// Keep panel identities at module scope; closed settings should not eagerly load every screen.
const ChannelsPanel = lazy(() =>
  import('../channels/ChannelsPanel').then((module) => ({ default: module.ChannelsPanel }))
);
const ConfigPanel = lazy(() =>
  import('../config/ConfigPanel').then((module) => ({ default: module.ConfigPanel }))
);
const ApplicationBackupPanel = lazy(() =>
  import('../sessions/ApplicationBackupPanel').then((module) => ({
    default: module.ApplicationBackupPanel,
  }))
);
const MemoryEvolutionPanel = lazy(() =>
  import('../memory/MemoryEvolutionPanel').then((module) => ({
    default: module.MemoryEvolutionPanel,
  }))
);
const RunDiagnosticsPanel = lazy(() =>
  import('../diagnostics/RunDiagnosticsPanel').then((module) => ({
    default: module.RunDiagnosticsPanel,
  }))
);
const ModesPanel = lazy(() =>
  import('../modes/ModesPanel').then((module) => ({ default: module.ModesPanel }))
);
const ToolsPanel = lazy(() =>
  import('../tools/ToolsPanel').then((module) => ({ default: module.ToolsPanel }))
);
const McpPanel = lazy(() =>
  import('../mcp/McpPanel').then((module) => ({ default: module.McpPanel }))
);
const SkillsPanel = lazy(() =>
  import('../skills/SkillsPanel').then((module) => ({ default: module.SkillsPanel }))
);
const ProviderPanel = lazy(() =>
  import('../providers/ProviderPanel').then((module) => ({ default: module.ProviderPanel }))
);
const PluginPanel = lazy(() =>
  import('../plugins/PluginPanel').then((module) => ({ default: module.PluginPanel }))
);
const HooksPanel = lazy(() =>
  import('../hooks/HooksPanel').then((module) => ({ default: module.HooksPanel }))
);
const SchedulerPanel = lazy(() =>
  import('../scheduler/SchedulerPanel').then((module) => ({ default: module.SchedulerPanel }))
);
const WorktreePanel = lazy(() =>
  import('../coding/WorktreePanel').then((module) => ({ default: module.WorktreePanel }))
);
const SandboxPanel = lazy(() =>
  import('../sandbox/SandboxPanel').then((module) => ({ default: module.SandboxPanel }))
);
const ArchivedConversationsPanel = lazy(() =>
  import('../sessions/ArchivedConversationsPanel').then((module) => ({
    default: module.ArchivedConversationsPanel,
  }))
);
const EchoDataPanel = lazy(() =>
  import('../sessions/EchoDataPanel').then((module) => ({ default: module.EchoDataPanel }))
);

interface SettingsPanelProps {
  /** 合并页的内部 tab 提示；由旧入口或命令面板的兼容映射传入。 */
  initialSection?: string;
}

interface SettingsItem {
  id: SettingsTabId;
  label: string;
  icon: typeof Settings;
  maturity: 'core' | 'live' | 'advanced' | 'lab';
  description: string;
}

interface SettingsGroup {
  label: string;
  tier: 'core' | 'advanced';
  items: SettingsItem[];
}

const defaultSettingsItem: SettingsItem = {
  id: 'providers',
  label: '模型',
  icon: Cpu,
  maturity: 'core',
  description: '模型、供应商和默认模型',
};

const channelsItem: SettingsItem = {
  id: 'channels',
  label: 'IM 渠道',
  icon: Globe,
  maturity: 'core',
  description: '消息渠道配置、连接与收发',
};

const settingsGroups: SettingsGroup[] = [
  {
    label: '基础',
    tier: 'core',
    items: [
      defaultSettingsItem,
      {
        id: 'config',
        label: '基础配置',
        icon: Settings,
        maturity: 'core',
        description: '智能体与常用应用配置',
      },
      channelsItem,
    ],
  },
  {
    label: '能力与扩展',
    tier: 'core',
    items: [
      {
        id: 'modes',
        label: '模式',
        icon: Layers3,
        maturity: 'core',
        description: '查看内置模式，管理当前工作空间的自定义模式',
      },
      {
        id: 'tools',
        label: '工具与权限',
        icon: Wrench,
        maturity: 'core',
        description: 'Agent 可用工具与权限',
      },
      { id: 'mcp', label: 'MCP', icon: Globe, maturity: 'core', description: '本地扩展服务连接' },
      {
        id: 'skills',
        label: '技能',
        icon: BookOpen,
        maturity: 'core',
        description: '可加载的能力包',
      },
      {
        id: 'plugins',
        label: '插件',
        icon: Package,
        maturity: 'core',
        description: '本地插件市场',
      },
    ],
  },
  {
    label: '智能与自动化',
    tier: 'core',
    items: [
      {
        id: 'memory',
        label: '记忆与自进化',
        icon: Brain,
        maturity: 'live',
        description: '记忆、Review Inbox、规则与技能提案',
      },
      {
        id: 'scheduler',
        label: '定时任务',
        icon: Timer,
        maturity: 'advanced',
        description: '后台计划任务',
      },
      {
        id: 'hooks',
        label: 'Hooks',
        icon: Webhook,
        maturity: 'core',
        description: '事件钩子来源与规则',
      },
    ],
  },
  {
    label: '数据',
    tier: 'core',
    items: [
      {
        id: 'archiveData',
        label: '归档数据管理',
        icon: Archive,
        maturity: 'core',
        description: '恢复或永久删除已归档的会话数据',
      },
      {
        id: 'echoData',
        label: 'Echo数据管理',
        icon: HardDrive,
        maturity: 'core',
        description: '管理 Echo 应用数据、备份与恢复',
      },
    ],
  },
  {
    label: '高级',
    tier: 'advanced',
    items: [
      {
        id: 'backup',
        label: '数据备份与恢复',
        icon: Archive,
        maturity: 'advanced',
        description: '创建应用数据备份包或恢复应用数据',
      },
      {
        id: 'diagnostics',
        label: '运行诊断',
        icon: Activity,
        maturity: 'live',
        description: '运行观测与审批、工具风险审计',
      },
      {
        id: 'sandbox',
        label: '沙箱',
        icon: ShieldCheck,
        maturity: 'live',
        description: '本地代码执行与隔离验证',
      },
      {
        id: 'worktree',
        label: 'Worktree',
        icon: GitBranch,
        maturity: 'advanced',
        description: '并行开发工作区',
      },
    ],
  },
];

const panels: Record<SettingsTabId, React.ComponentType<SettingsPanelProps>> = {
  modes: ModesPanel,
  tools: ToolsPanel,
  mcp: McpPanel,
  skills: SkillsPanel,
  memory: MemoryEvolutionPanel,
  config: ConfigPanel,
  providers: ProviderPanel,
  backup: ApplicationBackupPanel,
  diagnostics: RunDiagnosticsPanel,
  sandbox: SandboxPanel,
  plugins: PluginPanel,
  hooks: HooksPanel,
  scheduler: SchedulerPanel,
  channels: ChannelsPanel,
  worktree: WorktreePanel,
  archiveData: ArchivedConversationsPanel,
  echoData: EchoDataPanel,
};

export function SettingsDialog() {
  const {
    settingsOpen,
    closeSettings,
    activeSettingsTab,
    activeSettingsSection,
    setActiveSettingsTab,
  } = useUiStore();
  // 旧入口 ID 或历史深链仍可能直接写入 store；在渲染前统一映射到新入口。
  const rawSettingsTab: string = activeSettingsTab;
  const resolvedSettingsTab = resolveSettingsTabId(rawSettingsTab);
  const activeItem = settingsGroups
    .flatMap((group) => group.items)
    .find((item) => item.id === resolvedSettingsTab);
  // 旧选择只影响展示；仍沿用原设置 store 和按需加载的面板。
  const effectiveItem = activeItem ?? defaultSettingsItem;
  const effectiveSettingsTab = effectiveItem.id;
  const Panel = panels[effectiveSettingsTab];
  const independentChannels = effectiveSettingsTab === 'channels';
  const initialSection =
    effectiveSettingsTab === 'memory'
      ? rawSettingsTab === 'evolution' || activeSettingsSection === 'evolution'
        ? 'evolution'
        : 'memory'
      : effectiveSettingsTab === 'diagnostics'
        ? rawSettingsTab === 'audit' || activeSettingsSection === 'audit'
          ? 'audit'
          : 'observability'
        : undefined;
  const panelKey = `${effectiveSettingsTab}:${initialSection ?? ''}`;
  const closeButton = useRef<HTMLButtonElement>(null);
  useEffect(() => {
    // 基础页导航到独立渠道后，原链接已卸载，焦点留在现有弹窗的关闭控件。
    if (settingsOpen && independentChannels) closeButton.current?.focus();
  }, [settingsOpen, independentChannels]);
  const [expandedAdvanced, setExpandedAdvanced] = useState<Record<string, boolean>>({});
  const activeGroup = settingsGroups.find((group) =>
    group.items.some((item) => item.id === effectiveSettingsTab)
  );
  useEffect(() => {
    // 直接打开高级项（旧深链、命令面板、快捷入口）时自动展开高级分组；手动折叠后不强制重开。
    const advancedGroup = settingsGroups.find(
      (group) =>
        group.tier === 'advanced' && group.items.some((item) => item.id === effectiveSettingsTab)
    );
    if (!advancedGroup) return;
    setExpandedAdvanced((previous) =>
      previous[advancedGroup.label] ? previous : { ...previous, [advancedGroup.label]: true }
    );
  }, [effectiveSettingsTab]);

  if (!settingsOpen) return null;

  return (
    <Modal
      onClose={closeSettings}
      ariaLabelledBy={independentChannels ? 'channels-dialog-title' : 'settings-dialog-title'}
      className="settings-dialog animate-scale-in flex h-[min(760px,88vh)] w-[92vw] max-w-[1080px] overflow-hidden rounded-xl border border-[var(--border-primary)] bg-[var(--settings-dialog-bg)] shadow-[var(--shadow-xl)] max-sm:h-screen max-sm:w-screen max-sm:max-w-none max-sm:rounded-none"
      style={
        {
          '--accent': 'var(--settings-accent)',
          '--accent-bg': 'var(--settings-accent-bg)',
          '--border-focus': 'var(--settings-accent)',
          '--text-on-accent': 'var(--settings-text-on-accent)',
        } as CSSProperties
      }
    >
      {/* Left sidebar — settings nav */}
      <div className="settings-navigation flex w-[196px] shrink-0 max-sm:w-[144px] flex-col border-r border-[var(--border-secondary)] bg-[var(--settings-sidebar-bg)]">
        <div className="flex h-18 shrink-0 items-center px-5">
          <h2
            id="settings-dialog-title"
            className="text-base font-semibold text-[var(--text-primary)]"
          >
            设置
          </h2>
        </div>
        <nav aria-label="设置分类" className="flex-1 space-y-4 overflow-y-auto px-3 pb-4">
          {settingsGroups.map((group) => {
            const isAdvanced = group.tier === 'advanced';
            const expanded = isAdvanced
              ? (expandedAdvanced[group.label] ?? activeGroup?.label === group.label)
              : true;
            return (
              <div key={group.label} role="group" aria-label={group.label}>
                {isAdvanced ? (
                  <button
                    type="button"
                    aria-expanded={expanded}
                    onClick={() =>
                      setExpandedAdvanced((prev) => ({
                        ...prev,
                        [group.label]: !expanded,
                      }))
                    }
                    className="mb-1 flex w-full items-center justify-between px-2 py-1 text-xs font-medium text-[var(--text-tertiary)] hover:text-[var(--text-primary)]"
                  >
                    {group.label}
                    {expanded ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
                  </button>
                ) : (
                  <div className="mb-1 px-2 py-1 text-xs font-medium text-[var(--text-tertiary)]">
                    {group.label}
                  </div>
                )}
                {expanded &&
                  group.items.map(({ id, label, icon: Icon, maturity, description }) => (
                    <button
                      key={id}
                      type="button"
                      title={description}
                      aria-current={effectiveSettingsTab === id ? 'page' : undefined}
                      onClick={() => setActiveSettingsTab(id)}
                      className={`flex w-full items-center gap-2.5 rounded-md px-2 py-1.5 text-left transition-all duration-150
                    ${
                      effectiveSettingsTab === id
                        ? 'bg-[var(--settings-active-bg)] text-[var(--text-primary)]'
                        : 'text-[var(--text-secondary)] hover:bg-[var(--bg-sidebar-hover)] hover:text-[var(--text-primary)]'
                    }`}
                    >
                      <Icon size={15} className="shrink-0" />
                      <span className="min-w-0 flex-1">
                        <span className="flex min-w-0 items-center gap-2">
                          <span className="truncate text-sm font-medium">{label}</span>
                          {maturity === 'lab' && (
                            <span className="shrink-0 rounded-md bg-[var(--bg-hover)] px-2 py-0.5 text-[11px] text-[var(--text-secondary)]">
                              实验
                            </span>
                          )}
                        </span>
                      </span>
                    </button>
                  ))}
              </div>
            );
          })}
        </nav>
      </div>

      {/* Content area */}
      <div className="flex flex-1 flex-col min-w-0 bg-[var(--settings-content-bg)]">
        <div className="flex min-h-18 shrink-0 items-center justify-between gap-4 border-b border-[var(--border-secondary)] px-7 py-4 max-sm:px-4">
          <div className="min-w-0">
            <div className="flex items-center gap-2">
              <span
                id={independentChannels ? 'channels-dialog-title' : undefined}
                className="text-base font-semibold text-[var(--text-primary)]"
              >
                {effectiveItem.label}
              </span>
              {effectiveItem.maturity === 'lab' && (
                <span className="rounded-md bg-[var(--bg-hover)] px-2 py-0.5 text-[11px] text-[var(--text-secondary)]">
                  实验
                </span>
              )}
            </div>
            {effectiveItem && (
              <div className="mt-1 text-xs text-[var(--text-secondary)]">
                {effectiveItem.description}
              </div>
            )}
          </div>
          <button
            type="button"
            onClick={closeSettings}
            ref={closeButton}
            aria-label={independentChannels ? '关闭IM渠道' : '关闭设置'}
            className="flex h-8 w-8 shrink-0 items-center justify-center rounded-lg text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
          >
            <X size={16} />
          </button>
        </div>
        <div className="flex-1 overflow-y-auto">
          <div
            className={
              independentChannels
                ? 'animate-fade-up min-h-full bg-[var(--settings-dialog-bg)] p-6 max-sm:p-4'
                : 'settings-panel-content animate-fade-up mx-auto w-full max-w-[800px] px-7 py-6 max-sm:px-4'
            }
          >
            {/* A failed optional screen must leave the workspace and settings navigation mounted. */}
            <ErrorBoundary
              key={panelKey}
              fallback={
                <div role="alert" className="space-y-3 text-sm text-[var(--text-secondary)]">
                  <p>
                    {independentChannels
                      ? 'IM渠道页面加载失败。你可以关闭IM渠道，或刷新页面后再试。'
                      : '此设置页面加载失败。你可以选择其他设置项、关闭设置，或刷新页面后再试。'}
                  </p>
                  <div className="flex gap-2">
                    <button
                      type="button"
                      className="btn btn-secondary"
                      onClick={() => window.location.reload()}
                    >
                      刷新页面
                    </button>
                  </div>
                </div>
              }
            >
              <Suspense
                fallback={
                  <div
                    role="status"
                    className="flex min-h-40 items-center justify-center text-sm text-[var(--text-secondary)]"
                  >
                    正在加载…
                  </div>
                }
              >
                <Panel initialSection={initialSection} />
              </Suspense>
            </ErrorBoundary>
          </div>
        </div>
      </div>
    </Modal>
  );
}

import { create } from 'zustand';
import type { TaskMode } from '../generated/TaskMode';
import type { ModeTarget } from '../lib/taskModes';
import { extensionRequestScope, pluginApi, type PluginThemeDefinition } from '../api/endpoints';
import { useWorkspaceStore } from './workspaceStore';

/** 当前设置导航入口；旧入口只通过兼容映射进入这些页面。 */
export type SettingsTabId =
  | 'providers'
  | 'config'
  | 'channels'
  | 'modes'
  | 'tools'
  | 'mcp'
  | 'skills'
  | 'plugins'
  | 'memory'
  | 'scheduler'
  | 'hooks'
  | 'archiveData'
  | 'echoData'
  | 'backup'
  | 'diagnostics'
  | 'sandbox'
  | 'worktree';

/**
 * 精简后不再拥有独立设置页的旧入口。命令面板或深链仍可能传入这些 ID，
 * 打开时映射到最接近的新页面，避免落到空白页。
 */
export type LegacySettingsTabId =
  | 'sessions'
  | 'archives'
  | 'compress'
  | 'audit'
  | 'observability'
  | 'evolution';

export type SettingsTabTarget = SettingsTabId | LegacySettingsTabId;

/** 合并页内部 tab 提示：旧入口或命令面板可以直达对应子页。 */
export type SettingsSection = 'memory' | 'evolution' | 'observability' | 'audit';

const settingsTabIds: readonly SettingsTabId[] = [
  'providers',
  'config',
  'channels',
  'modes',
  'tools',
  'mcp',
  'skills',
  'plugins',
  'memory',
  'scheduler',
  'hooks',
  'archiveData',
  'echoData',
  'backup',
  'diagnostics',
  'sandbox',
  'worktree',
];

const legacySettingsTabMap: Record<LegacySettingsTabId, SettingsTabId> = {
  sessions: 'backup',
  archives: 'backup',
  compress: 'diagnostics',
  audit: 'diagnostics',
  observability: 'diagnostics',
  evolution: 'memory',
};

export function resolveSettingsTabId(tab: unknown): SettingsTabId | null {
  if (typeof tab !== 'string') return null;
  if ((settingsTabIds as readonly string[]).includes(tab)) return tab as SettingsTabId;
  return legacySettingsTabMap[tab as LegacySettingsTabId] ?? null;
}

function legacySettingsSection(tab: unknown): SettingsSection | null {
  switch (tab) {
    case 'evolution':
      return 'evolution';
    case 'audit':
      return 'audit';
    case 'observability':
    case 'compress':
      return 'observability';
    default:
      return null;
  }
}

type Theme = 'light' | 'dark';
export type WorkspaceSourceKind = 'existing_local' | 'new_local' | 'ssh';

interface UiState {
  leftSidebarOpen: boolean;
  settingsOpen: boolean;
  activeSettingsTab: SettingsTabId;
  /** 模式只供对应草稿的后续发送使用，不修改工作空间默认值。 */
  taskModeSelection: { target: ModeTarget; mode: TaskMode } | null;
  modeCreationTarget: ModeTarget | null;
  openModeCreator: (target: ModeTarget) => void;
  /** 合并页的初始/指定内部 tab；普通点击新入口时为 null。 */
  activeSettingsSection: SettingsSection | null;
  theme: Theme;
  activePluginTheme: string | null;
  terminalOpen: boolean;
  workspaceDialogOpen: boolean;
  workspaceDialogSource: WorkspaceSourceKind;
  workspaceDialogReconnect: { workspaceId: string; workspaceGeneration: string } | null;
  /** Presentation intent only; canonical Workspace/Conversation stores own transitions. */
  navigationEpoch: number;
  beginNavigation: () => number;
  openWorkspaceDialog: (
    source?: WorkspaceSourceKind,
    reconnect?: { workspaceId: string; workspaceGeneration: string }
  ) => void;
  closeWorkspaceDialog: () => void;
  toggleLeftSidebar: () => void;
  openSettings: () => void;
  closeSettings: () => void;
  setActiveSettingsTab: (tab: SettingsTabTarget) => void;
  toggleTheme: () => Promise<void>;
  setTheme: (theme: Theme) => Promise<void>;
  openTerminal: () => void;
  closeTerminal: () => void;
  toggleTerminal: () => void;
}

function getInitialTheme(): Theme {
  if (typeof window === 'undefined') return 'light';
  const stored = localStorage.getItem('echo-theme') as Theme | null;
  if (stored === 'dark' || stored === 'light') return stored;
  return window.matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light';
}

function applyTheme(theme: Theme) {
  document.documentElement.classList.toggle('dark', theme === 'dark');
}

let pluginThemeVariables: string[] = [];

function clearPluginThemeVariables() {
  const root = document.documentElement;
  for (const variable of pluginThemeVariables) {
    root.style.removeProperty(variable);
  }
  pluginThemeVariables = [];
}

async function deactivatePluginTheme(): Promise<boolean> {
  try {
    await pluginApi.activateTheme(
      extensionRequestScope(useWorkspaceStore.getState().current),
      null
    );
    return true;
  } catch {
    console.warn('Failed to deactivate the active plugin theme');
    return false;
  }
}

export function applyPluginTheme(pluginTheme: PluginThemeDefinition | null) {
  const root = document.documentElement;
  clearPluginThemeVariables();
  if (!pluginTheme) {
    const theme = getInitialTheme();
    applyTheme(theme);
    useUiStore.setState({ theme, activePluginTheme: null });
    return;
  }
  root.classList.toggle('dark', pluginTheme.dark);
  for (const [key, value] of Object.entries(pluginTheme.colors)) {
    const variable = key.startsWith('--') ? key : `--${key.replaceAll('_', '-')}`;
    root.style.setProperty(variable, value);
    pluginThemeVariables.push(variable);
  }
  useUiStore.setState({
    theme: pluginTheme.dark ? 'dark' : 'light',
    activePluginTheme: pluginTheme.name,
  });
}

export const useUiStore = create<UiState>((set, get) => ({
  leftSidebarOpen: typeof window !== 'undefined' && window.innerWidth >= 768,
  settingsOpen: false,
  taskModeSelection: null,
  modeCreationTarget: null,
  openModeCreator: (target) =>
    set({
      settingsOpen: true,
      activeSettingsTab: 'modes',
      activeSettingsSection: null,
      modeCreationTarget: target,
    }),
  activeSettingsTab: 'providers',
  activeSettingsSection: null,
  theme: getInitialTheme(),
  activePluginTheme: null,
  terminalOpen: false,
  workspaceDialogOpen: false,
  workspaceDialogSource: 'existing_local',
  workspaceDialogReconnect: null,
  navigationEpoch: 0,
  beginNavigation: () => {
    const epoch = get().navigationEpoch + 1;
    set({ navigationEpoch: epoch });
    return epoch;
  },
  openWorkspaceDialog: (source = 'existing_local', reconnect) =>
    set((state) => ({
      workspaceDialogOpen: true,
      workspaceDialogSource: source,
      workspaceDialogReconnect: reconnect ?? null,
      navigationEpoch: state.navigationEpoch + 1,
    })),
  closeWorkspaceDialog: () => set({ workspaceDialogOpen: false, workspaceDialogReconnect: null }),

  toggleLeftSidebar: () => set((s) => ({ leftSidebarOpen: !s.leftSidebarOpen })),
  openSettings: () =>
    set({
      settingsOpen: true,
      activeSettingsTab: 'providers',
      activeSettingsSection: null,
      modeCreationTarget: null,
    }),
  closeSettings: () => set({ settingsOpen: false, modeCreationTarget: null }),
  setActiveSettingsTab: (tab) =>
    set({
      activeSettingsTab: resolveSettingsTabId(tab) ?? 'providers',
      activeSettingsSection: legacySettingsSection(tab),
      modeCreationTarget: null,
      settingsOpen: true,
    }),
  toggleTheme: async () => {
    const next = get().theme === 'dark' ? 'light' : 'dark';
    if (!(await deactivatePluginTheme())) return;
    clearPluginThemeVariables();
    localStorage.setItem('echo-theme', next);
    applyTheme(next);
    set({ theme: next, activePluginTheme: null });
  },
  setTheme: async (theme) => {
    if (!(await deactivatePluginTheme())) return;
    clearPluginThemeVariables();
    localStorage.setItem('echo-theme', theme);
    applyTheme(theme);
    set({ theme, activePluginTheme: null });
  },
  openTerminal: () => set({ terminalOpen: true }),
  closeTerminal: () => set({ terminalOpen: false }),
  toggleTerminal: () => set((s) => ({ terminalOpen: !s.terminalOpen })),
}));

// Apply theme on load
if (typeof window !== 'undefined') {
  applyTheme(getInitialTheme());
}

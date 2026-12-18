import { useCallback, useState, useMemo, useEffect } from 'react';
import { AppLayout } from './components/layout/AppLayout';
import { LeftSidebar } from './components/layout/LeftSidebar';
import { ContextPane } from './components/layout/ContextPane';
import { PrimaryWorkspace } from './components/layout/PrimaryWorkspace';
import { SettingsDialog } from './components/layout/SettingsDialog';
import { InterruptPromptDialog } from './components/task/TaskRuntimePanel';
import { ToastContainer } from './components/common/Toast';
import { ErrorBoundary } from './components/common/ErrorBoundary';
import CommandPalette, { type CommandItem } from './components/common/CommandPalette';
import NewTaskDialog from './components/workspace/NewTaskDialog';
import { useKeyboardShortcuts } from './hooks/useKeyboardShortcuts';
import { useConversationStore } from './stores/conversationStore';
import { applyPluginTheme, useUiStore } from './stores/uiStore';
import { extensionRequestScope, pluginApi } from './api/endpoints';
import { useWorkspaceStore } from './stores/workspaceStore';
import { useTaskRuntimeStore } from './stores/taskRuntimeStore';
import { RequireAuth } from './components/Auth/RequireAuth';
import { workspaceIdForView } from './lib/viewAddress';
import { productDataScope } from './lib/productDataScope';
import { useContextPaneStore } from './stores/contextPaneStore';
import { useWorkspaceViewStore } from './stores/workspaceViewStore';
import { useToastStore } from './stores/toastStore';

function App() {
  const initConversations = useConversationStore((s) => s.init);
  const activeId = useConversationStore((s) => s.activeId);
  const loadTaskRun = useTaskRuntimeStore((s) => s.loadByConversation);
  const toggleSidebar = useUiStore((s) => s.toggleLeftSidebar);
  const openSettings = useUiStore((s) => s.openSettings);
  const setActiveSettingsTab = useUiStore((s) => s.setActiveSettingsTab);
  const toggleTheme = useUiStore((s) => s.toggleTheme);
  const toggleTerminal = useUiStore((s) => s.toggleTerminal);
  const initWorkspaces = useWorkspaceStore((s) => s.init);
  const currentWorkspace = useWorkspaceStore((s) => s.current);
  const currentWorkspaceId = useWorkspaceStore((s) => workspaceIdForView(s.current?.id));
  const openWorkspaceView = useWorkspaceViewStore((s) => s.open);
  const openTasks = useContextPaneStore((s) => s.openTasks);
  const openFiles = useContextPaneStore((s) => s.openFiles);
  const openPrimaryWorkbench = useCallback(
    (view: 'analysis' | 'research' | 'extract') => {
      useUiStore.getState().beginNavigation();
      useContextPaneStore.getState().reset();
      openWorkspaceView(view);
    },
    [openWorkspaceView]
  );

  const [paletteOpen, setPaletteOpen] = useState(false);
  const workspaceDialogOpen = useUiStore((state) => state.workspaceDialogOpen);
  const workspaceDialogSource = useUiStore((state) => state.workspaceDialogSource);
  const closeWorkspaceDialog = useUiStore((state) => state.closeWorkspaceDialog);

  // Initialize workspace and conversation stores on mount
  useEffect(() => {
    const initialize = async () => {
      await initWorkspaces();
      const workspaceId = workspaceIdForView(useWorkspaceStore.getState().current?.id);
      await initConversations(workspaceId);
    };
    void initialize();
  }, [initWorkspaces, initConversations]);

  useEffect(() => {
    pluginApi
      .themes(extensionRequestScope(currentWorkspace))
      .then((result) => {
        const active = result.themes.find((theme) => theme.name === result.active) || null;
        applyPluginTheme(active);
      })
      .catch(() => undefined);
  }, [currentWorkspace]);

  // Load the active conversation's TaskRuntime run so the main-window
  // ParallelExecutionBlock and the RightRail can render subagent state.
  // (Previously this was triggered by the now-removed TaskRuntimePanel.)
  useEffect(() => {
    if (activeId) {
      useTaskRuntimeStore.getState().bindScope(productDataScope(currentWorkspace));
      void loadTaskRun(currentWorkspaceId, activeId);
    } else {
      useTaskRuntimeStore.getState().reset();
    }
  }, [activeId, currentWorkspace, currentWorkspaceId, loadTaskRun]);

  const handleNewTask = useCallback(() => {
    if (useWorkspaceStore.getState().isLoading) {
      useToastStore.getState().addToast('info', '工作空间正在切换，请稍候');
      return;
    }
    const ui = useUiStore.getState();
    ui.beginNavigation();
    if (window.innerWidth < 768 && ui.leftSidebarOpen) ui.toggleLeftSidebar();
    useContextPaneStore.getState().reset();
    useWorkspaceViewStore.getState().openChat();
    // 切到新草稿的操作同步完成，旧会话的元数据刷新可以稍后结束。
    void useConversationStore
      .getState()
      .startNew()
      .catch(() => useToastStore.getState().addToast('error', '新建任务失败，请重试'));
  }, []);

  useKeyboardShortcuts({
    onNewChat: handleNewTask,
    onToggleSidebar: useCallback(() => {
      toggleSidebar();
    }, [toggleSidebar]),
    onCommandPalette: useCallback(() => {
      setPaletteOpen((o) => !o);
    }, []),
  });

  const commands: CommandItem[] = useMemo(
    () => [
      {
        id: 'new-chat',
        label: '新建任务',
        description: '在当前工作空间开始一个新任务',
        action: handleNewTask,
        category: 'Chat',
      },
      {
        id: 'open-settings',
        label: 'Open Settings',
        description: 'Open the settings dialog',
        action: () => {
          openSettings();
        },
        category: 'Navigation',
      },
      {
        id: 'settings-tools',
        label: 'Settings: Tools',
        description: 'Manage tool configuration',
        action: () => {
          setActiveSettingsTab('tools');
        },
        category: 'Settings',
      },
      {
        id: 'settings-mcp',
        label: 'Settings: MCP Servers',
        description: 'Manage MCP server connections',
        action: () => {
          setActiveSettingsTab('mcp');
        },
        category: 'Settings',
      },
      {
        id: 'settings-skills',
        label: 'Settings: Skills',
        description: 'Browse and manage skills',
        action: () => {
          setActiveSettingsTab('skills');
        },
        category: 'Settings',
      },
      {
        id: 'settings-memory',
        label: 'Settings: Memory & Self-Evolution',
        description: 'View memory entries, review inbox, and self-evolution',
        action: () => {
          setActiveSettingsTab('memory');
        },
        category: 'Settings',
      },
      {
        id: 'settings-observability',
        label: 'Settings: Run Diagnostics',
        description: 'Inspect token, cache, model, session trends, and audit logs',
        action: () => {
          setActiveSettingsTab('diagnostics');
        },
        category: 'Settings',
      },
      {
        id: 'settings-evolution',
        label: 'Settings: Self-Evolution',
        description: 'Memory review, rule proposals, and skill curation',
        action: () => {
          // 保留旧命令入口；兼容映射会打开“记忆与自进化”的自进化子页。
          setActiveSettingsTab('evolution');
        },
        category: 'Settings',
      },
      {
        id: 'toggle-theme',
        label: 'Toggle Theme',
        description: 'Switch between light and dark mode',
        action: () => {
          toggleTheme();
        },
        category: 'Appearance',
      },
      {
        id: 'toggle-sidebar',
        label: 'Toggle Sidebar',
        description: 'Show or hide the left sidebar',
        action: () => {
          toggleSidebar();
        },
        category: 'Appearance',
      },
      {
        id: 'toggle-terminal',
        label: 'Toggle Terminal',
        description: 'Show or hide the integrated terminal',
        action: () => {
          toggleTerminal();
        },
        category: 'Navigation',
      },
      {
        id: 'open-task-run',
        label: '任务运行',
        description: '查看当前目标、计划和执行状态',
        action: openTasks,
        category: '工作台',
      },
      {
        id: 'open-analysis',
        label: '分析',
        description: '打开数据分析工作台',
        action: () => openPrimaryWorkbench('analysis'),
        category: '工作台',
      },
      {
        id: 'open-research',
        label: '研究',
        description: '打开研究与来源工作台',
        action: () => openPrimaryWorkbench('research'),
        category: '工作台',
      },
      {
        id: 'open-files',
        label: '文件',
        description: '在右侧打开文件与 Diff',
        action: openFiles,
        category: '工作台',
      },
      {
        id: 'open-extract',
        label: '结构化提取',
        description: '打开结构化提取工作台',
        action: () => openPrimaryWorkbench('extract'),
        category: '工作台',
      },
    ],
    [
      openFiles,
      openSettings,
      openTasks,
      handleNewTask,
      openPrimaryWorkbench,
      setActiveSettingsTab,
      toggleSidebar,
      toggleTerminal,
      toggleTheme,
    ]
  );

  return (
    <ErrorBoundary>
      <RequireAuth>
        <AppLayout
          left={<LeftSidebar onNewTask={handleNewTask} />}
          center={<PrimaryWorkspace />}
          right={<ContextPane />}
        />
        <SettingsDialog />
        <NewTaskDialog
          isOpen={workspaceDialogOpen}
          onClose={closeWorkspaceDialog}
          initialSource={workspaceDialogSource}
        />
        <CommandPalette
          isOpen={paletteOpen}
          onClose={() => setPaletteOpen(false)}
          commands={commands}
        />
        <ToastContainer />
        <InterruptPromptDialog />
      </RequireAuth>
    </ErrorBoundary>
  );
}

export default App;

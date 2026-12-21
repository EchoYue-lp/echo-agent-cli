import { useState, useRef, useEffect, useMemo, useId, type ReactNode } from 'react';
import {
  Plus,
  Sun,
  Moon,
  Trash2,
  FolderOpen,
  Terminal,
  Settings,
  MessageSquare,
  Search,
  X,
  ChevronDown,
  ChevronRight,
  GitFork,
  Pencil,
  Loader2,
  RefreshCw,
  Archive,
  Server,
  CalendarClock,
  MessagesSquare,
  History,
} from 'lucide-react';
import { BrandIcon } from '../common/BrandIcon';
import { CheckpointDialog } from '../sessions/CheckpointDialog';
import { useUiStore } from '../../stores/uiStore';
import { useWorkspaceStore } from '../../stores/workspaceStore';
import { useConversationStore } from '../../stores/conversationStore';
import { conversationApi, taskRuntimeApi } from '../../api/endpoints';
import type { Workspace } from '../../api/endpoints';
import type { ConversationListItem } from '../../types/api';
import type { TaskRun } from '../../generated';
import { useTaskRuntimeStore } from '../../stores/taskRuntimeStore';
import { useContextPaneStore } from '../../stores/contextPaneStore';
import { taskRunSourceLabel } from '../../lib/taskRunPresentation';
import { errorMessage, fileSystem } from '../../lib/tauri-bridge';
import { workspaceIdForView, GLOBAL_WORKSPACE_ID } from '../../lib/viewAddress';
import { workspaceLocationLabel, workspaceIsRemote } from '../../lib/workspacePresentation';
import { useToastStore } from '../../stores/toastStore';
import { useWorkspaceViewStore } from '../../stores/workspaceViewStore';
import { isSubagentSession } from '../../lib/conversationIdentity';
import { productDataScope } from '../../lib/productDataScope';

function ConversationTitleButton({
  title,
  label,
  tooltip,
  className,
  children,
  onOpen,
  onRename,
  onArchive,
  archiveLabel,
}: {
  title: string;
  label: string;
  tooltip?: string;
  className: string;
  children: ReactNode;
  onOpen: () => void;
  onRename?: (title: string) => Promise<void>;
  onArchive?: (event: React.MouseEvent) => void;
  archiveLabel?: string;
}) {
  const [draft, setDraft] = useState<string | null>(null);
  const [menu, setMenu] = useState<{ left: number; top: number } | null>(null);
  const [saving, setSaving] = useState(false);
  const buttonRef = useRef<HTMLButtonElement>(null);
  const startEditing = () => {
    setMenu(null);
    setDraft(title);
  };
  const openMenu = (left: number, top: number) =>
    setMenu({
      left: Math.max(4, Math.min(left, window.innerWidth - 116)),
      top: Math.max(4, Math.min(top, window.innerHeight - 36)),
    });
  if (draft !== null && onRename) {
    return (
      <form
        className="px-2 py-1"
        onSubmit={async (event) => {
          event.preventDefault();
          const name = draft.trim();
          if (!name || saving) return;
          if (name === title) {
            setDraft(null);
            return;
          }
          setSaving(true);
          try {
            await onRename(name);
            setDraft(null);
          } catch {
            // The conversation store reports the failed write; keep the draft for retry.
          } finally {
            setSaving(false);
          }
        }}
      >
        <input
          aria-label="修改标题"
          autoFocus
          onFocus={(event) => event.target.select()}
          value={draft}
          maxLength={160}
          disabled={saving}
          onChange={(event) => setDraft(event.target.value)}
          onBlur={() => {
            if (!saving) setDraft(null);
          }}
          onKeyDown={(event) => {
            if (event.key === 'Escape') setDraft(null);
          }}
          className="w-full min-w-0 rounded border border-[var(--accent)] bg-[var(--bg-primary)] px-1.5 py-0.5 text-[13px] outline-none"
        />
      </form>
    );
  }
  const button = (
    <button
      ref={buttonRef}
      type="button"
      className={className}
      aria-label={label}
      title={tooltip}
      onClick={(event) => {
        if (event.detail <= 1) onOpen();
      }}
      onDoubleClick={onRename ? startEditing : undefined}
      onContextMenu={
        onRename
          ? (event) => {
              event.preventDefault();
              openMenu(event.clientX, event.clientY);
            }
          : undefined
      }
      onKeyDown={
        onRename
          ? (event) => {
              if (event.key === 'F2') {
                event.preventDefault();
                startEditing();
              }
              if (event.key === 'ContextMenu' || (event.shiftKey && event.key === 'F10')) {
                event.preventDefault();
                const bounds = event.currentTarget.getBoundingClientRect();
                openMenu(bounds.left, bounds.bottom);
              }
            }
          : undefined
      }
    >
      {children}
    </button>
  );
  return (
    <>
      {onArchive ? (
        <div className="group relative">
          {button}
          <button
            type="button"
            onClick={onArchive}
            className="absolute right-1 top-1/2 flex h-6 w-6 -translate-y-1/2 items-center justify-center rounded text-[var(--text-tertiary)] opacity-0 transition-opacity hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] group-hover:opacity-100 group-focus-within:opacity-100 focus-visible:opacity-100"
            aria-label={archiveLabel ?? '归档任务'}
            title="归档任务"
          >
            <Archive size={12} />
          </button>
        </div>
      ) : (
        button
      )}
      {menu && (
        <button
          type="button"
          autoFocus
          style={menu}
          className="fixed z-50 flex items-center gap-1.5 rounded-md border border-[var(--border-primary)] bg-[var(--bg-primary)] px-2 py-1.5 text-xs text-[var(--text-primary)] shadow-md hover:bg-[var(--bg-hover)]"
          onClick={startEditing}
          onBlur={() => setMenu(null)}
          onKeyDown={(event) => {
            if (event.key === 'Escape') {
              setMenu(null);
              buttonRef.current?.focus();
            }
          }}
        >
          <Pencil size={12} /> 重命名
        </button>
      )}
    </>
  );
}

const WORKSPACE_BATCH = 6;
const RECENT_PER_WORKSPACE = 8;

interface RecentTask {
  workspaceId: string;
  workspaceGeneration: string;
  workspaceName: string;
  conversation: ConversationListItem;
  run?: TaskRun;
  hasConversation?: boolean;
}
const RUN_STATUS_LABEL: Record<TaskRun['status'], string> = {
  pending: '待执行',
  running: '运行中',
  paused: '已暂停',
  interrupted: '已中断',
  completed: '已完成',
  failed: '失败',
  cancelled: '已取消',
};
const SIDE_STATUS_LABEL = {
  idle: '空闲',
  queued: '排队',
  running: '运行中',
  completed: '已完成',
  failed: '失败',
  cancelled: '已取消',
  degraded: '需清理',
} as const;

export function LeftSidebar({ onNewTask }: { onNewTask: () => void }) {
  const theme = useUiStore((s) => s.theme);
  const toggleTheme = useUiStore((s) => s.toggleTheme);
  const openSettings = useUiStore((s) => s.openSettings);
  const setActiveSettingsTab = useUiStore((s) => s.setActiveSettingsTab);
  const toggleTerminal = useUiStore((s) => s.toggleTerminal);
  const openWorkspaceDialog = useUiStore((state) => state.openWorkspaceDialog);

  const workspaces = useWorkspaceStore((s) => s.workspaces);
  const current = useWorkspaceStore((s) => s.current);
  const isWorkspaceLoading = useWorkspaceStore((state) => state.isLoading);
  const switchTo = useWorkspaceStore((s) => s.switchTo);
  const deleteWorkspace = useWorkspaceStore((s) => s.delete);

  const conversations = useConversationStore((s) => s.conversations);
  const conversationListNextOffset = useConversationStore((s) => s.conversationListNextOffset);
  const loadingMoreConversations = useConversationStore((s) => s.loadingMoreConversations);
  const sideConversations = useConversationStore((s) => s.sideConversations);
  const activeConvId = useConversationStore((s) => s.activeId);
  const isConvLoading = useConversationStore((s) => s.isLoading);
  const loadConversation = useConversationStore((s) => s.loadConversation);
  const loadMoreConversations = useConversationStore((s) => s.loadMoreConversations);
  const startNewConversation = useConversationStore((s) => s.startNew);
  const archiveConversation = useConversationStore((s) => s.archiveConversation);
  const deleteConversation = useConversationStore((s) => s.deleteConversation);
  const renameConversation = useConversationStore((s) => s.renameConversation);
  const retrySideConversation = useConversationStore((s) => s.retrySideConversation);

  const [expandedId, setExpandedId] = useState<string | null>(null);
  const [recentExpanded, setRecentExpanded] = useState(true);
  const recentListId = useId();
  const [searchQuery, setSearchQuery] = useState('');
  const [searchResults, setSearchResults] = useState<ConversationListItem[]>([]);
  const [searchResultScope, setSearchResultScope] = useState('');
  const currentSearchScope = JSON.stringify([
    current?.id ?? GLOBAL_WORKSPACE_ID,
    current?.product_data_generation ?? GLOBAL_WORKSPACE_ID,
  ]);
  const [isSearching, setIsSearching] = useState(false);
  const [renamingSideId, setRenamingSideId] = useState<string | null>(null);
  const [sideTitleDraft, setSideTitleDraft] = useState('');
  const [isRenamingSide, setIsRenamingSide] = useState(false);
  const searchInputRef = useRef<HTMLInputElement>(null);
  const [recentTasks, setRecentTasks] = useState<RecentTask[]>([]);
  const [recentWorkspaceCount, setRecentWorkspaceCount] = useState(WORKSPACE_BATCH);
  const [recentVisibleCount, setRecentVisibleCount] = useState(4);
  const [recentLoading, setRecentLoading] = useState(false);
  const [recentError, setRecentError] = useState('');
  const [recentRunPages, setRecentRunPages] = useState(1);
  const [recentHasMoreRuns, setRecentHasMoreRuns] = useState(false);
  const [recentTitleRefresh, setRecentTitleRefresh] = useState(0);
  const [checkpointTarget, setCheckpointTarget] = useState<{
    workspaceId: string;
    conversationId: string;
    title: string;
  } | null>(null);
  const recentScopes = useMemo(
    () => [
      {
        id: GLOBAL_WORKSPACE_ID,
        generation: GLOBAL_WORKSPACE_ID,
        name: '未分组任务',
        lastActive: '',
      },
      ...workspaces
        .map((workspace) => ({
          id: workspace.id,
          generation: workspace.product_data_generation,
          name: workspace.name,
          lastActive: workspace.last_active,
        }))
        .sort((a, b) =>
          a.id === current?.id
            ? -1
            : b.id === current?.id
              ? 1
              : b.lastActive.localeCompare(a.lastActive)
        ),
    ],
    [workspaces, current?.id]
  );
  useEffect(() => {
    let cancelled = false;
    let inFlight = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const conversationMetadata = new Map<string, ConversationListItem[]>();
    const backgroundRuns = new Map<string, string>();
    const scopeIsCurrent = (scope: (typeof recentScopes)[number]) =>
      scope.id === GLOBAL_WORKSPACE_ID ||
      useWorkspaceStore.getState().workspaces.find((item) => item.id === scope.id)
        ?.product_data_generation === scope.generation;
    const refresh = async (readConversations = false) => {
      if (cancelled || inFlight || document.hidden) return;
      inFlight = true;
      if (timer) clearTimeout(timer);
      const scopes = recentScopes.slice(0, recentWorkspaceCount);
      const rows: RecentTask[] = [];
      let next = 0;
      const failed = new Set<string>();
      let hasMoreRuns = false;
      setRecentLoading(true);
      setRecentError('');
      // Read only the explicitly requested finite batch, with two metadata reads at a time.
      const readNext = async () => {
        while (!cancelled && next < scopes.length) {
          const scope = scopes[next++];
          if (!scope) return;
          const key = JSON.stringify([scope.id, scope.generation]);
          let items = conversationMetadata.get(key) ?? [];
          const runs = new Map<string, TaskRun>();
          const readMetadata = async () => {
            try {
              items = (await conversationApi.list(scope.id)).filter(
                (item) => !isSubagentSession(item.conversation_id)
              );
              if (!cancelled && scopeIsCurrent(scope)) conversationMetadata.set(key, items);
            } catch {
              failed.add(scope.id);
            }
          };
          if (readConversations) await readMetadata();
          try {
            let continuation: string | null = null;
            for (let page = 0; page < recentRunPages; page += 1) {
              if (cancelled || !scopeIsCurrent(scope)) return;
              const result = await taskRuntimeApi.listRuns(
                { workspaceId: scope.id, workspaceGeneration: scope.generation },
                [],
                continuation,
                RECENT_PER_WORKSPACE
              );
              if (
                result.items.some((run) => run.workspace_id !== scope.id) ||
                (result.next_continuation !== null && result.next_continuation === continuation)
              )
                throw new Error('运行历史返回了错误的工作空间或分页位置');
              for (const run of result.items) runs.set(run.run_id, run);
              continuation = result.next_continuation;
              if (!continuation) break;
            }
            if (continuation) hasMoreRuns = true;
          } catch {
            failed.add(scope.id);
          }
          if (cancelled) return;
          if (!scopeIsCurrent(scope)) continue;
          // 新的 IM/定时运行可能在上次会话列表读取后才落盘。
          // 状态有变化且缺少会话时才补读一页，空闲轮询不扫描会话。
          const missing = [...runs.values()].filter(
            (run) =>
              (run.conversation_id.startsWith('channel:') ||
                run.conversation_id.startsWith('cron:')) &&
              !items.some((item) => item.conversation_id === run.conversation_id)
          );
          const revision = JSON.stringify(missing.map((run) => [run.run_id, run.status]));
          if (!readConversations && missing.length && backgroundRuns.get(key) !== revision) {
            await readMetadata();
            if (cancelled || !scopeIsCurrent(scope)) continue;
          }
          if (!failed.has(scope.id)) backgroundRuns.set(key, revision);
          const metadata = new Map(items.map((item) => [item.conversation_id, item]));
          const runConversations = new Set<string>();
          for (const run of runs.values()) {
            if (
              !run.conversation_id.startsWith('channel:') &&
              !run.conversation_id.startsWith('cron:')
            )
              continue;
            const conversation = metadata.get(run.conversation_id);
            if (conversation?.archived || conversation?.side_conversation) continue;
            runConversations.add(run.conversation_id);
            rows.push({
              workspaceId: scope.id,
              workspaceGeneration: scope.generation,
              workspaceName: scope.name,
              run,
              hasConversation: !!conversation,
              // 只读行投影；失败发生于消息落盘前时仍可打开原 Run，绝不补造会话。
              conversation: {
                id: -1,
                conversation_id: run.conversation_id,
                title: run.goal || conversation?.title || '新任务',
                created_at: run.created_at,
                updated_at: run.updated_at,
              },
            });
          }
          rows.push(
            ...items
              .filter(
                (item) =>
                  !item.archived &&
                  !item.side_conversation &&
                  !runConversations.has(item.conversation_id)
              )
              .sort((a, b) => b.updated_at.localeCompare(a.updated_at))
              .slice(0, RECENT_PER_WORKSPACE * recentRunPages)
              .map((conversation) => ({
                workspaceId: scope.id,
                workspaceGeneration: scope.generation,
                workspaceName: scope.name,
                conversation,
              }))
          );
        }
      };
      await Promise.all([readNext(), readNext()]);
      if (cancelled) return;
      setRecentTasks((previous) => {
        const retained = previous.filter(
          (row) =>
            failed.has(row.workspaceId) &&
            scopes.some(
              (scope) =>
                scope.id === row.workspaceId &&
                scope.generation === row.workspaceGeneration &&
                scopeIsCurrent(scope)
            )
        );
        const unique = new Map(
          [...retained, ...rows].map((row) => [
            JSON.stringify([
              row.workspaceId,
              row.workspaceGeneration,
              row.run?.run_id ?? row.conversation.conversation_id,
            ]),
            row,
          ])
        );
        const merged = [...unique.values()];
        const backgroundConversations = new Set(
          merged
            .filter((row) => row.run)
            .map((row) =>
              JSON.stringify([
                row.workspaceId,
                row.workspaceGeneration,
                row.conversation.conversation_id,
              ])
            )
        );
        return merged
          .filter(
            (row) =>
              row.run ||
              !backgroundConversations.has(
                JSON.stringify([
                  row.workspaceId,
                  row.workspaceGeneration,
                  row.conversation.conversation_id,
                ])
              )
          )
          .sort((a, b) => b.conversation.updated_at.localeCompare(a.conversation.updated_at));
      });
      setRecentHasMoreRuns(hasMoreRuns);
      setRecentError(failed.size ? `${failed.size} 个工作空间的最近任务暂时无法读取` : '');
      setRecentLoading(false);
      inFlight = false;
      timer = setTimeout(() => void refresh(), 5000);
    };
    const onFocus = () => void refresh(true);
    const onVisible = () => {
      if (document.hidden) {
        if (timer) clearTimeout(timer);
      } else void refresh(true);
    };
    void refresh(true);
    window.addEventListener('focus', onFocus);
    document.addEventListener('visibilitychange', onVisible);
    return () => {
      cancelled = true;
      if (timer) clearTimeout(timer);
      window.removeEventListener('focus', onFocus);
      document.removeEventListener('visibilitychange', onVisible);
    };
  }, [recentScopes, recentWorkspaceCount, recentRunPages, conversations, recentTitleRefresh]);

  const latestBackgroundRun = recentTasks.find(
    (task) =>
      task.workspaceId === (current?.id ?? GLOBAL_WORKSPACE_ID) &&
      task.workspaceGeneration === (current?.product_data_generation ?? GLOBAL_WORKSPACE_ID) &&
      task.conversation.conversation_id === activeConvId &&
      task.run
  );
  const observedRun = useRef<{ revision: string; remaining: number; reading: boolean } | null>(
    null
  );
  useEffect(() => {
    const run = latestBackgroundRun?.run;
    if (!run || !latestBackgroundRun.hasConversation || run.status !== 'completed') {
      observedRun.current = null;
      return;
    }
    const scope = {
      workspaceId: latestBackgroundRun.workspaceId,
      workspaceGeneration: latestBackgroundRun.workspaceGeneration,
    };
    const revision = JSON.stringify([scope, run.conversation_id, run.run_id, run.updated_at]);
    // Run 可能早于正文确认。复用最近任务轮询，最多读三次，不重放输入。
    if (observedRun.current?.revision !== revision) {
      observedRun.current = { revision, remaining: 3, reading: false };
    }
    const observation = observedRun.current;
    if (observation.reading || !observation.remaining) return;
    observation.reading = true;
    observation.remaining -= 1;
    void useConversationStore
      .getState()
      .refreshBackgroundDialogue(scope, run)
      .then((ready) => {
        if (ready) observation.remaining = 0;
      })
      .finally(() => {
        observation.reading = false;
      });
  }, [latestBackgroundRun]);

  const reportWorkspaceSwitchFailure = (workspace: Workspace | undefined, error: unknown) => {
    const message = error instanceof Error ? error.message : String(error);
    const latest = useWorkspaceStore
      .getState()
      .workspaces.find((item) => item.id === workspace?.id);
    if (
      workspace &&
      workspaceIsRemote(workspace) &&
      latest?.product_data_generation === workspace.product_data_generation
    ) {
      openWorkspaceDialog('ssh', {
        workspaceId: workspace.id,
        workspaceGeneration: workspace.product_data_generation,
      });
      useToastStore
        .getState()
        .addToast('error', `远程工作空间尚未连接，请在原认证表单重新连接；原数据保留。${message}`);
    } else {
      useToastStore.getState().addToast('error', message);
    }
  };

  const openRecentTask = async (task: RecentTask) => {
    const epoch = useUiStore.getState().beginNavigation();
    const before = useWorkspaceStore.getState();
    const target = before.workspaces.find((workspace) => workspace.id === task.workspaceId);
    if (
      task.workspaceId !== GLOBAL_WORKSPACE_ID &&
      target?.product_data_generation !== task.workspaceGeneration
    ) {
      useToastStore.getState().addToast('error', '工作空间已变化，请重新选择任务');
      return;
    }
    try {
      const currentId = before.current?.id ?? GLOBAL_WORKSPACE_ID;
      const transition =
        currentId === task.workspaceId
          ? null
          : task.workspaceId === GLOBAL_WORKSPACE_ID
            ? before.exit()
            : before.switchTo(task.workspaceId, undefined, task.workspaceGeneration);
      if (transition) await transition;
      // Fenced switch 仅在原生接受后分离来源；先拒绝后继导航，再绑定新稿代次。
      if (useUiStore.getState().navigationEpoch !== epoch) return;
      const draftEpoch = useConversationStore.getState().newConversationEpoch;
      const actual = useWorkspaceStore.getState().current;
      if (
        useUiStore.getState().navigationEpoch !== epoch ||
        useConversationStore.getState().newConversationEpoch !== draftEpoch
      )
        return;
      if (
        (actual?.id ?? GLOBAL_WORKSPACE_ID) !== task.workspaceId ||
        (actual?.product_data_generation ?? GLOBAL_WORKSPACE_ID) !== task.workspaceGeneration ||
        useConversationStore.getState().workspaceId !== task.workspaceId
      )
        return;
      if (task.hasConversation !== false) {
        let opened = false;
        const openSelectedChat = () => {
          if (
            opened ||
            useUiStore.getState().navigationEpoch !== epoch ||
            useConversationStore.getState().newConversationEpoch !== draftEpoch
          )
            return;
          opened = true;
          useWorkspaceViewStore.getState().openChat();
        };
        const loading = loadConversation(
          task.conversation.conversation_id,
          undefined,
          false,
          openSelectedChat
        );
        if (
          !task.run &&
          useConversationStore.getState().loadingId === task.conversation.conversation_id
        )
          openSelectedChat();
        const projected = await loading;
        if (!projected) return;
        if (!task.run) {
          openSelectedChat();
          return;
        }
      }
      if (
        useUiStore.getState().navigationEpoch !== epoch ||
        useConversationStore.getState().newConversationEpoch !== draftEpoch
      )
        return;
      if (task.run) {
        await useTaskRuntimeStore
          .getState()
          .loadByRun(
            { workspaceId: task.workspaceId, workspaceGeneration: task.workspaceGeneration },
            task.run.run_id
          );
        if (
          useUiStore.getState().navigationEpoch !== epoch ||
          useConversationStore.getState().newConversationEpoch !== draftEpoch
        )
          return;
        const state = useTaskRuntimeStore.getState();
        if (state.historyError) throw new Error(state.historyError);
        const loaded = state.historySnapshot?.activeRun;
        if (
          state.selectedRunId !== task.run.run_id ||
          state.taskScope?.workspaceId !== task.workspaceId ||
          state.taskScope.workspaceGeneration !== task.workspaceGeneration ||
          loaded?.run_id !== task.run.run_id ||
          loaded.workspace_id !== task.workspaceId ||
          loaded.conversation_id !== task.conversation.conversation_id
        )
          throw new Error('原任务结果尚未载入或身份不匹配');
      }
      if (
        useUiStore.getState().navigationEpoch === epoch &&
        useConversationStore.getState().newConversationEpoch === draftEpoch
      ) {
        useWorkspaceViewStore.getState().openChat();
        if (task.run) useContextPaneStore.getState().openTasks();
      }
    } catch (error) {
      if (useUiStore.getState().navigationEpoch === epoch)
        if ((useWorkspaceStore.getState().current?.id ?? GLOBAL_WORKSPACE_ID) !== task.workspaceId)
          reportWorkspaceSwitchFailure(target, error);
        else
          useToastStore
            .getState()
            .addToast('error', error instanceof Error ? error.message : '打开任务失败');
    }
  };

  // Debounced search across all conversation content
  useEffect(() => {
    if (!searchQuery.trim()) {
      setSearchResults([]);
      return;
    }
    const requestScope = JSON.stringify([
      current?.id ?? GLOBAL_WORKSPACE_ID,
      current?.product_data_generation ?? GLOBAL_WORKSPACE_ID,
    ]);
    const controller = new AbortController();
    const timer = setTimeout(async () => {
      if (controller.signal.aborted) return;
      setIsSearching(true);
      try {
        const results = await conversationApi.search(
          workspaceIdForView(current?.id),
          searchQuery.trim()
        );
        if (!controller.signal.aborted) {
          setSearchResultScope(requestScope);
          setSearchResults(results);
        }
      } catch (e) {
        if (!controller.signal.aborted) {
          console.error('Search failed:', e);
          setSearchResults([]);
        }
      } finally {
        if (!controller.signal.aborted) {
          setIsSearching(false);
        }
      }
    }, 300);
    return () => {
      clearTimeout(timer);
      controller.abort();
    };
  }, [current?.id, current?.product_data_generation, searchQuery]);

  useEffect(() => {
    setRenamingSideId(null);
    setSideTitleDraft('');
  }, [current?.id]);

  useEffect(() => {
    if (
      isConvLoading ||
      !sideConversations.some(
        (conversation) => conversation.status === 'queued' || conversation.status === 'running'
      )
    ) {
      return;
    }
    const interval = window.setInterval(() => {
      void useConversationStore.getState().init(workspaceIdForView(current?.id));
    }, 1200);
    return () => window.clearInterval(interval);
  }, [current?.id, isConvLoading, sideConversations]);

  // Always filter workspace names; search results come from API when searching
  const filtered = searchQuery.trim()
    ? workspaces.filter((w) => w.name.toLowerCase().includes(searchQuery.toLowerCase()))
    : workspaces;
  const isSearchingContent = searchQuery.trim().length > 0;
  const visibleSearchResults =
    searchResultScope === currentSearchScope
      ? searchResults.filter(
          (conversation) =>
            !conversation.archived && !isSubagentSession(conversation.conversation_id)
        )
      : [];

  const handleSwitch = async (ws: Workspace) => {
    if (current?.id === ws.id) {
      // Already active — toggle expand
      setExpandedId(expandedId === ws.id ? null : ws.id);
      return;
    }
    const epoch = useUiStore.getState().beginNavigation();
    try {
      await switchTo(ws.id, undefined, ws.product_data_generation);
      const actual = useWorkspaceStore.getState().current;
      if (
        useUiStore.getState().navigationEpoch !== epoch ||
        actual?.id !== ws.id ||
        actual.product_data_generation !== ws.product_data_generation
      )
        return;
      setExpandedId(ws.id);
      useWorkspaceViewStore.getState().openChat();
    } catch (error) {
      if (useUiStore.getState().navigationEpoch !== epoch) return;
      reportWorkspaceSwitchFailure(ws, error);
    }
  };

  const handleDelete = async (id: string, e: React.MouseEvent) => {
    e.stopPropagation();
    if (!confirm('确定移除此工作空间及其本机会话数据？项目代码文件不会被删除。')) return;
    try {
      await deleteWorkspace(id);
      if (expandedId === id) setExpandedId(null);
    } catch (e) {
      console.error('Delete workspace failed:', e);
    }
  };

  const handleOpenFolder = async (e: React.MouseEvent, ws: Workspace) => {
    e.stopPropagation();
    try {
      await fileSystem.openPath(workspaceLocationLabel(ws));
    } catch (err) {
      console.error('Open folder failed:', err);
    }
  };

  const handleNewConversation = async (e: React.MouseEvent, ws: Workspace) => {
    e.stopPropagation();
    const epoch = useUiStore.getState().beginNavigation();
    try {
      if (current?.id !== ws.id) await switchTo(ws.id, undefined, ws.product_data_generation);
      const actual = useWorkspaceStore.getState().current;
      if (
        useUiStore.getState().navigationEpoch !== epoch ||
        actual?.id !== ws.id ||
        actual.product_data_generation !== ws.product_data_generation
      )
        return;
      useWorkspaceViewStore.getState().openChat();
      setExpandedId(ws.id);
      await startNewConversation();
    } catch (err) {
      if (useUiStore.getState().navigationEpoch === epoch) reportWorkspaceSwitchFailure(ws, err);
    }
  };

  const handleSelectConv = async (convId: string) => {
    const epoch = useUiStore.getState().beginNavigation();
    if (useConversationStore.getState().retainCurrentSelection(convId)) {
      useWorkspaceViewStore.getState().openChat();
      return;
    }
    let opened = false;
    const openProjectedChat = () => {
      if (opened || useUiStore.getState().navigationEpoch !== epoch) return;
      opened = true;
      useWorkspaceViewStore.getState().openChat();
    };
    const loading = loadConversation(convId, undefined, false, openProjectedChat);
    if (useConversationStore.getState().loadingId === convId) openProjectedChat();
    if (await loading) openProjectedChat();
  };

  const handleSearchResult = async (id: string, scope: string) => {
    const live = useWorkspaceStore.getState().current;
    if (
      scope !==
      JSON.stringify([
        live?.id ?? GLOBAL_WORKSPACE_ID,
        live?.product_data_generation ?? GLOBAL_WORKSPACE_ID,
      ])
    )
      return;
    await handleSelectConv(id);
  };

  const handleArchiveConversation = async (id: string, e: React.MouseEvent) => {
    e.stopPropagation();
    try {
      await archiveConversation(id);
    } catch (error) {
      console.error('Archive conversation failed:', error);
    }
  };

  const handleArchiveRecentTask = async (task: RecentTask, e: React.MouseEvent) => {
    e.stopPropagation();
    if (task.hasConversation === false) return;
    try {
      const activeWorkspaceId = workspaceIdForView(useWorkspaceStore.getState().current?.id);
      if (activeWorkspaceId === task.workspaceId) {
        await archiveConversation(task.conversation.conversation_id);
      } else {
        await conversationApi.setArchived(
          task.workspaceId,
          task.conversation.conversation_id,
          true
        );
      }
      setRecentTitleRefresh((revision) => revision + 1);
    } catch (error) {
      useToastStore.getState().addToast('error', `归档会话失败：${errorMessage(error)}`);
    }
  };

  const handleDeleteSideConversation = async (
    id: string,
    title: string,
    event: React.MouseEvent
  ) => {
    event.stopPropagation();
    if (!confirm(`确定删除支线对话“${title}”？主对话不会被删除。`)) return;
    try {
      await deleteConversation(id);
      await useConversationStore.getState().init(workspaceIdForView(current?.id));
    } catch (error) {
      console.error('Delete Side Conversation failed:', error);
    }
  };

  const startRenamingSideConversation = (id: string, title: string, event: React.MouseEvent) => {
    event.stopPropagation();
    setRenamingSideId(id);
    setSideTitleDraft(title);
  };

  const commitSideConversationTitle = async (id: string) => {
    const title = sideTitleDraft.trim();
    if (!title || isRenamingSide) {
      if (!title) setRenamingSideId(null);
      return;
    }
    setIsRenamingSide(true);
    try {
      await renameConversation(id, title);
      setRenamingSideId(null);
      setSideTitleDraft('');
    } catch (error) {
      console.error('Rename Side Conversation failed:', error);
    } finally {
      setIsRenamingSide(false);
    }
  };

  const handleRetrySideConversation = async (id: string, event: React.MouseEvent) => {
    event.stopPropagation();
    try {
      await retrySideConversation(id);
    } catch (error) {
      console.error('Retry Side Conversation failed:', error);
    }
  };

  // Conversations are loaded from the active workspace-scoped store after switchWorkspace.
  const sideConversationIds = new Set(
    sideConversations.map((conversation) => conversation.conversation_id)
  );
  const filteredConversations = conversations.filter(
    (conversation) =>
      !conversation.archived &&
      !sideConversationIds.has(conversation.id) &&
      !isSubagentSession(conversation.id)
  );
  const visibleConvs = current ? filteredConversations : [];

  return (
    <div className="flex h-full flex-col bg-[var(--bg-sidebar)] text-[var(--text-secondary)]">
      {/* Brand Header */}
      <div className="flex h-14 items-center justify-between px-4">
        <div className="flex items-center gap-2">
          <BrandIcon size="md" />
          <span
            className="text-sm font-semibold tracking-tight text-[var(--text-primary)]"
            title="Echo /ˈɛk.oʊ/"
          >
            Echo
          </span>
        </div>
        <button
          onClick={toggleTheme}
          className="rounded-md p-1.5 text-[var(--text-tertiary)] transition-colors hover:bg-[var(--bg-sidebar-hover)] hover:text-[var(--text-primary)]"
          title={theme === 'dark' ? '浅色模式' : '深色模式'}
        >
          {theme === 'dark' ? <Sun size={14} /> : <Moon size={14} />}
        </button>
      </div>

      {/* New Task + Search */}
      <div className="space-y-2 px-3 pb-4">
        <button
          type="button"
          onClick={onNewTask}
          aria-keyshortcuts="Control+Shift+O Meta+Shift+O"
          disabled={isWorkspaceLoading}
          title={isWorkspaceLoading ? '工作空间正在切换，请稍候' : '在当前工作空间新建任务'}
          className="disabled:cursor-wait disabled:opacity-60 flex h-10 w-full items-center justify-start gap-2.5 rounded-xl bg-[var(--bg-sidebar-active)] px-3 text-sm font-medium text-[var(--text-primary)] transition-colors hover:bg-[var(--bg-sidebar-hover)]"
        >
          {isWorkspaceLoading ? <Loader2 size={16} className="animate-spin" /> : <Plus size={16} />}
          新建任务
        </button>

        {workspaces.length > 0 && (
          <div className="flex h-9 items-center gap-2 rounded-lg border border-transparent bg-[var(--bg-hover)] px-3 transition-colors focus-within:border-[var(--border-focus)]">
            <Search size={13} className="shrink-0 text-[var(--text-tertiary)]" />
            <input
              ref={searchInputRef}
              value={searchQuery}
              onChange={(e) => setSearchQuery(e.target.value)}
              placeholder="搜索任务或工作空间"
              aria-label="搜索任务或工作空间"
              className="flex-1 bg-transparent text-xs text-[var(--text-primary)] outline-none placeholder:text-[var(--text-tertiary)]"
            />
            {searchQuery && (
              <button
                type="button"
                aria-label="清除搜索"
                onClick={() => {
                  setSearchQuery('');
                  searchInputRef.current?.focus();
                }}
                className="shrink-0 rounded-md p-0.5 text-[var(--text-tertiary)] hover:text-[var(--text-primary)]"
              >
                <X size={12} />
              </button>
            )}
          </div>
        )}
      </div>

      <nav aria-label="后台服务" className="space-y-0.5 px-3 pb-3">
        <button
          type="button"
          onClick={() => setActiveSettingsTab('channels')}
          className="flex h-8 w-full items-center gap-2.5 rounded-lg px-3 text-[13px] hover:bg-[var(--bg-sidebar-hover)]"
        >
          <MessagesSquare size={15} />
          IM 渠道
        </button>
        <button
          type="button"
          onClick={() => setActiveSettingsTab('scheduler')}
          className="flex h-8 w-full items-center gap-2.5 rounded-lg px-3 text-[13px] hover:bg-[var(--bg-sidebar-hover)]"
        >
          <CalendarClock size={15} />
          定时任务
        </button>
      </nav>

      {/* Search Results — conversation content matches */}
      {isSearchingContent && (
        <div className="border-b border-[var(--border-primary)] px-2 pb-2">
          <div className="px-1 py-1 text-xs font-semibold uppercase text-[var(--text-tertiary)]">
            搜索结果 ({visibleSearchResults.length})
          </div>
          {isSearching && (
            <div className="flex items-center gap-2 px-2 py-3">
              <Loader2 size={12} className="animate-spin text-[var(--text-tertiary)]" />
              <span className="text-xs text-[var(--text-tertiary)]">搜索中...</span>
            </div>
          )}
          {!isSearching && visibleSearchResults.length === 0 && (
            <div className="px-2 py-3 text-center">
              <Search size={16} className="mx-auto mb-1 text-[var(--text-tertiary)]" />
              <p className="text-xs text-[var(--text-tertiary)]">未找到匹配的对话</p>
            </div>
          )}
          {!isSearching &&
            visibleSearchResults.map((conv) => (
              <div
                key={conv.conversation_id}
                role="button"
                tabIndex={0}
                className="cursor-pointer rounded-md px-2 py-2 text-[13px] transition-colors hover:bg-[var(--bg-hover)]"
                onClick={() => void handleSearchResult(conv.conversation_id, searchResultScope)}
                onKeyDown={(event) => {
                  if (event.key === 'Enter' || event.key === ' ') {
                    event.preventDefault();
                    void handleSearchResult(conv.conversation_id, searchResultScope);
                  }
                }}
              >
                <div className="flex items-center gap-1.5">
                  <MessageSquare size={11} className="shrink-0 text-[var(--accent)]" />
                  <span className="truncate font-medium text-[var(--text-primary)]">
                    {conv.title || '新对话'}
                  </span>
                </div>
                <div className="mt-0.5 flex items-center gap-2 text-xs text-[var(--text-tertiary)] pl-[17px]">
                  <span>{new Date(conv.updated_at).toLocaleDateString()}</span>
                </div>
              </div>
            ))}
        </div>
      )}

      {/* Task (Workspace) List — expandable with conversations */}
      <div className="flex-1 overflow-y-auto px-2 pb-2">
        {!isSearchingContent && (
          <section aria-label="最近任务" className="mb-3">
            <div className="flex items-center justify-between px-3 pb-2 text-[11px] font-medium text-[var(--text-tertiary)]">
              <h2 className="flex-1">
                <button
                  type="button"
                  aria-expanded={recentExpanded}
                  aria-controls={recentListId}
                  onClick={() => setRecentExpanded((expanded) => !expanded)}
                  className="flex min-h-7 w-full items-center justify-between gap-2 text-left hover:text-[var(--text-primary)]"
                >
                  最近任务
                  {recentExpanded ? (
                    <ChevronDown size={12} aria-hidden="true" />
                  ) : (
                    <ChevronRight size={12} aria-hidden="true" />
                  )}
                </button>
              </h2>
              {recentLoading && (
                <Loader2 size={12} className="animate-spin" aria-label="读取最近任务" />
              )}
            </div>
            <div id={recentListId} hidden={!recentExpanded}>
              {recentTasks.slice(0, recentVisibleCount).map((task) => (
                <ConversationTitleButton
                  key={`${task.workspaceId}:${task.workspaceGeneration}:${task.run?.run_id ?? task.conversation.conversation_id}`}
                  onOpen={() => void openRecentTask(task)}
                  label={`打开任务 ${task.conversation.title || '新任务'}，${task.workspaceName}`}
                  title={task.conversation.title || ''}
                  tooltip={`${task.conversation.title || '新任务'} · ${task.workspaceName}`}
                  onRename={
                    task.run
                      ? undefined
                      : async (title) => {
                          await renameConversation(task.conversation.conversation_id, title, {
                            workspaceId: task.workspaceId,
                            workspaceGeneration: task.workspaceGeneration,
                          });
                          setRecentTasks((rows) =>
                            rows.map((row) =>
                              row.workspaceId === task.workspaceId &&
                              row.workspaceGeneration === task.workspaceGeneration &&
                              row.conversation.conversation_id === task.conversation.conversation_id
                                ? { ...row, conversation: { ...row.conversation, title } }
                                : row
                            )
                          );
                          setRecentTitleRefresh((revision) => revision + 1);
                        }
                  }
                  onArchive={
                    task.hasConversation !== false
                      ? (event) => void handleArchiveRecentTask(task, event)
                      : undefined
                  }
                  archiveLabel={`归档任务 ${task.conversation.title || '新任务'}，${task.workspaceName}`}
                  className={`group flex min-h-8 w-full items-center gap-2.5 rounded-lg px-3 py-1.5 pr-9 text-left text-[13px] transition-colors hover:bg-[var(--bg-sidebar-hover)] focus-visible:bg-[var(--bg-sidebar-hover)] ${activeConvId === task.conversation.conversation_id && (current?.id ?? GLOBAL_WORKSPACE_ID) === task.workspaceId ? 'font-medium text-[var(--text-primary)]' : ''}`}
                >
                  <MessageSquare size={13} className="shrink-0 text-[var(--text-tertiary)]" />
                  <span className="min-w-0 flex-1">
                    <span className="block truncate">{task.conversation.title || '新任务'}</span>
                    {task.run && (
                      <span className="block text-[10px] text-[var(--text-tertiary)]">
                        {taskRunSourceLabel(task.run)} · {RUN_STATUS_LABEL[task.run.status]}
                      </span>
                    )}
                  </span>
                  <span className="max-w-[56px] shrink-0 truncate text-[10px] text-[var(--text-tertiary)]">
                    {task.workspaceName}
                  </span>
                </ConversationTitleButton>
              ))}
              {!recentLoading && recentTasks.length === 0 && (
                <p className="px-3 py-2 text-xs text-[var(--text-tertiary)]">从一个新任务开始</p>
              )}
              {recentError && (
                <p role="status" className="px-3 py-2 text-xs text-[var(--color-warning-text)]">
                  {recentError}
                </p>
              )}
              {(recentHasMoreRuns ||
                recentTasks.length > recentVisibleCount ||
                recentWorkspaceCount < recentScopes.length) && (
                <button
                  type="button"
                  disabled={recentLoading}
                  onClick={() => {
                    setRecentVisibleCount((count) => count + 8);
                    setRecentWorkspaceCount((count) => count + WORKSPACE_BATCH);
                    setRecentRunPages((count) => count + 1);
                  }}
                  className="px-3 py-2 text-xs text-[var(--text-tertiary)] hover:text-[var(--text-primary)]"
                >
                  查看更多任务
                </button>
              )}
            </div>
          </section>
        )}
        <div className="flex items-center justify-between px-3 pb-2 text-[11px] font-medium text-[var(--text-tertiary)]">
          <h2>工作空间</h2>
          <button
            type="button"
            onClick={() => openWorkspaceDialog()}
            aria-label="添加工作空间"
            title="添加工作空间"
            className="rounded-md p-1 hover:bg-[var(--bg-sidebar-hover)]"
          >
            <Plus size={13} />
          </button>
        </div>
        {filtered.length === 0 && !searchQuery && (
          <div className="px-3 py-8 text-center">
            <FolderOpen size={24} className="mx-auto mb-2 text-[var(--text-tertiary)]" />
            <p className="text-xs text-[var(--text-tertiary)]">还没有工作空间</p>
          </div>
        )}

        {filtered.length === 0 && searchQuery && (
          <div className="px-3 py-8 text-center">
            <Search size={24} className="mx-auto mb-2 text-[var(--text-tertiary)]" />
            <p className="text-xs text-[var(--text-tertiary)]">
              没有找到 &quot;{searchQuery}&quot;
            </p>
          </div>
        )}

        {filtered.map((ws) => {
          const isActive = current?.id === ws.id;
          const isExpanded = expandedId === ws.id && isActive;
          return (
            <div key={ws.id} className="mb-0.5">
              {/* Workspace row */}
              <div
                role="button"
                tabIndex={0}
                aria-label={`打开工作空间 ${ws.name}`}
                aria-current={isActive ? 'page' : undefined}
                className={`group relative cursor-pointer rounded-md transition-colors hover:bg-[var(--bg-sidebar-hover)] focus-within:bg-[var(--bg-sidebar-hover)]
                  ${
                    isActive
                      ? 'font-medium text-[var(--text-primary)]'
                      : 'hover:bg-[var(--bg-sidebar-hover)]'
                  }`}
                onClick={() => handleSwitch(ws)}
                onKeyDown={(event) => {
                  if (event.target !== event.currentTarget) return;
                  if (event.key === 'Enter' || event.key === ' ') {
                    event.preventDefault();
                    handleSwitch(ws);
                  }
                }}
              >
                <div className="flex h-9 items-center gap-2 px-3">
                  {/* Expand arrow */}
                  {isActive ? (
                    isExpanded ? (
                      <ChevronDown size={13} className="shrink-0 text-[var(--text-tertiary)]" />
                    ) : (
                      <ChevronRight size={13} className="shrink-0 text-[var(--text-tertiary)]" />
                    )
                  ) : workspaceIsRemote(ws) ? (
                    <Server size={14} className="shrink-0" />
                  ) : (
                    <FolderOpen size={14} className="shrink-0" />
                  )}

                  <div
                    className={`min-w-0 flex-1 truncate text-sm ${isActive ? 'font-medium' : ''}`}
                    title={workspaceLocationLabel(ws)}
                  >
                    {ws.name}
                  </div>

                  <div className="flex shrink-0 items-center gap-0.5 opacity-0 group-hover:opacity-100 group-focus-within:opacity-100 transition-opacity">
                    <button
                      onClick={(e) => handleNewConversation(e, ws)}
                      className="rounded-md p-1 text-[var(--text-tertiary)] transition-colors hover:text-[var(--accent)]"
                      title="新建会话"
                    >
                      <Plus size={12} />
                    </button>
                    {!workspaceIsRemote(ws) && (
                      <button
                        onClick={(e) => handleOpenFolder(e, ws)}
                        className="rounded-md p-1 text-[var(--text-tertiary)] transition-colors hover:text-[var(--text-primary)]"
                        title="打开文件夹"
                      >
                        <FolderOpen size={12} />
                      </button>
                    )}
                    <button
                      onClick={(e) => handleDelete(ws.id, e)}
                      className="rounded-md p-1 text-[var(--text-tertiary)] transition-colors hover:text-[var(--color-error)]"
                      title="删除"
                    >
                      <Trash2 size={12} />
                    </button>
                  </div>
                </div>
              </div>

              {/* Expanded conversations */}
              {isExpanded && (
                <div className="ml-7 pb-1">
                  {isConvLoading && visibleConvs.length === 0 && (
                    <div className="flex items-center gap-2 py-2 px-1">
                      <Loader2 size={12} className="animate-spin text-[var(--text-tertiary)]" />
                      <span className="text-xs text-[var(--text-tertiary)]">加载中...</span>
                    </div>
                  )}

                  {!isConvLoading && visibleConvs.length === 0 && (
                    <div className="py-2 px-1 text-xs text-[var(--text-tertiary)]">
                      暂无对话，开始聊天吧
                    </div>
                  )}

                  {visibleConvs.map((conv) => {
                    const children = sideConversations.filter(
                      (entry) => entry.parent_conversation_id === conv.id
                    );
                    return (
                      <div key={conv.id}>
                        <div
                          aria-current={activeConvId === conv.id ? 'page' : undefined}
                          className={`group relative rounded-md text-[13px] transition-colors hover:bg-[var(--bg-hover)] focus-within:bg-[var(--bg-hover)]
                            ${
                              activeConvId === conv.id
                                ? 'font-medium text-[var(--text-primary)]'
                                : 'text-[var(--text-secondary)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]'
                            }`}
                        >
                          <ConversationTitleButton
                            title={conv.title}
                            label={`打开会话 ${conv.title || '新对话'}`}
                            className="block w-full cursor-pointer px-2 py-1.5 pr-16 text-left"
                            onOpen={() => void handleSelectConv(conv.id)}
                            onRename={(title) =>
                              renameConversation(conv.id, title, productDataScope(ws))
                            }
                          >
                            <div className="flex min-w-0 items-center gap-1.5">
                              <MessageSquare
                                size={11}
                                className="shrink-0 text-[var(--text-tertiary)]"
                              />
                              <span className="min-w-0 flex-1 truncate">
                                {conv.title || '新对话'}
                              </span>
                            </div>
                          </ConversationTitleButton>
                          <div className="absolute right-1 top-1/2 flex -translate-y-1/2 items-center gap-0.5 opacity-0 transition-opacity group-hover:opacity-100 group-focus-within:opacity-100 focus-within:opacity-100">
                            <button
                              type="button"
                              onClick={(e) => {
                                e.stopPropagation();
                                setCheckpointTarget({
                                  workspaceId: ws.id,
                                  conversationId: conv.id,
                                  title: conv.title || '新对话',
                                });
                              }}
                              className="rounded p-1 text-[var(--text-tertiary)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
                              title="会话检查点"
                              aria-label={`会话检查点 ${conv.title || '新对话'}`}
                            >
                              <History size={11} />
                            </button>
                            <button
                              type="button"
                              onClick={(e) => handleArchiveConversation(conv.id, e)}
                              className="rounded p-1 text-[var(--text-tertiary)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
                              title="归档会话"
                              aria-label={`归档会话 ${conv.title || '新对话'}`}
                            >
                              <Archive size={11} />
                            </button>
                          </div>
                        </div>
                        {children.map((child) => {
                          return (
                            <div
                              key={child.conversation_id}
                              className={`group relative ml-3 rounded-md border-l border-[var(--border-secondary)] pl-1 text-xs transition-colors hover:bg-[var(--bg-hover)] focus-within:bg-[var(--bg-hover)] ${
                                activeConvId === child.conversation_id
                                  ? 'font-medium text-[var(--text-primary)]'
                                  : 'text-[var(--text-tertiary)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]'
                              }`}
                            >
                              {renamingSideId === child.conversation_id ? (
                                <input
                                  autoFocus
                                  value={sideTitleDraft}
                                  maxLength={160}
                                  disabled={isRenamingSide}
                                  onClick={(event) => event.stopPropagation()}
                                  onChange={(event) => setSideTitleDraft(event.target.value)}
                                  onBlur={() =>
                                    void commitSideConversationTitle(child.conversation_id)
                                  }
                                  onKeyDown={(event) => {
                                    event.stopPropagation();
                                    if (event.key === 'Enter') {
                                      event.preventDefault();
                                      void commitSideConversationTitle(child.conversation_id);
                                    } else if (event.key === 'Escape') {
                                      setRenamingSideId(null);
                                      setSideTitleDraft('');
                                    }
                                  }}
                                  aria-label={`重命名支线对话 ${child.title}`}
                                  className="mx-2 my-1 h-6 w-[calc(100%_-_1rem)] rounded border border-[var(--accent)] bg-[var(--bg-primary)] px-1.5 text-xs text-[var(--text-primary)] outline-none disabled:opacity-60"
                                />
                              ) : (
                                <>
                                  <button
                                    type="button"
                                    onClick={(event) => {
                                      event.stopPropagation();
                                      if (!child.degraded)
                                        void handleSelectConv(child.conversation_id);
                                    }}
                                    disabled={child.degraded}
                                    className={`flex min-h-7 w-full items-center gap-1.5 px-2 text-left disabled:cursor-not-allowed ${child.launch_error ? 'pr-16' : 'pr-12'}`}
                                    aria-label={`打开支线对话 ${child.title}`}
                                  >
                                    <GitFork size={10} className="shrink-0 text-[var(--accent)]" />
                                    <span className="min-w-0 flex-1 truncate">{child.title}</span>
                                    <span
                                      className={`shrink-0 text-[11px] ${child.status === 'failed' || child.status === 'degraded' ? 'text-[var(--color-error)]' : 'text-[var(--text-tertiary)]'}`}
                                    >
                                      {SIDE_STATUS_LABEL[child.status]}
                                    </span>
                                    {child.unread_count > 0 &&
                                      activeConvId !== child.conversation_id && (
                                        <span
                                          className="min-w-3 shrink-0 rounded-full bg-[var(--accent)] px-1 text-center text-[8px] leading-3 text-white"
                                          aria-label={`${child.unread_count} 条未读更新`}
                                        >
                                          {child.unread_count > 9 ? '9+' : child.unread_count}
                                        </span>
                                      )}
                                  </button>
                                  <div className="absolute right-1 top-1/2 flex -translate-y-1/2 items-center opacity-0 transition-opacity group-hover:opacity-100 group-focus-within:opacity-100 focus-within:opacity-100">
                                    {child.launch_error && (
                                      <button
                                        type="button"
                                        onClick={(event) =>
                                          void handleRetrySideConversation(
                                            child.conversation_id,
                                            event
                                          )
                                        }
                                        className="flex h-5 w-5 items-center justify-center rounded text-[var(--color-error)] hover:bg-[var(--bg-hover)]"
                                        title={`重试支线首轮：${child.launch_error}`}
                                        aria-label={`重试支线对话 ${child.title}`}
                                      >
                                        <RefreshCw size={10} />
                                      </button>
                                    )}
                                    {!child.degraded && (
                                      <button
                                        type="button"
                                        onClick={(event) =>
                                          startRenamingSideConversation(
                                            child.conversation_id,
                                            child.title,
                                            event
                                          )
                                        }
                                        className="flex h-5 w-5 items-center justify-center rounded text-[var(--text-tertiary)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
                                        title="重命名支线对话"
                                        aria-label={`重命名支线对话 ${child.title}`}
                                      >
                                        <Pencil size={10} />
                                      </button>
                                    )}
                                    <button
                                      type="button"
                                      onClick={(event) =>
                                        void handleDeleteSideConversation(
                                          child.conversation_id,
                                          child.title,
                                          event
                                        )
                                      }
                                      className="flex h-5 w-5 items-center justify-center rounded text-[var(--text-tertiary)] hover:bg-[var(--bg-hover)] hover:text-[var(--color-error)]"
                                      title="删除支线对话"
                                      aria-label={`删除支线对话 ${child.title}`}
                                    >
                                      <Trash2 size={10} />
                                    </button>
                                  </div>
                                </>
                              )}
                            </div>
                          );
                        })}
                      </div>
                    );
                  })}
                  {conversationListNextOffset !== null && (
                    <button
                      type="button"
                      disabled={loadingMoreConversations}
                      onClick={() => void loadMoreConversations()}
                      className="w-full px-2 py-2 text-left text-xs text-[var(--text-tertiary)] hover:text-[var(--text-primary)] disabled:opacity-60"
                    >
                      {loadingMoreConversations ? '加载中...' : '查看更多对话'}
                    </button>
                  )}
                </div>
              )}
            </div>
          );
        })}
      </div>

      {/* Bottom actions */}
      <div className="space-y-1 border-t border-[var(--border-primary)] px-3 py-3">
        <button
          onClick={toggleTerminal}
          className="flex w-full items-center gap-2.5 rounded-lg px-3 py-2 text-sm font-medium text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-sidebar-hover)] hover:text-[var(--text-primary)]"
        >
          <Terminal size={14} />
          终端
        </button>
        <button
          onClick={openSettings}
          className="flex w-full items-center gap-2.5 rounded-lg px-3 py-2 text-sm font-medium text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-sidebar-hover)] hover:text-[var(--text-primary)]"
        >
          <Settings size={14} />
          设置
        </button>
      </div>
      {checkpointTarget && (
        <CheckpointDialog
          workspaceId={checkpointTarget.workspaceId}
          conversationId={checkpointTarget.conversationId}
          conversationTitle={checkpointTarget.title}
          onClose={() => setCheckpointTarget(null)}
        />
      )}
    </div>
  );
}

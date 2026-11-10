import { create } from 'zustand';
import { LEFT_SIDEBAR_WIDTH } from '../lib/layoutMetrics';

export type SubagentPaneTarget = {
  kind: 'subagent';
  runId: string;
  subagentRunId: string;
};

/**
 * 绑定范围的任务定位请求。
 *
 * 只保存"要打开哪一项"的选择，不携带任务数据；范围与 run 一并带上，迟到的
 * 定位不会命中另一个工作区或另一个 run 的同名任务。
 */
export type TasksPaneFocus = {
  workspaceId: string;
  workspaceGeneration: string;
  runId: string;
  taskId: string;
};

export type ContextPaneTarget =
  | { kind: 'tasks'; focus?: TasksPaneFocus | null }
  | { kind: 'browser' }
  | { kind: 'files' }
  | SubagentPaneTarget;

interface ContextPaneState {
  target: ContextPaneTarget | null;
  returnTarget: SubagentPaneTarget | null;
  width: number;
  openTasks: () => void;
  /** 打开任务面板并定位到指定任务；缺失时由任务面板给出提示。 */
  openTask: (focus: TasksPaneFocus) => void;
  /** 定位已消费：保留面板与导航，清掉一次性请求。 */
  consumeTaskFocus: () => void;
  openBrowser: () => void;
  openFiles: () => void;
  openSubagent: (runId: string, subagentRunId: string) => void;
  close: () => void;
  reset: () => void;
  setWidth: (width: number) => void;
}

function storageWidth(): number | null {
  if (typeof window === 'undefined') return null;
  try {
    const stored = Number.parseInt(localStorage.getItem('eko-context-pane-width') ?? '', 10);
    return Number.isFinite(stored) ? stored : null;
  } catch {
    return null;
  }
}

function initialWidth(): number {
  return boundContextPaneWidth(storageWidth() ?? 520);
}

export function boundContextPaneWidth(width: number): number {
  return Math.min(760, Math.max(380, width));
}

export function contextPaneWidthForViewport(
  preferredWidth: number,
  viewportWidth: number,
  leftSidebarOpen: boolean
): number {
  const bounded = boundContextPaneWidth(preferredWidth);
  if (viewportWidth < 1280) return Math.min(bounded, Math.floor(viewportWidth * 0.94));

  const leftSidebarWidth = leftSidebarOpen ? LEFT_SIDEBAR_WIDTH : 0;
  const available = viewportWidth - leftSidebarWidth - 520;
  return Math.max(380, Math.min(bounded, available));
}

function contextualToolTarget(
  state: ContextPaneState,
  target: Extract<ContextPaneTarget, { kind: 'browser' | 'files' }>
): Partial<ContextPaneState> {
  const returnTarget = state.target?.kind === 'subagent' ? state.target : state.returnTarget;
  return { target, returnTarget };
}

export const useContextPaneStore = create<ContextPaneState>((set) => ({
  target: null,
  returnTarget: null,
  width: initialWidth(),
  openTasks: () => set({ target: { kind: 'tasks' }, returnTarget: null }),
  openTask: (focus) => set({ target: { kind: 'tasks', focus }, returnTarget: null }),
  consumeTaskFocus: () =>
    set((state) =>
      state.target?.kind === 'tasks' && state.target.focus
        ? { target: { kind: 'tasks', focus: null } }
        : {}
    ),
  openBrowser: () => set((state) => contextualToolTarget(state, { kind: 'browser' })),
  openFiles: () => set((state) => contextualToolTarget(state, { kind: 'files' })),
  openSubagent: (runId, subagentRunId) =>
    set({ target: { kind: 'subagent', runId, subagentRunId }, returnTarget: null }),
  close: () =>
    set((state) =>
      state.returnTarget
        ? { target: state.returnTarget, returnTarget: null }
        : { target: null, returnTarget: null }
    ),
  reset: () => set({ target: null, returnTarget: null }),
  setWidth: (width) => {
    const bounded = boundContextPaneWidth(width);
    try {
      localStorage.setItem('eko-context-pane-width', String(bounded));
    } catch {
      // The in-memory preference still applies when storage is unavailable.
    }
    set({ width: bounded });
  },
}));

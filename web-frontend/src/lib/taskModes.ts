import type { Workspace } from '../api/endpoints';
import type { BuiltinTaskMode } from '../generated/BuiltinTaskMode';
import type { TaskMode } from '../generated/TaskMode';
import { productDataScope, productDataScopeKey } from './productDataScope';
import { BUILTIN_MODES } from './workspaceKinds';

export const emptyMode: TaskMode = {
  name: '',
  prompt: '',
  skills: [],
  mcp: [],
  plugins: [],
  hooks: [],
  tools: [],
};

export function builtinMode(builtin: BuiltinTaskMode, label: string): TaskMode {
  return { ...emptyMode, builtin, name: label };
}

// 旧工作空间可能只保存了类型字符串，或使用 data 作为数据分析的别名。
export function defaultMode(workspace: Workspace | null) {
  const kind = workspace?.kind;
  const id = workspace === null ? 'general' : typeof kind === 'string' ? kind : kind?.type;
  return BUILTIN_MODES.find(({ builtin }) => builtin === (id === 'data' ? 'data_analysis' : id));
}

export function modeStorageKey(workspace: Workspace | null) {
  return 'echo.task-modes.v1.' + productDataScopeKey(productDataScope(workspace));
}

export type ModeTarget = { storageKey: string; conversationId: string | null; epoch: number };

export function sameModeTarget(a: ModeTarget | null | undefined, b: ModeTarget) {
  return (
    a?.storageKey === b.storageKey && a.conversationId === b.conversationId && a.epoch === b.epoch
  );
}

const capabilityKeys = ['skills', 'mcp', 'plugins', 'hooks', 'tools'] as const;

export function savedModes(key: string): TaskMode[] | null {
  try {
    const data: unknown = JSON.parse(localStorage.getItem(key) ?? '[]');
    if (
      !Array.isArray(data) ||
      !data.every(
        (item) =>
          item &&
          item.builtin === undefined &&
          typeof item.name === 'string' &&
          item.name.trim() &&
          typeof item.prompt === 'string' &&
          capabilityKeys.every(
            (k) => Array.isArray(item[k]) && item[k].every((v: unknown) => typeof v === 'string')
          )
      )
    )
      return null;
    return data;
  } catch {
    return null;
  }
}

export function saveMode(
  key: string,
  modes: TaskMode[],
  initial: TaskMode | null,
  value: TaskMode | null
) {
  if (JSON.stringify(savedModes(key)) !== JSON.stringify(modes)) {
    throw new Error('模式列表已变化，请重新打开模式设置后再试');
  }
  const updated = initial
    ? modes.flatMap((item) => (item.name !== initial.name ? [item] : value ? [value] : []))
    : [...modes, ...(value ? [value] : [])];
  try {
    localStorage.setItem(key, JSON.stringify(updated));
  } catch {
    throw new Error('保存失败，请检查本机存储空间和权限');
  }
  return updated;
}

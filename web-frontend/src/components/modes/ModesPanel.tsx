import { Layers3, Pencil, Plus } from 'lucide-react';
import { useState } from 'react';
import type { Workspace } from '../../api/endpoints';
import type { TaskMode } from '../../generated/TaskMode';
import {
  defaultMode,
  modeStorageKey,
  sameModeTarget,
  savedModes,
  saveMode,
} from '../../lib/taskModes';
import { BUILTIN_MODES } from '../../lib/workspaceKinds';
import { useConversationStore } from '../../stores/conversationStore';
import { useUiStore } from '../../stores/uiStore';
import { useWorkspaceStore } from '../../stores/workspaceStore';
import { TaskModeEditor } from './TaskModeEditor';

export function ModesPanel() {
  const workspace = useWorkspaceStore((state) => state.current);
  const switching = useWorkspaceStore((state) => state.isLoading);
  const storageKey = modeStorageKey(workspace);
  if (switching) return <p role="status">正在切换工作空间…</p>;
  // 工作空间或数据代际变化时销毁编辑草稿和能力列表。
  return <WorkspaceModes key={storageKey} workspace={workspace} storageKey={storageKey} />;
}

function WorkspaceModes({
  workspace,
  storageKey,
}: {
  workspace: Workspace | null;
  storageKey: string;
}) {
  const [modes, setModes] = useState(() => savedModes(storageKey));
  const [editing, setEditing] = useState<TaskMode | null | undefined>();
  const creationTarget = useUiStore((state) => state.modeCreationTarget);
  const conversationId = useConversationStore((state) => state.activeId);
  const epoch = useConversationStore((state) => state.newConversationEpoch);
  const fromTask = sameModeTarget(creationTarget, { storageKey, conversationId, epoch });
  const workspaceMode = defaultMode(workspace);

  function backToList() {
    setEditing(undefined);
    if (creationTarget) useUiStore.getState().setActiveSettingsTab('modes');
  }

  if (modes && (fromTask || editing !== undefined)) {
    const initial = editing ?? null;
    const save = (value: TaskMode | null) => {
      const updated = saveMode(storageKey, modes, initial, value);
      setModes(updated);
      const ui = useUiStore.getState();
      if (fromTask && creationTarget && value) {
        useUiStore.setState({ taskModeSelection: { target: creationTarget, mode: value } });
        ui.closeSettings();
        return;
      }
      const selection = ui.taskModeSelection;
      if (
        initial &&
        selection?.target.storageKey === storageKey &&
        !selection.mode.builtin &&
        selection.mode.name === initial.name
      ) {
        useUiStore.setState({ taskModeSelection: value ? { ...selection, mode: value } : null });
      }
      backToList();
    };
    return (
      <TaskModeEditor
        workspace={workspace}
        initial={initial}
        modes={modes}
        applyOnSave={fromTask}
        onClose={backToList}
        onSave={save}
      />
    );
  }

  return (
    <div className="space-y-6 text-[var(--text-primary)]">
      <section aria-label="自定义模式">
        <div className="settings-panel-toolbar mb-3 flex flex-wrap items-center justify-between gap-3">
          <div className="min-w-0">
            <h2>自定义模式</h2>
            <p className="mt-1 break-all text-xs text-[var(--text-secondary)]">
              保存在本机 · {workspace?.name ?? '未分组任务'}
            </p>
          </div>
          <button
            type="button"
            className="btn btn-primary"
            disabled={!modes}
            onClick={() => setEditing(null)}
          >
            <Plus size={15} aria-hidden />
            新建模式
          </button>
        </div>
        {modes === null ? (
          <div
            role="alert"
            className="flex flex-wrap items-center gap-3 text-sm text-[var(--color-error)]"
          >
            无法读取自定义模式，请检查本机存储。
            <button type="button" className="btn" onClick={() => setModes(savedModes(storageKey))}>
              重试
            </button>
          </div>
        ) : modes.length === 0 ? (
          <p className="rounded-xl border border-dashed border-[var(--border-primary)] px-4 py-5 text-sm text-[var(--text-secondary)]">
            还没有自定义模式。可以将常用提示词、技能和工具保存为一个模式。
          </p>
        ) : (
          <ul className="divide-y divide-[var(--border-secondary)] rounded-xl border border-[var(--border-secondary)]">
            {modes.map((mode) => (
              <li key={mode.name} className="flex items-center gap-3 px-4 py-3">
                <Layers3 size={17} className="shrink-0 text-[var(--accent)]" aria-hidden />
                <div className="min-w-0 flex-1">
                  <p className="break-all text-sm font-medium">{mode.name}</p>
                  <p className="mt-0.5 truncate text-xs text-[var(--text-secondary)]">
                    {mode.prompt ||
                      [
                        ...mode.skills,
                        ...mode.mcp,
                        ...mode.plugins,
                        ...mode.hooks,
                        ...mode.tools,
                      ].join('、')}
                  </p>
                </div>
                <button
                  type="button"
                  className="btn shrink-0"
                  aria-label={'编辑模式 ' + mode.name}
                  onClick={() => setEditing(mode)}
                >
                  <Pencil size={14} aria-hidden />
                  编辑
                </button>
              </li>
            ))}
          </ul>
        )}
      </section>
      <section aria-label="内置模式">
        <h2 className="mb-3">内置模式</h2>
        <ul className="divide-y divide-[var(--border-secondary)] rounded-xl border border-[var(--border-secondary)]">
          {BUILTIN_MODES.map(({ builtin, label, description, meta }) => {
            const Icon = builtin === 'general' ? Layers3 : meta.icon;
            return (
              <li key={builtin} className="flex items-center gap-3 px-4 py-3">
                <Icon size={18} className="shrink-0" style={{ color: meta.color }} aria-hidden />
                <div>
                  <div className="flex flex-wrap items-center gap-2">
                    <span className="text-sm font-medium">{label}</span>
                    {workspaceMode?.builtin === builtin && (
                      <span className="rounded-md bg-[var(--accent-bg)] px-1.5 py-0.5 text-[11px] text-[var(--accent)]">
                        默认
                      </span>
                    )}
                  </div>
                  <p className="mt-0.5 text-xs text-[var(--text-secondary)]">{description}</p>
                </div>
              </li>
            );
          })}
        </ul>
      </section>
    </div>
  );
}

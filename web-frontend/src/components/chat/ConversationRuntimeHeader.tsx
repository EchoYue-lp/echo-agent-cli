import { type ComponentProps, useEffect, useId, useRef, useState } from 'react';
import type { Workspace } from '../../api/endpoints';
import { Check, ChevronDown, Layers3, Plus } from 'lucide-react';
import type { TaskMode } from '../../generated/TaskMode';
import { BUILTIN_MODES } from '../../lib/workspaceKinds';
import { builtinMode, defaultMode, modeStorageKey, savedModes } from '../../lib/taskModes';
import type {
  SubagentRuntimeRecord,
  SubagentScopeSummary,
} from '../../lib/conversationRuntimePresentation';
import { SubagentStatusPopover } from './SubagentStatusPopover';

type ModeSelection = {
  mode?: TaskMode;
  onSelectMode?: (mode?: TaskMode) => void;
  onCreateMode?: () => void;
};

function ProfessionalModeChip({
  workspace,
  switching,
  mode,
  onSelectMode,
  onCreateMode,
}: ModeSelection & {
  workspace: Workspace | null;
  switching: boolean;
}) {
  const [open, setOpen] = useState(false);
  const [modes, setModes] = useState<TaskMode[] | null>([]);
  const rootRef = useRef<HTMLDivElement>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const panelId = useId();
  const workspaceMode = defaultMode(workspace);
  const active = mode ? BUILTIN_MODES.find((item) => item.builtin === mode.builtin) : workspaceMode;
  const label = switching ? '正在切换' : (mode?.name ?? active?.label ?? '模式待识别');
  const Icon = !switching && active && active.builtin !== 'general' ? active.meta.icon : Layers3;

  const closeMenu = () => {
    setOpen(false);
    triggerRef.current?.focus();
  };
  const choose = (value?: TaskMode) => {
    onSelectMode?.(value);
    closeMenu();
  };
  useEffect(() => {
    if (!open) return;
    rootRef.current?.querySelector<HTMLButtonElement>('[aria-pressed="true"]')?.focus();
    const onPointerDown = (event: MouseEvent) => {
      if (rootRef.current && !rootRef.current.contains(event.target as Node)) setOpen(false);
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== 'Escape') return;
      setOpen(false);
      triggerRef.current?.focus();
    };
    document.addEventListener('mousedown', onPointerDown);
    document.addEventListener('keydown', onKeyDown);
    return () => {
      document.removeEventListener('mousedown', onPointerDown);
      document.removeEventListener('keydown', onKeyDown);
    };
  }, [open]);

  const optionClass =
    'flex w-full items-center gap-2.5 rounded-lg px-2.5 py-2.5 text-left hover:bg-[var(--bg-hover)] aria-pressed:bg-[var(--accent-bg)]';
  return (
    <div ref={rootRef} className="relative min-w-0 shrink-0">
      <button
        ref={triggerRef}
        type="button"
        aria-label={label}
        aria-haspopup="dialog"
        aria-expanded={open}
        aria-controls={open ? panelId : undefined}
        disabled={switching}
        title={label}
        onClick={() => {
          if (!open) setModes(savedModes(modeStorageKey(workspace)));
          setOpen(!open);
        }}
        className="flex h-8 max-w-44 items-center gap-1.5 rounded-full border border-[var(--border-secondary)] bg-[var(--bg-secondary)] px-3 text-xs font-medium text-[var(--text-primary)] transition-colors hover:bg-[var(--bg-hover)] focus-visible:ring-2 focus-visible:ring-[var(--accent)] disabled:opacity-60 @max-[460px]:max-w-28 @max-[370px]:px-2"
      >
        <Icon
          size={14}
          className="shrink-0"
          style={{ color: switching ? undefined : (active?.meta.color ?? 'var(--accent)') }}
          aria-hidden
        />
        <span className="truncate @max-[300px]:hidden">{label}</span>
        <ChevronDown size={13} aria-hidden className="shrink-0 text-[var(--text-tertiary)]" />
      </button>
      {open && !switching && (
        <div
          id={panelId}
          role="dialog"
          aria-label="选择任务模式"
          className="absolute right-0 top-full z-40 mt-2 flex max-h-[calc(100dvh-5rem)] w-64 max-w-[calc(100vw-2rem)] flex-col rounded-xl border border-[var(--border-primary)] bg-[var(--bg-primary)] p-1.5 text-[13px] text-[var(--text-primary)] shadow-lg @max-[560px]:-right-16"
        >
          <div className="min-h-0 max-h-[60vh] overflow-y-auto">
            <div className="px-2.5 py-1.5 text-xs text-[var(--text-tertiary)]">内置模式</div>
            {BUILTIN_MODES.map(({ builtin, label, description, meta }) => {
              const selected = active?.builtin === builtin;
              const isDefault = workspaceMode?.builtin === builtin;
              const ModeIcon = builtin === 'general' ? Layers3 : meta.icon;
              return (
                <button
                  key={builtin}
                  type="button"
                  aria-label={label}
                  title={description}
                  aria-pressed={selected}
                  className={optionClass}
                  onClick={() =>
                    selected
                      ? closeMenu()
                      : choose(isDefault ? undefined : builtinMode(builtin, label))
                  }
                >
                  <ModeIcon size={15} style={{ color: meta.color }} aria-hidden />
                  {label}
                  {isDefault && (
                    <span className="text-[11px] text-[var(--text-tertiary)]">默认</span>
                  )}
                  {selected && (
                    <Check
                      size={15}
                      className="ml-auto shrink-0 text-[var(--accent)]"
                      aria-hidden
                    />
                  )}
                </button>
              );
            })}
            {modes === null ? (
              <p role="alert" className="p-2 text-xs text-[var(--color-error)]">
                无法读取自定义模式，请检查本机存储
              </p>
            ) : (
              modes.length > 0 && (
                <>
                  <div className="mt-1 border-t border-[var(--border-secondary)] px-2.5 pb-1 pt-2.5 text-xs text-[var(--text-tertiary)]">
                    自定义模式
                  </div>
                  {modes.map((item) => {
                    const selected = !mode?.builtin && mode?.name === item.name;
                    return (
                      <button
                        key={item.name}
                        type="button"
                        title={item.name}
                        className={optionClass}
                        onClick={() => (selected ? closeMenu() : choose(item))}
                        aria-pressed={selected}
                      >
                        <Layers3
                          size={15}
                          className="shrink-0 text-[var(--text-tertiary)]"
                          aria-hidden
                        />
                        <span className="truncate">{item.name}</span>
                        {selected && (
                          <Check
                            size={15}
                            className="ml-auto shrink-0 text-[var(--accent)]"
                            aria-hidden
                          />
                        )}
                      </button>
                    );
                  })}
                </>
              )
            )}
          </div>
          <div className="mt-1 border-t border-[var(--border-secondary)] pt-1">
            <button
              type="button"
              className="flex w-full items-center gap-2.5 rounded-lg px-2.5 py-2.5 font-medium text-[var(--accent)] hover:bg-[var(--bg-hover)]"
              onClick={() => {
                closeMenu();
                onCreateMode?.();
              }}
            >
              <Plus size={15} aria-hidden />
              新建模式
            </button>
          </div>
        </div>
      )}
    </div>
  );
}

export function ConversationRuntimeHeader({
  workspace,
  switching = false,
  mode,
  onSelectMode,
  onCreateMode,
  summary,
  runs,
  onOpenSubagent,
  history,
}: ModeSelection & {
  workspace: Workspace | null;
  switching?: boolean;
  summary: SubagentScopeSummary;
  runs: readonly SubagentRuntimeRecord[];
  onOpenSubagent: (runId: string, subagentRunId: string) => void;
  history?: ComponentProps<typeof SubagentStatusPopover>['history'];
}) {
  return (
    <div className="flex min-w-0 shrink-0 items-center gap-1">
      <ProfessionalModeChip
        key={switching ? 'switching' : modeStorageKey(workspace)}
        workspace={workspace}
        switching={switching}
        mode={mode}
        onSelectMode={onSelectMode}
        onCreateMode={onCreateMode}
      />
      <SubagentStatusPopover
        summary={summary}
        runs={runs}
        onOpenSubagent={onOpenSubagent}
        history={history}
      />
    </div>
  );
}

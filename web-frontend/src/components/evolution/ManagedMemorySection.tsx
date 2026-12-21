import { useEffect, useLayoutEffect, useRef, useState } from 'react';
import { Database, RefreshCw } from 'lucide-react';
import {
  evolutionApi,
  type ManagedMemoryAction,
  type ManagedMemoryEntry,
  type ManagedMemoryPage,
  type ProductDataScope,
} from '../../api/endpoints';
import { productDataScope, sameProductDataScope } from '../../lib/productDataScope';
import { errorMessage, fileSystem } from '../../lib/tauri-bridge';
import { useWorkspaceStore } from '../../stores/workspaceStore';

const statusLabels: Record<ManagedMemoryEntry['status'], string> = {
  draft: '待确认',
  active: '已确认',
  superseded: '已替代',
  archived: '已归档',
};

const actionClass =
  'rounded px-2 py-1 text-xs font-medium hover:bg-[var(--bg-hover)] disabled:opacity-50';

type PendingChange =
  | { action: 'revise'; memoryId: string; content: string }
  | { action: 'forget'; memoryId: string };

type MemorySubmission = {
  memoryId: string;
  version: string;
  action: ManagedMemoryAction;
  requestId: string;
  content?: string;
};

export function ManagedMemorySection() {
  const workspace = useWorkspaceStore((state) => state.current);
  const switching = useWorkspaceStore((state) => state.isLoading);
  const scope = productDataScope(workspace);
  const currentSelection = useRef(0);
  const [selection, setSelection] = useState(0);

  useLayoutEffect(
    () =>
      useWorkspaceStore.subscribe((next, previous) => {
        if (
          next.isLoading !== previous.isLoading ||
          !sameProductDataScope(productDataScope(next.current), productDataScope(previous.current))
        ) {
          // Zustand notifies synchronously even if React batches an A → B → A switch.
          setSelection(++currentSelection.current);
        }
      }),
    []
  );

  if (switching) return null;
  return (
    <MemoryPage
      key={selection}
      scope={scope}
      selection={selection}
      currentSelection={currentSelection}
    />
  );
}

function MemoryPage({
  scope,
  selection,
  currentSelection,
}: {
  scope: ProductDataScope;
  selection: number;
  currentSelection: { current: number };
}) {
  const { workspaceId, workspaceGeneration } = scope;
  const lifetime = useRef(false);
  const mutationInFlight = useRef(false);
  const [cursors, setCursors] = useState<Array<string | undefined>>([undefined]);
  const [refresh, setRefresh] = useState(0);
  const [page, setPage] = useState<ManagedMemoryPage | null>(null);
  const [loading, setLoading] = useState(true);
  const [loadError, setLoadError] = useState('');
  const [acting, setActing] = useState(false);
  const [feedback, setFeedback] = useState<{ message: string; error?: boolean } | null>(null);
  const [pendingChange, setPendingChange] = useState<PendingChange | null>(null);
  const [unanswered, setUnanswered] = useState<MemorySubmission | null>(null);
  const [projectionNotice, setProjectionNotice] = useState<{
    message: string;
    degraded: boolean;
  } | null>(null);
  const [projectionRetrying, setProjectionRetrying] = useState(false);
  const cursor = cursors.at(-1);

  useLayoutEffect(() => {
    lifetime.current = true;
    return () => {
      lifetime.current = false;
    };
  }, []);

  useEffect(() => {
    let cancelled = false;
    setLoading(true);
    setLoadError('');
    async function load() {
      try {
        const next = await evolutionApi.listManagedMemories(
          { workspaceId, workspaceGeneration },
          cursor
        );
        if (!cancelled && selection === currentSelection.current) setPage(next);
      } catch (error) {
        if (!cancelled && selection === currentSelection.current) setLoadError(errorMessage(error));
      } finally {
        if (!cancelled && selection === currentSelection.current) setLoading(false);
      }
    }
    void load();
    return () => {
      cancelled = true;
    };
  }, [workspaceId, workspaceGeneration, cursor, refresh, selection, currentSelection]);

  const selectedEntry = page?.entries.find((entry) => entry.memoryId === pendingChange?.memoryId);
  const busy = loading || acting;

  function reload() {
    setLoading(true);
    setRefresh((value) => value + 1);
  }

  function movePage(nextCursors: Array<string | undefined>) {
    setLoading(true);
    setPage(null);
    setFeedback(null);
    setCursors(nextCursors);
  }

  function submit(entry: ManagedMemoryEntry, action: ManagedMemoryAction, content?: string) {
    if (unanswered) return;
    return send({
      memoryId: entry.memoryId,
      version: entry.version,
      action,
      requestId: globalThis.crypto.randomUUID(),
      content,
    });
  }

  async function send(submission: MemorySubmission) {
    const current = () => lifetime.current && selection === currentSelection.current;
    if (busy || mutationInFlight.current || !current()) return;
    mutationInFlight.current = true;
    setActing(true);
    setFeedback(null);
    setProjectionNotice(null);
    const { memoryId, version, action, requestId, content } = submission;
    try {
      const result = await evolutionApi.mutateManagedMemory(
        scope,
        memoryId,
        version,
        action,
        requestId,
        content
      );
      if (!current()) return;
      setUnanswered(null);
      if (result.status === 'stale_scope') {
        setPage(null);
        setPendingChange(null);
        setLoadError(result.message || '工作区状态已变化，请刷新。');
        return;
      }
      if (result.status === 'partial_rule_conflict') {
        const fallback =
          action === 'forget'
            ? '记忆已忘记，关联规则已在文件中修改并保留。请检查 learned-rules.md。'
            : '记忆已修订，关联规则已在文件中修改并保留。请检查 learned-rules.md。';
        setFeedback({ message: result.message || fallback, error: true });
        setPendingChange(null);
        reload();
        return;
      }
      if (result.status === 'conflict') {
        setFeedback({
          message: result.message || '这条记忆已更新。请核对当前内容后重试。',
          error: true,
        });
        reload();
        return;
      }
      if (result.projection) {
        setProjectionNotice(
          result.projection.status === 'degraded'
            ? {
                message: `已保存，但界面显示尚未更新：${result.projection.error ?? '投影待刷新'}`,
                degraded: true,
              }
            : null
        );
      }
      const message =
        result.status === 'deleted'
          ? '已忘记这条记忆。'
          : action === 'revise'
            ? '记忆已修订。'
            : '记忆已确认。';
      setFeedback({ message: result.message || message });
      setPendingChange(null);
      reload();
    } catch (error) {
      if (current()) {
        setUnanswered(submission);
        setFeedback({ message: errorMessage(error), error: true });
      }
    } finally {
      mutationInFlight.current = false;
      if (current()) setActing(false);
    }
  }

  async function retryProjection() {
    if (projectionRetrying) return;
    setProjectionRetrying(true);
    try {
      const receipt = await evolutionApi.settleMemoryProjection(scope);
      if (!lifetime.current || selection !== currentSelection.current) return;
      setProjectionNotice(
        receipt.status === 'settled'
          ? { message: '显示已刷新。', degraded: false }
          : {
              message: `显示尚未更新：${receipt.error ?? '投影待刷新'}`,
              degraded: true,
            }
      );
    } catch (error) {
      if (lifetime.current && selection === currentSelection.current) {
        setProjectionNotice({
          message: `刷新显示失败：${errorMessage(error)}`,
          degraded: true,
        });
      }
    } finally {
      if (lifetime.current && selection === currentSelection.current) setProjectionRetrying(false);
    }
  }

  return (
    <section aria-label="长期记忆">
      <div className="mb-3 flex items-center justify-between">
        <div className="flex items-center gap-2">
          <Database size={14} style={{ color: 'var(--accent)' }} />
          <h3 className="text-sm font-semibold" style={{ color: 'var(--text-primary)' }}>
            长期记忆
          </h3>
        </div>
        <button
          type="button"
          onClick={reload}
          disabled={busy}
          className={`${actionClass} flex items-center gap-1`}
          style={{ color: 'var(--accent)' }}
        >
          <RefreshCw size={12} className={loading ? 'animate-spin' : undefined} />
          刷新记忆
        </button>
      </div>

      {feedback && (
        <p className="mb-2 text-xs" role={feedback.error ? 'alert' : 'status'}>
          {feedback.message}
        </p>
      )}
      {projectionNotice && (
        <div className="mb-2 text-xs" role={projectionNotice.degraded ? 'alert' : 'status'}>
          <p>{projectionNotice.message}</p>
          {projectionNotice.degraded && (
            <button
              type="button"
              className={actionClass}
              disabled={busy || projectionRetrying}
              onClick={() => void retryProjection()}
            >
              重试刷新显示
            </button>
          )}
        </div>
      )}
      {unanswered && (
        <div className="mb-2 flex gap-2">
          <button
            type="button"
            className={actionClass}
            disabled={busy}
            onClick={() => void send(unanswered)}
          >
            重试同一请求
          </button>
          <button
            type="button"
            className={actionClass}
            disabled={busy}
            onClick={() => {
              setUnanswered(null);
              reload();
            }}
          >
            刷新并检查状态
          </button>
        </div>
      )}
      {page?.ruleConflicts?.map((conflict) => (
        <div key={conflict.ruleId} className="mb-2 text-xs" role="alert">
          <p>{conflict.message}</p>
          <button
            type="button"
            className={actionClass}
            onClick={() => {
              void fileSystem.openPath(conflict.path).catch((error: unknown) => {
                if (lifetime.current && selection === currentSelection.current) {
                  setFeedback({ message: errorMessage(error), error: true });
                }
              });
            }}
          >
            打开规则文件
          </button>
        </div>
      ))}
      {loadError && (
        <p className="mb-2 text-xs" role="alert">
          读取记忆失败。{loadError}
        </p>
      )}
      {loading && !page && (
        <p className="text-xs" role="status">
          正在读取记忆…
        </p>
      )}
      {page && page.entries.length === 0 && (
        <p className="text-xs" style={{ color: 'var(--text-secondary)' }}>
          {cursors.length === 1 ? '当前工作区还没有长期记忆。' : '这一页没有记忆。'}
        </p>
      )}
      {page && page.entries.length > 0 && (
        <ul className="space-y-2">
          {page.entries.map((entry) => (
            <li
              key={entry.memoryId}
              className="rounded-lg border px-3 py-2"
              style={{ borderColor: 'var(--border-primary)' }}
            >
              <div className="flex flex-wrap items-center justify-between gap-2">
                <span className="text-xs" style={{ color: 'var(--text-secondary)' }}>
                  {statusLabels[entry.status]}
                  {entry.linkedRule && ' · 已关联协作规则'}
                </span>
                <div className="flex flex-wrap gap-1">
                  {entry.status === 'draft' && (
                    <button
                      type="button"
                      className={actionClass}
                      disabled={busy || !!loadError || !!pendingChange || !!unanswered}
                      onClick={() => void submit(entry, 'confirm')}
                    >
                      确认草稿
                    </button>
                  )}
                  {(entry.status === 'draft' || entry.status === 'active') && (
                    <button
                      type="button"
                      className={actionClass}
                      disabled={busy || !!loadError || !!pendingChange || !!unanswered}
                      onClick={() => {
                        setFeedback(null);
                        setPendingChange({
                          action: 'revise',
                          memoryId: entry.memoryId,
                          content: entry.content,
                        });
                      }}
                    >
                      修订
                    </button>
                  )}
                  <button
                    type="button"
                    className={actionClass}
                    disabled={busy || !!loadError || !!pendingChange || !!unanswered}
                    onClick={() => {
                      setFeedback(null);
                      setPendingChange({ action: 'forget', memoryId: entry.memoryId });
                    }}
                  >
                    忘记
                  </button>
                </div>
              </div>
              <p className="mt-1 whitespace-pre-wrap break-words text-xs">{entry.content}</p>
            </li>
          ))}
        </ul>
      )}
      {pendingChange && (
        <div
          className="mt-2 rounded-lg border p-3 text-xs"
          style={{ borderColor: 'var(--border-primary)' }}
        >
          {selectedEntry ? (
            <p className="mb-2">
              {pendingChange.action === 'forget'
                ? `忘记「${selectedEntry.content}」？`
                : `当前记忆：${selectedEntry.content}`}
            </p>
          ) : (
            <p className="mb-2">此页已找不到这条记忆。</p>
          )}
          {selectedEntry?.linkedRule && (
            <p className="mb-2">
              {pendingChange.action === 'forget'
                ? '忘记这条记忆也会撤下关联的协作规则。'
                : '保存修订也会更新关联的协作规则。'}
            </p>
          )}
          {pendingChange.action === 'revise' && (
            <label className="block">
              修订后的记忆
              <textarea
                className="mt-1 w-full rounded border p-2"
                rows={3}
                style={{ borderColor: 'var(--border-primary)', background: 'var(--bg-primary)' }}
                value={pendingChange.content}
                disabled={acting}
                onChange={(event) =>
                  setPendingChange({ ...pendingChange, content: event.target.value })
                }
              />
            </label>
          )}
          <div className="mt-2 flex gap-1">
            <button
              type="button"
              className={actionClass}
              disabled={acting}
              onClick={() => setPendingChange(null)}
            >
              取消
            </button>
            {pendingChange.action === 'revise' ? (
              <button
                type="button"
                className={actionClass}
                disabled={
                  busy ||
                  !!loadError ||
                  !selectedEntry ||
                  !!unanswered ||
                  !pendingChange.content.trim() ||
                  pendingChange.content === selectedEntry.content
                }
                onClick={() =>
                  selectedEntry && void submit(selectedEntry, 'revise', pendingChange.content)
                }
              >
                保存修订
              </button>
            ) : (
              <button
                type="button"
                className={actionClass}
                disabled={busy || !!loadError || !selectedEntry || !!unanswered}
                onClick={() => selectedEntry && void submit(selectedEntry, 'forget')}
              >
                确认忘记
              </button>
            )}
          </div>
        </div>
      )}
      {page && (cursors.length > 1 || page.nextCursor) && (
        <div className="mt-2 flex gap-1">
          <button
            type="button"
            className={actionClass}
            disabled={busy || cursors.length === 1 || !!pendingChange}
            onClick={() => movePage(cursors.slice(0, -1))}
          >
            上一页
          </button>
          <button
            type="button"
            className={actionClass}
            disabled={busy || !page.nextCursor || !!pendingChange}
            onClick={() => page.nextCursor && movePage([...cursors, page.nextCursor])}
          >
            下一页
          </button>
        </div>
      )}
    </section>
  );
}

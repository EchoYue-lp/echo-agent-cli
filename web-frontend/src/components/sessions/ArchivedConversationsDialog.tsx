import { lazy, Suspense } from 'react';
import { Archive, X } from 'lucide-react';
import { Modal } from '../common/Modal';
import { ErrorBoundary } from '../common/ErrorBoundary';

const ArchivedConversationsPanel = lazy(() =>
  import('./ArchivedConversationsPanel').then((module) => ({
    default: module.ArchivedConversationsPanel,
  }))
);

/** 左侧会话列表的“已归档会话”入口；复用既有归档面板的恢复与永久删除能力。 */
export function ArchivedConversationsDialog({ onClose }: { onClose: () => void }) {
  return (
    <Modal
      onClose={onClose}
      ariaLabelledBy="archived-conversations-dialog-title"
      className="flex h-[min(640px,84vh)] w-[92vw] max-w-[640px] flex-col overflow-hidden rounded-xl border border-[var(--border-primary)] bg-[var(--bg-primary)] shadow-[var(--shadow-xl)]"
    >
      <div className="flex min-h-14 shrink-0 items-center justify-between gap-3 border-b border-[var(--border-secondary)] px-5 py-3">
        <h2
          id="archived-conversations-dialog-title"
          className="flex items-center gap-2 text-base font-semibold text-[var(--text-primary)]"
        >
          <Archive size={16} />
          已归档会话
        </h2>
        <button
          type="button"
          onClick={onClose}
          aria-label="关闭已归档会话"
          className="flex h-8 w-8 shrink-0 items-center justify-center rounded-lg text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
        >
          <X size={16} />
        </button>
      </div>
      <div className="min-h-0 flex-1 overflow-y-auto p-4">
        <ErrorBoundary
          fallback={
            <div role="alert" className="space-y-3 text-sm text-[var(--text-secondary)]">
              <p>已归档会话加载失败。你可以关闭弹层，或刷新页面后再试。</p>
              <button
                type="button"
                className="btn btn-secondary"
                onClick={() => window.location.reload()}
              >
                刷新页面
              </button>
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
            <ArchivedConversationsPanel />
          </Suspense>
        </ErrorBoundary>
      </div>
    </Modal>
  );
}

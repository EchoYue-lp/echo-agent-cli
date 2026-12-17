import { lazy, Suspense } from 'react';
import { History, X } from 'lucide-react';
import { Modal } from '../common/Modal';
import { ErrorBoundary } from '../common/ErrorBoundary';

const CheckpointPanel = lazy(() =>
  import('./CheckpointPanel').then((module) => ({ default: module.CheckpointPanel }))
);

export function CheckpointDialog({
  workspaceId,
  conversationId,
  conversationTitle,
  onClose,
}: {
  workspaceId: string;
  conversationId: string;
  conversationTitle?: string;
  onClose: () => void;
}) {
  return (
    <Modal
      onClose={onClose}
      ariaLabelledBy="checkpoint-dialog-title"
      className="flex h-[min(620px,84vh)] w-[92vw] max-w-[560px] flex-col overflow-hidden rounded-xl border border-[var(--border-primary)] bg-[var(--bg-primary)] shadow-[var(--shadow-xl)]"
    >
      <div className="flex min-h-14 shrink-0 items-center justify-between gap-3 border-b border-[var(--border-secondary)] px-5 py-3">
        <div className="min-w-0">
          <h2
            id="checkpoint-dialog-title"
            className="flex items-center gap-2 text-base font-semibold text-[var(--text-primary)]"
          >
            <History size={16} />
            会话检查点
          </h2>
          {conversationTitle && (
            <p className="mt-0.5 truncate text-xs text-[var(--text-secondary)]">
              {conversationTitle}
            </p>
          )}
        </div>
        <button
          type="button"
          onClick={onClose}
          aria-label="关闭会话检查点"
          className="flex h-8 w-8 shrink-0 items-center justify-center rounded-lg text-[var(--text-secondary)] transition-colors hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)]"
        >
          <X size={16} />
        </button>
      </div>
      <div className="min-h-0 flex-1 overflow-y-auto">
        <ErrorBoundary
          fallback={
            <div role="alert" className="space-y-3 p-4 text-sm text-[var(--text-secondary)]">
              <p>会话检查点加载失败。你可以关闭弹层，或刷新页面后再试。</p>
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
            <CheckpointPanel workspaceId={workspaceId} conversationId={conversationId} />
          </Suspense>
        </ErrorBoundary>
      </div>
    </Modal>
  );
}

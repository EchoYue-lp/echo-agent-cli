import { AlertTriangle, Archive, CheckCircle, RefreshCw, Search } from 'lucide-react';
import { useState } from 'react';
import { evolutionApi, type ProductDataScope } from '../../api/endpoints';

function ReviewReceipt({
  scope,
  operationId,
  runId,
}: {
  scope: ProductDataScope;
  operationId: string;
  runId: string;
}) {
  const [loading, setLoading] = useState(false);
  const [notice, setNotice] = useState('');
  async function lookup() {
    setLoading(true);
    setNotice('');
    try {
      const receipt = await evolutionApi.reviewReceipt(scope, operationId);
      if (
        !receipt ||
        receipt.operation_id !== operationId ||
        receipt.identity?.run_id !== runId ||
        receipt.authority_scope !== scope.workspaceId ||
        receipt.workspace_generation !== scope.workspaceGeneration
      ) {
        setNotice('没有匹配原工作区和运行的回执，请稍后再查。');
        return;
      }
      const terminal = receipt.terminal;
      if (terminal?.kind === 'settled') {
        setNotice(
          terminal.evidence_candidate_id
            ? '审查已结束，已生成待审核建议。'
            : '审查已结束，未生成待审核建议。'
        );
      } else if (terminal?.kind === 'interrupted') {
        setNotice(
          terminal.memory_persisted === true
            ? '审查中断，记忆已保存。'
            : terminal.memory_persisted === false
              ? '审查中断，记忆未保存。'
              : '审查中断，记忆保存状态待确认。'
        );
      } else {
        setNotice('审查尚未确认结束，请稍后再查。');
      }
    } catch {
      setNotice('暂时无法读取原回执，请稍后再查。');
    } finally {
      setLoading(false);
    }
  }
  return (
    <div className="mb-2 text-xs" style={{ color: 'var(--text-tertiary)' }}>
      <span className="break-all">审查编号 {operationId}</span>
      <button
        type="button"
        className="ml-2 underline"
        disabled={loading}
        onClick={() => void lookup()}
      >
        {loading ? '查询中…' : '查询回执'}
      </button>
      {notice && (
        <p role="status" className="mt-1">
          {notice}
        </p>
      )}
    </div>
  );
}

export function RunReview({
  scope,
  reviewing,
  reviewError,
  runReview,
  reviewResult,
}: {
  scope: ProductDataScope;
  reviewing: boolean;
  reviewError: string | null;
  runReview: () => Promise<void>;
  reviewResult: Awaited<ReturnType<typeof evolutionApi.review>> | null;
}) {
  return (
    <section>
      <div className="flex items-center gap-2 mb-3">
        <Search size={14} style={{ color: 'var(--accent)' }} />
        <h3 className="text-sm font-semibold" style={{ color: 'var(--text-primary)' }}>
          运行回顾
        </h3>
      </div>

      <p className="text-xs mb-3" style={{ color: 'var(--text-secondary)' }}>
        对最近一次运行生成带证据的长期记忆候选，默认不会自动写入记忆。
      </p>

      <button
        onClick={runReview}
        disabled={reviewing}
        className="flex w-full items-center justify-center gap-2 rounded-lg py-2.5 text-xs font-medium transition-colors"
        style={{
          background: reviewing ? 'var(--border-primary)' : 'var(--action-run)',
          color: reviewing ? 'var(--text-tertiary)' : 'var(--text-on-run)',
        }}
      >
        {reviewing ? (
          <>
            <RefreshCw size={12} className="animate-spin" /> 审查中...
          </>
        ) : (
          <>
            <Search size={12} /> 立即审查
          </>
        )}
      </button>

      {reviewError && (
        <div
          className="mt-2 rounded-lg px-3 py-2 text-xs"
          style={{
            background: 'var(--color-error-bg, rgba(239,68,68,0.1))',
            color: 'var(--color-error)',
          }}
        >
          {reviewError}
        </div>
      )}

      {reviewResult && (
        <div
          className="mt-2 rounded-lg border p-3"
          style={{ borderColor: 'var(--border-primary)' }}
        >
          <div className="flex items-center gap-2 mb-2">
            {reviewResult.error || !reviewResult.success ? (
              <AlertTriangle size={12} style={{ color: 'var(--color-warning, orange)' }} />
            ) : reviewResult.nothing_to_save ? (
              <Archive size={12} style={{ color: 'var(--text-tertiary)' }} />
            ) : (
              <CheckCircle size={12} style={{ color: 'var(--color-success)' }} />
            )}
            <span className="text-xs font-medium" style={{ color: 'var(--text-primary)' }}>
              运行: <span className="font-mono">{reviewResult.run_id.slice(0, 12)}</span>
            </span>
          </div>
          {reviewResult.review_operation_id && (
            <ReviewReceipt
              key={reviewResult.review_operation_id}
              scope={scope}
              operationId={reviewResult.review_operation_id}
              runId={reviewResult.run_id}
            />
          )}
          {reviewResult.nothing_to_save && !reviewResult.error ? (
            <p className="text-xs" style={{ color: 'var(--text-tertiary)' }}>
              没有发现需要保存的内容。
            </p>
          ) : (
            <ul className="space-y-1">
              {reviewResult.actions.map((action, i) => (
                <li
                  key={i}
                  className="text-xs flex items-start gap-1.5"
                  style={{ color: 'var(--text-secondary)' }}
                >
                  <span style={{ color: 'var(--accent)' }}>-</span>
                  {action}
                </li>
              ))}
            </ul>
          )}
          {reviewResult.candidate && (
            <div
              className="mt-2 rounded-md px-2.5 py-2 text-[11px]"
              style={{ background: 'var(--bg-hover)', color: 'var(--text-secondary)' }}
            >
              <div>
                类型: <span className="font-mono">{reviewResult.candidate.kind}</span>
              </div>
              <div className="mt-1 whitespace-pre-wrap">{reviewResult.candidate.content}</div>
              <div className="mt-1">证据: {reviewResult.candidate.evidence}</div>
              <div className="mt-1">
                置信度: {reviewResult.candidate.confidence.toFixed(2)} ·{' '}
                {reviewResult.candidate.persisted === true
                  ? '已保存为草稿记忆'
                  : reviewResult.candidate.persisted === null
                    ? '保存状态待确认'
                    : '未自动保存'}
              </div>
              <div className="mt-1">
                {reviewResult.evidence_candidate
                  ? `已加入 Review Inbox: ${reviewResult.evidence_candidate.candidate_id}`
                  : '未生成 Review Inbox 候选。'}
              </div>
            </div>
          )}
          {reviewResult.error && (
            <p className="mt-1 text-[10px]" style={{ color: 'var(--color-warning, orange)' }}>
              {reviewResult.error}
            </p>
          )}
        </div>
      )}
    </section>
  );
}

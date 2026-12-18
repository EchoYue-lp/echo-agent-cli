import { CheckCircle, Gift, RefreshCw } from 'lucide-react';
import type { RuleProposal } from '../../types/api';

export function RuleSuggestions({
  proposals,
  loadingProposals,
  promotingKey,
  handlePromote,
  loadProposals,
}: {
  proposals: RuleProposal[];
  loadingProposals: boolean;
  promotingKey: string | null;
  handlePromote: (key: string) => Promise<void>;
  loadProposals: () => Promise<void>;
}) {
  return (
    <section>
      <div className="flex items-center justify-between mb-3">
        <div className="flex items-center gap-2">
          <Gift size={14} style={{ color: 'var(--accent)' }} />
          <h3 className="text-sm font-semibold" style={{ color: 'var(--text-primary)' }}>
            规则候选
          </h3>
          {proposals.length > 0 && (
            <span
              className="rounded-full px-1.5 py-0.5 text-[9px] font-medium"
              style={{ background: 'var(--accent-bg)', color: 'var(--accent)' }}
            >
              {proposals.length}
            </span>
          )}
        </div>
        <button
          onClick={loadProposals}
          disabled={loadingProposals}
          className="flex items-center gap-1 text-[10px] font-medium transition-colors"
          style={{ color: 'var(--accent)' }}
        >
          <RefreshCw size={10} className={loadingProposals ? 'animate-spin' : ''} />
          刷新
        </button>
      </div>

      <p className="text-xs mb-3" style={{ color: 'var(--text-secondary)' }}>
        高置信记忆可晋升为 learned-rules.md 永久规则。采纳才会写入,agent 不会自动改规则。
      </p>

      {proposals.length > 0 ? (
        <div className="space-y-2">
          {proposals.map((p) => (
            <div
              key={p.memory_key}
              className="rounded-lg border p-3"
              style={{ borderColor: 'var(--border-primary)' }}
            >
              <div className="flex items-center justify-between mb-1.5">
                <div className="flex items-center gap-2 min-w-0">
                  <span
                    className="rounded-md px-1.5 py-0.5 text-[9px] shrink-0"
                    style={{ background: 'var(--bg-hover)', color: 'var(--text-tertiary)' }}
                  >
                    {p.memory_type}
                  </span>
                  <span
                    className="font-mono text-[10px] truncate"
                    style={{ color: 'var(--text-tertiary)' }}
                  >
                    {p.memory_key}
                  </span>
                </div>
                <span
                  className="font-mono text-[10px] shrink-0"
                  style={{ color: 'var(--accent)' }}
                  title="置信度"
                >
                  {p.confidence.toFixed(2)}
                </span>
              </div>
              <p className="text-xs mb-2" style={{ color: 'var(--text-primary)' }}>
                {p.rule_text}
              </p>
              <div className="flex items-center justify-between">
                <span className="text-[10px]" style={{ color: 'var(--text-tertiary)' }}>
                  {p.reason}
                </span>
                <button
                  onClick={() => handlePromote(p.memory_key)}
                  disabled={promotingKey !== null}
                  className="flex items-center gap-1 rounded-md px-2 py-1 text-[10px] font-medium transition-colors shrink-0"
                  style={{
                    background:
                      promotingKey === p.memory_key ? 'var(--border-primary)' : 'var(--action-run)',
                    color:
                      promotingKey === p.memory_key ? 'var(--text-tertiary)' : 'var(--text-on-run)',
                  }}
                >
                  {promotingKey === p.memory_key ? (
                    <>
                      <RefreshCw size={9} className="animate-spin" /> 采纳中...
                    </>
                  ) : (
                    <>
                      <CheckCircle size={9} /> 采纳
                    </>
                  )}
                </button>
              </div>
            </div>
          ))}
        </div>
      ) : (
        <div className="py-4 text-center text-xs" style={{ color: 'var(--text-tertiary)' }}>
          {loadingProposals ? (
            <RefreshCw size={16} className="mx-auto mb-1 animate-spin" />
          ) : (
            <Gift size={20} className="mx-auto mb-1" />
          )}
          {loadingProposals
            ? '加载中...'
            : '暂无规则候选。记忆置信度 ≥ 0.95 且存续 ≥ 7 天后会出现在此。'}
        </div>
      )}
    </section>
  );
}

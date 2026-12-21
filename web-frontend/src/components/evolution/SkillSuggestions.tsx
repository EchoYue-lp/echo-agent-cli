import { CheckCircle, RefreshCw, Wand2, Zap } from 'lucide-react';
import type { ReviewedSkillCandidate } from '../../types/api';

type SkillActionState = 'generate' | 'activate' | 'active' | 'readonly';

function skillActionState(candidate: ReviewedSkillCandidate): SkillActionState {
  if (candidate.lifecycle === 'active' || candidate.active.state === 'present') return 'active';
  if (candidate.draft.state === 'present') {
    return candidate.lifecycle === 'draft' || candidate.lifecycle === 'candidate'
      ? 'activate'
      : 'readonly';
  }
  if (candidate.lifecycle === 'candidate' || candidate.lifecycle === 'draft') return 'generate';
  return 'readonly';
}

export function SkillSuggestions({
  skillCandidates,
  loadingCandidates,
  actingOnSkill,
  skillRecoveryName,
  handleActivateSkill,
  handleGenerateDraft,
  handleRetrySkillLoad,
  loadSkillCandidates,
}: {
  skillCandidates: ReviewedSkillCandidate[];
  loadingCandidates: boolean;
  actingOnSkill: string | null;
  skillRecoveryName: string | null;
  handleActivateSkill: (reviewed: ReviewedSkillCandidate) => Promise<void>;
  handleGenerateDraft: (reviewed: ReviewedSkillCandidate) => Promise<void>;
  handleRetrySkillLoad: () => Promise<void>;
  loadSkillCandidates: () => Promise<void>;
}) {
  return (
    <section>
      <div className="flex items-center justify-between mb-3">
        <div className="flex items-center gap-2">
          <Wand2 size={14} style={{ color: 'var(--accent)' }} />
          <h3 className="text-sm font-semibold" style={{ color: 'var(--text-primary)' }}>
            技能候选
          </h3>
          {skillCandidates.length > 0 && (
            <span
              className="rounded-full px-1.5 py-0.5 text-[9px] font-medium"
              style={{ background: 'var(--accent-bg)', color: 'var(--accent)' }}
            >
              {skillCandidates.length}
            </span>
          )}
        </div>
        <button
          onClick={loadSkillCandidates}
          disabled={loadingCandidates}
          className="flex items-center gap-1 text-[10px] font-medium transition-colors"
          style={{ color: 'var(--accent)' }}
        >
          <RefreshCw size={10} className={loadingCandidates ? 'animate-spin' : ''} />
          刷新
        </button>
      </div>

      <p className="text-xs mb-3" style={{ color: 'var(--text-secondary)' }}>
        系统从重复工作流/调试经验中检测出可复用模式。生成草稿 → 审阅 → 激活后, 技能进入正式 skills
        目录,下次加载时自动生效。
      </p>

      {skillCandidates.length > 0 ? (
        <div className="space-y-2">
          {skillCandidates.map((c) => {
            const state = skillActionState(c);
            const busy = actingOnSkill === c.name;
            const recovering = skillRecoveryName === c.name;
            return (
              <div
                key={c.name}
                className="rounded-lg border p-3"
                style={{ borderColor: 'var(--border-primary)' }}
              >
                <div className="flex items-center justify-between mb-1.5">
                  <div className="flex items-center gap-2 min-w-0">
                    <span
                      className="text-xs font-medium truncate"
                      style={{ color: 'var(--text-primary)' }}
                    >
                      {c.name}
                    </span>
                    {state === 'active' && (
                      <span
                        className="flex items-center gap-0.5 rounded-md px-1 py-0.5 text-[9px] shrink-0"
                        style={{
                          background: 'var(--color-success-bg, rgba(34,197,94,0.1))',
                          color: 'var(--color-success)',
                        }}
                      >
                        <CheckCircle size={8} /> 已激活
                      </span>
                    )}
                  </div>
                  <div
                    className="flex items-center gap-2 shrink-0 text-[10px]"
                    style={{ color: 'var(--text-tertiary)' }}
                  >
                    <span title="观测样本数">{c.sample_count} 次</span>
                    <span
                      className="rounded-md px-1 py-0.5"
                      style={{ background: 'var(--bg-hover)' }}
                    >
                      {c.source_type}
                    </span>
                  </div>
                </div>
                <p className="text-xs mb-2" style={{ color: 'var(--text-secondary)' }}>
                  {c.description}
                </p>
                <div className="flex items-center justify-end gap-2">
                  {recovering ? (
                    <button
                      onClick={() => void handleRetrySkillLoad()}
                      disabled={actingOnSkill !== null}
                      className="flex items-center gap-1 rounded-md px-2 py-1 text-[10px] font-medium transition-colors"
                      style={{
                        background: busy ? 'var(--border-primary)' : 'var(--action-run)',
                        color: busy ? 'var(--text-tertiary)' : 'var(--text-on-run)',
                      }}
                    >
                      {busy ? <RefreshCw size={9} className="animate-spin" /> : <Zap size={9} />}
                      重试加载
                    </button>
                  ) : state === 'generate' ? (
                    <button
                      onClick={() => void handleGenerateDraft(c)}
                      disabled={actingOnSkill !== null}
                      className="flex items-center gap-1 rounded-md px-2 py-1 text-[10px] font-medium transition-colors"
                      style={{
                        background: busy ? 'var(--border-primary)' : 'var(--bg-hover)',
                        color: busy ? 'var(--text-tertiary)' : 'var(--text-primary)',
                      }}
                    >
                      {busy ? <RefreshCw size={9} className="animate-spin" /> : <Wand2 size={9} />}
                      生成草稿
                    </button>
                  ) : state === 'activate' ? (
                    <button
                      onClick={() => void handleActivateSkill(c)}
                      disabled={actingOnSkill !== null}
                      className="flex items-center gap-1 rounded-md px-2 py-1 text-[10px] font-medium transition-colors"
                      style={{
                        background: busy ? 'var(--border-primary)' : 'var(--action-run)',
                        color: busy ? 'var(--text-tertiary)' : 'var(--text-on-run)',
                      }}
                    >
                      {busy ? <RefreshCw size={9} className="animate-spin" /> : <Zap size={9} />}
                      激活
                    </button>
                  ) : state === 'active' ? (
                    <span className="text-[10px]" style={{ color: 'var(--text-tertiary)' }}>
                      下次加载生效
                    </span>
                  ) : (
                    <span className="text-[10px]" style={{ color: 'var(--text-tertiary)' }}>
                      {c.lifecycle} · 仅查看
                    </span>
                  )}
                </div>
              </div>
            );
          })}
        </div>
      ) : (
        <div className="py-4 text-center text-xs" style={{ color: 'var(--text-tertiary)' }}>
          {loadingCandidates ? (
            <RefreshCw size={16} className="mx-auto mb-1 animate-spin" />
          ) : (
            <Wand2 size={20} className="mx-auto mb-1" />
          )}
          {loadingCandidates
            ? '加载中...'
            : '暂无技能候选。同类工作流或调试经验积累至少 3 次后，系统会在审查时提出建议。'}
        </div>
      )}
    </section>
  );
}

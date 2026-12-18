import { EvolutionHistory } from './EvolutionHistory';
import { SkillMaintenance } from './SkillMaintenance';
import { RunReview } from './RunReview';
import { SkillSuggestions } from './SkillSuggestions';
import { RuleSuggestions } from './RuleSuggestions';
import { useCallback, useEffect, useState, useRef } from 'react';
import { RefreshCw, Inbox, Check, X, Undo2, Pencil, Save, AlertTriangle } from 'lucide-react';
import { evolutionApi } from '../../api/endpoints';
import { isTauri } from '../../lib/tauri-bridge';
import { useToastStore } from '../../stores/toastStore';
import { ManagedMemorySection } from './ManagedMemorySection';
import type {
  CuratorStatus,
  CuratorTransition,
  DashboardMetrics,
  RuleProposal,
  SkillCandidateInfo,
  EvidenceCandidate,
  EvidenceInboxFilter,
} from '../../types/api';

import { useWorkspaceStore } from '../../stores/workspaceStore';
import { productDataScope } from '../../lib/productDataScope';
import { EvidenceDetails } from './EvidenceDetails';

const evidenceKind = {
  user_preference: '用户偏好',
  project_fact: '项目信息',
  debugging_lesson: '调试经验',
  error_resolution: '解决方案',
  workflow_pattern: '工作方式',
  skill: '技能',
  memory_conflict: '记忆冲突',
};
const pages = [
  ['review', '学习建议'],
  ['memory', '长期记忆'],
  ['rules', '协作规则'],
  ['skills', '技能'],
  ['history', '变更记录'],
] as const;
type Page = (typeof pages)[number][0];
type Source = 'dashboard' | 'rules' | 'skills' | 'curator' | 'inbox';

export function EvolutionPanel() {
  const current = useWorkspaceStore((state) => state.current);
  return <EvolutionWorkspace key={JSON.stringify(productDataScope(current))} />;
}

function EvolutionWorkspace() {
  const [page, setPage] = useState<Page>('review');
  const [errors, setErrors] = useState<Partial<Record<Source, string>>>({});
  const requests = useRef<Record<Source, number>>({
    inbox: 0,
    dashboard: 0,
    skills: 0,
    curator: 0,
    rules: 0,
  });
  const currentFilter = useRef<EvidenceInboxFilter>('pending');
  const begin = useCallback((source: Source) => {
    setErrors((old) => ({ ...old, [source]: undefined }));
    return ++requests.current[source];
  }, []);
  const failed = useCallback((source: Source, error: unknown) => {
    setErrors((old) => ({
      ...old,
      [source]: error instanceof Error ? error.message : '暂时无法读取，请稍后重试',
    }));
  }, []);

  const addToast = useToastStore((s) => s.addToast);

  // ── Dashboard state(进化概览:分层记忆统计 + 技能健康 + 变更活动)
  const [dashboard, setDashboard] = useState<DashboardMetrics | null>(null);
  const [triggerDelivery, setTriggerDelivery] = useState<{
    pending: number;
    failures: number;
    rejected: number;
    last_error?: string | null;
  } | null>(null);
  const [loadingDashboard, setLoadingDashboard] = useState(false);

  // ── Rule proposals state(规则候选:用户审阅 → 采纳才写 learned-rules.md)
  const [proposals, setProposals] = useState<RuleProposal[]>([]);
  const [loadingProposals, setLoadingProposals] = useState(false);
  const [promotingKey, setPromotingKey] = useState<string | null>(null);

  // ── Skill candidates state(技能自动创建:检测 → 草稿 → 激活)
  const [allSkills, setSkillCandidates] = useState<SkillCandidateInfo[]>([]);
  const [loadingCandidates, setLoadingCandidates] = useState(false);
  const [actingOnSkill, setActingOnSkill] = useState<string | null>(null);

  const [evidenceCandidates, setEvidenceCandidates] = useState<EvidenceCandidate[]>([]);
  const [evidenceFilter, setEvidenceFilter] = useState<EvidenceInboxFilter>('pending');
  const [loadingEvidence, setLoadingEvidence] = useState(false);
  const [actingOnEvidence, setActingOnEvidence] = useState<string | null>(null);
  const [editingEvidence, setEditingEvidence] = useState<string | null>(null);
  const [evidenceEditText, setEvidenceEditText] = useState('');

  // ── Review state
  const [reviewing, setReviewing] = useState(false);
  const [reviewResult, setReviewResult] = useState<Awaited<
    ReturnType<typeof evolutionApi.review>
  > | null>(null);
  const [reviewError, setReviewError] = useState<string | null>(null);

  // ── Curator state
  const [curatorStatus, setCuratorStatus] = useState<CuratorStatus | null>(null);
  const [transitions, setTransitions] = useState<CuratorTransition[]>([]);
  const [curatorLoading, setCuratorLoading] = useState(false);
  const [curatorMsg, setCuratorMsg] = useState<string | null>(null);

  // ── Load data
  const loadDashboard = useCallback(async () => {
    const request = begin('dashboard');
    setLoadingDashboard(true);
    try {
      const data = await evolutionApi.dashboard();
      if (request !== requests.current.dashboard) return;
      setDashboard(data.metrics);
      setTriggerDelivery(data.trigger_delivery ?? null);
    } catch (e) {
      if (request !== requests.current.dashboard) return;
      setDashboard(null);
      failed('dashboard', e);
    }
    setLoadingDashboard(false);
  }, [begin, failed]);

  const loadProposals = useCallback(async () => {
    const request = begin('rules');
    setLoadingProposals(true);
    try {
      const data = await evolutionApi.scanProposals();
      if (request !== requests.current.rules) return;
      setProposals(data.proposals);
    } catch (e) {
      if (request !== requests.current.rules) return;
      setProposals([]);
      failed('rules', e);
    }
    setLoadingProposals(false);
  }, [begin, failed]);

  // review gate:用户点「采纳」才写 learned-rules.md。采纳后 toast 提示 + 刷新候选 +
  // 刷新 dashboard(晋升会改 memory 状态 + 写变更日志)。
  const handlePromote = async (memoryKey: string) => {
    setPromotingKey(memoryKey);
    try {
      await evolutionApi.promoteRule(memoryKey);
      addToast('success', `已采纳规则并写入 learned-rules.md`);
      await Promise.all([loadProposals(), loadDashboard()]);
    } catch (e) {
      addToast('error', `采纳失败: ${e instanceof Error ? e.message : '未知错误'}`);
    }
    setPromotingKey(null);
  };

  // ── Skill candidates(技能自动创建闭环)
  const loadSkillCandidates = useCallback(async () => {
    const request = begin('skills');
    setLoadingCandidates(true);
    try {
      const data = await evolutionApi.scanSkillCandidates();
      if (request !== requests.current.skills) return;
      setSkillCandidates(data.candidates);
    } catch (e) {
      if (request !== requests.current.skills) return;
      setSkillCandidates([]);
      failed('skills', e);
    }
    setLoadingCandidates(false);
  }, [begin, failed]);

  // review gate:用户点「生成草稿」才写 _drafts/<name>/SKILL.md
  const handleGenerateDraft = async (name: string) => {
    setActingOnSkill(name);
    try {
      await evolutionApi.generateSkillDraft(name);
      addToast('success', `已为「${name}」生成草稿 SKILL.md`);
      await loadSkillCandidates();
    } catch (e) {
      addToast('error', `生成草稿失败: ${e instanceof Error ? e.message : '未知错误'}`);
    }
    setActingOnSkill(null);
  };

  // review gate:用户点「激活」才把草稿复制到正式 skills/ + curator Draft→Active
  const handleActivateSkill = async (name: string) => {
    setActingOnSkill(name);
    try {
      await evolutionApi.activateSkillDraft(name);
      addToast('success', `技能「${name}」已激活,下次加载时生效`);
      await loadSkillCandidates();
    } catch (e) {
      addToast('error', `激活失败: ${e instanceof Error ? e.message : '未知错误'}`);
    }
    setActingOnSkill(null);
  };

  const loadCuratorStatus = useCallback(async () => {
    const request = begin('curator');
    try {
      const res = await evolutionApi.curator('status');
      if (request !== requests.current.curator) return;
      setCuratorStatus(res.status ?? null);
    } catch (e) {
      if (request !== requests.current.curator) return;
      setCuratorStatus(null);
      failed('curator', e);
    }
  }, [begin, failed]);

  const loadEvidence = useCallback(
    async (filter: EvidenceInboxFilter) => {
      const request = begin('inbox');
      setLoadingEvidence(true);
      try {
        const data = await evolutionApi.listEvidence(filter);
        if (request !== requests.current.inbox) return;
        setEvidenceCandidates(data.candidates);
      } catch (e) {
        if (request !== requests.current.inbox) return;
        setEvidenceCandidates([]);
        failed('inbox', e);
      }
      setLoadingEvidence(false);
    },
    [begin, failed]
  );

  const selectEvidenceFilter = (filter: EvidenceInboxFilter) => {
    currentFilter.current = filter;
    setEditingEvidence(null);
    setEvidenceCandidates([]);
    setEvidenceFilter(filter);
    void loadEvidence(filter);
  };

  const runEvidenceAction = async (
    action: 'edit' | 'accept' | 'reject' | 'undo',
    candidateId: string,
    content?: string
  ) => {
    setActingOnEvidence(candidateId);
    try {
      await evolutionApi.evidenceAction(action, candidateId, content);
      setEditingEvidence(null);
      addToast(
        'success',
        `候选已${action === 'accept' ? '采纳' : action === 'reject' ? '拒绝' : action === 'undo' ? '撤销' : '更新'}`
      );
      await Promise.all([loadEvidence(currentFilter.current), loadDashboard(), loadProposals()]);
    } catch (e) {
      addToast('error', `操作失败: ${e instanceof Error ? e.message : '未知错误'}`);
      await loadEvidence(currentFilter.current);
    }
    setActingOnEvidence(null);
  };

  useEffect(() => {
    loadDashboard();
    loadProposals();
    loadSkillCandidates();
    loadCuratorStatus();
    loadEvidence('pending');
    const generations = requests.current;
    return () => {
      for (const key of Object.keys(generations) as Source[]) generations[key]++;
    };
  }, [loadDashboard, loadProposals, loadSkillCandidates, loadCuratorStatus, loadEvidence]);

  // ── Actions
  const runReview = async () => {
    setReviewing(true);
    setReviewResult(null);
    setReviewError(null);
    try {
      const res = await evolutionApi.review();
      // A failed memory write may still leave a supported candidate and a
      // durable Inbox receipt. Keep those facts alongside the reported error.
      setReviewResult(res);
      if (res.evidence_candidate || res.success) {
        await loadEvidence(currentFilter.current);
      }
    } catch (e: unknown) {
      setReviewError(e instanceof Error ? e.message : 'Unknown error');
    }
    setReviewing(false);
  };

  const runCurator = async () => {
    setCuratorLoading(true);
    setCuratorMsg(null);
    setTransitions([]);
    try {
      const res = await evolutionApi.curator('run');
      if (res.error) {
        setCuratorMsg(`操作失败，${res.error}`);
      } else {
        setTransitions(res.transitions ?? []);
        setCuratorMsg(res.count ? `已更新 ${res.count} 项` : '当前无需调整');
        await loadCuratorStatus();
      }
    } catch (e: unknown) {
      setCuratorMsg(`Error: ${e instanceof Error ? e.message : 'Unknown error'}`);
    }
    setCuratorLoading(false);
  };

  const pendingSkills = allSkills.filter((skill) => !skill.activated);
  const skillCandidates = page === 'review' ? pendingSkills : allSkills;
  const review = page === 'review';
  const retry = (source: Source, action: () => Promise<void>) =>
    errors[source] ? (
      <div
        role="alert"
        className="flex items-center justify-between gap-3 rounded-lg border border-[var(--border-primary)] p-3 text-xs text-[var(--color-error-text)]"
      >
        <span>读取失败，{errors[source]}</span>
        <button className="shrink-0 underline" onClick={() => void action()}>
          重试
        </button>
      </div>
    ) : null;
  return (
    <div className="space-y-5">
      <nav
        aria-label="自进化内容"
        className="flex flex-wrap gap-1 rounded-lg bg-[var(--bg-hover)] p-1"
      >
        {pages.map(([key, label]) =>
          key === 'memory' && !isTauri() ? null : (
            <button
              key={key}
              aria-current={page === key ? 'page' : undefined}
              className="flex-1 whitespace-nowrap rounded-md px-3 py-2 text-xs font-medium text-[var(--text-secondary)] transition-colors hover:text-[var(--text-primary)] aria-[current=page]:bg-[var(--bg-primary)] aria-[current=page]:text-[var(--text-primary)] aria-[current=page]:shadow-sm"
              onClick={() => setPage(key)}
            >
              {label}
            </button>
          )
        )}
      </nav>
      {review && (
        <>
          <p className="text-xs leading-5 text-[var(--text-secondary)]">
            核对来源后，决定要让 Echo 记住什么。采纳后可在长期记忆中管理。
          </p>
          <section>
            <div className="flex items-center justify-between mb-3">
              <div className="flex items-center gap-2">
                <Inbox size={14} style={{ color: 'var(--accent)' }} />
                <h3 className="text-sm font-semibold" style={{ color: 'var(--text-primary)' }}>
                  记忆建议
                </h3>
                {evidenceCandidates.length > 0 && (
                  <span
                    className="rounded-full px-1.5 py-0.5 text-xs font-medium"
                    style={{ background: 'var(--accent-bg)', color: 'var(--accent)' }}
                  >
                    {evidenceCandidates.length}
                  </span>
                )}
              </div>
              <button
                onClick={() => loadEvidence(evidenceFilter)}
                disabled={loadingEvidence}
                className="p-1 transition-colors"
                style={{ color: 'var(--accent)' }}
                title="刷新记忆建议"
              >
                <RefreshCw size={12} className={loadingEvidence ? 'animate-spin' : ''} />
              </button>
            </div>

            <div
              className="grid grid-cols-3 gap-0.5 rounded-md p-0.5 mb-3"
              style={{ background: 'var(--bg-hover)' }}
            >
              {(['pending', 'expired', 'applied'] as const).map((filter) => (
                <button
                  key={filter}
                  aria-pressed={filter === evidenceFilter}
                  disabled={!!actingOnEvidence}
                  onClick={() => selectEvidenceFilter(filter)}
                  className="rounded px-2 py-1 text-xs font-medium transition-colors"
                  style={{
                    background: evidenceFilter === filter ? 'var(--bg-primary)' : 'transparent',
                    color:
                      evidenceFilter === filter ? 'var(--text-primary)' : 'var(--text-tertiary)',
                  }}
                >
                  {filter === 'pending' ? '待确认' : filter === 'expired' ? '已过期' : '可撤销'}
                </button>
              ))}
            </div>

            {retry('inbox', () => loadEvidence(evidenceFilter)) ??
              (evidenceCandidates.length > 0 ? (
                <div className="space-y-2">
                  {evidenceCandidates.map((candidate) => {
                    const isEditing = editingEvidence === candidate.candidate_id;
                    const isActing = actingOnEvidence === candidate.candidate_id;
                    const isMemoryMerge = candidate.action.kind === 'merge_memories';
                    return (
                      <div
                        key={candidate.candidate_id}
                        className="rounded-lg border p-3"
                        style={{ borderColor: 'var(--border-primary)' }}
                      >
                        <div className="flex items-center justify-between gap-2 mb-2">
                          <div className="flex items-center gap-1.5 min-w-0">
                            <span
                              className="rounded px-1.5 py-0.5 text-xs shrink-0"
                              style={{
                                background: 'var(--bg-hover)',
                                color: 'var(--text-secondary)',
                              }}
                            >
                              {evidenceKind[candidate.kind] ?? candidate.kind}
                            </span>
                            {candidate.expired && (
                              <span
                                className="flex items-center gap-1 rounded px-1.5 py-0.5 text-xs shrink-0"
                                style={{
                                  background: 'var(--bg-hover)',
                                  color: 'var(--color-warning, orange)',
                                }}
                              >
                                <AlertTriangle size={9} /> 已过期
                              </span>
                            )}
                            <span
                              className="font-mono text-xs truncate"
                              style={{ color: 'var(--text-tertiary)' }}
                            >
                              {
                                { user: '个人', workspace: '工作区', session: '当前会话' }[
                                  candidate.scope.kind
                                ]
                              }{' '}
                              · {isMemoryMerge ? '合并记忆' : '保存记忆'}
                            </span>
                          </div>
                          <span className="font-mono text-xs" style={{ color: 'var(--accent)' }}>
                            {Math.round(candidate.confidence * 100)}% 置信度
                          </span>
                        </div>

                        {isEditing ? (
                          <textarea
                            aria-label="建议内容"
                            value={evidenceEditText}
                            onChange={(event) => setEvidenceEditText(event.target.value)}
                            rows={3}
                            className="w-full resize-y rounded-md border px-2 py-1.5 text-xs outline-none"
                            style={{
                              borderColor: 'var(--border-primary)',
                              background: 'var(--bg-primary)',
                              color: 'var(--text-primary)',
                            }}
                          />
                        ) : (
                          <p
                            className="whitespace-pre-wrap break-words text-sm leading-6"
                            style={{ color: 'var(--text-primary)' }}
                          >
                            {candidate.content}
                          </p>
                        )}

                        <EvidenceDetails candidate={candidate} />
                        <div className="flex items-center justify-end gap-1.5 mt-3">
                          {candidate.status !== 'applied' &&
                            !candidate.expired &&
                            !isMemoryMerge &&
                            (isEditing ? (
                              <>
                                <button
                                  onClick={() => setEditingEvidence(null)}
                                  className="inline-flex items-center gap-1 rounded px-2 py-1.5 text-xs hover:bg-[var(--bg-hover)] disabled:opacity-50"
                                  title="取消编辑"
                                  style={{ color: 'var(--text-tertiary)' }}
                                >
                                  <X size={12} />
                                </button>
                                <button
                                  onClick={() =>
                                    runEvidenceAction(
                                      'edit',
                                      candidate.candidate_id,
                                      evidenceEditText
                                    )
                                  }
                                  disabled={!!actingOnEvidence || !evidenceEditText.trim()}
                                  className="inline-flex items-center gap-1 rounded px-2 py-1.5 text-xs hover:bg-[var(--bg-hover)] disabled:opacity-50"
                                  title="保存编辑"
                                  style={{ color: 'var(--accent)' }}
                                >
                                  <Save size={12} />
                                </button>
                              </>
                            ) : (
                              <button
                                onClick={() => {
                                  setEditingEvidence(candidate.candidate_id);
                                  setEvidenceEditText(candidate.content);
                                }}
                                className="inline-flex items-center gap-1 rounded px-2 py-1.5 text-xs hover:bg-[var(--bg-hover)] disabled:opacity-50"
                                title="编辑候选"
                                style={{ color: 'var(--text-tertiary)' }}
                              >
                                <Pencil size={12} /> 编辑
                              </button>
                            ))}
                          {candidate.status !== 'applied' && (
                            <button
                              onClick={() => runEvidenceAction('reject', candidate.candidate_id)}
                              disabled={!!actingOnEvidence || isEditing}
                              className="inline-flex items-center gap-1 rounded px-2 py-1.5 text-xs hover:bg-[var(--bg-hover)] disabled:opacity-50"
                              title="拒绝候选"
                              style={{ color: 'var(--color-error)' }}
                            >
                              <X size={13} /> 拒绝
                            </button>
                          )}
                          {candidate.status !== 'applied' && !candidate.expired ? (
                            <button
                              onClick={() => runEvidenceAction('accept', candidate.candidate_id)}
                              disabled={!!actingOnEvidence || isEditing}
                              className="inline-flex items-center gap-1 rounded px-2 py-1.5 text-xs hover:bg-[var(--bg-hover)] disabled:opacity-50"
                              title={isMemoryMerge ? '采纳并执行记忆合并' : '采纳候选'}
                              style={{ color: 'var(--color-success)' }}
                            >
                              {isActing ? (
                                <RefreshCw size={13} className="animate-spin" />
                              ) : (
                                <>
                                  <Check size={13} />
                                  {isMemoryMerge ? '合并' : '采纳'}
                                </>
                              )}
                            </button>
                          ) : candidate.status === 'applied' ? (
                            <button
                              onClick={() => runEvidenceAction('undo', candidate.candidate_id)}
                              disabled={!!actingOnEvidence || isEditing}
                              className="inline-flex items-center gap-1 rounded px-2 py-1.5 text-xs hover:bg-[var(--bg-hover)] disabled:opacity-50"
                              title="撤销采纳"
                              style={{ color: 'var(--text-secondary)' }}
                            >
                              {isActing ? (
                                <RefreshCw size={13} className="animate-spin" />
                              ) : (
                                <>
                                  <Undo2 size={13} />
                                  撤销
                                </>
                              )}
                            </button>
                          ) : null}
                        </div>
                      </div>
                    );
                  })}
                </div>
              ) : (
                <div className="py-4 text-center text-xs" style={{ color: 'var(--text-tertiary)' }}>
                  {loadingEvidence ? (
                    <RefreshCw size={16} className="mx-auto mb-1 animate-spin" />
                  ) : (
                    <Inbox size={20} className="mx-auto mb-1" />
                  )}
                  {loadingEvidence ? '加载中...' : '当前筛选下没有候选。'}
                </div>
              ))}
          </section>
        </>
      )}
      {page === 'memory' && isTauri() && <ManagedMemorySection />}
      {(page === 'rules' ||
        (review && (proposals.length > 0 || errors.rules || loadingProposals))) &&
        (retry('rules', loadProposals) ?? (
          <>
            <RuleSuggestions
              proposals={proposals}
              loadingProposals={loadingProposals}
              promotingKey={promotingKey}
              handlePromote={handlePromote}
              loadProposals={loadProposals}
            />
          </>
        ))}
      {(page === 'skills' ||
        (review && (pendingSkills.length > 0 || errors.skills || loadingCandidates))) &&
        (retry('skills', loadSkillCandidates) ?? (
          <>
            <SkillSuggestions
              skillCandidates={skillCandidates}
              loadingCandidates={loadingCandidates}
              actingOnSkill={actingOnSkill}
              handleActivateSkill={handleActivateSkill}
              handleGenerateDraft={handleGenerateDraft}
              loadSkillCandidates={loadSkillCandidates}
            />
          </>
        ))}
      {review && (
        <>
          {' '}
          {/* ── Run Review ── */}
          <RunReview
            reviewing={reviewing}
            reviewError={reviewError}
            runReview={runReview}
            reviewResult={reviewResult}
          />
        </>
      )}
      {page === 'skills' &&
        (retry('curator', loadCuratorStatus) ?? (
          <>
            <SkillMaintenance
              curatorLoading={curatorLoading}
              curatorMsg={curatorMsg}
              curatorStatus={curatorStatus}
              transitions={transitions}
              runCurator={runCurator}
            />
          </>
        ))}
      {page === 'history' &&
        (retry('dashboard', loadDashboard) ?? (
          <>
            <EvolutionHistory
              dashboard={dashboard}
              loadingDashboard={loadingDashboard}
              loadDashboard={loadDashboard}
              triggerDelivery={triggerDelivery}
            />
          </>
        ))}
    </div>
  );
}

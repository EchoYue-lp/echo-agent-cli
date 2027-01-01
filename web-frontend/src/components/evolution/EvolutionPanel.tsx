import { EvolutionHistory } from './EvolutionHistory';
import { SkillMaintenance } from './SkillMaintenance';
import { RunReview } from './RunReview';
import { SkillSuggestions } from './SkillSuggestions';
import { RuleSuggestions } from './RuleSuggestions';
import { useCallback, useEffect, useLayoutEffect, useState, useRef } from 'react';
import { RefreshCw, Inbox, Check, X, Undo2, Pencil, Save, AlertTriangle } from 'lucide-react';
import {
  evolutionApi,
  evidenceActionWitness,
  reconcileEvidenceAction,
  type ProductDataScope,
} from '../../api/endpoints';
import { isTauri } from '../../lib/tauri-bridge';
import { useToastStore } from '../../stores/toastStore';
import { ManagedMemorySection } from './ManagedMemorySection';
import type {
  CuratorStatus,
  CuratorTransition,
  DashboardMetrics,
  RuleProposal,
  ReviewedRuleProposal,
  RuleReviewScope,
  RulePromotionReceipt,
  ReviewedSkillCandidate,
  ReviewedSkillDraft,
  SkillReviewScope,
  EvidenceCandidate,
  EvidenceInboxFilter,
} from '../../types/api';

import { useWorkspaceStore } from '../../stores/workspaceStore';
import { productDataScope, sameProductDataScope } from '../../lib/productDataScope';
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

function sameRuleScope(a: RuleReviewScope, b: RuleReviewScope) {
  return (
    a.workspace_id === b.workspace_id &&
    a.workspace_generation === b.workspace_generation &&
    a.database_id === b.database_id &&
    a.product_data_generation === b.product_data_generation &&
    a.review_generation === b.review_generation &&
    a.rules_path_sha256 === b.rules_path_sha256
  );
}

function sameSkillScope(a: SkillReviewScope, b: SkillReviewScope) {
  return (
    a.workspace_id === b.workspace_id &&
    a.workspace_generation === b.workspace_generation &&
    a.database_id === b.database_id &&
    a.product_data_generation === b.product_data_generation &&
    a.review_generation === b.review_generation &&
    a.skills_path_sha256 === b.skills_path_sha256
  );
}

type EvolutionNotice = { tone: 'success' | 'warning' | 'error'; text: string };
type EvidenceAction = 'edit' | 'accept' | 'reject' | 'undo';

type RuleHandle = Pick<
  RulePromotionReceipt,
  'promotion_id' | 'memory_key' | 'namespace' | 'source_sha256' | 'rule_sha256'
> & { scope: RuleReviewScope };

type RuleRecovery = { handle: RuleHandle; next: 'check' | 'refresh'; message: string };
type RuleAction =
  | { kind: 'apply'; item: ReviewedRuleProposal }
  | { kind: 'check' | 'refresh'; handle: RuleHandle };

// 只保存尚未取得权威回执的原号及校验字段，面板卸载也不能把丢响应当作未写。
// 持久阶段始终由原库提供。这里不保存候选正文或写入请求。
const unansweredRules = new Map<string, RuleHandle>();

function ruleHandle(
  scope: RuleReviewScope,
  source: ReviewedRuleProposal | RulePromotionReceipt
): RuleHandle {
  const { memory_key, namespace } = 'proposal' in source ? source.proposal : source;
  return {
    scope,
    memory_key,
    namespace,
    promotion_id: source.promotion_id,
    source_sha256: source.source_sha256,
    rule_sha256: source.rule_sha256,
  };
}

function handleKey({ scope, promotion_id }: RuleHandle) {
  return JSON.stringify([
    scope.workspace_id,
    scope.workspace_generation,
    scope.database_id,
    scope.product_data_generation,
    scope.review_generation,
    scope.rules_path_sha256,
    promotion_id,
  ]);
}

function matchesRuleReceipt(handle: RuleHandle, receipt: RulePromotionReceipt) {
  return (
    receipt.promotion_id === handle.promotion_id &&
    receipt.memory_key === handle.memory_key &&
    JSON.stringify(receipt.namespace) === JSON.stringify(handle.namespace) &&
    receipt.source_sha256 === handle.source_sha256 &&
    receipt.rule_sha256 === handle.rule_sha256
  );
}

function recoveryFor(handle: RuleHandle, receipt?: RulePromotionReceipt | null): RuleRecovery {
  if (receipt && !matchesRuleReceipt(handle, receipt)) {
    return { handle, next: 'check', message: '回执与原候选不匹配，请核对原操作，勿重复采纳。' };
  }
  return receipt?.phase === 'effects_applied'
    ? { handle, next: 'refresh', message: '规则已写入，尚未确认生效。只需刷新规则，无需重复采纳。' }
    : { handle, next: 'check', message: '采纳结果未确认，请核对原回执，勿重复采纳。' };
}

export function EvolutionPanel() {
  const current = useWorkspaceStore((state) => state.current);
  const switching = useWorkspaceStore((state) => state.isLoading);
  const selectionEpoch = useRef(0);
  const [selection, setSelection] = useState(0);
  // 即使 React 合并 A → B → A，也不能让旧页面的回执更新新页面。
  useLayoutEffect(
    () =>
      useWorkspaceStore.subscribe((next, previous) => {
        if (
          next.isLoading !== previous.isLoading ||
          !sameProductDataScope(productDataScope(next.current), productDataScope(previous.current))
        ) {
          setSelection(++selectionEpoch.current);
        }
      }),
    []
  );
  return switching ? null : (
    <EvolutionWorkspace
      key={selection}
      {...productDataScope(current)}
      selected={() => selectionEpoch.current === selection}
    />
  );
}

function EvolutionWorkspace({
  workspaceId,
  workspaceGeneration,
  selected,
}: ProductDataScope & { selected: () => boolean }) {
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
  const active = useCallback(
    () =>
      selected() &&
      !useWorkspaceStore.getState().isLoading &&
      sameProductDataScope(
        { workspaceId, workspaceGeneration },
        productDataScope(useWorkspaceStore.getState().current)
      ),
    [selected, workspaceId, workspaceGeneration]
  );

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
  const [proposals, setProposals] = useState<(RuleProposal | ReviewedRuleProposal)[]>([]);
  const [loadingProposals, setLoadingProposals] = useState(false);
  const [promotingKey, setPromotingKey] = useState<string | null>(null);

  const ruleBusy = useRef(false);
  const [ruleNotice, setRuleNotice] = useState<string | null>(null);
  const [recoveries, setRecoveries] = useState<RuleRecovery[]>([]);

  // ── Skill candidates state(技能自动创建:检测 → 草稿 → 激活)
  const [skillDrafts, setSkillDrafts] = useState<ReviewedSkillCandidate[]>([]);
  const [loadingCandidates, setLoadingCandidates] = useState(false);
  const [actingOnSkill, setActingOnSkill] = useState<string | null>(null);
  const [skillNotice, setSkillNotice] = useState<EvolutionNotice | null>(null);
  const [skillRecovery, setSkillRecovery] = useState<{
    name: string;
    reviewed: ReviewedSkillDraft;
  } | null>(null);

  const [evidenceCandidates, setEvidenceCandidates] = useState<EvidenceCandidate[]>([]);
  const [evidenceFilter, setEvidenceFilter] = useState<EvidenceInboxFilter>('pending');
  const [evidenceNext, setEvidenceNext] = useState<string | null>(null);
  const [loadingEvidence, setLoadingEvidence] = useState(false);
  const [actingOnEvidence, setActingOnEvidence] = useState<string | null>(null);
  const [editingEvidence, setEditingEvidence] = useState<string | null>(null);
  const [evidenceEditText, setEvidenceEditText] = useState('');
  const [evidenceNotice, setEvidenceNotice] = useState<EvolutionNotice | null>(null);

  // ── Review state
  const [reviewing, setReviewing] = useState(false);
  const [reviewResult, setReviewResult] = useState<Awaited<
    ReturnType<typeof evolutionApi.review>
  > | null>(null);
  const [reviewError, setReviewError] = useState<string | null>(null);
  const [reviewProjectionNotice, setReviewProjectionNotice] = useState<EvolutionNotice | null>(
    null
  );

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
      const data = await evolutionApi.dashboard({ workspaceId, workspaceGeneration });
      if (request !== requests.current.dashboard) return;
      setDashboard(data.metrics);
      setTriggerDelivery(data.trigger_delivery ?? null);
    } catch (e) {
      if (request !== requests.current.dashboard) return;
      setDashboard(null);
      failed('dashboard', e);
    }
    setLoadingDashboard(false);
  }, [begin, failed, workspaceId, workspaceGeneration]);

  const loadProposals = useCallback(
    async (blocked = false) => {
      if (ruleBusy.current) return;
      const request = begin('rules');
      setLoadingProposals(true);
      try {
        const items: (ReviewedRuleProposal | RuleProposal)[] = [];
        const cursors = new Set<string>();
        const pending = new Map<string, RuleRecovery>();
        let observed: RuleReviewScope | undefined;
        let after: string | undefined;
        for (;;) {
          const data = await evolutionApi.scanProposals(
            { workspaceId, workspaceGeneration },
            after
          );
          if (request !== requests.current.rules) return;
          if ('proposals' in data) {
            // 旧 HTTP 只有展示信息，不能用键名补齐版本。
            if (observed) throw new Error('规则列表版本已变更，请刷新');
            items.push(...data.proposals);
            break;
          }
          observed ??= data.observed_scope;
          if (
            observed.workspace_id !== workspaceId ||
            observed.workspace_generation !== workspaceGeneration ||
            !sameRuleScope(observed, data.observed_scope) ||
            data.items.some((item) => !sameRuleScope(item.scope, data.observed_scope))
          ) {
            throw new Error('原工作区或审核代次已变更，请刷新');
          }
          for (const receipt of data.pending ?? []) {
            if (receipt.phase !== 'prepared' && receipt.phase !== 'effects_applied') {
              throw new Error('未完成规则的回执阶段异常，请刷新');
            }
            const handle = ruleHandle(observed, receipt);
            const prior =
              pending.get(handle.promotion_id)?.handle ?? unansweredRules.get(handleKey(handle));
            if (prior && !matchesRuleReceipt(prior, receipt))
              throw new Error('原规则回执不一致，请刷新核对');
            pending.set(handle.promotion_id, recoveryFor(prior ?? handle, receipt));
          }
          items.push(...data.items);
          if (data.next === null) break;
          if (typeof data.next !== 'string' || cursors.has(data.next))
            throw new Error('规则列表分页异常，请刷新');
          cursors.add(data.next);
          after = data.next;
        }
        for (const handle of unansweredRules.values()) {
          if (
            observed &&
            sameRuleScope(observed, handle.scope) &&
            !pending.has(handle.promotion_id)
          ) {
            pending.set(handle.promotion_id, recoveryFor(handle));
          }
        }
        setProposals(items);
        setRecoveries([...pending.values()]);
        setRuleNotice(
          blocked && pending.size === 0 ? '仍有待处理的关联规则操作，请处理后刷新列表。' : null
        );
      } catch (e) {
        if (request !== requests.current.rules) return;
        failed('rules', e);
      } finally {
        if (request === requests.current.rules) setLoadingProposals(false);
      }
    },
    [begin, failed, workspaceId, workspaceGeneration]
  );

  const handleRule = async (action: RuleAction) => {
    if (ruleBusy.current || loadingProposals) return;
    if (
      action.kind === 'apply' &&
      (ruleNotice || recoveries.length || !proposals.includes(action.item))
    )
      return;
    const handle =
      action.kind === 'apply' ? ruleHandle(action.item.scope, action.item) : action.handle;
    const request = requests.current.rules;
    const active = () =>
      request === requests.current.rules &&
      selected() &&
      !useWorkspaceStore.getState().isLoading &&
      sameProductDataScope(
        { workspaceId, workspaceGeneration },
        productDataScope(useWorkspaceStore.getState().current)
      );
    if (!active()) return;
    const { scope, promotion_id: id } = handle;
    const key = handleKey(handle);
    if (action.kind === 'apply') {
      if (unansweredRules.has(key)) return;
      unansweredRules.set(key, handle);
    }
    ruleBusy.current = true;
    setPromotingKey(id);
    const readReceipt = () => evolutionApi.rulePromotionReceipt(scope, id);
    let receipt: RulePromotionReceipt | null = null;
    let error = '';
    let lookupError = '';
    let knownNoWrite = false;
    try {
      receipt =
        action.kind === 'apply'
          ? await evolutionApi.promoteRule(action.item)
          : action.kind === 'refresh'
            ? await evolutionApi.refreshRuleProjection(scope, id)
            : await readReceipt();
    } catch (e) {
      error = e instanceof Error ? e.message : '采纳结果未确认';
      knownNoWrite =
        action.kind === 'apply' && /^(preflight_failed|review_blocked|not_applied):/.test(error);
      if (!knownNoWrite && action.kind !== 'check' && active()) {
        try {
          receipt = await readReceipt();
        } catch (lookup) {
          // 查证失败不能替代写入结果，尤其不能据此放开第二次采纳。
          lookupError =
            lookup instanceof Error && /^(scope_mismatch|refresh_required):/.test(lookup.message)
              ? lookup.message
              : '无法核对原回执';
        }
      }
    } finally {
      ruleBusy.current = false;
      if (active()) setPromotingKey(null);
    }
    const verified = receipt && matchesRuleReceipt(handle, receipt) ? receipt : null;
    const rejected =
      /^(refresh_required|scope_mismatch|conflict|rejected):/.test(error) ||
      (action.kind === 'refresh' && error.startsWith('receipt_required:'));
    const rejectedApply = action.kind === 'apply' && rejected;
    const terminal = verified?.phase === 'committed' || verified?.phase === 'not_applied';
    if ((terminal || knownNoWrite || rejectedApply) && unansweredRules.get(key) === handle) {
      unansweredRules.delete(key);
    }
    if (!active()) return;
    if (knownNoWrite && error.startsWith('review_blocked:')) {
      // 本次没有认领。重读原作用域的未决操作，不拿刚点击的候选号代替。
      await loadProposals(true);
    } else if (knownNoWrite || (rejectedApply && !receipt)) {
      setRuleNotice(error);
    } else if (terminal) {
      setRecoveries((old) => old.filter((row) => row.handle.promotion_id !== id));
      if (verified.phase === 'not_applied') {
        setRuleNotice('原文件或记忆已变化，规则未写入，请刷新后重新审阅。');
      } else if (rejected) {
        // 历史提交能结清原号，不能证明本次被拒的采纳或刷新成功。
        setRuleNotice(
          error.startsWith('receipt_required:')
            ? '规则状态冲突。原回执显示曾经提交，本次刷新未确认，请重新加载列表。'
            : error
        );
      } else {
        setRuleNotice(null);
        addToast(
          'success',
          error || action.kind === 'check'
            ? '已核实原规则采纳回执'
            : '规则已写入 learned-rules.md 并生效'
        );
        await Promise.all([loadProposals(), loadDashboard()]);
      }
    } else {
      const next = recoveryFor(handle, receipt);
      next.message = [error, lookupError, next.message].filter(Boolean).join(' ');
      setRecoveries((old) => [...old.filter((row) => row.handle.promotion_id !== id), next]);
    }
  };

  // ── Skill candidates(技能自动创建闭环)
  const loadSkillDrafts = useCallback(async () => {
    const request = begin('skills');
    setLoadingCandidates(true);
    try {
      const data = await evolutionApi.listSkillDrafts({ workspaceId, workspaceGeneration });
      if (request !== requests.current.skills) return;
      if (
        data.observed_scope.workspace_id !== workspaceId ||
        data.observed_scope.workspace_generation !== workspaceGeneration ||
        data.items.some((item) => !sameSkillScope(item.scope, data.observed_scope))
      ) {
        throw new Error('scope_mismatch: 原技能审核范围已变更，请刷新');
      }
      setSkillDrafts(data.items);
    } catch (e) {
      if (request !== requests.current.skills) return;
      setSkillDrafts([]);
      failed('skills', e);
    } finally {
      if (request === requests.current.skills) setLoadingCandidates(false);
    }
  }, [begin, failed, workspaceId, workspaceGeneration]);

  // review gate:用户点「生成草稿」才写 _drafts/<name>/SKILL.md
  const handleGenerateDraft = async (reviewed: ReviewedSkillCandidate) => {
    if (actingOnSkill !== null) return;
    setActingOnSkill(reviewed.name);
    setSkillNotice(null);
    try {
      const result = await evolutionApi.generateSkillDraft(
        { workspaceId, workspaceGeneration },
        reviewed.name,
        reviewed.candidate_sha256
      );
      if (!active()) return;
      if (result.conflict || result.success === false) {
        setSkillNotice({
          tone: 'error',
          text: result.conflict?.reason ?? result.error ?? '生成草稿失败',
        });
      } else {
        setSkillNotice({ tone: 'success', text: `已为「${reviewed.name}」生成草稿 SKILL.md` });
      }
      await loadSkillDrafts();
    } catch (e) {
      if (!active()) return;
      setSkillNotice({
        tone: 'error',
        text: e instanceof Error ? e.message : '生成草稿失败',
      });
      await loadSkillDrafts();
    } finally {
      if (active()) setActingOnSkill(null);
    }
  };

  // review gate:用户点「激活」才把 reviewed 草稿复制到正式 skills/ + curator Draft→Active
  const handleActivateSkill = async (reviewed: ReviewedSkillDraft) => {
    if (actingOnSkill !== null) return;
    setActingOnSkill(reviewed.name);
    setSkillNotice(null);
    try {
      const outcome = await evolutionApi.activateReviewedSkillDraft(
        { workspaceId, workspaceGeneration },
        reviewed
      );
      if (!active()) return;
      if (outcome.mutation_state === 'conflict' || outcome.mutation_state === 'rejected') {
        setSkillRecovery(null);
        setSkillNotice({
          tone: 'error',
          text: outcome.conflict?.reason ?? outcome.error ?? '原技能候选已变更，请重新审阅。',
        });
        await loadSkillDrafts();
        return;
      }
      if (outcome.mutation_state === 'unknown') {
        setSkillRecovery(null);
        setSkillNotice({
          tone: 'warning',
          text: outcome.error ?? '技能激活结果未确认，已刷新列表，请核对原候选。',
        });
        await loadSkillDrafts();
        return;
      }
      if (outcome.projection_state === 'degraded' || outcome.status === 'degraded') {
        setSkillRecovery({ name: reviewed.name, reviewed });
        setSkillNotice({
          tone: 'warning',
          text: `已保存并激活，但尚未加载：${outcome.runtime_error ?? '运行时尚未加载该技能'}`,
        });
        await loadSkillDrafts();
        return;
      }
      setSkillRecovery(null);
      setSkillNotice({
        tone: 'success',
        text:
          outcome.mutation_state === 'unchanged'
            ? `技能「${reviewed.name}」已是激活状态`
            : `技能「${reviewed.name}」已激活，下次加载时生效`,
      });
      await loadSkillDrafts();
    } catch (e) {
      if (!active()) return;
      setSkillNotice({
        tone: 'error',
        text: e instanceof Error ? e.message : '激活失败',
      });
      await loadSkillDrafts();
    } finally {
      if (active()) setActingOnSkill(null);
    }
  };

  // 投影 degraded 后只重试加载：原样重发同一 reviewed（08a 幂等 → Unchanged），不写第二批。
  const handleRetrySkillLoad = async (reviewed: ReviewedSkillDraft) => {
    await handleActivateSkill(reviewed);
  };

  const loadCuratorStatus = useCallback(async () => {
    const request = begin('curator');
    try {
      const res = await evolutionApi.curator({ workspaceId, workspaceGeneration }, 'status');
      if (request !== requests.current.curator) return;
      setCuratorStatus(res.status ?? null);
    } catch (e) {
      if (request !== requests.current.curator) return;
      setCuratorStatus(null);
      failed('curator', e);
    }
  }, [begin, failed, workspaceId, workspaceGeneration]);

  const loadEvidence = useCallback(
    async (filter: EvidenceInboxFilter, after?: string): Promise<EvidenceCandidate[] | null> => {
      const request = begin('inbox');
      setLoadingEvidence(true);
      try {
        const scope = { workspaceId, workspaceGeneration };
        const data = after
          ? await evolutionApi.listEvidence(scope, filter, after)
          : await evolutionApi.listEvidence(scope, filter);
        if (after && data.next === after) throw new Error('候选列表游标未推进，请刷新');
        if (request !== requests.current.inbox) return null;
        if (
          data.observed_scope &&
          (data.observed_scope.workspace_id !== workspaceId ||
            data.observed_scope.workspace_generation !== workspaceGeneration)
        ) {
          throw new Error('scope_mismatch: 原工作区或代次已变更，请刷新');
        }
        setEvidenceNext(data.next ?? null);
        setEvidenceCandidates((previous) =>
          after
            ? [
                ...new Map(
                  [...previous, ...data.candidates].map((row) => [row.candidate_id, row])
                ).values(),
              ]
            : data.candidates
        );
        return data.candidates;
      } catch (e) {
        if (request !== requests.current.inbox) return null;
        setEvidenceCandidates([]);
        setEvidenceNext(null);
        failed('inbox', e);
        return null;
      } finally {
        if (request === requests.current.inbox) setLoadingEvidence(false);
      }
    },
    [begin, failed, workspaceId, workspaceGeneration]
  );

  const selectEvidenceFilter = (filter: EvidenceInboxFilter) => {
    currentFilter.current = filter;
    setEditingEvidence(null);
    setEvidenceNotice(null);
    setEvidenceCandidates([]);
    setEvidenceNext(null);
    setEvidenceFilter(filter);
    void loadEvidence(filter);
  };

  // 状态改变后原候选可能已跨筛选或跨页。只有按原 ID 查询才能证明记录缺失。
  const originalCandidate = async (rows: EvidenceCandidate[], id: string) => {
    const row = rows.find((item) => item.candidate_id === id);
    if (row) return row;
    try {
      return await evolutionApi.readEvidence({ workspaceId, workspaceGeneration }, id);
    } catch {
      if (active())
        setEvidenceNotice({ tone: 'warning', text: '暂时无法核对原候选，请刷新后再查。' });
      return undefined;
    }
  };

  const runEvidenceAction = async (
    action: EvidenceAction,
    candidate: EvidenceCandidate,
    content?: string
  ) => {
    if (actingOnEvidence) return;
    const witness = evidenceActionWitness(candidate);
    if (!witness) {
      setEditingEvidence(null);
      setEvidenceNotice({
        tone: 'warning',
        text: '此候选来自旧版本，缺少版次或摘要；已刷新列表，请重新审阅。',
      });
      await loadEvidence(currentFilter.current);
      return;
    }
    setActingOnEvidence(candidate.candidate_id);
    setEvidenceNotice(null);
    try {
      const outcome = await evolutionApi.evidenceAction(
        { workspaceId, workspaceGeneration },
        action,
        candidate.candidate_id,
        witness,
        content
      );
      if (!active()) return;
      if (outcome.mutation_state === 'applied' || outcome.mutation_state === 'unchanged') {
        setEditingEvidence(null);
        const skillScan = outcome.skill_candidate_scan;
        const skillScanNotice =
          action === 'accept' && skillScan?.status === 'degraded'
            ? ' 技能候选扫描暂时降级，请稍后从技能页刷新。'
            : action === 'accept' && skillScan?.status === 'settled' && skillScan.new_candidates
              ? ` 已发现 ${skillScan.new_candidates} 个技能候选。`
              : '';
        setEvidenceNotice({
          tone: 'success',
          text:
            outcome.mutation_state === 'unchanged'
              ? '原操作此前已生效。'
              : action === 'accept'
                ? `候选已采纳。${skillScanNotice}`
                : action === 'reject'
                  ? '候选已拒绝。'
                  : action === 'undo'
                    ? '已撤销采纳。'
                    : '候选已更新。',
        });
        await Promise.all([loadEvidence(currentFilter.current), loadDashboard(), loadProposals()]);
        return;
      }
      if (outcome.mutation_state === 'conflict' || outcome.mutation_state === 'rejected') {
        setEvidenceNotice({
          tone: 'error',
          text: outcome.conflict?.reason ?? outcome.error ?? '原候选已变更，请重新审阅。',
        });
        if (action !== 'edit') setEditingEvidence(null);
        await loadEvidence(currentFilter.current);
        return;
      }
      // unknown：只读核对原候选，不自动重发
      setEvidenceNotice({
        tone: 'warning',
        text: outcome.error ?? '结果未确认，正在核对原候选。',
      });
      const next = await loadEvidence(currentFilter.current);
      if (!active() || next === null) return;
      const current = await originalCandidate(next, candidate.candidate_id);
      if (!active() || current === undefined) return;
      const resolution = reconcileEvidenceAction(current, witness, action);
      setEvidenceNotice({
        tone: resolution === 'applied' ? 'success' : 'warning',
        text:
          resolution === 'applied'
            ? '原操作已生效，已刷新列表。'
            : resolution === 'retry'
              ? '原操作未生效，可核对后重新操作。'
              : resolution === 'gone'
                ? '原候选已不存在，请刷新。'
                : resolution === 'conflict'
                  ? '原候选已变更，请重新审阅。'
                  : '结果仍未确认，请刷新后核对原候选。',
      });
    } catch (error) {
      if (!active()) return;
      const message = error instanceof Error ? error.message : '操作结果未确认';
      setEvidenceNotice({ tone: 'warning', text: message });
      const next = await loadEvidence(currentFilter.current);
      if (!active() || next === null) return;
      const current = await originalCandidate(next, candidate.candidate_id);
      if (!active() || current === undefined) return;
      const resolution = reconcileEvidenceAction(current, witness, action);
      if (resolution === 'applied') {
        setEvidenceNotice({ tone: 'success', text: `原操作已生效。${message}` });
      } else if (resolution === 'retry') {
        setEvidenceNotice({
          tone: 'warning',
          text: `${message}；原候选未变，可核对后重试。`,
        });
      } else if (resolution === 'gone') {
        setEvidenceNotice({ tone: 'error', text: `${message}；原候选已不存在。` });
      } else if (resolution === 'conflict') {
        setEvidenceNotice({
          tone: 'error',
          text: `${message}；原候选已变更，请重新审阅。`,
        });
      }
    } finally {
      if (active()) setActingOnEvidence(null);
    }
  };

  const generateReviewedSkillCandidate = async (candidate: EvidenceCandidate) => {
    if (actingOnEvidence) return;
    setActingOnEvidence(candidate.candidate_id);
    setEvidenceNotice(null);
    try {
      const outcome = await evolutionApi.generateReviewedSkillCandidate(
        { workspaceId, workspaceGeneration },
        candidate
      );
      if (!active()) return;
      if (outcome.success) {
        setEvidenceNotice({
          tone: 'success',
          text:
            outcome.mutation_state === 'unchanged'
              ? '技能候选此前已生成。'
              : `技能候选「${outcome.skill_candidate?.name ?? 'reviewed'}」已生成，请到技能页审阅草稿。`,
        });
        await Promise.all([loadEvidence(currentFilter.current), loadSkillDrafts()]);
      } else {
        setEvidenceNotice({
          tone: 'error',
          text: outcome.conflict?.reason ?? '技能候选生成未完成，请刷新后重试。',
        });
        await loadEvidence(currentFilter.current);
      }
    } catch (error) {
      if (active())
        setEvidenceNotice({
          tone: 'error',
          text: error instanceof Error ? error.message : '技能候选生成失败',
        });
    } finally {
      if (active()) setActingOnEvidence(null);
    }
  };

  useLayoutEffect(() => {
    const generations = requests.current;
    return () => {
      generations.rules++;
    };
  }, []);

  useEffect(() => {
    loadDashboard();
    loadProposals();
    loadSkillDrafts();
    loadCuratorStatus();
    loadEvidence('pending');
    const generations = requests.current;
    return () => {
      for (const key of Object.keys(generations) as Source[]) generations[key]++;
    };
  }, [loadDashboard, loadProposals, loadSkillDrafts, loadCuratorStatus, loadEvidence]);

  // ── Actions
  const runReview = async () => {
    setReviewing(true);
    setReviewResult(null);
    setReviewError(null);
    setReviewProjectionNotice(null);
    try {
      const res = await evolutionApi.review({ workspaceId, workspaceGeneration });
      if (!active()) return;
      if (
        res.observed_scope &&
        (res.observed_scope.workspace_id !== workspaceId ||
          res.observed_scope.workspace_generation !== workspaceGeneration)
      ) {
        throw new Error('审查结果来自其他工作区或代次，请刷新。');
      }
      // A failed memory write may still leave a supported candidate and a
      // durable Inbox receipt. Keep those facts alongside the reported error.
      setReviewResult(res);
      setReviewProjectionNotice(
        res.projection_settlement?.status === 'degraded'
          ? {
              tone: 'warning',
              text: `已生成建议，但热记忆显示尚未更新：${res.projection_settlement.error ?? '投影待刷新'}`,
            }
          : null
      );
      if (res.evidence_candidate || res.success) {
        await loadEvidence(currentFilter.current);
      }
    } catch (e: unknown) {
      if (!active()) return;
      setReviewError(e instanceof Error ? e.message : 'Unknown error');
    } finally {
      if (active()) setReviewing(false);
    }
  };

  const retryReviewProjection = async () => {
    try {
      const receipt = await evolutionApi.settleMemoryProjection({
        workspaceId,
        workspaceGeneration,
      });
      if (!active()) return;
      setReviewProjectionNotice(
        receipt.status === 'settled'
          ? { tone: 'success', text: '显示已刷新。' }
          : { tone: 'warning', text: `显示尚未更新：${receipt.error ?? '投影待刷新'}` }
      );
    } catch (e) {
      if (!active()) return;
      setReviewProjectionNotice({
        tone: 'error',
        text: e instanceof Error ? e.message : '刷新显示失败',
      });
    }
  };

  const runCurator = async () => {
    setCuratorLoading(true);
    setCuratorMsg(null);
    setTransitions([]);
    try {
      const res = await evolutionApi.curator({ workspaceId, workspaceGeneration }, 'run');
      if (!active()) return;
      if (res.error) {
        setCuratorMsg(`操作失败，${res.error}`);
      } else {
        setTransitions(res.transitions ?? []);
        setCuratorMsg(res.count ? `已更新 ${res.count} 项` : '当前无需调整');
        await loadCuratorStatus();
      }
    } catch (e: unknown) {
      if (!active()) return;
      setCuratorMsg(`Error: ${e instanceof Error ? e.message : 'Unknown error'}`);
    } finally {
      if (active()) setCuratorLoading(false);
    }
  };

  const pendingSkills = skillDrafts.filter(
    (skill) => skill.lifecycle !== 'active' && skill.active.state !== 'present'
  );
  const skillCandidates = page === 'review' ? pendingSkills : skillDrafts;
  const review = page === 'review';
  const retry = (source: Source, action: () => Promise<unknown>) =>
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

            {evidenceNotice && (
              <div
                role="alert"
                className="mb-3 rounded-lg border p-3 text-xs"
                style={{
                  borderColor: 'var(--border-primary)',
                  color:
                    evidenceNotice.tone === 'error'
                      ? 'var(--color-error)'
                      : evidenceNotice.tone === 'success'
                        ? 'var(--color-success)'
                        : 'var(--color-warning, orange)',
                }}
              >
                {evidenceNotice.text}
              </div>
            )}

            {retry('inbox', () => loadEvidence(evidenceFilter)) ??
              (evidenceCandidates.length > 0 ? (
                <div className="space-y-2">
                  {evidenceCandidates.map((candidate) => {
                    const isEditing = editingEvidence === candidate.candidate_id;
                    const isActing = actingOnEvidence === candidate.candidate_id;
                    const isMemoryMerge = candidate.action.kind === 'merge_memories';
                    const isSkillEvidence = candidate.kind === 'skill';
                    const witness = evidenceActionWitness(candidate);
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
                        {witness ? (
                          <div className="flex items-center justify-end gap-1.5 mt-3">
                            {candidate.status !== 'applied' &&
                              !candidate.expired &&
                              !isMemoryMerge &&
                              !isSkillEvidence &&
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
                                      runEvidenceAction('edit', candidate, evidenceEditText)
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
                                onClick={() => runEvidenceAction('reject', candidate)}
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
                                onClick={() =>
                                  isSkillEvidence
                                    ? generateReviewedSkillCandidate(candidate)
                                    : runEvidenceAction('accept', candidate)
                                }
                                disabled={!!actingOnEvidence || isEditing}
                                className="inline-flex items-center gap-1 rounded px-2 py-1.5 text-xs hover:bg-[var(--bg-hover)] disabled:opacity-50"
                                title={
                                  isSkillEvidence
                                    ? '生成技能候选'
                                    : isMemoryMerge
                                      ? '采纳并执行记忆合并'
                                      : '采纳候选'
                                }
                                style={{ color: 'var(--color-success)' }}
                              >
                                {isActing ? (
                                  <RefreshCw size={13} className="animate-spin" />
                                ) : (
                                  <>
                                    <Check size={13} />
                                    {isSkillEvidence
                                      ? '生成技能候选'
                                      : isMemoryMerge
                                        ? '合并'
                                        : '采纳'}
                                  </>
                                )}
                              </button>
                            ) : candidate.status === 'applied' &&
                              candidate.target?.kind !== 'skill_candidate' ? (
                              <button
                                onClick={() => runEvidenceAction('undo', candidate)}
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
                            ) : candidate.status === 'applied' &&
                              candidate.target?.kind === 'skill_candidate' ? (
                              <span className="text-xs" style={{ color: 'var(--text-tertiary)' }}>
                                已生成技能候选，请到技能页审阅
                              </span>
                            ) : null}
                          </div>
                        ) : (
                          <p className="mt-3 text-xs" role="status">
                            旧候选缺少版次或摘要，刷新后可重新审阅。
                          </p>
                        )}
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
                  {loadingEvidence
                    ? '加载中...'
                    : evidenceNext
                      ? '本批没有匹配项，可继续查看。'
                      : '当前筛选下没有候选。'}
                </div>
              ))}
            {evidenceNext && (
              <button
                type="button"
                className="mt-3 w-full text-xs underline"
                disabled={loadingEvidence || !!actingOnEvidence}
                onClick={() => void loadEvidence(evidenceFilter, evidenceNext)}
              >
                加载更多建议
              </button>
            )}
          </section>
        </>
      )}
      {page === 'memory' && isTauri() && <ManagedMemorySection />}
      {(page === 'rules' ||
        (review &&
          (proposals.length > 0 ||
            errors.rules ||
            loadingProposals ||
            ruleNotice ||
            recoveries.length > 0))) &&
        (retry('rules', loadProposals) ?? (
          <>
            {ruleNotice && (
              <div role="alert" className="text-xs">
                {ruleNotice}
              </div>
            )}
            {recoveries.map(({ handle, next, message }) => (
              <div
                key={handle.promotion_id}
                role="alert"
                className="flex items-center justify-between gap-3 text-xs"
              >
                <span className="break-all">
                  {handle.memory_key}（{handle.promotion_id}） · {message}
                </span>
                <button
                  className="shrink-0 underline"
                  disabled={!!promotingKey || loadingProposals}
                  onClick={() => void handleRule({ kind: next, handle })}
                >
                  {next === 'refresh' ? '刷新规则生效状态' : '核对原回执'}
                </button>
              </div>
            ))}
            <RuleSuggestions
              proposals={proposals}
              blocked={!!ruleNotice || recoveries.length > 0}
              loadingProposals={loadingProposals}
              promotingKey={promotingKey}
              handlePromote={(item) => handleRule({ kind: 'apply', item })}
              loadProposals={() => loadProposals()}
            />
          </>
        ))}
      {(page === 'skills' ||
        (review &&
          (pendingSkills.length > 0 ||
            errors.skills ||
            loadingCandidates ||
            skillNotice ||
            skillRecovery))) &&
        (retry('skills', loadSkillDrafts) ?? (
          <>
            {skillNotice && (
              <div
                role="alert"
                className="mb-2 text-xs"
                style={{
                  color:
                    skillNotice.tone === 'error'
                      ? 'var(--color-error)'
                      : skillNotice.tone === 'success'
                        ? 'var(--color-success)'
                        : 'var(--color-warning, orange)',
                }}
              >
                {skillNotice.text}
              </div>
            )}
            <SkillSuggestions
              skillCandidates={skillCandidates}
              loadingCandidates={loadingCandidates}
              actingOnSkill={actingOnSkill}
              skillRecoveryName={skillRecovery?.name ?? null}
              handleActivateSkill={handleActivateSkill}
              handleGenerateDraft={handleGenerateDraft}
              handleRetrySkillLoad={async () => {
                if (skillRecovery) await handleRetrySkillLoad(skillRecovery.reviewed);
              }}
              loadSkillCandidates={loadSkillDrafts}
            />
          </>
        ))}
      {review && (
        <>
          {' '}
          {/* ── Run Review ── */}
          <RunReview
            scope={{ workspaceId, workspaceGeneration }}
            reviewing={reviewing}
            reviewError={reviewError}
            runReview={runReview}
            reviewResult={reviewResult}
          />
          {reviewProjectionNotice && (
            <div role="alert" className="text-xs">
              {reviewProjectionNotice.text}
              {reviewProjectionNotice.tone === 'warning' && (
                <button className="ml-2 underline" onClick={() => void retryReviewProjection()}>
                  重试刷新显示
                </button>
              )}
            </div>
          )}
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

// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import type {
  ReviewedRuleProposal,
  RulePromotionReceipt,
  ReviewedSkillCandidate,
  SkillReviewScope,
} from '../../types/api';
import { useToastStore } from '../../stores/toastStore';
import { useWorkspaceStore } from '../../stores/workspaceStore';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const api = vi.hoisted(() => ({
  dashboard: vi.fn(),
  scanProposals: vi.fn(),
  promoteRule: vi.fn(),
  rulePromotionReceipt: vi.fn(),
  refreshRuleProjection: vi.fn(),
  listSkillDrafts: vi.fn(),
  generateSkillDraft: vi.fn(),
  activateReviewedSkillDraft: vi.fn(),
  settleMemoryProjection: vi.fn(),
  curator: vi.fn(),
  listEvidence: vi.fn(),
  readEvidence: vi.fn(),
  review: vi.fn(),
  reviewReceipt: vi.fn(),
  evidenceAction: vi.fn(),
}));

vi.mock('../../api/endpoints', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../../api/endpoints')>();
  return { ...actual, evolutionApi: api };
});

const defaultSkillScope: SkillReviewScope = {
  workspace_id: 'global',
  workspace_generation: 'global',
  database_id: 'db-a',
  product_data_generation: 'p1',
  review_generation: 'r1',
  skills_path_sha256: 'skills-a',
};

function skillDraft(overrides: Partial<ReviewedSkillCandidate> = {}): ReviewedSkillCandidate {
  return {
    scope: defaultSkillScope,
    name: 'draft-x',
    candidate_sha256: 'candidate-sha-1',
    draft: { state: 'present', sha256: 'draft-sha-1' },
    active: { state: 'absent' },
    lifecycle: 'draft',
    description: '把重复的工作流整理为技能',
    sample_count: 3,
    source_type: 'workflow_pattern',
    confidence: 0.92,
    ...overrides,
  };
}

import { EvolutionPanel } from './EvolutionPanel';

describe('EvolutionPanel run review settlement', () => {
  afterEach(cleanup);

  beforeEach(() => {
    for (const mock of Object.values(api)) mock.mockReset();
    useWorkspaceStore.setState({ current: null, isLoading: false });
    useToastStore.getState().clearAll();
    api.dashboard.mockResolvedValue({ metrics: null });
    api.scanProposals.mockResolvedValue({ proposals: [] });
    api.listSkillDrafts.mockResolvedValue({ observed_scope: defaultSkillScope, items: [] });
    api.curator.mockResolvedValue({ status: null });
    api.listEvidence.mockResolvedValue({ candidates: [] });
  });

  it('不接收工作区代次不匹配的审查结果', async () => {
    api.review.mockResolvedValue({
      success: true,
      observed_scope: { workspace_id: 'global', workspace_generation: 'other' },
      review_operation_id: 'wrong-review',
      run_id: 'wrong-run',
      actions: [],
      nothing_to_save: true,
    });
    render(<EvolutionPanel />);
    fireEvent.click(screen.getByRole('button', { name: '立即审查' }));
    expect(await screen.findByText('审查结果来自其他工作区或代次，请刷新。')).toBeTruthy();
    expect(screen.queryByText(/wrong-review/)).toBeNull();
  });

  it('只查询原运行的回执，拒绝错代次和错身份，先前未确认的审查不重跑', async () => {
    api.review.mockResolvedValue({
      success: false,
      review_operation_id: 'review-x',
      run_id: 'run-x',
      actions: [],
      nothing_to_save: false,
      error: '等待确认',
    });
    const original = {
      operation_id: 'review-x',
      identity: { run_id: 'run-x' },
      authority_scope: 'global',
      workspace_generation: 'global',
      outcome_recorded: true,
      terminal: { kind: 'settled', evidence_candidate_id: 'suggestion' },
    };
    api.reviewReceipt
      .mockResolvedValueOnce({ ...original, workspace_generation: 'other' })
      .mockResolvedValueOnce({ ...original, identity: { run_id: 'other' } })
      .mockResolvedValueOnce({ ...original, operation_id: 'other' })
      .mockResolvedValueOnce({ ...original, authority_scope: 'other' })
      .mockResolvedValueOnce({ ...original, terminal: null })
      .mockResolvedValueOnce({
        ...original,
        terminal: { kind: 'interrupted', memory_persisted: null },
      })
      .mockRejectedValueOnce(new Error('unavailable'))
      .mockResolvedValueOnce(original);
    render(<EvolutionPanel />);
    fireEvent.click(screen.getByRole('button', { name: '立即审查' }));
    for (const label of [
      ...Array(4).fill('没有匹配原工作区和运行的回执，请稍后再查。'),
      '审查尚未确认结束，请稍后再查。',
      '审查中断，记忆保存状态待确认。',
      '暂时无法读取原回执，请稍后再查。',
      '审查已结束，已生成待审核建议。',
    ]) {
      fireEvent.click(await screen.findByRole('button', { name: '查询回执' }));
      expect(await screen.findByText(label)).toBeTruthy();
    }
    expect(api.reviewReceipt).toHaveBeenCalledTimes(8);
    expect(api.reviewReceipt).toHaveBeenCalledWith(
      { workspaceId: 'global', workspaceGeneration: 'global' },
      'review-x'
    );
    expect(api.review).toHaveBeenCalledTimes(1);
    expect(api.evidenceAction).not.toHaveBeenCalled();
  });

  it.each([
    { persisted: null, label: '保存状态待确认' },
    { persisted: false, label: '未自动保存' },
    { persisted: true, label: '已保存为草稿记忆' },
  ])(
    'keeps the candidate and $label visible alongside a review error',
    async ({ persisted, label }) => {
      api.review.mockResolvedValue({
        success: false,
        review_operation_id: 'operation-review-partial',
        run_id: 'run-review-partial',
        actions: ['Proposed an evidence-linked candidate'],
        nothing_to_save: false,
        candidate: {
          kind: 'debugging_lesson',
          content: 'A cleanup error does not discard a supported candidate.',
          evidence: 'The user confirmed the successful work before cleanup failed.',
          confidence: 0.91,
          persisted,
        },
        evidence_candidate: null,
        error: 'Memory write completion is uncertain',
      });
      render(<EvolutionPanel />);

      fireEvent.click(screen.getByRole('button', { name: '立即审查' }));

      expect(
        await screen.findByText('A cleanup error does not discard a supported candidate.')
      ).toBeTruthy();
      expect(screen.getByText(/The user confirmed the successful work/)).toBeTruthy();
      expect(screen.getByText('Proposed an evidence-linked candidate')).toBeTruthy();
      expect(screen.getByText(new RegExp(label))).toBeTruthy();
      expect(screen.getByText(/Memory write completion is uncertain/)).toBeTruthy();
      expect(screen.getByText(/operation-review-partial/)).toBeTruthy();
      expect(screen.getByText('未生成 Review Inbox 候选。')).toBeTruthy();
      expect(screen.queryByText(/已加入 Review Inbox/)).toBeNull();
    }
  );

  it('reports an inbox candidate only from the durable settlement receipt', async () => {
    api.review.mockResolvedValue({
      success: false,
      review_operation_id: 'operation-inbox',
      run_id: 'run-inbox',
      actions: ['Candidate ready for review'],
      nothing_to_save: false,
      candidate: {
        kind: 'project_fact',
        content: 'Review Inbox and draft-memory persistence are independent.',
        evidence: 'The durable owner recorded an inbox candidate.',
        confidence: 0.8,
        persisted: false,
      },
      evidence_candidate: { candidate_id: 'evidence-durable-id' },
      error: 'Hot-memory projection remains pending',
    });
    render(<EvolutionPanel />);

    fireEvent.click(screen.getByRole('button', { name: '立即审查' }));

    expect(await screen.findByText(/已加入 Review Inbox: evidence-durable-id/)).toBeTruthy();
    expect(screen.getByText(/未自动保存/)).toBeTruthy();
    expect(screen.getByText(/Hot-memory projection remains pending/)).toBeTruthy();
    expect(screen.queryByText('未生成 Review Inbox 候选。')).toBeNull();
  });

  it('retains an error-only operation receipt without inventing a candidate', async () => {
    api.review.mockResolvedValue({
      success: false,
      review_operation_id: 'operation-failed',
      run_id: 'run-failed',
      actions: [],
      nothing_to_save: true,
      candidate: null,
      evidence_candidate: null,
      error: 'Review provider failed',
    });
    render(<EvolutionPanel />);

    fireEvent.click(screen.getByRole('button', { name: '立即审查' }));

    expect(await screen.findByText(/Review provider failed/)).toBeTruthy();
    expect(screen.getByText(/operation-failed/)).toBeTruthy();
    expect(screen.queryByText(/已加入 Review Inbox/)).toBeNull();
    expect(screen.queryByText(/置信度:/)).toBeNull();
  });

  const scope = {
    workspace_id: 'global',
    workspace_generation: 'global',
    database_id: 'db-a',
    product_data_generation: 'p1',
    review_generation: 'r1',
    rules_path_sha256: 'path-a',
  };
  const reviewed: ReviewedRuleProposal = {
    scope,
    proposal: {
      memory_key: 'same-key',
      namespace: ['warm'],
      rule_text: '原始规则',
      memory_type: 'project',
      confidence: 0.99,
      proposed_at: '2026-01-01T00:00:00Z',
      reason: '符合条件',
    },
    expected_revision: '9007199254740993',
    source_sha256: 'source-a',
    rule_sha256: 'rule-a',
    file: { state: 'present', sha256: 'file-a' },
    promotion_id: 'original-op',
  };
  const page = { observed_scope: scope, items: [reviewed], next: null };
  const receipt: RulePromotionReceipt = {
    version: 1,
    promotion_id: reviewed.promotion_id,
    namespace: reviewed.proposal.namespace,
    memory_key: reviewed.proposal.memory_key,
    source_sha256: reviewed.source_sha256,
    rule_sha256: reviewed.rule_sha256,
    prepared_at: reviewed.proposal.proposed_at,
    phase: 'committed',
  };

  it('keeps unversioned rules read-only until a fresh reviewed candidate is shown', async () => {
    api.scanProposals
      .mockResolvedValueOnce({ proposals: [reviewed.proposal] })
      .mockResolvedValueOnce(page);
    api.promoteRule.mockResolvedValueOnce(receipt);
    render(<EvolutionPanel />);
    fireEvent.click(screen.getByText('协作规则'));
    expect(await screen.findByText(/仅供查看/)).toBeTruthy();
    expect(screen.queryByRole('button', { name: '采纳' })).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: '刷新' }));
    fireEvent.click(await screen.findByRole('button', { name: '采纳' }));
    expect(await screen.findByText(/暂无规则候选/)).toBeTruthy();
    expect(api.promoteRule).toHaveBeenCalledExactlyOnceWith(reviewed);
    expect(api.rulePromotionReceipt).not.toHaveBeenCalled();
    expect(useToastStore.getState().toasts.at(-1)?.type).toBe('success');
  });

  it('submits exactly the reviewed version through an empty filtered page and rejects a stale click', async () => {
    const changed = {
      ...reviewed,
      expected_revision: '9007199254740994',
      proposal: { ...reviewed.proposal, rule_text: '同键新值' },
    };
    api.scanProposals
      .mockResolvedValueOnce({ ...page, items: [], next: 'skip' })
      .mockResolvedValueOnce(page)
      .mockResolvedValue({ ...page, items: [changed] });
    api.promoteRule.mockRejectedValueOnce(new Error('conflict: 原候选已过期'));
    // 同键内容曾经提交过，原回执也不能把新一次过期点击改成成功。
    api.rulePromotionReceipt.mockResolvedValueOnce(receipt);
    render(<EvolutionPanel />);
    fireEvent.click(screen.getByText('协作规则'));
    fireEvent.click(await screen.findByRole('button', { name: '采纳' }));
    expect(await screen.findByText(/原候选已过期/)).toBeTruthy();
    expect(api.scanProposals).toHaveBeenCalledTimes(2);
    expect(api.scanProposals).toHaveBeenLastCalledWith(
      { workspaceId: 'global', workspaceGeneration: 'global' },
      'skip'
    );
    expect(api.promoteRule).toHaveBeenCalledExactlyOnceWith(reviewed);
    expect(api.rulePromotionReceipt).toHaveBeenCalledExactlyOnceWith(scope, reviewed.promotion_id);
    fireEvent.click(screen.getByRole('button', { name: '刷新' }));
    expect(await screen.findByText('同键新值')).toBeTruthy();
    expect(api.promoteRule).toHaveBeenCalledTimes(1);
    expect(useToastStore.getState().toasts).toHaveLength(0);
  });

  it('refreshes only the original projection after saved effects and a lost response', async () => {
    api.scanProposals.mockResolvedValueOnce(page);
    api.promoteRule.mockRejectedValueOnce(new Error('响应中断'));
    api.rulePromotionReceipt.mockResolvedValueOnce({ ...receipt, phase: 'effects_applied' });
    api.refreshRuleProjection.mockResolvedValueOnce(receipt);
    render(<EvolutionPanel />);
    fireEvent.click(await screen.findByRole('button', { name: '采纳' }));
    expect(await screen.findByText(/规则已写入，尚未确认生效/)).toBeTruthy();
    expect(useToastStore.getState().toasts).toHaveLength(0);
    fireEvent.click(screen.getByRole('button', { name: '采纳' }));
    fireEvent.click(screen.getByRole('button', { name: '刷新规则生效状态' }));
    await act(async () => {});
    expect(api.refreshRuleProjection).toHaveBeenCalledExactlyOnceWith(scope, reviewed.promotion_id);
    expect(api.promoteRule).toHaveBeenCalledExactlyOnceWith(reviewed);
    expect(useToastStore.getState().toasts.at(-1)?.type).toBe('success');
  });

  it.each([null, { ...receipt, phase: 'prepared' }, { ...receipt, promotion_id: 'wrong' }])(
    'only reads the original receipt when promotion is uncertain (%j)',
    async (result) => {
      api.scanProposals.mockResolvedValueOnce(page);
      api.promoteRule.mockRejectedValueOnce(new Error('响应中断'));
      api.rulePromotionReceipt.mockResolvedValueOnce(result).mockResolvedValueOnce(receipt);
      render(<EvolutionPanel />);
      fireEvent.click(await screen.findByRole('button', { name: '采纳' }));
      fireEvent.click(await screen.findByRole('button', { name: '核对原回执' }));
      await act(async () => {});
      expect(api.rulePromotionReceipt).toHaveBeenCalledTimes(2);
      expect(api.rulePromotionReceipt).toHaveBeenLastCalledWith(scope, reviewed.promotion_id);
      expect(api.promoteRule).toHaveBeenCalledTimes(1);
      expect(api.refreshRuleProjection).not.toHaveBeenCalled();
      expect(useToastStore.getState().toasts.at(-1)?.type).toBe('success');
    }
  );

  it('rejects mixed review generations and distinguishes read failure from an empty list', async () => {
    api.scanProposals
      .mockResolvedValueOnce({ ...page, items: [], next: 'after' })
      .mockResolvedValueOnce({ ...page, observed_scope: { ...scope, review_generation: 'r2' } })
      .mockRejectedValueOnce(new Error('read_failed: 原列表不可用'))
      .mockResolvedValueOnce({ ...page, items: [] });
    render(<EvolutionPanel />);
    fireEvent.click(screen.getByText('协作规则'));
    expect(await screen.findByText(/审核代次已变更/)).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: '重试' }));
    expect(await screen.findByText(/原列表不可用/)).toBeTruthy();
    expect(screen.queryByText(/暂无规则候选/)).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: '重试' }));
    expect(await screen.findByText(/暂无规则候选/)).toBeTruthy();
    expect(api.promoteRule).not.toHaveBeenCalled();
  });

  it('discards a committed receipt after leaving and returning to the same workspace', async () => {
    let settle: (v: RulePromotionReceipt) => void = () => {};
    api.scanProposals.mockResolvedValueOnce(page);
    api.promoteRule.mockReturnValueOnce(
      new Promise<RulePromotionReceipt>((resolve) => {
        settle = resolve;
      })
    );
    render(<EvolutionPanel />);
    fireEvent.click(await screen.findByRole('button', { name: '采纳' }));
    act(() => {
      useWorkspaceStore.setState({ isLoading: true });
      useWorkspaceStore.setState({ isLoading: false });
    });
    await act(async () => {
      settle(receipt);
    });
    expect(api.promoteRule).toHaveBeenCalledTimes(1);
    expect(useToastStore.getState().toasts).toHaveLength(0);
    expect(screen.queryByText('原始规则')).toBeNull();
  });

  const written = { ...receipt, phase: 'effects_applied' } as const;

  it('passes the original rule, scope and operation through all four native commands', async () => {
    const cursor = '上一页最后的键';
    const invoke = vi
      .fn()
      .mockResolvedValueOnce({ ...page, items: [], next: cursor })
      .mockResolvedValueOnce(page)
      .mockRejectedValueOnce({ kind: 'internal', message: '响应中断' })
      .mockResolvedValueOnce(written)
      .mockResolvedValueOnce(receipt)
      .mockResolvedValueOnce({ ...page, items: [] });
    vi.resetModules();
    vi.stubGlobal('__TAURI_INTERNALS__', {});
    vi.doMock('@tauri-apps/api/core', () => ({ invoke }));
    try {
      const { evolutionApi } =
        await vi.importActual<typeof import('../../api/endpoints')>('../../api/endpoints');
      api.scanProposals.mockImplementation(evolutionApi.scanProposals);
      api.promoteRule.mockImplementation(evolutionApi.promoteRule);
      api.rulePromotionReceipt.mockImplementation(evolutionApi.rulePromotionReceipt);
      api.refreshRuleProjection.mockImplementation(evolutionApi.refreshRuleProjection);
      render(<EvolutionPanel />);
      fireEvent.click(screen.getByText('协作规则'));
      fireEvent.click(await screen.findByRole('button', { name: '采纳' }));
      expect(await screen.findByText(/规则已写入，尚未确认生效/)).toBeTruthy();
      expect(useToastStore.getState().toasts).toHaveLength(0);
      fireEvent.click(screen.getByRole('button', { name: '刷新规则生效状态' }));
      expect(await screen.findByText(/暂无规则候选/)).toBeTruthy();
      expect(useToastStore.getState().toasts.at(-1)?.type).toBe('success');
      const workspace = { workspaceId: 'global', workspaceGeneration: 'global' };
      expect(invoke.mock.calls).toEqual([
        ['list_rule_proposals', { ...workspace, after: undefined }],
        ['list_rule_proposals', { ...workspace, after: cursor }],
        ['promote_reviewed_rule', { reviewed }],
        ['rule_promotion_receipt', { scope, promotionId: 'original-op' }],
        ['refresh_rule_projection', { scope, promotionId: 'original-op' }],
        ['list_rule_proposals', { ...workspace, after: undefined }],
      ]);
    } finally {
      vi.doUnmock('@tauri-apps/api/core');
      vi.unstubAllGlobals();
      vi.resetModules();
    }
  });

  it.each([
    ['scope_mismatch: 原审核范围已变更', /原审核范围已变更/],
    ['receipt_required: 操作状态冲突，请核对原回执', /原回执显示曾经提交，本次刷新未确认/],
  ] as const)(
    'does not turn a rejected projection refresh into success from an older receipt (%s)',
    async (error, notice) => {
      api.scanProposals.mockResolvedValue({ ...page, items: [], pending: [written] });
      api.refreshRuleProjection.mockRejectedValueOnce(new Error(error));
      api.rulePromotionReceipt.mockResolvedValueOnce(receipt);
      render(<EvolutionPanel />);
      fireEvent.click(await screen.findByRole('button', { name: '刷新规则生效状态' }));
      await act(async () => {});
      expect(api.refreshRuleProjection).toHaveBeenCalledExactlyOnceWith(scope, 'original-op');
      expect(api.rulePromotionReceipt).toHaveBeenCalledExactlyOnceWith(scope, 'original-op');
      expect(api.promoteRule).not.toHaveBeenCalled();
      expect(useToastStore.getState().toasts).toHaveLength(0);
      expect(screen.getByText(notice)).toBeTruthy();
      expect(screen.queryByRole('button', { name: '刷新规则生效状态' })).toBeNull();
    }
  );

  it('shows the original scope error when a lost response cannot be verified', async () => {
    api.scanProposals.mockResolvedValueOnce(page);
    api.promoteRule.mockRejectedValueOnce(new Error('响应中断'));
    api.rulePromotionReceipt
      .mockRejectedValueOnce(new Error('scope_mismatch: 原工作区已变更'))
      .mockResolvedValueOnce(receipt);
    render(<EvolutionPanel />);
    fireEvent.click(await screen.findByRole('button', { name: '采纳' }));
    const check = await screen.findByRole('button', { name: '核对原回执' });
    expect(screen.getByText(/原工作区已变更/)).toBeTruthy();
    expect(useToastStore.getState().toasts).toHaveLength(0);
    fireEvent.click(screen.getByRole('button', { name: '采纳' }));
    fireEvent.click(check);
    await act(async () => {});
    expect(api.promoteRule).toHaveBeenCalledExactlyOnceWith(reviewed);
    expect(api.rulePromotionReceipt.mock.calls).toEqual([
      [scope, 'original-op'],
      [scope, 'original-op'],
    ]);
    expect(screen.queryByRole('button', { name: '核对原回执' })).toBeNull();
  });

  const other = {
    ...reviewed,
    proposal: { ...reviewed.proposal, memory_key: 'other', rule_text: '另一条规则' },
    promotion_id: 'other-op',
  };
  const otherPage = { ...page, items: [other] };

  it('recovers the original saved operation after remount without submitting the other candidate', async () => {
    api.scanProposals
      .mockResolvedValueOnce(page)
      .mockResolvedValueOnce({ ...otherPage, pending: [written] })
      .mockResolvedValueOnce(otherPage);
    api.promoteRule.mockResolvedValueOnce(written);
    api.refreshRuleProjection.mockResolvedValueOnce(receipt);
    const first = render(<EvolutionPanel />);
    fireEvent.click(await screen.findByRole('button', { name: '采纳' }));
    expect(await screen.findByText(/original-op/)).toBeTruthy();
    first.unmount();
    render(<EvolutionPanel />);
    expect(await screen.findByText('另一条规则')).toBeTruthy();
    expect(screen.queryByText('原始规则')).toBeNull();
    expect(screen.getByText(/original-op/)).toBeTruthy();
    expect(api.refreshRuleProjection).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole('button', { name: '采纳' }));
    expect(api.promoteRule).toHaveBeenCalledExactlyOnceWith(reviewed);
    fireEvent.click(screen.getByRole('button', { name: '刷新规则生效状态' }));
    await act(async () => {});
    expect(api.refreshRuleProjection).toHaveBeenCalledExactlyOnceWith(scope, 'original-op');
    expect(api.rulePromotionReceipt).not.toHaveBeenCalled();
    expect(screen.queryByText(/original-op/)).toBeNull();
    expect(api.promoteRule).toHaveBeenCalledTimes(1);
  });

  it('reads a prepared operation once across empty pages and never projects not_applied', async () => {
    const empty = { ...page, items: [], pending: [{ ...receipt, phase: 'prepared' }] };
    api.scanProposals
      .mockResolvedValueOnce({ ...empty, next: 'cursor' })
      .mockResolvedValueOnce(empty);
    api.rulePromotionReceipt.mockResolvedValueOnce({ ...receipt, phase: 'not_applied' });
    render(<EvolutionPanel />);
    const check = await screen.findByRole('button', { name: '核对原回执' });
    expect(screen.queryByText(/暂无规则候选/)).toBeNull();
    expect(api.rulePromotionReceipt).not.toHaveBeenCalled();
    fireEvent.click(check);
    expect(await screen.findByText(/规则未写入/)).toBeTruthy();
    expect(api.rulePromotionReceipt).toHaveBeenCalledExactlyOnceWith(scope, 'original-op');
    expect(api.refreshRuleProjection).not.toHaveBeenCalled();
    expect(api.promoteRule).not.toHaveBeenCalled();
    expect(useToastStore.getState().toasts).toHaveLength(0);
  });

  it('reloads the actual blocking operation instead of examining the new click ID', async () => {
    api.scanProposals
      .mockResolvedValueOnce(otherPage)
      .mockResolvedValueOnce({ ...otherPage, pending: [written] })
      .mockResolvedValueOnce(otherPage);
    api.promoteRule.mockRejectedValueOnce(new Error('review_blocked: 有未完成操作'));
    api.refreshRuleProjection.mockResolvedValueOnce(receipt);
    render(<EvolutionPanel />);
    fireEvent.click(await screen.findByRole('button', { name: '采纳' }));
    expect(await screen.findByText(/original-op/)).toBeTruthy();
    expect(api.rulePromotionReceipt).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole('button', { name: '刷新规则生效状态' }));
    await act(async () => {});
    expect(api.refreshRuleProjection).toHaveBeenCalledExactlyOnceWith(scope, 'original-op');
    expect(api.promoteRule).toHaveBeenCalledExactlyOnceWith(other);
  });

  it('identifies a blocking linked edit without inventing a promotion receipt', async () => {
    api.scanProposals.mockResolvedValue(otherPage);
    api.promoteRule.mockRejectedValueOnce(new Error('review_blocked: 有未完成操作'));
    render(<EvolutionPanel />);
    fireEvent.click(screen.getByText('协作规则'));
    fireEvent.click(await screen.findByRole('button', { name: '采纳' }));
    expect(await screen.findByText(/待处理的关联规则/)).toBeTruthy();
    expect(screen.queryByRole('button', { name: '核对原回执' })).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: '刷新' }));
    await act(async () => {});
    expect(api.promoteRule).toHaveBeenCalledExactlyOnceWith(other);
    expect(api.rulePromotionReceipt).not.toHaveBeenCalled();
  });

  it.each(['preflight_failed', 'not_applied'])(
    'allows a fresh explicit review after %s without polling the original receipt',
    async (code) => {
      // 明确终止的原号不能再次生效。源内容变化后使用新列表给出的新号。
      const fresh =
        code === 'not_applied'
          ? {
              ...reviewed,
              expected_revision: '9007199254740995',
              promotion_id: 'new-op',
              proposal: { ...reviewed.proposal, rule_text: '修订后的规则' },
              source_sha256: 'new-source',
              rule_sha256: 'new-rule',
            }
          : reviewed;
      api.scanProposals
        .mockResolvedValueOnce(page)
        .mockResolvedValueOnce({ ...page, items: [fresh] });
      api.promoteRule
        .mockRejectedValueOnce(new Error(code + ': 未写入，请修复后刷新'))
        .mockResolvedValueOnce({
          ...receipt,
          promotion_id: fresh.promotion_id,
          source_sha256: fresh.source_sha256,
          rule_sha256: fresh.rule_sha256,
        });
      render(<EvolutionPanel />);
      fireEvent.click(screen.getByText('协作规则'));
      fireEvent.click(await screen.findByRole('button', { name: '采纳' }));
      expect(await screen.findByText(/未写入，请修复后刷新/)).toBeTruthy();
      expect(screen.queryByRole('button', { name: '核对原回执' })).toBeNull();
      expect(api.rulePromotionReceipt).not.toHaveBeenCalled();
      fireEvent.click(screen.getByRole('button', { name: '刷新' }));
      await act(async () => {});
      expect(api.promoteRule).toHaveBeenCalledTimes(1);
      fireEvent.click(screen.getByRole('button', { name: '采纳' }));
      await act(async () => {});
      expect(api.promoteRule).toHaveBeenNthCalledWith(2, fresh);
      expect(useToastStore.getState().toasts.at(-1)?.type).toBe('success');
    }
  );

  it('keeps an unanswered operation read-only through remount and isolates other database generations', async () => {
    const nextScope = { ...scope, database_id: 'db-other' };
    api.scanProposals
      .mockResolvedValueOnce(page)
      .mockResolvedValueOnce({
        ...page,
        observed_scope: nextScope,
        items: [{ ...reviewed, scope: nextScope }],
      })
      .mockResolvedValueOnce(page);
    api.promoteRule.mockRejectedValueOnce(new Error('response lost'));
    api.rulePromotionReceipt.mockResolvedValueOnce(null).mockResolvedValueOnce(receipt);
    const first = render(<EvolutionPanel />);
    fireEvent.click(await screen.findByRole('button', { name: '采纳' }));
    expect(await screen.findByRole('button', { name: '核对原回执' })).toBeTruthy();
    first.unmount();
    const second = render(<EvolutionPanel />);
    expect(await screen.findByText('原始规则')).toBeTruthy();
    expect(screen.queryByRole('button', { name: '核对原回执' })).toBeNull();
    second.unmount();
    render(<EvolutionPanel />);
    const check = await screen.findByRole('button', { name: '核对原回执' });
    fireEvent.click(screen.getByRole('button', { name: '采纳' }));
    expect(api.promoteRule).toHaveBeenCalledTimes(1);
    fireEvent.click(check);
    await act(async () => {});
    expect(api.rulePromotionReceipt).toHaveBeenLastCalledWith(scope, 'original-op');
    expect(api.refreshRuleProjection).not.toHaveBeenCalled();
    expect(screen.queryByRole('button', { name: '核对原回执' })).toBeNull();
  });

  const candidate = {
    candidate_id: 'c1',
    kind: 'project_fact' as const,
    action: { kind: 'save_memory' as const },
    content: '保留项目约定',
    scope: { kind: 'workspace' as const, id: 'demo' },
    status: 'pending' as const,
    confidence: 0.9,
    evidence: [{ source: 'auto_memory' as const, quote: '使用中文' }],
    revision: 3,
    fingerprint: 'fp-c1',
  };
  it('separates evidence, edit and confirmation from history', async () => {
    api.listEvidence.mockResolvedValue({ candidates: [candidate] });
    render(<EvolutionPanel />);
    expect(await screen.findByText('保留项目约定')).toBeTruthy();
    expect(screen.queryByText('进化概览')).toBeNull();
    fireEvent.click(screen.getByText(/查看依据/));
    expect(screen.getByText('使用中文')).toBeTruthy();
    fireEvent.click(screen.getByTitle('编辑候选'));
    fireEvent.change(screen.getByLabelText('建议内容'), { target: { value: '修改约定' } });
    api.evidenceAction.mockResolvedValueOnce({
      success: true,
      mutation_state: 'applied',
      candidate: { ...candidate, content: '修改约定', revision: 4 },
      projection_settlement: null,
      conflict: null,
      error: null,
    });
    fireEvent.click(screen.getByTitle('保存编辑'));
    expect(api.evidenceAction).toHaveBeenCalledWith(
      { workspaceId: 'global', workspaceGeneration: 'global' },
      'edit',
      'c1',
      { expectedRevision: '3', expectedFingerprint: 'fp-c1' },
      '修改约定'
    );
    expect(await screen.findByText('候选已更新。')).toBeTruthy();
    await act(async () => {});
    fireEvent.click(screen.getByText('变更记录'));
    expect(screen.getByText('进化概览')).toBeTruthy();
    expect(screen.queryByText('保留项目约定')).toBeNull();
  });
  it('never displays a late result for another filter', async () => {
    let resolve: (v: unknown) => void = () => {};
    api.listEvidence.mockReturnValueOnce(
      new Promise((r) => {
        resolve = r;
      })
    );
    render(<EvolutionPanel />);
    fireEvent.click(screen.getByRole('button', { name: '可撤销' }));
    await act(async () => {
      resolve({ candidates: [candidate] });
    });
    expect(screen.queryByText(candidate.content)).toBeNull();
    expect(screen.getByText('当前筛选下没有候选。')).toBeTruthy();
  });
  it('provides retry on a read failure instead of showing empty data', async () => {
    api.listEvidence.mockRejectedValueOnce(new Error('读取中断'));
    render(<EvolutionPanel />);
    expect(await screen.findByText(/读取中断/)).toBeTruthy();
    expect(screen.queryByText('当前筛选下没有候选。')).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: '重试' }));
    expect(await screen.findByText('当前筛选下没有候选。')).toBeTruthy();
  });

  it('passes the original scope and candidate witness to the evidence action', async () => {
    api.listEvidence.mockResolvedValue({
      candidates: [candidate],
      observed_scope: { workspace_id: 'global', workspace_generation: 'global' },
    });
    api.evidenceAction.mockResolvedValueOnce({
      success: true,
      mutation_state: 'applied',
      candidate: { ...candidate, status: 'applied', revision: 4 },
      projection_settlement: null,
      conflict: null,
      error: null,
    });
    render(<EvolutionPanel />);
    fireEvent.click(await screen.findByTitle('采纳候选'));
    expect(await screen.findByText('候选已采纳。')).toBeTruthy();
    expect(api.evidenceAction).toHaveBeenCalledExactlyOnceWith(
      { workspaceId: 'global', workspaceGeneration: 'global' },
      'accept',
      'c1',
      { expectedRevision: '3', expectedFingerprint: 'fp-c1' },
      undefined
    );
    expect(api.listEvidence).toHaveBeenCalledWith(
      { workspaceId: 'global', workspaceGeneration: 'global' },
      'pending'
    );
    expect(api.listEvidence.mock.calls.length).toBeGreaterThanOrEqual(2);
  });

  it('keeps the original conflict message and reloads after a stale candidate witness', async () => {
    api.listEvidence.mockResolvedValue({ candidates: [candidate] });
    api.evidenceAction.mockResolvedValueOnce({
      success: false,
      mutation_state: 'conflict',
      candidate,
      projection_settlement: null,
      conflict: {
        code: 'stale_candidate',
        reason: 'evidence candidate changed; refresh before applying',
      },
      error: null,
    });
    render(<EvolutionPanel />);
    fireEvent.click(await screen.findByTitle('采纳候选'));
    expect(
      await screen.findByText('evidence candidate changed; refresh before applying')
    ).toBeTruthy();
    expect(api.listEvidence.mock.calls.length).toBeGreaterThanOrEqual(2);
    expect(api.evidenceAction).toHaveBeenCalledTimes(1);
  });

  it('treats an old candidate without revision or fingerprint as read-only and refreshes', async () => {
    const legacyCandidate = {
      candidate_id: 'old-1',
      kind: 'project_fact',
      action: { kind: 'save_memory' },
      content: '旧版候选内容',
      scope: { kind: 'workspace', id: 'demo' },
      status: 'pending',
      confidence: 0.9,
      evidence: [{ source: 'auto_memory', quote: '旧证据' }],
    };
    api.listEvidence.mockResolvedValue({ candidates: [legacyCandidate] });
    render(<EvolutionPanel />);
    expect(await screen.findByText('旧版候选内容')).toBeTruthy();
    expect(screen.queryByTitle('采纳候选')).toBeNull();
    expect(screen.getByText(/旧候选缺少版次或摘要/)).toBeTruthy();
    expect(api.evidenceAction).not.toHaveBeenCalled();
  });

  it('继续读取空筛选批，并按原 ID 核对已经移出该筛选的候选', async () => {
    api.listEvidence
      .mockResolvedValueOnce({ candidates: [], next: 'page-2' })
      .mockResolvedValueOnce({ candidates: [candidate], next: null })
      .mockResolvedValue({ candidates: [] });
    api.readEvidence.mockResolvedValueOnce({ ...candidate, status: 'applied', revision: 4 });
    api.evidenceAction.mockRejectedValueOnce(new Error('回执未确认'));
    render(<EvolutionPanel />);
    fireEvent.click(await screen.findByRole('button', { name: '加载更多建议' }));
    fireEvent.click(await screen.findByTitle('采纳候选'));
    expect(await screen.findByText(/原操作已生效/)).toBeTruthy();
    expect(api.listEvidence).toHaveBeenCalledWith(
      { workspaceId: 'global', workspaceGeneration: 'global' },
      'pending',
      'page-2'
    );
    expect(api.readEvidence).toHaveBeenCalledExactlyOnceWith(
      { workspaceId: 'global', workspaceGeneration: 'global' },
      'c1'
    );
    expect(api.evidenceAction).toHaveBeenCalledTimes(1);
  });

  it('reconciles an unknown evidence action by rereading the original candidate', async () => {
    api.listEvidence.mockResolvedValueOnce({ candidates: [candidate] }).mockResolvedValue({
      candidates: [{ ...candidate, status: 'applied', revision: 4 }],
    });
    api.evidenceAction.mockRejectedValueOnce(new Error('IPC response lost'));
    render(<EvolutionPanel />);
    fireEvent.click(await screen.findByTitle('采纳候选'));
    expect(await screen.findByText(/原操作已生效/)).toBeTruthy();
    expect(api.evidenceAction).toHaveBeenCalledTimes(1);
  });

  it('does not show a late evidence result after leaving that scope', async () => {
    let resolveAction: (value: unknown) => void = () => {};
    api.listEvidence.mockResolvedValue({ candidates: [candidate] });
    api.evidenceAction.mockReturnValueOnce(
      new Promise((resolve) => {
        resolveAction = resolve;
      })
    );
    render(<EvolutionPanel />);
    fireEvent.click(await screen.findByTitle('采纳候选'));
    act(() => {
      useWorkspaceStore.setState({ isLoading: true });
      useWorkspaceStore.setState({ isLoading: false });
    });
    await act(async () => {
      resolveAction({
        success: true,
        mutation_state: 'applied',
        candidate: { ...candidate, status: 'applied', revision: 4 },
        projection_settlement: null,
        conflict: null,
        error: null,
      });
    });
    expect(screen.queryByText('候选已采纳。')).toBeNull();
    expect(useToastStore.getState().toasts).toHaveLength(0);
  });

  it('generates a skill draft only with the original scope and candidate digest', async () => {
    const draft = skillDraft({ lifecycle: 'candidate', draft: { state: 'absent' } });
    api.listSkillDrafts.mockResolvedValue({ observed_scope: defaultSkillScope, items: [draft] });
    api.generateSkillDraft.mockResolvedValueOnce({
      success: true,
      name: draft.name,
      path: '/skills/_drafts/draft-x/SKILL.md',
      mutation_state: 'applied',
      receipt: null,
      conflict: null,
      error: null,
    });
    render(<EvolutionPanel />);
    fireEvent.click(await screen.findByRole('button', { name: '生成草稿' }));
    expect(await screen.findByText(/已为「draft-x」生成草稿/)).toBeTruthy();
    expect(api.generateSkillDraft).toHaveBeenCalledExactlyOnceWith(
      { workspaceId: 'global', workspaceGeneration: 'global' },
      'draft-x',
      'candidate-sha-1'
    );
  });

  it('loads skill drafts with the original scope and activates exactly the reviewed digests', async () => {
    const draft = skillDraft();
    api.listSkillDrafts.mockResolvedValue({ observed_scope: defaultSkillScope, items: [draft] });
    api.activateReviewedSkillDraft.mockResolvedValueOnce({
      success: true,
      name: draft.name,
      active_path: '/skills/draft-x/SKILL.md',
      durable_committed: true,
      idempotent: false,
      mutation_state: 'applied',
      projection_state: 'settled',
      status: 'settled',
      receipt: {
        request_id: 'skill-activation-x',
        batch_id: 'batch-1',
        generation: 2,
        change_ids: ['change-1'],
        approval_id: 'approval-1',
      },
      loaded_entries: ['draft-x'],
      runtime_error: null,
      conflict: null,
      error: null,
    });
    render(<EvolutionPanel />);
    fireEvent.click(await screen.findByRole('button', { name: '激活' }));
    expect(await screen.findByText(/技能「draft-x」已激活/)).toBeTruthy();
    expect(api.listSkillDrafts).toHaveBeenCalledWith({
      workspaceId: 'global',
      workspaceGeneration: 'global',
    });
    expect(api.activateReviewedSkillDraft).toHaveBeenCalledExactlyOnceWith(
      { workspaceId: 'global', workspaceGeneration: 'global' },
      draft
    );
  });

  it('keeps the reviewed skill witness and retries only the runtime load after degraded projection', async () => {
    const draft = skillDraft();
    api.listSkillDrafts.mockResolvedValue({ observed_scope: defaultSkillScope, items: [draft] });
    api.activateReviewedSkillDraft
      .mockResolvedValueOnce({
        success: true,
        name: draft.name,
        active_path: '/skills/draft-x/SKILL.md',
        durable_committed: true,
        idempotent: false,
        mutation_state: 'applied',
        projection_state: 'degraded',
        status: 'degraded',
        receipt: null,
        loaded_entries: [],
        runtime_error: 'skill runtime load failed',
        conflict: null,
        error: null,
      })
      .mockResolvedValueOnce({
        success: true,
        name: draft.name,
        active_path: '/skills/draft-x/SKILL.md',
        durable_committed: true,
        idempotent: true,
        mutation_state: 'unchanged',
        projection_state: 'settled',
        status: 'settled',
        receipt: null,
        loaded_entries: ['draft-x'],
        runtime_error: null,
        conflict: null,
        error: null,
      });
    render(<EvolutionPanel />);
    fireEvent.click(await screen.findByRole('button', { name: '激活' }));
    expect(await screen.findByText(/尚未加载.*skill runtime load failed/)).toBeTruthy();
    expect(useToastStore.getState().toasts).toHaveLength(0);
    const retryButton = await screen.findByRole('button', { name: '重试加载' });
    await waitFor(() => expect((retryButton as HTMLButtonElement).disabled).toBe(false));
    fireEvent.click(retryButton);
    expect(await screen.findByText(/已是激活状态/, {}, { timeout: 3000 })).toBeTruthy();
    expect(api.activateReviewedSkillDraft).toHaveBeenCalledTimes(2);
    expect(api.activateReviewedSkillDraft.mock.calls[1]).toEqual(
      api.activateReviewedSkillDraft.mock.calls[0]
    );
  });

  it('reports a skill digest conflict without overwriting and reloads the draft list', async () => {
    const draft = skillDraft();
    api.listSkillDrafts.mockResolvedValue({ observed_scope: defaultSkillScope, items: [draft] });
    api.activateReviewedSkillDraft.mockRejectedValueOnce(
      new Error('candidate_changed: Skill candidate changed since it was shown')
    );
    render(<EvolutionPanel />);
    fireEvent.click(await screen.findByRole('button', { name: '激活' }));
    expect(await screen.findByText(/Skill candidate changed since it was shown/)).toBeTruthy();
    await waitFor(() => expect(api.listSkillDrafts.mock.calls.length).toBeGreaterThanOrEqual(2));
    expect(api.activateReviewedSkillDraft).toHaveBeenCalledTimes(1);
  });

  it('passes the original scope to review, curator and dashboard reads', async () => {
    api.review.mockResolvedValue({
      success: true,
      run_id: 'run-1',
      actions: [],
      nothing_to_save: true,
      candidate: null,
      evidence_candidate: null,
      error: null,
      projection_settlement: null,
    });
    render(<EvolutionPanel />);
    await waitFor(() =>
      expect(api.dashboard).toHaveBeenCalledWith({
        workspaceId: 'global',
        workspaceGeneration: 'global',
      })
    );
    expect(api.curator).toHaveBeenCalledWith(
      { workspaceId: 'global', workspaceGeneration: 'global' },
      'status'
    );
    fireEvent.click(screen.getByRole('button', { name: '立即审查' }));
    await waitFor(() =>
      expect(api.review).toHaveBeenCalledWith({
        workspaceId: 'global',
        workspaceGeneration: 'global',
      })
    );
  });

  it('shows a degraded review projection and retries only the projection', async () => {
    api.review.mockResolvedValue({
      success: true,
      review_operation_id: 'operation-projection',
      run_id: 'run-1',
      actions: [],
      nothing_to_save: false,
      candidate: null,
      evidence_candidate: null,
      error: null,
      projection_settlement: { status: 'degraded', error: '热记忆投影失败' },
    });
    api.settleMemoryProjection.mockResolvedValue({
      status: 'settled',
      changed: true,
      error: null,
    });
    render(<EvolutionPanel />);
    fireEvent.click(screen.getByRole('button', { name: '立即审查' }));
    expect(await screen.findByText(/热记忆显示尚未更新/)).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: '重试刷新显示' }));
    expect(await screen.findByText('显示已刷新。')).toBeTruthy();
    expect(api.settleMemoryProjection).toHaveBeenCalledExactlyOnceWith({
      workspaceId: 'global',
      workspaceGeneration: 'global',
    });
    expect(api.review).toHaveBeenCalledTimes(1);
  });
});

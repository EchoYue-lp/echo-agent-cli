/// <reference types="node" />
// @vitest-environment jsdom
import { readFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { EvidenceCandidate, ReviewedSkillCandidate, SkillReviewScope } from '../types/api';

const native = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock('@tauri-apps/api/core', () => ({ invoke: native.invoke }));

const rustPanels = readFileSync(
  resolve(dirname(fileURLToPath(import.meta.url)), '../../../src/tauri/commands/panels.rs'),
  'utf8'
);

const scope = { workspaceId: 'workspace-a', workspaceGeneration: 'workspace-a-generation' };

const candidate: EvidenceCandidate = {
  schema_version: 1,
  candidate_id: 'ec_1',
  fingerprint: 'fp-a',
  kind: 'project_fact',
  scope: { kind: 'workspace', id: 'workspace-a' },
  content: '保留项目约定',
  evidence: [{ source: 'auto_memory', quote: '使用中文' }],
  action: { kind: 'save_memory' },
  confidence: 0.9,
  status: 'pending',
  revision: 3,
  created_at: '2026-12-19T00:00:00Z',
  updated_at: '2026-12-19T00:00:00Z',
};

const skillScope: SkillReviewScope = {
  workspace_id: 'workspace-a',
  workspace_generation: 'workspace-a-generation',
  database_id: 'db-a',
  product_data_generation: 'p1',
  review_generation: 'r1',
  skills_path_sha256: 'skills-a',
};

const reviewed: ReviewedSkillCandidate = {
  scope: skillScope,
  name: 'draft-x',
  candidate_sha256: 'candidate-sha-1',
  draft: { state: 'present', sha256: 'draft-sha-1' },
  active: { state: 'absent' },
  lifecycle: 'draft',
  description: '把重复的工作流整理为技能',
  sample_count: 3,
  source_type: 'workflow_pattern',
  confidence: 0.92,
};

function signature(name: string): string {
  const match = rustPanels.match(new RegExp(`pub async fn ${name}\\(([\\s\\S]*?)\\)\\s*->`));
  if (!match) throw new Error(`Missing actual evolution command ${name}`);
  return match[1];
}

type NativeParameter = { key: string; type: string; optional: boolean };

function nativeParameters(name: string): NativeParameter[] {
  return [...signature(name).matchAll(/^\s*(\w+):\s*(.+?),\s*$/gm)]
    .map((match) => ({
      key: match[1].replace(/_([a-z])/g, (_, letter: string) => letter.toUpperCase()),
      type: match[2].trim(),
      optional: match[2].trim().startsWith('Option<'),
    }))
    .filter((parameter) => !parameter.type.includes('tauri::State'));
}

// 独立依据：与 scheduler-invoke-contract.test.ts 相同——tauri-macros 默认
// ArgumentCase::Camel，Tauri 2 的 ipc/command.rs 按该 key 从 JSON 取参数。
function decodeNativeArguments(command: string, args: Record<string, unknown> = {}) {
  const parameters = nativeParameters(command);
  for (const parameter of parameters) {
    if (!parameter.optional && !Object.hasOwn(args, parameter.key)) {
      throw new Error(`command ${command} missing required key ${parameter.key}`);
    }
    const value = args[parameter.key];
    if (parameter.type.includes('String') && value != null && typeof value !== 'string') {
      throw new Error(`command ${command} expected string for ${parameter.key}`);
    }
  }
  return args;
}

beforeEach(() => {
  vi.resetModules();
  native.invoke.mockReset();
  window.__TAURI_INTERNALS__ = {};
  native.invoke.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
    decodeNativeArguments(command, args);
    return { original_native_receipt: command };
  });
});

afterEach(() => {
  delete window.__TAURI_INTERNALS__;
  vi.unstubAllGlobals();
});

describe('evolution endpoints at the actual bridge boundary', () => {
  it('describes the original scope and witness fields on the real Rust commands', () => {
    const review = signature('review_run');
    expect(review).toContain('workspace_id: Option<String>');
    expect(review).toContain('workspace_generation: Option<String>');
    expect(review).toContain('run_id: Option<String>');

    const evidence = signature('evidence_candidate_action');
    expect(evidence).toContain('workspace_id: Option<String>');
    expect(evidence).toContain('workspace_generation: Option<String>');
    expect(evidence).toContain('expected_revision: Option<String>');
    expect(evidence).toContain('expected_fingerprint: Option<String>');

    const curator = signature('curator_action');
    expect(curator).toContain('workspace_id: Option<String>');
    expect(curator).toContain('skill_name: Option<String>');

    expect(signature('list_skill_drafts')).toContain('workspace_id: String');
    expect(signature('list_skill_drafts')).toContain('workspace_generation: String');
    expect(signature('activate_reviewed_skill_draft')).toContain('reviewed: ReviewedSkillDraft');
    expect(signature('generate_skill_draft')).toContain('candidate_sha256: Option<String>');
    expect(signature('settle_evolution_memory_projection')).toContain(
      'workspace_generation: String'
    );
  });

  it('rejects a call that omits a required native key before the handler body', () => {
    expect(() =>
      decodeNativeArguments('evidence_candidate_action', {
        workspaceId: scope.workspaceId,
        workspaceGeneration: scope.workspaceGeneration,
      })
    ).toThrow('missing required key action');
    expect(() => decodeNativeArguments('evidence_candidate_action', { action: 'accept' })).toThrow(
      'missing required key candidateId'
    );
    // 旧的 run_id 键不满足 camelCase 取参；新调用必须发 runId。
    expect(nativeParameters('review_run').map((parameter) => parameter.key)).toContain('runId');
    expect(nativeParameters('curator_action').map((parameter) => parameter.key)).toContain(
      'skillName'
    );
  });

  it('passes the original scope and exact witness keys to the native evidence action', async () => {
    const { evolutionApi, evidenceActionWitness } = await import('./endpoints');
    const witness = evidenceActionWitness(candidate);
    expect(witness).toEqual({
      expectedRevision: '3',
      expectedFingerprint: 'fp-a',
    });
    await evolutionApi.evidenceAction(scope, 'accept', candidate.candidate_id, witness!);
    expect(native.invoke).toHaveBeenCalledExactlyOnceWith('evidence_candidate_action', {
      ...scope,
      action: 'accept',
      candidateId: 'ec_1',
      expectedRevision: '3',
      expectedFingerprint: 'fp-a',
      content: undefined,
    });
    await evolutionApi.evidenceAction(
      scope,
      'edit',
      'ec_1',
      {
        expectedRevision: '9007199254740993',
        expectedFingerprint: 'fp-a',
      },
      '修改后的内容'
    );
    expect(native.invoke).toHaveBeenLastCalledWith('evidence_candidate_action', {
      ...scope,
      action: 'edit',
      candidateId: 'ec_1',
      expectedRevision: '9007199254740993',
      expectedFingerprint: 'fp-a',
      content: '修改后的内容',
    });
  });

  it('rejects a witness that cannot prove its revision or digest and reconciles only by reread', async () => {
    const { evidenceActionWitness, reconcileEvidenceAction } = await import('./endpoints');
    expect(evidenceActionWitness({ revision: 3, fingerprint: 'fp-a' })).toEqual({
      expectedRevision: '3',
      expectedFingerprint: 'fp-a',
    });
    expect(evidenceActionWitness({ revision: 3, fingerprint: '' })).toBeNull();
    expect(
      evidenceActionWitness({ revision: Number.MAX_SAFE_INTEGER + 1, fingerprint: 'fp-a' })
    ).toBeNull();
    expect(
      evidenceActionWitness({
        revision: undefined as unknown as number,
        fingerprint: 'fp-a',
      })
    ).toBeNull();

    const witness = { expectedRevision: '3', expectedFingerprint: 'fp-a' };
    expect(reconcileEvidenceAction(candidate, witness, 'accept')).toBe('retry');
    expect(
      reconcileEvidenceAction({ ...candidate, revision: 4, status: 'applied' }, witness, 'accept')
    ).toBe('applied');
    expect(reconcileEvidenceAction({ ...candidate, revision: 4 }, witness, 'accept')).toBe(
      'conflict'
    );
    expect(reconcileEvidenceAction({ ...candidate, fingerprint: 'other' }, witness, 'accept')).toBe(
      'conflict'
    );
    expect(reconcileEvidenceAction(null, witness, 'accept')).toBe('gone');
  });

  it('uses native camelCase argument keys for review, curator and skill commands', async () => {
    const { evolutionApi } = await import('./endpoints');
    await evolutionApi.review(scope);
    await evolutionApi.review(scope, 'run-1');
    await evolutionApi.curator(scope, 'pin', 'draft-x');
    await evolutionApi.curator(scope, 'status');
    await evolutionApi.listSkillDrafts(scope);
    await evolutionApi.generateSkillDraft(scope, 'draft-x', 'candidate-sha-1');
    await evolutionApi.activateReviewedSkillDraft(scope, reviewed);
    expect(native.invoke.mock.calls).toEqual([
      ['review_run', { ...scope, runId: undefined }],
      ['review_run', { ...scope, runId: 'run-1' }],
      ['curator_action', { ...scope, action: 'pin', skillName: 'draft-x' }],
      ['curator_action', { ...scope, action: 'status', skillName: undefined }],
      ['list_skill_drafts', { ...scope }],
      ['generate_skill_draft', { ...scope, name: 'draft-x', candidateSha256: 'candidate-sha-1' }],
      ['activate_reviewed_skill_draft', { ...scope, reviewed }],
    ]);
    expect(native.invoke.mock.calls[6]?.[1]?.reviewed).toEqual(reviewed);
  });

  it('sends scope on evidence list, review receipt, dashboard and projection retry commands', async () => {
    const { evolutionApi } = await import('./endpoints');
    await evolutionApi.listEvidence(scope, 'pending');
    await evolutionApi.reviewReceipt(scope, 'operation-1');
    await evolutionApi.dashboard(scope);
    await evolutionApi.settleMemoryProjection(scope);
    expect(native.invoke.mock.calls).toEqual([
      ['list_evidence_candidates', { ...scope, status: 'pending', limit: 32, after: undefined }],
      ['get_review_receipt', { ...scope, operationId: 'operation-1' }],
      ['get_evolution_dashboard', { ...scope }],
      ['settle_evolution_memory_projection', { ...scope }],
    ]);
  });

  it('keeps the legacy name-only activation on the refresh-required path', () => {
    expect(signature('activate_skill_draft')).toContain('name: String');
    expect(() => decodeNativeArguments('activate_skill_draft', { name: 'draft-x' })).not.toThrow();
    expect(rustPanels).toMatch(
      /pub async fn activate_skill_draft\(name: String\)[\s\S]{0,200}refresh_required/
    );
  });
});

import { describe, expect, it } from 'vitest';
import type { SubagentRunState } from '../stores/subagentRunStore';
import { stageStreamingResultTail, subagentOutcomePresentation } from './subagentOutcome';

const CONTRACT = '{"contract_version":1,"status":"completed","summary":"done"}';

function completedRun(overrides: Partial<SubagentRunState> = {}): SubagentRunState {
  return {
    subagentRunId: 'task-1:1',
    runId: 'run-1',
    taskId: 'task-1',
    agent: 'explorer',
    status: 'completed',
    startedAt: 1,
    events: [],
    outcome: {
      contract_version: 1,
      status: 'completed',
      summary: 'done',
      artifacts: [],
      evidence: [],
      verification: [],
      remaining_work: [],
      touched_files: { read: [], written: [] },
    },
    ...overrides,
  };
}

describe('subagentOutcomePresentation', () => {
  it('keeps the readable body and exposes the trusted terminal envelope separately', () => {
    const run = completedRun({
      finalOutput: `# Architecture analysis\n\nComplete report.\n\n## Result\n\`\`\`json\n${CONTRACT}\n\`\`\``,
    });

    expect(subagentOutcomePresentation(run)).toEqual({
      text: '# Architecture analysis\n\nComplete report.',
      envelope: `## Result\n\`\`\`json\n${CONTRACT}\n\`\`\``,
    });
  });

  it('does not strip a contract whose fields do not match this run outcome', () => {
    const finalOutput = `# Report\n\nBody.\n\n## Result\n\`\`\`json\n${CONTRACT}\n\`\`\``;
    const run = completedRun({
      finalOutput,
      outcome: {
        contract_version: 1,
        status: 'completed',
        summary: 'another attempt summary',
        artifacts: [],
        evidence: [],
        verification: [],
        remaining_work: [],
        touched_files: { read: [], written: [] },
      },
    });

    expect(subagentOutcomePresentation(run)).toEqual({
      text: finalOutput,
      unrecognizedEnvelope: true,
    });
  });

  it('keeps a user-facing Result section and user JSON code intact', () => {
    const finalOutput =
      '# Analysis\n\n## Result\n\nThe measured result is 42.\n\n```json\n{"summary":"user example"}\n```';

    expect(subagentOutcomePresentation(completedRun({ finalOutput }))).toEqual({
      text: finalOutput,
    });
  });

  it('reports an incomplete terminal Result attempt without dropping text', () => {
    const finalOutput = '# Report\n\nBody.\n\n## Result\n```json\n{"contract_version":1,"summ';
    const presentation = subagentOutcomePresentation(completedRun({ finalOutput }));

    expect(presentation.text).toBe(finalOutput);
    expect(presentation.envelope).toBeUndefined();
    expect(presentation.unrecognizedEnvelope).toBe(true);
  });

  it('does not use a JSON status to hide a failed run', () => {
    const finalOutput = `## Result\n\`\`\`json\n${CONTRACT}\n\`\`\``;
    const presentation = subagentOutcomePresentation(
      completedRun({ status: 'failed', outcome: undefined, finalOutput, error: 'provider error' })
    );

    expect(presentation.text).toBe(finalOutput);
    expect(presentation.envelope).toBeUndefined();
  });

  it('falls back to the terminal summary when no full output is available', () => {
    expect(subagentOutcomePresentation(completedRun())).toEqual({ text: 'done' });
  });
});

describe('stageStreamingResultTail', () => {
  it('withholds a full heading and any candidate envelope prefix', () => {
    expect(stageStreamingResultTail('Visible body.\n\n## Result')).toBe('Visible body.');
    expect(stageStreamingResultTail('Visible body.\n\n## Result\n```json')).toBe('Visible body.');
    expect(stageStreamingResultTail('Visible body.\n\n## Result\n```json\n{"contract_')).toBe(
      'Visible body.'
    );
  });

  it('withholds a partially typed heading', () => {
    expect(stageStreamingResultTail('Visible body.\n\n## Res')).toBe('Visible body.');
  });

  it('keeps ordinary prose named Result', () => {
    const text = 'Visible body.\n\n## Result\n\nThe measured result is 42.';
    expect(stageStreamingResultTail(text)).toBe(text);
  });
});

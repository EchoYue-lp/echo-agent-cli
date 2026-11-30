import { describe, expect, it } from 'vitest';
import {
  sortSubagentRuns,
  subagentGroupOf,
  type SubagentRuntimeRecord,
} from './conversationRuntimePresentation';

function record(status: SubagentRuntimeRecord['status']): SubagentRuntimeRecord {
  return {
    subagentRunId: `child-${status}`,
    runId: 'parent-run',
    workspaceId: 'workspace',
    conversationId: 'parent-conversation',
    status,
    startedAt: 1,
  };
}

describe('Interrupted child invocation presentation', () => {
  it('groups the explicit Interrupted outcome as finished, not live or unknown', () => {
    expect(subagentGroupOf(record('interrupted'))).toBe('finished');
    expect(
      sortSubagentRuns([record('interrupted'), record('running')]).map(subagentGroupOf)
    ).toEqual(['running', 'finished']);
  });
});

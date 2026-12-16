import { beforeEach, describe, expect, it } from 'vitest';
import {
  ingestOrdinaryInvocations,
  subagentRunStoreKey,
  useSubagentRunStore,
} from './subagentRunStore';
import type { AgentInvocation } from '../types/ordinaryWork';
const scope = { workspaceId: 'workspace', workspaceGeneration: 'original-host-receipt' };
function call(
  execution = 'execution',
  status: AgentInvocation['status'] = 'accepted',
  outcome: AgentInvocation['outcome'] = null
): AgentInvocation {
  return {
    owner: {
      database_id: 'db',
      product_data_generation: 'product',
      scope_generation: 'product',
      scope_id: 'workspace',
      owner_run_id: 'run',
      owner_conversation_id: 'conversation',
    },
    revision: '1',
    execution_id: execution,
    session_id: 'stable-session',
    agent_id: 'stable-agent',
    agent_role: 'explorer',
    conversation_id: 'child-conversation',
    parent_run_id: 'run',
    parent_execution_id: null,
    turn_id: `turn-${execution}`,
    status,
    outcome,
    result: null,
  };
}
beforeEach(() => useSubagentRunStore.getState().clear());
describe('ordinary invocation current projection', () => {
  it('keeps accepted, paused, unknown and failed outcomes distinct without fabricating a graph node', () => {
    const calls = [
      call(),
      call('paused', 'paused'),
      call('unknown', 'settled', 'unknown'),
      call('failed', 'settled', 'failed'),
    ];
    ingestOrdinaryInvocations(calls, scope);
    expect(Object.values(useSubagentRunStore.getState().runs).map((run) => run.status)).toEqual([
      'accepted',
      'paused',
      'unknown',
      'failed',
    ]);
    for (const run of Object.values(useSubagentRunStore.getState().runs)) {
      expect(run.controlScope).toEqual(scope);
      expect(run).not.toHaveProperty('taskId');
    }
  });
  it('preserves multiple real calls in the same session and refuses an older current-row revision', () => {
    const a = call('first', 'settled', 'completed');
    a.revision = '9007199254740993';
    ingestOrdinaryInvocations([a, call('second', 'running')], scope);
    ingestOrdinaryInvocations(
      [{ ...a, revision: '9007199254740992', status: 'running', outcome: null }],
      scope
    );
    expect(Object.values(useSubagentRunStore.getState().runs)).toHaveLength(2);
    expect(useSubagentRunStore.getState().runs[subagentRunStoreKey('run', 'first')]?.status).toBe(
      'completed'
    );
  });
});

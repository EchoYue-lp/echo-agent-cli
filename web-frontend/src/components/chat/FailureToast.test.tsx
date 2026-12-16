// @vitest-environment jsdom
import { cleanup, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { FailureToast } from './FailureToast';
import { useTaskRuntimeStore } from '../../stores/taskRuntimeStore';
import type { AgentInvocation } from '../../types/ordinaryWork';
function call(
  outcome: AgentInvocation['outcome'],
  status: AgentInvocation['status'] = 'settled'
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
    revision: '3',
    execution_id: 'execution',
    session_id: 'session',
    agent_id: 'agent',
    agent_role: 'explorer',
    conversation_id: 'child',
    parent_run_id: 'run',
    parent_execution_id: null,
    turn_id: 'child-turn',
    status,
    outcome,
    result: null,
  };
}
beforeEach(() => useTaskRuntimeStore.getState().reset());
afterEach(() => {
  cleanup();
  useTaskRuntimeStore.getState().reset();
});
describe('ordinary invocation failure observations', () => {
  it('reports a real failed call without claiming its parent Goal failed', () => {
    useTaskRuntimeStore.setState({ invocations: [call('failed')] });
    render(<FailureToast onDismiss={vi.fn()} />);
    expect(screen.getByText('有 1 项执行失败')).toBeTruthy();
    expect(screen.queryByText('任务执行失败')).toBeNull();
  });
  it.each([
    call(null, 'accepted'),
    call(null, 'running'),
    call(null, 'paused'),
    call('unknown'),
    call('completed'),
  ])('does not turn %j into a known failure', (invocation) => {
    useTaskRuntimeStore.setState({ invocations: [invocation] });
    const { container } = render(<FailureToast onDismiss={vi.fn()} />);
    expect(container.textContent).toBe('');
  });
});

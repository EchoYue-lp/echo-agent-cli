// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { SubagentRunState } from '../../stores/subagentRunStore';
import { SubagentDetailView } from './SubagentDetailView';
const api = vi.hoisted(() => ({ message: vi.fn(), cancel: vi.fn(), inspect: vi.fn() }));
vi.mock('../../api/endpoints', () => ({ ordinaryInvocationApi: api }));
function run(status: SubagentRunState['status'] = 'running'): SubagentRunState {
  return {
    subagentRunId: 'original-execution',
    runId: 'original-run',
    workspaceId: 'original-workspace',
    agent: 'explorer',
    status,
    startedAt: 1,
    events: [],
    agentSessionId: 'original-session',
    controlScope: {
      workspaceId: 'original-workspace',
      workspaceGeneration: 'original-host-receipt',
    },
    invocation: {
      owner: {
        database_id: 'db',
        product_data_generation: 'product-generation',
        scope_generation: 'product-generation',
        scope_id: 'original-workspace',
        owner_run_id: 'original-run',
        owner_conversation_id: 'parent-conversation',
      },
      revision: '3',
      execution_id: 'original-execution',
      session_id: 'original-session',
      agent_id: 'original-agent',
      agent_role: 'explorer',
      conversation_id: 'child-conversation',
      parent_run_id: 'original-run',
      parent_execution_id: null,
      turn_id: 'child-turn',
      status: status === 'running' ? 'running' : 'settled',
      outcome: status === 'running' ? null : 'failed',
      result: null,
    },
  };
}
beforeEach(() => {
  vi.clearAllMocks();
  api.message.mockResolvedValue({ status: 'accepted' });
  api.cancel.mockResolvedValue({ status: 'accepted' });
});
afterEach(cleanup);
describe('ordinary invocation controls', () => {
  it('sends a message to the original session/execution with separate host and durable generations', async () => {
    render(<SubagentDetailView run={run()} onBack={vi.fn()} />);
    fireEvent.change(screen.getByRole('textbox', { name: 'Subagent 消息' }), {
      target: { value: '核对原调用' },
    });
    fireEvent.click(screen.getByRole('button', { name: '发送 Subagent 消息' }));
    await waitFor(() => expect(api.message).toHaveBeenCalledOnce());
    expect(api.message).toHaveBeenCalledWith(
      { workspaceId: 'original-workspace', workspaceGeneration: 'original-host-receipt' },
      {
        workspace_id: 'original-workspace',
        parent_run_id: 'original-run',
        session_id: 'original-session',
        execution_id: 'original-execution',
        scope_generation: 'product-generation',
      },
      '核对原调用',
      expect.any(String)
    );
    expect(api.message.mock.calls[0]?.[1]).not.toHaveProperty('task_id');
  });
  it('keeps a cold or imported view without the original control receipt readonly', () => {
    render(<SubagentDetailView run={{ ...run(), controlScope: undefined }} onBack={vi.fn()} />);
    expect(
      (screen.getByRole('textbox', { name: 'Subagent 消息' }) as HTMLTextAreaElement).disabled
    ).toBe(true);
    expect(api.message).not.toHaveBeenCalled();
    expect(api.cancel).not.toHaveBeenCalled();
  });
  it('does not turn a terminal session into a fabricated next graph attempt', () => {
    render(<SubagentDetailView run={run('failed')} onBack={vi.fn()} />);
    expect(
      (screen.getByRole('textbox', { name: 'Subagent 后续任务' }) as HTMLTextAreaElement).disabled
    ).toBe(true);
    expect(api.message).not.toHaveBeenCalled();
  });
  it('does not clear a replacement invocation draft after the original message settles late', async () => {
    let finish: (value: { status: string }) => void = () => undefined;
    api.message.mockReturnValue(
      new Promise((resolve) => {
        finish = resolve;
      })
    );
    const { rerender } = render(<SubagentDetailView run={run()} onBack={vi.fn()} />);
    fireEvent.change(screen.getByRole('textbox', { name: 'Subagent 消息' }), {
      target: { value: '原调用消息' },
    });
    fireEvent.click(screen.getByRole('button', { name: '发送 Subagent 消息' }));
    const next = run();
    next.subagentRunId = 'next-execution';
    if (next.invocation) next.invocation = { ...next.invocation, execution_id: 'next-execution' };
    rerender(<SubagentDetailView run={next} onBack={vi.fn()} />);
    fireEvent.change(screen.getByRole('textbox', { name: 'Subagent 消息' }), {
      target: { value: '新调用草稿' },
    });
    await act(async () => finish({ status: 'accepted' }));
    expect(
      (screen.getByRole('textbox', { name: 'Subagent 消息' }) as HTMLTextAreaElement).value
    ).toBe('新调用草稿');
  });
});

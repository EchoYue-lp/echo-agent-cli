// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { TaskRuntimePanel } from './TaskRuntimePanel';
import { useTaskRuntimeStore } from '../../stores/taskRuntimeStore';
import type { TaskRun } from '../../generated';
const resolve = vi.fn(async () => true);
const followup = vi.fn();
const originalResolve = useTaskRuntimeStore.getState().resolveRecoveryExecution;
const originalResume = useTaskRuntimeStore.getState().resumeTaskRun;
const run: TaskRun = {
  run_id: 'run',
  workspace_id: 'workspace',
  conversation_id: 'conversation',
  root_message_id: 'root',
  domain_profile: 'general',
  domain_binding: null,
  status: 'paused',
  goal: '检查真实外部效果',
  goal_revision: 1,
  goal_sha256: 'goal-sha',
  route: 'long_running',
  attended_mode: 'attended',
  created_at: '2026-11-16T00:00:00Z',
  updated_at: '2026-11-16T00:00:01Z',
};
beforeEach(() => {
  resolve.mockClear();
  useTaskRuntimeStore.getState().reset();
  useTaskRuntimeStore.setState({
    activeRun: run,
    taskScope: { workspaceId: 'workspace', workspaceGeneration: 'original-host' },
    recoveryBlockers: [
      {
        run_id: 'run',
        execution_id: 'original-execution',
        call_id: 'original-call',
        tool_name: 'shell',
        reason: '原效果未知',
      },
    ],
    resolveRecoveryExecution: resolve,
  });
});
afterEach(() => {
  cleanup();
  useTaskRuntimeStore.getState().reset();
  useTaskRuntimeStore.setState({
    resolveRecoveryExecution: originalResolve,
    resumeTaskRun: originalResume,
  });
});
describe('explicit execution recovery observation', () => {
  it('shows original execution/call/tool/reason and requires a checked explanation before resolving', async () => {
    render(<TaskRuntimePanel />);
    expect(
      screen.getByText('original-execution · original-call · shell · 原效果未知')
    ).toBeTruthy();
    const button = screen.getByRole('button', { name: '已检查，解除阻塞' });
    expect((button as HTMLButtonElement).disabled).toBe(true);
    fireEvent.change(screen.getByLabelText('人工检查说明'), {
      target: { value: '已核对文件与目标结果，保留UNKNOWN原记录' },
    });
    await act(async () => fireEvent.click(button));
    expect(resolve).toHaveBeenCalledExactlyOnceWith(
      'original-execution',
      'original-call',
      '已核对文件与目标结果，保留UNKNOWN原记录',
      { run_id: 'run', workspace_id: 'workspace', workspace_generation: 'original-host' }
    );
    expect(useTaskRuntimeStore.getState().activeRun?.status).toBe('paused');
    expect(
      screen.queryByRole('button', { name: '继续执行' })?.getAttribute('disabled')
    ).not.toBeNull();
  });
  it('keeps a view without the original host receipt readonly', () => {
    useTaskRuntimeStore.setState({ taskScope: null });
    render(<TaskRuntimePanel />);
    expect(
      (screen.getByRole('button', { name: '已检查，解除阻塞' }) as HTMLButtonElement).disabled
    ).toBe(true);
    expect((screen.getByLabelText('人工检查说明') as HTMLTextAreaElement).disabled).toBe(true);
    expect(resolve).not.toHaveBeenCalled();
  });

  it('shows the real accepted message receipt and leaves the interrupted run terminal', async () => {
    const interrupted = { ...run, status: 'interrupted' as const };
    followup.mockResolvedValueOnce({
      kind: 'followup_queued',
      previous_run_id: interrupted.run_id,
      delivery: {
        message_id: 'accepted-message-id',
        target: { workspace_id: 'workspace', conversation_id: 'conversation' },
        phase: 'mailbox_accepted',
        outcome: null,
        drained: false,
        reason: null,
        persisted_at: '2026-11-17T10:00:00Z',
        duplicate: false,
        durability: { status: 'confirmed' },
      },
    });
    useTaskRuntimeStore.setState({
      activeRun: interrupted,
      recoveryBlockers: [],
      resumeTaskRun: followup,
    });
    render(<TaskRuntimePanel />);
    await act(async () => fireEvent.click(screen.getByRole('button', { name: '在本会话接续' })));
    expect(screen.getByRole('status').textContent).toContain('accepted-message-id');
    expect(screen.getByRole('status').textContent).toContain('原运行保持中断');
    expect(useTaskRuntimeStore.getState().activeRun?.status).toBe('interrupted');
    expect(screen.queryByRole('button', { name: '继续执行' })).toBeNull();
  });
});

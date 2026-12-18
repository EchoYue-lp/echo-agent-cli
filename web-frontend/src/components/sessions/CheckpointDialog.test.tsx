// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';

const sessionApi = vi.hoisted(() => ({
  listCheckpoints: vi.fn(),
  createCheckpoint: vi.fn(),
  restoreCheckpoint: vi.fn(),
}));
vi.mock('../../api/endpoints', () => ({ sessionApi }));

import { CheckpointDialog } from './CheckpointDialog';

const snapshot = (id: string, iteration = 1) => ({
  id,
  iteration,
  created_at: 1_700_000_000,
});

beforeEach(() => {
  vi.clearAllMocks();
  sessionApi.listCheckpoints.mockResolvedValue([snapshot('snapshot-one-123456')]);
  sessionApi.createCheckpoint.mockResolvedValue({
    success: true,
    snapshot_id: 'snapshot-new-abcdef',
  });
  sessionApi.restoreCheckpoint.mockResolvedValue({
    success: true,
    restored_to: 'restored-target-abcdef',
  });
});
afterEach(cleanup);

it('opens as an accessible dialog and manages checkpoints for the chosen conversation', async () => {
  const onClose = vi.fn();
  render(
    <CheckpointDialog
      workspaceId="workspace-a"
      conversationId="conversation-a"
      conversationTitle="长任务"
      onClose={onClose}
    />
  );

  const dialog = screen.getByRole('dialog', { name: '会话检查点' });
  expect(within(dialog).getByText('长任务')).toBeTruthy();
  expect(await within(dialog).findByText('snapshot-one...')).toBeTruthy();
  expect(sessionApi.listCheckpoints).toHaveBeenCalledExactlyOnceWith(
    'workspace-a',
    'conversation-a'
  );

  fireEvent.click(within(dialog).getByRole('button', { name: '恢复' }));
  await waitFor(() =>
    expect(sessionApi.restoreCheckpoint).toHaveBeenCalledExactlyOnceWith(
      'workspace-a',
      'conversation-a',
      'snapshot-one-123456'
    )
  );
  expect(await within(dialog).findByText('已恢复到 restored...')).toBeTruthy();

  fireEvent.click(within(dialog).getByRole('button', { name: '创建' }));
  await waitFor(() =>
    expect(sessionApi.createCheckpoint).toHaveBeenCalledExactlyOnceWith(
      'workspace-a',
      'conversation-a'
    )
  );
  expect(await within(dialog).findByText('检查点已创建：snapshot...')).toBeTruthy();
  expect(sessionApi.listCheckpoints).toHaveBeenCalledTimes(2);

  fireEvent.click(within(dialog).getByRole('button', { name: '关闭会话检查点' }));
  expect(onClose).toHaveBeenCalledOnce();
});

it('keeps an empty conversation state visible without inventing checkpoints', async () => {
  sessionApi.listCheckpoints.mockResolvedValueOnce([]);
  render(
    <CheckpointDialog workspaceId="global" conversationId="conversation-empty" onClose={vi.fn()} />
  );
  expect(await screen.findByText(/暂无检查点/)).toBeTruthy();
  expect(screen.getByRole('button', { name: '创建' })).toBeTruthy();
});

// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';

const restore = vi.hoisted(() => vi.fn());
vi.mock('../../api/endpoints', () => ({
  applicationBackupApi: { restore },
  sessionApi: {},
}));
vi.mock('../../stores/conversationStore', () => ({
  useConversationStore: (select: (state: { activeId: null; workspaceId: string }) => unknown) =>
    select({ activeId: null, workspaceId: 'global' }),
}));
vi.mock('../../stores/workspaceStore', () => ({
  useWorkspaceStore: (select: (state: { current: null }) => unknown) => select({ current: null }),
}));
vi.mock('../../lib/tauri-bridge', () => ({
  isTauri: () => true,
  errorMessage: String,
  fileSystem: {},
}));

import { SessionsPanel } from './SessionsPanel';

afterEach(cleanup);

it('shows missing dependencies and reconnect requirements after the data is restored', async () => {
  restore.mockResolvedValueOnce({
    data_root: '/restore/new',
    external_dependencies: [
      {
        kind: 'user_database',
        location: '/original/user.sqlite',
        reason: '全局数据库位于备份范围外',
        status: 'missing',
      },
      {
        kind: 'project_environment',
        location: 'ssh.example:/project',
        reason: '远程项目需要显式连接',
        status: 'reconnect_required',
      },
    ],
  });
  render(<SessionsPanel />);
  fireEvent.change(screen.getByLabelText('新目标目录'), { target: { value: '/restore/new' } });
  fireEvent.change(screen.getByLabelText('备份包目录'), { target: { value: '/backup/echo' } });
  fireEvent.click(screen.getByRole('button', { name: '恢复备份' }));
  expect(await screen.findByText('应用数据已恢复到 /restore/new')).toBeTruthy();
  expect(screen.getByText('缺失')).toBeTruthy();
  expect(screen.getByText('需要重新连接')).toBeTruthy();
  expect(restore).toHaveBeenCalledWith('/backup/echo', '/restore/new');
});

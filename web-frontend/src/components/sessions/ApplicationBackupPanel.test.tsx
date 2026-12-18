// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';

const api = vi.hoisted(() => ({
  create: vi.fn(),
  restore: vi.fn(),
  tauri: true,
}));
vi.mock('../../api/endpoints', () => ({
  applicationBackupApi: { create: api.create, restore: api.restore },
}));
vi.mock('../../stores/workspaceStore', () => ({
  useWorkspaceStore: (select: (state: { current: null }) => unknown) => select({ current: null }),
}));
vi.mock('../../lib/tauri-bridge', () => ({
  isTauri: () => api.tauri,
  errorMessage: (failure: unknown) =>
    failure instanceof Error ? failure.message : String(failure),
  fileSystem: { selectDirectory: vi.fn().mockResolvedValue('/chosen/backup') },
}));

import { ApplicationBackupPanel } from './ApplicationBackupPanel';

afterEach(cleanup);
beforeEach(() => {
  vi.clearAllMocks();
  api.tauri = true;
});

it('shows missing dependencies and reconnect requirements after the data is restored', async () => {
  api.restore.mockResolvedValueOnce({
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
  render(<ApplicationBackupPanel />);
  fireEvent.change(screen.getByLabelText('新目标目录'), { target: { value: '/restore/new' } });
  fireEvent.change(screen.getByLabelText('备份包目录'), { target: { value: '/backup/echo' } });
  fireEvent.click(screen.getByRole('button', { name: '恢复备份' }));
  expect(await screen.findByText('应用数据已恢复到 /restore/new')).toBeTruthy();
  expect(screen.getByText('缺失')).toBeTruthy();
  expect(screen.getByText('需要重新连接')).toBeTruthy();
  expect(api.restore).toHaveBeenCalledWith('/backup/echo', '/restore/new');
});

it('creates a backup through the original API and keeps failures visible', async () => {
  api.create
    .mockResolvedValueOnce('/created/backup')
    .mockRejectedValueOnce(new Error('目标目录已存在'));
  render(<ApplicationBackupPanel />);
  fireEvent.change(screen.getByLabelText('新目标目录'), {
    target: { value: '/created/backup' },
  });
  fireEvent.click(screen.getByRole('button', { name: '创建备份' }));
  expect(await screen.findByText('备份已创建于 /created/backup')).toBeTruthy();
  fireEvent.click(screen.getByRole('button', { name: '创建备份' }));
  expect(await screen.findByRole('alert')).toHaveProperty(
    'textContent',
    expect.stringContaining('目标目录已存在')
  );
});

it('explains that application backups require the desktop application', () => {
  api.tauri = false;
  render(<ApplicationBackupPanel />);
  expect(screen.getByRole('status').textContent).toContain('仅支持 Echo 桌面应用');
  expect(screen.queryByRole('button', { name: '创建备份' })).toBeNull();
});

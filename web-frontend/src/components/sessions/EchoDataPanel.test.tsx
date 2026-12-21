// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const mocks = vi.hoisted(() => ({
  getInfo: vi.fn(),
  openPath: vi.fn(),
}));

vi.mock('./ApplicationBackupPanel', () => ({
  ApplicationBackupPanel: () => <div>应用备份内容</div>,
}));
vi.mock('../../lib/tauri-bridge', () => ({
  errorMessage: (failure: unknown) => String(failure),
  fileSystem: { openPath: mocks.openPath },
  isTauri: () => true,
  system: { getInfo: mocks.getInfo },
}));

import { EchoDataPanel } from './EchoDataPanel';

afterEach(cleanup);
beforeEach(() => {
  vi.clearAllMocks();
  mocks.getInfo.mockResolvedValue({
    os: 'macos',
    arch: 'arm64',
    home_dir: '/Users/test',
    data_root: '/Users/test/.echo',
  });
});

describe('EchoDataPanel', () => {
  it('shows the authoritative Echo data root and can open it', async () => {
    render(<EchoDataPanel />);
    expect(await screen.findByText('/Users/test/.echo')).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: '打开' }));
    await waitFor(() => expect(mocks.openPath).toHaveBeenCalledWith('/Users/test/.echo'));
    expect(screen.getByText('应用备份内容')).toBeTruthy();
  });
});

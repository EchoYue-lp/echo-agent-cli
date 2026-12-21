// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const mocks = vi.hoisted(() => ({
  list: vi.fn(),
  setArchived: vi.fn(),
  delete: vi.fn(),
}));

vi.mock('../../api/endpoints', () => ({
  sessionApi: {},
  conversationApi: {
    listPage: mocks.list,
    setArchived: mocks.setArchived,
    delete: mocks.delete,
  },
  toolExecutionApi: {},
}));

import { useConversationStore } from '../../stores/conversationStore';
import { ArchivedConversationsPanel } from './ArchivedConversationsPanel';
import { ArchivedConversationsDialog } from './ArchivedConversationsDialog';

describe('ArchivedConversationsPanel', () => {
  afterEach(() => {
    cleanup();
    vi.unstubAllGlobals();
  });

  beforeEach(() => {
    vi.clearAllMocks();
    mocks.list.mockResolvedValue({
      items: [
        {
          id: 1,
          conversation_id: 'conversation-1',
          title: 'Archived task',
          message_count: 3,
          created_at: '2026-09-03T00:00:00Z',
          updated_at: '2026-09-03T01:00:00Z',
          archived: true,
        },
        {
          id: 2,
          conversation_id: 'agent_session-00000000-0000-4000-8000-000000000001',
          title: 'Internal explorer',
          created_at: '2026-09-03T00:00:00Z',
          updated_at: '2026-09-03T01:00:00Z',
          archived: true,
        },
      ],
      sideConversations: [],
      nextOffset: null,
    });
    mocks.setArchived.mockResolvedValue({
      success: true,
      conversation_id: 'conversation-1',
      archived: false,
    });
    mocks.delete.mockResolvedValue({ cleanup_pending: false });
    useConversationStore.setState({
      workspaceId: 'workspace-1',
      conversations: [],
      sideConversations: [],
      archivedConversationIds: [],
      activeId: null,
      isLoading: false,
    });
  });

  it('lists archived conversations and exposes restore and permanent delete actions', async () => {
    const { findByText, queryByText, getByRole } = render(<ArchivedConversationsPanel />);

    expect(await findByText('Archived task')).toBeTruthy();
    expect(queryByText('Internal explorer')).toBeNull();
    expect(getByRole('button', { name: '恢复' })).toBeTruthy();
    expect(getByRole('button', { name: '永久删除' })).toBeTruthy();

    fireEvent.click(getByRole('button', { name: '恢复' }));
    await waitFor(() =>
      expect(mocks.setArchived).toHaveBeenCalledWith('workspace-1', 'conversation-1', false)
    );
  });

  it('requires confirmation before permanently deleting a conversation', async () => {
    vi.stubGlobal(
      'confirm',
      vi.fn(() => false)
    );
    const { findByText, getByRole } = render(<ArchivedConversationsPanel />);
    await findByText('Archived task');

    fireEvent.click(getByRole('button', { name: '永久删除' }));
    expect(mocks.delete).not.toHaveBeenCalled();
  });

  it('sends the confirmed permanent delete to the active workspace', async () => {
    vi.stubGlobal(
      'confirm',
      vi.fn(() => true)
    );
    const { findByText, getByRole } = render(<ArchivedConversationsPanel />);
    await findByText('Archived task');

    fireEvent.click(getByRole('button', { name: '永久删除' }));
    await waitFor(() => expect(mocks.delete).toHaveBeenCalledWith('workspace-1', 'conversation-1'));
  });

  it('wraps the archived panel in a closable sidebar dialog', async () => {
    const onClose = vi.fn();
    render(<ArchivedConversationsDialog onClose={onClose} />);
    const dialog = screen.getByRole('dialog', { name: '已归档会话' });
    expect(await within(dialog).findByText('Archived task')).toBeTruthy();
    expect(within(dialog).getByRole('button', { name: '恢复' })).toBeTruthy();
    expect(within(dialog).getByRole('button', { name: '永久删除' })).toBeTruthy();
    fireEvent.click(within(dialog).getByRole('button', { name: '关闭已归档会话' }));
    expect(onClose).toHaveBeenCalledOnce();
  });
});

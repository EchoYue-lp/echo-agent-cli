// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';

const mocks = vi.hoisted(() => {
  Object.defineProperty(window, 'matchMedia', {
    configurable: true,
    value: () => ({ matches: false }),
  });
  return {
    listConfigured: vi.fn(),
    listProviders: vi.fn(),
    setThinking: vi.fn(),
    getMode: vi.fn(),
    getStats: vi.fn(),
    trigger: vi.fn(),
  };
});

vi.mock('../../api/endpoints', async (original) => {
  const actual = await original<typeof import('../../api/endpoints')>();
  return {
    ...actual,
    providerApi: {
      ...actual.providerApi,
      listConfigured: mocks.listConfigured,
      listProviders: mocks.listProviders,
      setThinking: mocks.setThinking,
    },
    permissionsApi: { ...actual.permissionsApi, getMode: mocks.getMode },
    compressApi: { getStats: mocks.getStats, trigger: mocks.trigger },
  };
});
vi.mock('../../hooks/useConversationUsage', () => ({
  useConversationUsage: () => ({ value: null, error: null }),
}));

import { ChatInput } from './ChatInput';
import { useWorkspaceStore } from '../../stores/workspaceStore';
import { initialHistoryReadState, useConversationStore } from '../../stores/conversationStore';
import type { Workspace } from '../../api/endpoints';

const workspace: Workspace = {
  id: 'workspace-a',
  name: 'Workspace A',
  root: '/data/a',
  project_root: '/code/a',
  kind: { type: 'code' },
  metadata: { tags: [], project_location: { kind: 'local' as const, path: '/code/a' } },
  product_data_generation: 'a-v1',
  created_at: '',
  last_active: '',
};

beforeEach(() => {
  vi.clearAllMocks();
  localStorage.clear();
  useWorkspaceStore.setState({ current: workspace, workspaces: [workspace], isLoading: false });
  useConversationStore.setState({
    workspaceId: workspace.id,
    activeId: 'conversation-a',
    newConversationEpoch: 0,
    isLoading: false,
    history: initialHistoryReadState,
  });
  mocks.getMode.mockResolvedValue({ mode: 'default' });
  mocks.listProviders.mockResolvedValue({ providers: [] });
  mocks.listConfigured.mockResolvedValue({
    default_model_id: 'provider:model',
    models: [
      {
        id: 'provider:model',
        display_name: 'Model',
        provider: 'provider',
        model: 'model',
        api_protocol: 'responses',
        input_modalities: ['text'],
        enabled: true,
        is_default: true,
        has_auth_token: true,
        auth_source: 'config',
        base_url: 'https://example.test/v1',
        max_tokens: null,
        context_window: 32_000,
        thinking_levels: [],
      },
    ],
  });
  mocks.setThinking.mockResolvedValue({ success: true, applied: true, spec: 'auto' });
  mocks.getStats.mockResolvedValue({
    current_tokens: 1200,
    token_limit: 4000,
    message_count: 3,
    compression_ratio: 0.3,
    protected_message_count: 1,
    runtime_recovery_active: false,
    needs_compression: false,
  });
  mocks.trigger.mockResolvedValue({
    success: true,
    messages_before: 3,
    messages_after: 1,
    tokens_saved: 50,
    message: 'ok',
  });
});
afterEach(cleanup);

it('opens the existing compression panel from the input context usage area', async () => {
  render(<ChatInput onSend={vi.fn()} />);
  await waitFor(() =>
    expect(screen.getByRole('button', { name: '选择模型' }).textContent).toContain('Model')
  );
  const usageArea = screen.getByLabelText('运行统计');
  const trigger = within(usageArea).getByRole('button', { name: '上下文压缩' });
  expect(trigger.getAttribute('aria-expanded')).toBe('false');
  expect(mocks.getStats).not.toHaveBeenCalled();

  trigger.focus();
  fireEvent.click(trigger);
  const dialog = await screen.findByRole('dialog', { name: '上下文压缩' });
  expect(trigger.getAttribute('aria-expanded')).toBe('true');
  expect(await within(dialog).findByText('上下文运行态')).toBeTruthy();
  await waitFor(() =>
    expect(mocks.getStats).toHaveBeenCalledExactlyOnceWith('workspace-a', 'conversation-a')
  );

  fireEvent.click(within(dialog).getByRole('button', { name: '压缩上下文' }));
  await waitFor(() =>
    expect(mocks.trigger).toHaveBeenCalledExactlyOnceWith('workspace-a', {
      conversation_id: 'conversation-a',
      focus: undefined,
    })
  );
  expect(await within(dialog).findByText('已压缩：3 → 1 条消息，节省 50 个令牌')).toBeTruthy();
  await waitFor(() => expect(mocks.getStats).toHaveBeenCalledTimes(2));

  fireEvent.click(within(dialog).getByRole('button', { name: '关闭上下文压缩' }));
  await waitFor(() => expect(screen.queryByRole('dialog', { name: '上下文压缩' })).toBeNull());
  expect(trigger.getAttribute('aria-expanded')).toBe('false');
  expect(document.activeElement).toBe(trigger);

  fireEvent.click(trigger);
  await waitFor(() => expect(mocks.getStats).toHaveBeenCalledTimes(3));
});

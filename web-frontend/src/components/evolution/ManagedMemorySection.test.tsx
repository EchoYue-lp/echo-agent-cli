// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { ManagedMemoryEntry, ManagedMemoryPage, Workspace } from '../../api/endpoints';
import { useWorkspaceStore } from '../../stores/workspaceStore';
import { ManagedMemorySection } from './ManagedMemorySection';

const { invoke } = vi.hoisted(() => ({ invoke: vi.fn() }));

vi.mock('../../lib/tauri-bridge', async (importOriginal) => {
  const original = await importOriginal<typeof import('../../lib/tauri-bridge')>();
  return { ...original, apiInvoke: invoke };
});

function workspace(id: string): Workspace {
  return {
    id,
    name: id,
    root: `/${id}`,
    kind: { type: 'general' },
    metadata: { tags: [], project_location: { kind: 'local', path: `/${id}` } },
    product_data_generation: `${id}-generation`,
    created_at: '2026-12-03T00:00:00Z',
    last_active: '2026-12-03T00:00:00Z',
  };
}

function page(entry: Partial<ManagedMemoryEntry> = {}, nextCursor: string | null = null) {
  return {
    entries: [
      {
        memoryId: 'memory-1',
        version: '18446744073709551614',
        status: 'draft',
        content: '线上发布需要人工确认。',
        linkedRule: false,
        ...entry,
      },
    ],
    nextCursor,
  } satisfies ManagedMemoryPage;
}

function deferred<T>() {
  let resolve: (value: T) => void = () => {};
  const promise = new Promise<T>((resolvePromise) => {
    resolve = resolvePromise;
  });
  return { promise, resolve };
}

describe('ManagedMemorySection', () => {
  beforeEach(() => {
    invoke.mockReset();
    useWorkspaceStore.setState({ current: workspace('workspace-a'), isLoading: false });
  });

  afterEach(cleanup);

  it('requests a bounded page and confirms the exact draft version with desktop IPC', async () => {
    const active = page({ status: 'active', version: '18446744073709551615' });
    invoke
      .mockResolvedValueOnce(page())
      .mockResolvedValueOnce({ status: 'applied', entry: active.entries[0] })
      .mockResolvedValueOnce(active);
    render(<ManagedMemorySection />);

    fireEvent.click(await screen.findByRole('button', { name: '确认草稿' }));

    expect(invoke).toHaveBeenNthCalledWith(1, 'list_managed_memories', {
      workspaceId: 'workspace-a',
      workspaceGeneration: 'workspace-a-generation',
      after: undefined,
      limit: 20,
    });
    expect(invoke).toHaveBeenNthCalledWith(2, 'mutate_managed_memory', {
      workspaceId: 'workspace-a',
      workspaceGeneration: 'workspace-a-generation',
      memoryId: 'memory-1',
      expectedVersion: '18446744073709551614',
      action: 'confirm',
      requestId: expect.any(String),
      content: undefined,
    });
    expect(await screen.findByText('已确认')).toBeTruthy();
    expect(screen.getByRole('status').textContent).toBe('记忆已确认。');
  });

  it('uses the server cursor for the next page and can return to the first page', async () => {
    const first = page({ content: '第一页的记忆' }, 'server-cursor');
    invoke
      .mockResolvedValueOnce(first)
      .mockResolvedValueOnce(page({ content: '第二页的记忆' }))
      .mockResolvedValueOnce(first);
    render(<ManagedMemorySection />);

    fireEvent.click(await screen.findByRole('button', { name: '下一页' }));
    expect(await screen.findByText('第二页的记忆')).toBeTruthy();
    expect(invoke.mock.calls[1]?.[1]).toMatchObject({ after: 'server-cursor' });
    expect(screen.queryByText('第一页的记忆')).toBeNull();

    fireEvent.click(screen.getByRole('button', { name: '上一页' }));
    expect(await screen.findByText('第一页的记忆')).toBeTruthy();
    expect(invoke.mock.calls[2]?.[1]).toMatchObject({ after: undefined });
  });

  it('retains a conflicting edit and only retries after the user sees the latest version', async () => {
    const original = page({ status: 'active', version: '4', linkedRule: true });
    const latest = page({
      status: 'active',
      version: '5',
      content: '另一次会话已经修订。',
      linkedRule: true,
    });
    const revision = '只在生产发布时人工确认。';
    invoke
      .mockResolvedValueOnce(original)
      .mockResolvedValueOnce({ status: 'conflict' })
      .mockResolvedValueOnce(latest)
      .mockResolvedValueOnce({ status: 'applied' })
      .mockResolvedValueOnce(
        page({ status: 'active', version: '6', content: revision, linkedRule: true })
      );
    render(<ManagedMemorySection />);

    fireEvent.click(await screen.findByRole('button', { name: '修订' }));
    expect(screen.getByText('保存修订也会更新关联的协作规则。')).toBeTruthy();
    fireEvent.change(screen.getByRole('textbox', { name: '修订后的记忆' }), {
      target: { value: revision },
    });
    fireEvent.click(screen.getByRole('button', { name: '保存修订' }));

    expect(await screen.findByText('当前记忆：另一次会话已经修订。')).toBeTruthy();
    expect(screen.getByRole('alert').textContent).toMatch(/请核对当前内容/);
    expect(
      (screen.getByRole('textbox', { name: '修订后的记忆' }) as HTMLTextAreaElement).value
    ).toBe(revision);
    expect(
      invoke.mock.calls.filter(([command]) => command === 'mutate_managed_memory')
    ).toHaveLength(1);

    fireEvent.click(screen.getByRole('button', { name: '保存修订' }));
    expect(await screen.findByText(revision)).toBeTruthy();
    expect(invoke.mock.calls[3]?.[1].requestId).not.toBe(invoke.mock.calls[1]?.[1].requestId);
    expect(invoke.mock.calls[3]?.[1]).toMatchObject({
      action: 'revise',
      expectedVersion: '5',
      content: revision,
    });
  });

  it('shows the linked rule effect before allowing the user to forget', async () => {
    invoke
      .mockResolvedValueOnce(page({ status: 'active', linkedRule: true }))
      .mockResolvedValueOnce({ status: 'deleted' })
      .mockResolvedValueOnce({ entries: [], nextCursor: null });
    render(<ManagedMemorySection />);

    fireEvent.click(await screen.findByRole('button', { name: '忘记' }));
    expect(screen.getByText('忘记这条记忆也会撤下关联的协作规则。')).toBeTruthy();
    expect(invoke).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByRole('button', { name: '确认忘记' }));

    expect(await screen.findByText('当前工作区还没有长期记忆。')).toBeTruthy();
    expect(invoke.mock.calls[1]?.[1]).toMatchObject({ action: 'forget', memoryId: 'memory-1' });
  });

  it('reports the remaining rule after a partially applied forget', async () => {
    const message = '记忆已忘记。关联规则保留在 /workspace-a/.echo/learned-rules.md。';
    invoke
      .mockResolvedValueOnce(page({ status: 'active', linkedRule: true }))
      .mockResolvedValueOnce({ status: 'partial_rule_conflict', message })
      .mockResolvedValueOnce({ entries: [], nextCursor: null });
    render(<ManagedMemorySection />);

    fireEvent.click(await screen.findByRole('button', { name: '忘记' }));
    fireEvent.click(screen.getByRole('button', { name: '确认忘记' }));

    expect(await screen.findByText('当前工作区还没有长期记忆。')).toBeTruthy();
    expect(screen.getByRole('alert').textContent).toBe(message);
    expect(screen.queryByRole('button', { name: '确认忘记' })).toBeNull();
  });

  it('retries the exact request after losing the response and reloads a durable rule conflict', async () => {
    const conflict = {
      ruleId: 'rp_fixture',
      path: '/workspace-a/.echo/learned-rules.md',
      message: '记忆已忘记，协作规则仍有外部修改待处理。',
    };
    const refreshed = { entries: [], nextCursor: null, ruleConflicts: [conflict] };
    invoke
      .mockResolvedValueOnce(page({ status: 'active', linkedRule: true }))
      .mockRejectedValueOnce(new Error('IPC response lost'))
      .mockResolvedValueOnce({ status: 'partial_rule_conflict' })
      .mockResolvedValueOnce(refreshed)
      .mockResolvedValueOnce(refreshed);
    const first = render(<ManagedMemorySection />);
    fireEvent.click(await screen.findByRole('button', { name: '忘记' }));
    fireEvent.click(screen.getByRole('button', { name: '确认忘记' }));
    fireEvent.click(await screen.findByRole('button', { name: '重试同一请求' }));
    expect(await screen.findByText(conflict.message)).toBeTruthy();
    expect(invoke.mock.calls[2]?.[1]).toEqual(invoke.mock.calls[1]?.[1]);
    first.unmount();
    render(<ManagedMemorySection />);
    expect(await screen.findByText(conflict.message)).toBeTruthy();
    expect(screen.getByRole('button', { name: '打开规则文件' })).toBeTruthy();
  });

  it('discards a late list even if React batches workspace A to B to A', async () => {
    const old = deferred<ManagedMemoryPage>();
    invoke
      .mockReturnValueOnce(old.promise)
      .mockResolvedValueOnce(page({ content: 'A 最新的记忆' }));
    render(<ManagedMemorySection />);

    act(() => {
      useWorkspaceStore.setState({ current: workspace('workspace-b') });
      useWorkspaceStore.setState({ current: workspace('workspace-a') });
    });
    expect(await screen.findByText('A 最新的记忆')).toBeTruthy();
    await act(async () => old.resolve(page({ content: 'A 迟到的列表' })));
    expect(screen.queryByText('A 迟到的列表')).toBeNull();
  });

  it('discards an earlier mutation receipt and editor after leaving that selection', async () => {
    const oldMutation = deferred<{ status: 'conflict'; message: string }>();
    const original = page({ status: 'active', content: 'A 的记忆' });
    invoke
      .mockResolvedValueOnce(original)
      .mockReturnValueOnce(oldMutation.promise)
      .mockResolvedValueOnce(page({ content: 'B 的记忆' }))
      .mockResolvedValueOnce(original);
    render(<ManagedMemorySection />);

    fireEvent.click(await screen.findByRole('button', { name: '修订' }));
    fireEvent.change(screen.getByRole('textbox', { name: '修订后的记忆' }), {
      target: { value: 'A 的未提交修订' },
    });
    fireEvent.click(screen.getByRole('button', { name: '保存修订' }));
    act(() => useWorkspaceStore.setState({ current: workspace('workspace-b') }));
    expect(await screen.findByText('B 的记忆')).toBeTruthy();
    act(() => useWorkspaceStore.setState({ current: workspace('workspace-a') }));
    expect(await screen.findByText('A 的记忆')).toBeTruthy();

    await act(async () => oldMutation.resolve({ status: 'conflict', message: '迟到的修改结果' }));
    expect(screen.queryByRole('textbox', { name: '修订后的记忆' })).toBeNull();
    expect(screen.queryByText('迟到的修改结果')).toBeNull();
    expect(invoke).toHaveBeenCalledTimes(4);
  });

  it('shows a saved memory whose projection is degraded and retries only the projection', async () => {
    const initial = page();
    const active = page({ status: 'active' });
    const degradedProjection = {
      authority_scope: 'workspace-a',
      workspace_generation: 'workspace-a-generation',
      revision: '7',
      changed: true,
      status: 'degraded',
      primary_bound: true,
      pool_bound: false,
      future_bound: false,
      pending_revision: '8',
      error: '投影暂不可用',
    };
    invoke
      .mockResolvedValueOnce(initial)
      .mockResolvedValueOnce({
        status: 'applied',
        entry: active.entries[0],
        projection: degradedProjection,
      })
      .mockResolvedValueOnce(active)
      .mockResolvedValueOnce({
        ...degradedProjection,
        status: 'settled',
        changed: true,
        error: null,
        pending_revision: null,
      });
    render(<ManagedMemorySection />);

    fireEvent.click(await screen.findByRole('button', { name: '确认草稿' }));
    expect(await screen.findByText(/已保存，但界面显示尚未更新/)).toBeTruthy();
    const retryButton = await screen.findByRole('button', { name: '重试刷新显示' });
    await waitFor(() => expect((retryButton as HTMLButtonElement).disabled).toBe(false));
    fireEvent.click(retryButton);
    expect(await screen.findByText('显示已刷新。', {}, { timeout: 3000 })).toBeTruthy();
    expect(invoke.mock.calls.map(([command]) => command)).toEqual([
      'list_managed_memories',
      'mutate_managed_memory',
      'list_managed_memories',
      'settle_evolution_memory_projection',
    ]);
    expect(invoke.mock.calls[3]?.[1]).toEqual({
      workspaceId: 'workspace-a',
      workspaceGeneration: 'workspace-a-generation',
    });
    expect(
      invoke.mock.calls.filter(([command]) => command === 'mutate_managed_memory')
    ).toHaveLength(1);
  });
});

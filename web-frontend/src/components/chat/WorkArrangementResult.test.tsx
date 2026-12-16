// @vitest-environment jsdom
// 合成consumer夹具；实际Rust wire由统一协调器另行捕获和验收。
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import type { ToolExecution } from '../../types/api';
import { toolDisplayFixture } from '../../testing/toolDisplayFixture';
import { useToolExecutionStore } from '../../stores/toolExecutionStore';
import { useTaskRuntimeStore } from '../../stores/taskRuntimeStore';
import { useChatStore } from '../../stores/chatStore';
import { InlineToolCall } from './InlineToolCall';
import { WorkArrangementResult } from './WorkArrangementResult';

const detailApi = vi.hoisted(() => ({
  detail: vi.fn(),
  readOutput: vi.fn(),
  readMetadata: vi.fn(),
}));
vi.mock('../../api/endpoints', () => ({ toolExecutionApi: detailApi }));

function tool(id = 'todo-detail'): ToolExecution {
  return {
    id,
    database_id: 'original-db',
    workspace_generation: 'original-generation',
    workspace_id: 'workspace-1',
    call_id: 'call-todo',
    owner: { kind: 'chat', message_id: 'message-1' },
    conversation_id: 'conversation-1',
    run_id: 'run-1',
    name: 'todo_update',
    args_preview: '',
    status: 'succeeded',
    started_at: 1000,
    finished_at: 2000,
    detail_ref: id,
  };
}
function item(content = '主 Agent 核对完当前需求') {
  return {
    owner: {
      database_id: 'original-db',
      product_data_generation: 'product-generation',
      scope_id: 'workspace-1',
      scope_generation: 'product-generation',
      owner_run_id: 'run-1',
      owner_conversation_id: 'conversation-1',
    },
    revision: '18446744073709551615',
    todo_id: 'ordinary-todo',
    content,
    status: 'completed',
  };
}
function manifest(id = 'todo-detail', content = '主 Agent 核对完当前需求') {
  return toolDisplayFixture({
    id,
    invocation: {
      requested_name: 'todo_update',
      requested_args: { todo_id: 'ordinary-todo' },
      name: 'todo_update',
      args: { todo_id: 'ordinary-todo' },
    },
    status: 'succeeded',
    result: {
      kind: { kind_type: 'json' },
      success: true,
      output: JSON.stringify(item(content)),
      data: item(content),
      error: null,
      truncated: false,
      metadata: {},
    },
    output_bytes: 1000,
  });
}

afterEach(cleanup);
beforeEach(() => {
  useToolExecutionStore.getState().clear();
  detailApi.detail.mockReset();
  detailApi.readOutput.mockReset().mockResolvedValue({
    chunks: [],
    complete: true,
    next_cursor: null,
  });
  detailApi.readMetadata.mockReset();
});

describe('ordinary work-list results in the existing tool row', () => {
  it('renders completion as model progress while leaving formal-task and chat authority unchanged', async () => {
    const taskState = useTaskRuntimeStore.getState();
    const chatState = useChatStore.getState();
    detailApi.detail.mockResolvedValue(manifest());
    useToolExecutionStore.getState().ingest(tool());
    render(<InlineToolCall toolId="todo-detail" />);
    fireEvent.click(screen.getByRole('button', { name: /更新工作安排.*已完成/ }));
    expect(await screen.findByText('主 Agent 核对完当前需求')).toBeDefined();
    expect(screen.getByText('已勾选完成')).toBeDefined();
    expect(screen.getByText(/Agent 调用和正式任务以各自结果为准/)).toBeDefined();
    expect(screen.queryByRole('checkbox')).toBeNull();
    expect(useTaskRuntimeStore.getState()).toBe(taskState);
    expect(useChatStore.getState()).toBe(chatState);
    expect(useToolExecutionStore.getState().tools['todo-detail']).toEqual(tool());
  });

  it('does not auto-read deferred data or present it as an empty completed list', async () => {
    const value = manifest();
    if (!value.result) throw new Error('fixture result is absent');
    const json = value.result.data_json ?? '';
    value.result.data_json = null;
    value.result.data_deferred = true;
    detailApi.detail.mockResolvedValue(value);
    detailApi.readMetadata.mockResolvedValue({
      chunks: [{ text: json, channel: 'result' }],
      complete: true,
      next_cursor: null,
    });
    useToolExecutionStore.getState().ingest(tool());
    render(<InlineToolCall toolId="todo-detail" />);
    fireEvent.click(screen.getByRole('button', { name: /更新工作安排.*已完成/ }));
    await screen.findByText('工作安排尚未读取。');
    expect(detailApi.readMetadata).not.toHaveBeenCalled();
    expect(screen.queryByText('本页没有工作项。')).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: '读取工作安排' }));
    await screen.findByText('主 Agent 核对完当前需求');
    expect(detailApi.readMetadata).toHaveBeenCalledExactlyOnceWith(
      {
        workspaceId: 'workspace-1',
        workspaceGeneration: 'original-generation',
        databaseId: 'original-db',
        conversationId: 'conversation-1',
      },
      'todo-detail',
      'result_data',
      null
    );
  });

  it('keeps unverified owner data unavailable instead of treating it as progress', async () => {
    const value = manifest();
    const wrong = item('不属于当前调用的工作项');
    wrong.owner.scope_generation = 'stale-generation';
    if (!value.result) throw new Error('fixture result is absent');
    value.result.data_json = JSON.stringify(wrong);
    detailApi.detail.mockResolvedValue(value);
    useToolExecutionStore.getState().ingest(tool());
    render(<InlineToolCall toolId="todo-detail" />);
    fireEvent.click(screen.getByRole('button', { name: /更新工作安排.*已完成/ }));
    await screen.findByText('工作安排结果尚未核对；保留原始工具记录。');
    expect(screen.queryByText('不属于当前调用的工作项')).toBeNull();
    expect(screen.queryByText('已勾选完成')).toBeNull();
  });

  it('rejects a late result-data read after the original detail binding changes', async () => {
    const valueA = manifest('detail-A', '旧调用清单不得复活');
    if (!valueA.result) throw new Error('fixture result is absent');
    const jsonA = valueA.result.data_json ?? '';
    valueA.result.data_json = null;
    valueA.result.data_deferred = true;
    detailApi.detail.mockImplementation((_scope, ref) =>
      Promise.resolve(ref === 'detail-A' ? valueA : manifest('detail-B', '当前调用工作安排'))
    );
    let resolveOld: (value: unknown) => void = () => undefined;
    detailApi.readMetadata.mockReturnValue(
      new Promise((resolve) => {
        resolveOld = resolve;
      })
    );
    useToolExecutionStore.getState().replaceAll([tool('detail-A')]);
    const { rerender } = render(<InlineToolCall toolId="detail-A" />);
    fireEvent.click(screen.getByRole('button', { name: /更新工作安排.*已完成/ }));
    await screen.findByText('工作安排尚未读取。');
    fireEvent.click(screen.getByRole('button', { name: '读取工作安排' }));
    await waitFor(() => expect(detailApi.readMetadata).toHaveBeenCalledTimes(1));
    act(() => useToolExecutionStore.getState().replaceAll([tool('detail-B')]));
    rerender(<InlineToolCall toolId="detail-B" />);
    await screen.findByText('当前调用工作安排');
    await act(async () =>
      resolveOld({ chunks: [{ text: jsonA }], complete: true, next_cursor: null })
    );
    expect(screen.queryByText('旧调用清单不得复活')).toBeNull();
    expect(screen.getByText('当前调用工作安排')).toBeDefined();
  });

  it('labels a partial list and keeps deferred reads explicit', () => {
    const read = vi.fn();
    render(
      <WorkArrangementResult
        tool={{ ...tool(), name: 'todo_list' }}
        json={JSON.stringify({ items: [item()], next_after_id: 'ordinary-todo' })}
        deferred={false}
        loading={false}
        error={null}
        onRead={read}
      />
    );
    expect(screen.getByText(/本次仅显示已读取的一页/)).toBeDefined();
    expect(read).not.toHaveBeenCalled();
  });
});

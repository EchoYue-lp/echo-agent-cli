// @vitest-environment jsdom
import { beforeEach, afterEach, describe, expect, it, vi } from 'vitest';
import { cleanup, render, screen, fireEvent, act, waitFor } from '@testing-library/react';
import { toolExecutionIdsForOwner, useToolExecutionStore } from '../../stores/toolExecutionStore';
import {
  transcriptToolExecution,
  type ToolExecution,
  type TranscriptToolRecord,
} from '../../types/api';
import { InlineToolCall } from './InlineToolCall';
import { formatToolSummary } from '../../lib/activityPresentation';

const detailApi = vi.hoisted(() => ({
  detail: vi.fn(),
  readOutput: vi.fn(),
  readMetadata: vi.fn(),
}));
vi.mock('../../api/endpoints', () => ({ toolExecutionApi: detailApi }));

function summary(overrides: Partial<ToolExecution> = {}): ToolExecution {
  return {
    id: 'detail-1',
    database_id: 'original-tool-db',
    workspace_generation: 'original-generation',
    workspace_id: 'workspace-1',
    call_id: 'call-1',
    owner: { kind: 'chat', message_id: 'message-1' },
    conversation_id: 'conversation-1',
    run_id: 'run-1',
    name: 'shell',
    args_preview: '{"command":"printf hello"}',
    display_detail: 'printf hello',
    status: 'succeeded',
    started_at: 1_000,
    finished_at: 2_000,
    duration_ms: 1_000,
    detail_ref: 'detail-1',
    ...overrides,
  };
}

describe('InlineToolCall', () => {
  beforeEach(() => {
    useToolExecutionStore.getState().clear();
  });

  it('keeps only summaries in the normalized store', () => {
    useToolExecutionStore.getState().ingest(summary());
    const tool = useToolExecutionStore.getState().tools['detail-1'];

    expect(tool).toEqual(summary());
    expect(formatToolSummary(tool?.name ?? '', tool?.display_detail, tool?.args_preview)).toBe(
      '运行命令 · printf hello'
    );
  });

  it('uses the same row for a running subagent-owned tool', () => {
    useToolExecutionStore.getState().ingest(
      summary({
        id: 'detail-subagent',
        detail_ref: 'detail-subagent',
        owner: { kind: 'subagent', subagent_run_id: 'task-1:1' },
        name: 'read_file',
        args_preview: '{"path":"README.md"}',
        status: 'running',
        finished_at: null,
        duration_ms: null,
      })
    );
    const ownerIds = useToolExecutionStore.getState().idsByOwner['subagent:run-1:task-1:1'];

    expect(ownerIds).toEqual(['detail-subagent']);
    expect(useToolExecutionStore.getState().tools['detail-subagent']?.status).toBe('running');
  });

  it('returns a stable empty snapshot for an owner without tools', () => {
    const selectMissingOwner = () =>
      toolExecutionIdsForOwner(
        useToolExecutionStore.getState().idsByOwner,
        'subagent:without-tools'
      );

    const firstSnapshot = selectMissingOwner();
    const secondSnapshot = selectMissingOwner();

    expect(firstSnapshot).toBe(secondSnapshot);
    expect(firstSnapshot).toEqual([]);
  });
});

afterEach(cleanup);

const transcript: TranscriptToolRecord = {
  id: 'transcript-only',
  workspaceId: 'workspace-1',
  conversationId: 'conversation-1',
  messageId: 'message-1',
  callId: 'call-1',
  name: 'shell',
  callType: 'function',
  requestedArguments: '{"command":"原始参数"}',
  recordedOutput: '[Error] 只是记录，不推断失败',
};

describe('InlineToolCall canonical transcript display', () => {
  beforeEach(() => useToolExecutionStore.getState().clear());

  it('expands original records without inventing an execution status or duration', () => {
    render(<InlineToolCall toolId={transcript.id} transcript={transcript} />);
    fireEvent.click(screen.getByRole('button', { name: /运行命令.*状态未恢复/ }));
    expect(screen.getByText('原始请求参数')).toBeDefined();
    expect(screen.getByText(transcript.requestedArguments ?? '')).toBeDefined();
    expect(screen.getByText(transcript.recordedOutput ?? '')).toBeDefined();
    expect(screen.queryByText('失败', { exact: true })).toBeNull();
    expect(screen.queryByText(/\d+\.\d+s/)).toBeNull();
  });

  it('reads real running and terminal states without replacing them with fallback data', () => {
    const running = summary({
      status: 'running',
      finished_at: null,
      duration_ms: null,
      detail_ref: '',
    });
    useToolExecutionStore.getState().ingest(running);
    render(<InlineToolCall toolId={transcript.id} transcript={transcript} />);
    expect(screen.getByText('执行中', { exact: true })).toBeDefined();
    act(() =>
      useToolExecutionStore
        .getState()
        .ingest({ ...running, status: 'cancelled', finished_at: 3000, duration_ms: 2000 })
    );
    expect(screen.getByText('已取消', { exact: true })).toBeDefined();
    expect(screen.queryByText('状态未恢复', { exact: true })).toBeNull();
    expect(useToolExecutionStore.getState().tools['detail-1']?.status).toBe('cancelled');
  });

  it('ignores an unrelated summary even when its UI key equals the fallback key', () => {
    useToolExecutionStore
      .getState()
      .ingest(summary({ id: transcript.id, owner: { kind: 'chat', message_id: 'wrong-owner' } }));
    render(<InlineToolCall toolId={transcript.id} transcript={transcript} />);
    expect(screen.getByText('状态未恢复', { exact: true })).toBeDefined();
    expect(screen.queryByText('已完成', { exact: true })).toBeNull();
  });

  it('keeps an imported declaration readonly even when a loaded canonical execution matches every coordinate and UI ID', async () => {
    detailApi.detail.mockReset().mockResolvedValue(testManifest('detail-1'));
    detailApi.readOutput
      .mockReset()
      .mockResolvedValue(testPage('must not become imported execution detail'));
    detailApi.readMetadata.mockReset();
    const canonical = summary();
    const declaration: TranscriptToolRecord = {
      ...transcript,
      id: canonical.id,
      sourceKind: 'imported_declaration',
    };
    useToolExecutionStore.getState().ingest(canonical);
    expect(
      transcriptToolExecution(declaration, useToolExecutionStore.getState().tools)
    ).toBeUndefined();
    render(<InlineToolCall toolId={declaration.id} transcript={declaration} />);
    fireEvent.click(screen.getByRole('button', { name: /运行命令.*状态未恢复/ }));
    expect(screen.getByText(declaration.requestedArguments!)).toBeDefined();
    expect(screen.getByText(declaration.recordedOutput!)).toBeDefined();
    expect(screen.getByText(/原会话导入的工具声明/)).toBeDefined();
    await act(async () => Promise.resolve());
    expect(detailApi.detail).not.toHaveBeenCalled();
    expect(detailApi.readOutput).not.toHaveBeenCalled();
    expect(detailApi.readMetadata).not.toHaveBeenCalled();
    expect(screen.queryByText('已完成', { exact: true })).toBeNull();
    expect(useToolExecutionStore.getState().tools[canonical.id]).toEqual(canonical);
  });

  it('denies canonical detail when a real invocation import explicitly lacks original owner proof', async () => {
    detailApi.detail.mockReset().mockResolvedValue(testManifest('detail-1'));
    detailApi.readOutput.mockReset().mockResolvedValue(testPage('must not borrow local detail'));
    const canonical = summary();
    const imported: TranscriptToolRecord = {
      ...transcript,
      id: canonical.id,
      sourceKind: 'invocation',
      canonicalDetailAvailable: false,
    };
    useToolExecutionStore.getState().ingest(canonical);
    expect(
      transcriptToolExecution(imported, useToolExecutionStore.getState().tools)
    ).toBeUndefined();
    render(<InlineToolCall toolId={imported.id} transcript={imported} />);
    fireEvent.click(screen.getByRole('button', { name: /运行命令.*状态未恢复/ }));
    expect(screen.getByText(imported.requestedArguments!)).toBeDefined();
    expect(screen.getByText(imported.recordedOutput!)).toBeDefined();
    await act(async () => Promise.resolve());
    expect(detailApi.detail).not.toHaveBeenCalled();
    expect(detailApi.readOutput).not.toHaveBeenCalled();
  });

  it('keeps real invocation detail readable with its original physical scope', async () => {
    detailApi.detail.mockReset().mockResolvedValue(testManifest('detail-1'));
    detailApi.readOutput
      .mockReset()
      .mockResolvedValue(testPage('verified local invocation detail'));
    const canonical = summary();
    const invocation: TranscriptToolRecord = {
      ...transcript,
      id: canonical.id,
      sourceKind: 'invocation',
      canonicalDetailAvailable: true,
    };
    useToolExecutionStore.getState().ingest(canonical);
    render(<InlineToolCall toolId={invocation.id} transcript={invocation} />);
    fireEvent.click(screen.getByRole('button', { name: /运行命令.*已完成/ }));
    await screen.findByText('verified local invocation detail');
    expect(detailApi.detail).toHaveBeenCalledExactlyOnceWith(
      {
        workspaceId: canonical.workspace_id,
        workspaceGeneration: canonical.workspace_generation,
        databaseId: canonical.database_id,
        conversationId: canonical.conversation_id,
      },
      canonical.detail_ref
    );
  });
});

it('hides an already loaded detail when the original owner/call identity later becomes ambiguous', async () => {
  useToolExecutionStore.getState().clear();
  detailApi.detail.mockResolvedValue({
    id: 'detail-1',
    invocation: { name: 'shell', args: {} },
    canonical_invocation_json: '{"name":"shell","args":{}}',
    invocation_ref: { part: 'invocation', byte_length: 26 },
    status: 'succeeded',
    result: null,
    output_bytes: 10,
  });
  detailApi.readOutput.mockResolvedValue({
    chunks: [{ channel: 'result', text: '精确来源的详情正文' }],
    complete: true,
    next_cursor: null,
  });
  useToolExecutionStore.getState().ingest(summary());
  render(<InlineToolCall toolId={transcript.id} transcript={transcript} />);
  fireEvent.click(screen.getByRole('button', { name: /运行命令.*已完成/ }));
  await screen.findByText('精确来源的详情正文');
  act(() =>
    useToolExecutionStore
      .getState()
      .ingest(summary({ id: 'other-detail', detail_ref: 'other-detail' }))
  );
  expect(screen.getByText('状态未恢复', { exact: true })).toBeDefined();
  expect(screen.queryByText('精确来源的详情正文')).toBeNull();
  expect(screen.queryByText('success', { exact: true })).toBeNull();
});

function testManifest(id: string) {
  return {
    id,
    invocation: { name: 'shell', args: {} },
    canonical_invocation_json: '{"name":"shell","args":{}}',
    invocation_ref: { part: 'invocation', byte_length: 26 },
    status: 'succeeded',
    result: null,
    output_bytes: 4,
  };
}
function testPage(text: string) {
  return { chunks: [{ channel: 'result', text }], complete: true, next_cursor: null };
}
function detailSummary(id: string) {
  return summary({ id, detail_ref: id });
}

describe('InlineToolCall bound detail request isolation', () => {
  beforeEach(() => {
    useToolExecutionStore.getState().clear();
    detailApi.detail.mockReset();
    detailApi.readOutput.mockReset();
  });

  it('loads B after an already completed A when the same call changes detail identity', async () => {
    detailApi.detail.mockImplementation(async (_workspaceId, ref) => testManifest(ref));
    detailApi.readOutput.mockImplementation(async (_workspaceId, ref) =>
      testPage(ref === 'detail-A' ? 'A已加载详情' : 'B新详情')
    );
    useToolExecutionStore.getState().replaceAll([detailSummary('detail-A')]);
    render(<InlineToolCall toolId={transcript.id} transcript={transcript} />);
    fireEvent.click(screen.getByRole('button', { name: /运行命令.*已完成/ }));
    await screen.findByText('A已加载详情');
    act(() => useToolExecutionStore.getState().replaceAll([detailSummary('detail-B')]));
    await screen.findByText('B新详情');
    expect(screen.queryByText('A已加载详情')).toBeNull();
    expect(detailApi.detail).toHaveBeenCalledWith(
      {
        workspaceId: 'workspace-1',
        workspaceGeneration: 'original-generation',
        databaseId: 'original-tool-db',
        conversationId: 'conversation-1',
      },
      'detail-B'
    );
  });

  it.each(['resolve', 'reject'] as const)(
    'ignores a late A %s across A→unknown→B and lets B load normally',
    async (outcome) => {
      let resolveA: (value: ReturnType<typeof testManifest>) => void = () => undefined;
      let rejectA: (reason: Error) => void = () => undefined;
      const manifestA = new Promise<ReturnType<typeof testManifest>>((resolve, reject) => {
        resolveA = resolve;
        rejectA = reject;
      });
      detailApi.detail.mockImplementation((_workspaceId, ref) =>
        ref === 'detail-A' ? manifestA : Promise.resolve(testManifest(ref))
      );
      detailApi.readOutput.mockImplementation(async (_workspaceId, ref) =>
        testPage(ref === 'detail-A' ? 'A迟到详情' : 'B正常详情')
      );
      useToolExecutionStore.getState().replaceAll([detailSummary('detail-A')]);
      render(<InlineToolCall toolId={transcript.id} transcript={transcript} />);
      fireEvent.click(screen.getByRole('button', { name: /运行命令.*已完成/ }));
      await waitFor(() => expect(detailApi.detail).toHaveBeenCalledTimes(1));
      act(() => useToolExecutionStore.getState().replaceAll([]));
      expect(screen.getByText('状态未恢复', { exact: true })).toBeDefined();
      act(() => useToolExecutionStore.getState().replaceAll([detailSummary('detail-B')]));
      try {
        await screen.findByText('B正常详情');
      } finally {
        await act(async () => {
          if (outcome === 'resolve') resolveA(testManifest('detail-A'));
          else rejectA(new Error('A旧请求错误'));
        });
      }
      expect(screen.getByText('B正常详情')).toBeDefined();
      expect(screen.queryByText('A迟到详情')).toBeNull();
      expect(screen.queryByText('A旧请求错误')).toBeNull();
    }
  );

  it('loads the first detail when an unknown row gains an exact summary', async () => {
    detailApi.detail.mockResolvedValue(testManifest('detail-B'));
    detailApi.readOutput.mockResolvedValue(testPage('从未知恢复B'));
    render(<InlineToolCall toolId={transcript.id} transcript={transcript} />);
    fireEvent.click(screen.getByRole('button', { name: /运行命令.*状态未恢复/ }));
    expect(detailApi.detail).not.toHaveBeenCalled();
    act(() => useToolExecutionStore.getState().replaceAll([detailSummary('detail-B')]));
    await screen.findByText('从未知恢复B');
  });

  it('reloads details when the same id and reference bind to another original owner', async () => {
    detailApi.detail.mockResolvedValue(testManifest('same-detail'));
    detailApi.readOutput
      .mockResolvedValueOnce(testPage('owner-A详情'))
      .mockResolvedValueOnce(testPage('owner-B详情'));
    useToolExecutionStore.getState().replaceAll([detailSummary('same-detail')]);
    const { rerender } = render(<InlineToolCall toolId={transcript.id} transcript={transcript} />);
    fireEvent.click(screen.getByRole('button', { name: /运行命令.*已完成/ }));
    await screen.findByText('owner-A详情');
    act(() =>
      useToolExecutionStore.getState().replaceAll([
        summary({
          id: 'same-detail',
          detail_ref: 'same-detail',
          owner: { kind: 'chat', message_id: 'owner-B' },
        }),
      ])
    );
    rerender(
      <InlineToolCall toolId={transcript.id} transcript={{ ...transcript, messageId: 'owner-B' }} />
    );
    await screen.findByText('owner-B详情');
    expect(screen.queryByText('owner-A详情')).toBeNull();
  });
});

it.each(['resolve', 'reject'] as const)(
  'does not let an old A %s finish or fail the in-flight B request',
  async (outcome) => {
    useToolExecutionStore.getState().clear();
    detailApi.detail.mockReset();
    detailApi.readOutput.mockReset();
    let resolveA: (value: ReturnType<typeof testManifest>) => void = () => undefined;
    let rejectA: (reason: Error) => void = () => undefined;
    let resolveB: (value: ReturnType<typeof testManifest>) => void = () => undefined;
    const a = new Promise<ReturnType<typeof testManifest>>((resolve, reject) => {
      resolveA = resolve;
      rejectA = reject;
    });
    const b = new Promise<ReturnType<typeof testManifest>>((resolve) => {
      resolveB = resolve;
    });
    detailApi.detail.mockImplementation((_workspaceId, ref) => (ref === 'detail-A' ? a : b));
    detailApi.readOutput.mockImplementation(async (_workspaceId, ref) =>
      testPage(ref === 'detail-A' ? 'A旧详情' : 'B后到详情')
    );
    useToolExecutionStore.getState().replaceAll([detailSummary('detail-A')]);
    render(<InlineToolCall toolId={transcript.id} transcript={transcript} />);
    fireEvent.click(screen.getByRole('button', { name: /运行命令.*已完成/ }));
    await waitFor(() => expect(detailApi.detail).toHaveBeenCalledTimes(1));
    act(() => useToolExecutionStore.getState().replaceAll([detailSummary('detail-B')]));
    await waitFor(() => expect(detailApi.detail).toHaveBeenCalledTimes(2));
    await act(async () => {
      if (outcome === 'resolve') resolveA(testManifest('detail-A'));
      else rejectA(new Error('A旧错误不属于B'));
    });
    expect(screen.getByText('正在加载完整信息...')).toBeDefined();
    expect(screen.queryByText('A旧错误不属于B')).toBeNull();
    expect(screen.queryByText('A旧详情')).toBeNull();
    await act(async () => resolveB(testManifest('detail-B')));
    expect(await screen.findByText('B后到详情')).toBeDefined();
  }
);

it('retries only the current bound detail after a real current request failure', async () => {
  useToolExecutionStore.getState().clear();
  detailApi.detail.mockReset();
  detailApi.readOutput.mockReset();
  detailApi.detail
    .mockRejectedValueOnce(new Error('当前详情读取失败'))
    .mockResolvedValueOnce(testManifest('detail-B'));
  detailApi.readOutput.mockResolvedValue(testPage('B重试成功详情'));
  useToolExecutionStore.getState().replaceAll([detailSummary('detail-B')]);
  render(<InlineToolCall toolId={transcript.id} transcript={transcript} />);
  fireEvent.click(screen.getByRole('button', { name: /运行命令.*已完成/ }));
  await screen.findByText('当前详情读取失败');
  expect(detailApi.detail).toHaveBeenCalledTimes(1);
  fireEvent.click(screen.getByRole('button', { name: '重试加载' }));
  await screen.findByText('B重试成功详情');
  expect(screen.queryByText('当前详情读取失败')).toBeNull();
  expect(detailApi.detail).toHaveBeenCalledTimes(2);
  expect(detailApi.detail).toHaveBeenLastCalledWith(
    {
      workspaceId: 'workspace-1',
      workspaceGeneration: 'original-generation',
      databaseId: 'original-tool-db',
      conversationId: 'conversation-1',
    },
    'detail-B'
  );
});

it('does not invent elapsed time for a terminal history lacking both duration and finish time', () => {
  useToolExecutionStore.getState().ingest(summary({ duration_ms: null, finished_at: null }));
  render(<InlineToolCall toolId="detail-1" />);
  expect(screen.getByText('已完成', { exact: true })).toBeTruthy();
  expect(screen.queryByText(/^\d+\.\d+s$/)).toBeNull();
  cleanup();
});

it('refreshes only a running observation and then uses the stored terminal duration', () => {
  vi.useFakeTimers();
  vi.setSystemTime(2000);
  try {
    const tool = summary({ status: 'running', duration_ms: null, finished_at: null });
    useToolExecutionStore.getState().replaceAll([tool]);
    render(<InlineToolCall toolId="detail-1" />);
    expect(screen.getByText('1.0s')).toBeTruthy();
    act(() => vi.advanceTimersByTime(500));
    expect(screen.getByText('1.5s')).toBeTruthy();
    act(() =>
      useToolExecutionStore
        .getState()
        .ingest({ ...tool, status: 'succeeded', finished_at: 3000, duration_ms: 2000 })
    );
    expect(screen.getByText('2.0s')).toBeTruthy();
    act(() => vi.advanceTimersByTime(1000));
    expect(screen.getByText('2.0s')).toBeTruthy();
  } finally {
    cleanup();
    vi.useRealTimers();
  }
});

describe('bounded display manifest and canonical JSON metadata', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    useToolExecutionStore.getState().replaceAll([summary()]);
    detailApi.readOutput.mockResolvedValue(testPage('独立分页输出'));
  });

  it.each(['succeeded', 'failed'] as const)(
    'shows incomplete stream capture independently of the real %s tool result',
    async (status) => {
      useToolExecutionStore.getState().replaceAll([summary({ status })]);
      detailApi.detail.mockResolvedValue({
        ...testManifest('detail-1'),
        status,
        result: {
          success: status === 'succeeded',
          metadata: { stream_capture_complete: 'false' },
          metadata_deferred: false,
        },
      });
      render(<InlineToolCall toolId="detail-1" />);
      fireEvent.click(screen.getByRole('button', { name: /运行命令/ }));
      expect(
        await screen.findByText('流式日志未完整保存；工具结果和状态按原始记录显示。')
      ).toBeTruthy();
      expect(useToolExecutionStore.getState().tools['detail-1']?.status).toBe(status);
      expect(screen.getByText('独立分页输出')).toBeTruthy();
    }
  );

  it('reads a deferred stream-capture marker only from the original diagnostic envelope', async () => {
    const envelope = JSON.stringify({
      success: true,
      metadata: { stream_capture_complete: 'false' },
    });
    detailApi.detail.mockResolvedValue({
      ...testManifest('detail-1'),
      result: {
        success: true,
        metadata: null,
        metadata_deferred: true,
        envelope_ref: {
          part: 'result_envelope',
          byte_length: new TextEncoder().encode(envelope).length,
        },
      },
    });
    detailApi.readMetadata.mockResolvedValue(testPage(envelope));
    render(<InlineToolCall toolId="detail-1" />);
    fireEvent.click(screen.getByRole('button', { name: /运行命令/ }));
    await screen.findByText('诊断信息未完整读取；输出仍沿独立分页。');
    expect(screen.queryByText('流式日志未完整保存；工具结果和状态按原始记录显示。')).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: '读取完整诊断 JSON' }));
    expect(
      await screen.findByText('流式日志未完整保存；工具结果和状态按原始记录显示。')
    ).toBeTruthy();
    expect(useToolExecutionStore.getState().tools['detail-1']?.status).toBe('succeeded');
  });

  it('copies the original small JSON without rounding large integer arguments', async () => {
    const json = '{"name":"shell","args":{"coordinate":9007199254740993}}';
    detailApi.detail.mockResolvedValue({
      ...testManifest('detail-1'),
      canonical_invocation_json: json,
    });
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText } });
    render(<InlineToolCall toolId="detail-1" />);
    fireEvent.click(screen.getByRole('button', { name: /运行命令.*已完成/ }));
    await screen.findByText(json);
    fireEvent.click(screen.getByRole('button', { name: '复制' }));
    expect(writeText).toHaveBeenCalledWith(json);
    expect(detailApi.readMetadata).not.toHaveBeenCalled();
  });

  it('does not fake absent arguments, and reads the original referenced JSON only on request', async () => {
    const json = '{"name":"shell","args":{"coordinate":9007199254740993,"text":"中文"}}';
    detailApi.detail.mockResolvedValue({
      ...testManifest('detail-1'),
      invocation: null,
      canonical_invocation_json: null,
      invocation_ref: {
        part: 'invocation',
        byte_length: new TextEncoder().encode(json).byteLength,
      },
    });
    detailApi.readMetadata
      .mockResolvedValueOnce({
        chunks: [{ channel: 'result', text: json.slice(0, 25) }],
        complete: false,
        next_cursor: 'original-json-2',
      })
      .mockResolvedValueOnce({
        chunks: [{ channel: 'result', text: json.slice(25) }],
        complete: true,
        next_cursor: null,
      });
    render(<InlineToolCall toolId="detail-1" />);
    fireEvent.click(screen.getByRole('button', { name: /运行命令.*已完成/ }));
    await screen.findByText('完整参数尚未读取');
    expect(detailApi.readMetadata).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole('button', { name: '读取完整原参数 JSON' }));
    await screen.findByText(json);
    expect(detailApi.readMetadata).toHaveBeenLastCalledWith(
      {
        workspaceId: 'workspace-1',
        workspaceGeneration: 'original-generation',
        databaseId: 'original-tool-db',
        conversationId: 'conversation-1',
      },
      'detail-1',
      'invocation',
      'original-json-2'
    );
    expect(detailApi.detail).toHaveBeenCalledTimes(1);
  });

  it('rejects an early complete metadata page whose byte count does not close the original reference', async () => {
    detailApi.detail.mockResolvedValue({
      ...testManifest('detail-1'),
      invocation: null,
      canonical_invocation_json: null,
      invocation_ref: { part: 'invocation', byte_length: 9000000 },
    });
    detailApi.readMetadata.mockResolvedValue({
      chunks: [{ channel: 'result', text: '{"name":"shell"}' }],
      complete: true,
      next_cursor: null,
    });
    render(<InlineToolCall toolId="detail-1" />);
    fireEvent.click(screen.getByRole('button', { name: /运行命令.*已完成/ }));
    await screen.findByText('完整参数尚未读取');
    fireEvent.click(screen.getByRole('button', { name: '读取完整原参数 JSON' }));
    await screen.findByText('元信息未闭合原字节长度');
    expect(screen.queryByText('{"name":"shell"}')).toBeNull();
  });
});

it.each(['generation', 'database'] as const)(
  'invalidates a pending detail when the same tool ID belongs to a replacement %s',
  async (change) => {
    detailApi.detail.mockReset();
    detailApi.readOutput.mockReset();
    let finishOld: (value: ReturnType<typeof testManifest>) => void = () => undefined;
    const pending = new Promise<ReturnType<typeof testManifest>>((resolve) => {
      finishOld = resolve;
    });
    const replacement =
      change === 'database'
        ? { database_id: 'replacement-db', workspace_generation: 'original-generation' }
        : { database_id: 'original-tool-db', workspace_generation: 'replacement-generation' };
    const fresh = (scope: { databaseId: string; workspaceGeneration: string }) =>
      scope.databaseId === 'replacement-db' ||
      scope.workspaceGeneration === 'replacement-generation';
    detailApi.detail.mockImplementation((scope) =>
      fresh(scope) ? Promise.resolve(testManifest('detail-1')) : pending
    );
    detailApi.readOutput.mockImplementation(async (scope) =>
      testPage(fresh(scope) ? '新原库详情' : '旧原库详情')
    );
    useToolExecutionStore.getState().replaceAll([summary()]);
    render(<InlineToolCall toolId="detail-1" />);
    fireEvent.click(screen.getByRole('button', { name: /运行命令.*已完成/ }));
    await waitFor(() => expect(detailApi.detail).toHaveBeenCalledTimes(1));
    act(() => useToolExecutionStore.getState().replaceAll([summary(replacement)]));
    await screen.findByText('新原库详情');
    await act(async () => finishOld(testManifest('detail-1')));
    expect(screen.queryByText('旧原库详情')).toBeNull();
    expect(detailApi.detail).toHaveBeenLastCalledWith(
      {
        workspaceId: 'workspace-1',
        workspaceGeneration: replacement.workspace_generation,
        databaseId: replacement.database_id,
        conversationId: 'conversation-1',
      },
      'detail-1'
    );
  }
);

import { beforeEach, describe, expect, it, vi } from 'vitest';

const bridge = vi.hoisted(() => ({ apiInvoke: vi.fn(), isTauri: vi.fn(() => true) }));
const http = vi.hoisted(() => ({ get: vi.fn(), post: vi.fn(), del: vi.fn() }));
vi.mock('../lib/tauri-bridge', () => bridge);
vi.mock('./client', () => http);
import { applicationBackupApi, taskRuntimeApi } from './endpoints';

beforeEach(() => {
  vi.resetAllMocks();
  bridge.isTauri.mockReturnValue(true);
});

describe('formal task history IPC contracts', () => {
  it('keeps backup creation scoped and restore targeted at the caller-provided fresh root', async () => {
    const restored = {
      data_root: '/restored/独立数据根',
      external_dependencies: [
        {
          kind: 'user_database',
          location: '/original/user.sqlite',
          reason: 'outside package',
          status: 'missing',
        },
        {
          kind: 'project_environment',
          location: 'ssh project',
          reason: 'reconnect explicitly',
          status: 'reconnect_required',
        },
      ],
    };
    bridge.apiInvoke.mockResolvedValueOnce('/backups/应用包').mockResolvedValueOnce(restored);
    await expect(
      applicationBackupApi.create(
        { workspaceId: 'workspace-a', workspaceGeneration: 'generation-a' },
        '/backups/应用包'
      )
    ).resolves.toBe('/backups/应用包');
    await expect(
      applicationBackupApi.restore('/backups/应用包', '/restored/独立数据根')
    ).resolves.toEqual(restored);
    expect(bridge.apiInvoke).toHaveBeenNthCalledWith(1, 'create_application_backup', {
      workspaceId: 'workspace-a',
      workspaceGeneration: 'generation-a',
      destination: '/backups/应用包',
    });
    expect(bridge.apiInvoke).toHaveBeenNthCalledWith(2, 'restore_application_backup', {
      packageRoot: '/backups/应用包',
      destinationRoot: '/restored/独立数据根',
    });
    expect(http.post).not.toHaveBeenCalled();
  });

  it('preserves backup validation failures and does not fall back to HTTP', async () => {
    const failure = new Error('application backup manifest is absent');
    bridge.apiInvoke.mockRejectedValueOnce(failure);
    await expect(applicationBackupApi.restore('/bad-package', '/fresh-root')).rejects.toBe(failure);
    bridge.isTauri.mockReturnValue(false);
    await expect(applicationBackupApi.restore('/package', '/fresh-root')).rejects.toThrow(
      '应用数据恢复仅支持桌面模式'
    );
    expect(bridge.apiInvoke).toHaveBeenCalledTimes(1);
    expect(http.post).not.toHaveBeenCalled();
  });

  it('keeps the paused-run resume receipt and Interrupted follow-up receipt distinct', async () => {
    const paused = { kind: 'continuation_resumed', run_id: 'paused-run', turn_id: 'turn-1' };
    const interrupted = {
      kind: 'followup_queued',
      previous_run_id: 'interrupted-run',
      delivery: {
        message_id: 'message-1',
        target: { workspace_id: 'workspace-a', conversation_id: 'conversation-a' },
        phase: 'mailbox_accepted',
        outcome: null,
        drained: false,
        reason: null,
        persisted_at: '2026-11-17T10:00:00Z',
        duplicate: false,
        durability: { status: 'confirmed' },
      },
    };
    bridge.apiInvoke.mockResolvedValueOnce(paused).mockResolvedValueOnce(interrupted);
    await expect(
      taskRuntimeApi.resumeRun('workspace-a', 'paused-run', 'generation-a')
    ).resolves.toBe(paused);
    await expect(
      taskRuntimeApi.resumeRun('workspace-a', 'interrupted-run', 'generation-a')
    ).resolves.toBe(interrupted);
    expect(bridge.apiInvoke).toHaveBeenNthCalledWith(1, 'resume_task_run', {
      workspaceGeneration: 'generation-a',
      workspaceId: 'workspace-a',
      runId: 'paused-run',
    });
    expect(bridge.apiInvoke).toHaveBeenNthCalledWith(2, 'resume_task_run', {
      workspaceGeneration: 'generation-a',
      workspaceId: 'workspace-a',
      runId: 'interrupted-run',
    });
  });

  it('does not expose completion-gate read or skip operations in the ordinary TaskRuntime API', () => {
    expect('getCompletionGate' in taskRuntimeApi).toBe(false);
    expect('skipGoalRequirement' in taskRuntimeApi).toBe(false);
  });

  it('preserves the captured workspace generation, status filter and opaque run continuation', async () => {
    const scope = { workspaceId: 'workspace-a', workspaceGeneration: 'generation-a' };
    const page = { items: [], next_continuation: 'next 中文 🧭' };
    bridge.apiInvoke.mockResolvedValueOnce(page);
    await expect(taskRuntimeApi.listRuns(scope, ['paused'], 'previous 中文 🧭')).resolves.toBe(
      page
    );
    expect(bridge.apiInvoke).toHaveBeenCalledExactlyOnceWith('list_task_runs', {
      ...scope,
      statuses: ['paused'],
      continuation: 'previous 中文 🧭',
      limit: 20,
    });
    expect(http.get).not.toHaveBeenCalled();
  });

  it('resolves an execution barrier only with the captured host scope and explicit checked reason', async () => {
    bridge.apiInvoke.mockResolvedValue(undefined);
    await taskRuntimeApi.resolveRecoveryExecution(
      'workspace-a',
      'original-host',
      'original-run',
      'original-execution',
      'original-call',
      '已人工检查'
    );
    expect(bridge.apiInvoke).toHaveBeenCalledExactlyOnceWith('resolve_recovery_execution', {
      workspaceId: 'workspace-a',
      workspaceGeneration: 'original-host',
      runId: 'original-run',
      executionId: 'original-execution',
      callId: 'original-call',
      reason: '已人工检查',
    });
    expect(http.post).not.toHaveBeenCalled();
  });

  it('reads the selected run and lossless event cursor without querying conversation latest', async () => {
    const sequence = '9007199254740993';
    const page = {
      tool_database_id: 'original-physical-database',
      tool_product_data_generation: 'original-database-product-generation',
      events: [],
      next_after_sequence: sequence,
      has_more: false,
    };
    bridge.apiInvoke.mockResolvedValueOnce(null).mockResolvedValueOnce(page);
    await taskRuntimeApi.getRun('workspace-a', 'history-run', 'generation-a');
    await expect(
      taskRuntimeApi.listEvents('workspace-a', 'history-run', sequence, 'generation-a')
    ).resolves.toBe(page);
    expect(bridge.apiInvoke).toHaveBeenNthCalledWith(1, 'get_task_run', {
      workspaceId: 'workspace-a',
      runId: 'history-run',
      workspaceGeneration: 'generation-a',
    });
    expect(bridge.apiInvoke).toHaveBeenNthCalledWith(2, 'list_task_events', {
      workspaceId: 'workspace-a',
      runId: 'history-run',
      workspaceGeneration: 'generation-a',
      sinceSeq: sequence,
      limit: 256,
    });
    expect(bridge.apiInvoke).toHaveBeenCalledTimes(2);
  });

  it('preserves native recovery and generation errors instead of falling back to an empty HTTP list', async () => {
    const failure = new Error('工作空间代际已改变，原journal无法恢复');
    bridge.apiInvoke.mockRejectedValueOnce(failure);
    await expect(
      taskRuntimeApi.listRuns({ workspaceId: 'workspace-a', workspaceGeneration: 'generation-a' })
    ).rejects.toBe(failure);
    expect(http.get).not.toHaveBeenCalled();
  });
});

/// <reference types="node" />
// @vitest-environment jsdom
import { readFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { SchedulerTask, SchedulerTaskVersion } from './endpoints';

const native = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock('@tauri-apps/api/core', () => ({ invoke: native.invoke }));

const rustScheduler = readFileSync(
  resolve(dirname(fileURLToPath(import.meta.url)), '../../../src/tauri/commands/scheduler.rs'),
  'utf8'
);
const commands = new Map(
  [
    ...rustScheduler.matchAll(
      /#\[tauri::command(?:\(([^)]*)\))?\]\s*pub async fn (\w+)\(([\s\S]*?)\)\s*->/g
    ),
  ].map((match) => [match[2], { annotation: match[1] ?? '', signature: match[3] }] as const)
);

// 独立依据：锁定的 tauri-macros 2.7.3 wrapper 默认 ArgumentCase::Camel，
// parse_arg 再用 to_lower_camel_case；Tauri 2.12.4 ipc/command.rs 按该 key 取 JSON。
// 这里只在原生边界模拟取参；endpoints、apiInvoke、bridge 与 HTTP serializer 都走真实实现。
function decodeNativeArguments(command: string, args: Record<string, unknown> = {}) {
  const producer = commands.get(command);
  if (!producer) throw new Error(`Missing actual scheduler command ${command}`);
  expect(producer.annotation).toBe('');
  const parameters = [...producer.signature.matchAll(/^\s*(\w+):\s*(.+),\s*$/gm)]
    .filter((match) => !match[2].includes('tauri::State'))
    .map((match) => ({
      key: match[1].replace(/_([a-z])/g, (_, letter: string) => letter.toUpperCase()),
      type: match[2],
      optional: match[2].startsWith('Option<'),
    }));
  const wire = JSON.parse(JSON.stringify(args)) as Record<string, unknown>;
  for (const parameter of parameters) {
    if (!parameter.optional && !Object.hasOwn(wire, parameter.key)) {
      throw new Error(`command ${command} missing required key ${parameter.key}`);
    }
    const value = wire[parameter.key];
    if (parameter.type.includes('String') && value != null && typeof value !== 'string') {
      throw new Error(`command ${command} expected string for ${parameter.key}`);
    }
  }
  return wire;
}

const task: SchedulerTask = {
  id: 'original-task',
  definition_id: 'original-definition',
  control_revision: 7,
  name: '验证cron历史',
  cron_expr: '0 0 1 1 *',
  prompt: 'NATIVE_HELLO',
  status: 'disabled',
  last_run_at: null,
  last_result: null,
  created_at: '2026-11-01T00:00:00Z',
  timezone: 'local',
  next_run: null,
  next_run_local: null,
  timezone_label: '本机时区（UTC+08:00）',
  workspace_id: 'global',
};
const edit = { name: task.name, cron_expr: task.cron_expr, prompt: task.prompt };
// 精确版本：字符串控制修订高于 2^53，绝不能变成 JS number。
const version: SchedulerTaskVersion = {
  task_id: task.id,
  definition_id: task.definition_id,
  control_revision: '9007199254740993',
};
const cursor =
  '{"after_sequence":18446744073709551614,"snapshot_end_sequence":18446744073709551615}';

beforeEach(() => {
  vi.resetModules();
  native.invoke.mockReset();
  sessionStorage.clear();
  window.__TAURI_INTERNALS__ = {};
  native.invoke.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
    decodeNativeArguments(command, args);
    return { original_native_receipt: command };
  });
});
afterEach(() => {
  delete window.__TAURI_INTERNALS__;
  vi.unstubAllGlobals();
});

describe('scheduler endpoints at the actual bridge boundary', () => {
  it('tracks the eight current Rust commands using default Tauri argument naming', () => {
    expect(commands.size).toBe(8);
    for (const producer of commands.values()) expect(producer.annotation).toBe('');
  });

  it('creates the reported task with the top-level cronExpr required by the Rust command', async () => {
    const { schedulerApi } = await import('./endpoints');
    await expect(schedulerApi.create(edit)).resolves.toEqual({
      original_native_receipt: 'add_scheduler_task',
    });
    expect(native.invoke).toHaveBeenCalledExactlyOnceWith('add_scheduler_task', {
      name: task.name,
      cronExpr: task.cron_expr,
      prompt: task.prompt,
    });
  });

  it('keeps the captured choice and paused creation receipt without a second enable', async () => {
    const { schedulerApi } = await import('./endpoints');
    const choice = { channel: 'wecom', revision: 'c7', peer: 'group-a', group: true } as const;
    const saved = { success: true, task, notification_error: 'configuration_conflict' };
    native.invoke.mockResolvedValueOnce(saved);
    await expect(
      schedulerApi.create({ ...edit, workspace_id: 'global', notification_choice: choice })
    ).resolves.toEqual(saved);
    expect(native.invoke).toHaveBeenCalledExactlyOnceWith('add_scheduler_task', {
      name: task.name,
      cronExpr: task.cron_expr,
      prompt: task.prompt,
      workspaceId: 'global',
      notificationChoice: choice,
    });
  });

  it('keeps the enabled revision returned by creation without another status write', async () => {
    const { schedulerApi } = await import('./endpoints');
    const choice = { channel: 'weixin', revision: 'c7' } as const;
    const saved = {
      success: true,
      task: { ...task, status: 'enabled', control_revision: 2 },
      notification: { enabled: true, channel: 'weixin', configuration_revision: 'c8' },
      notification_error: null,
    };
    native.invoke.mockResolvedValueOnce(saved);
    await expect(schedulerApi.create({ ...edit, notification_choice: choice })).resolves.toEqual(
      saved
    );
    expect(native.invoke).toHaveBeenCalledExactlyOnceWith('add_scheduler_task', {
      name: task.name,
      cronExpr: task.cron_expr,
      prompt: task.prompt,
      notificationChoice: choice,
    });
  });

  it('preserves the task and warning when the notification commit is uncertain', async () => {
    const { schedulerApi } = await import('./endpoints');
    const saved = {
      success: true,
      task: { ...task, control_revision: 1 },
      notification: null,
      notification_error: 'commit_outcome_unknown: 写入结果未确认，请读取原任务，勿重复操作',
    };
    native.invoke.mockResolvedValueOnce(saved);
    await expect(
      schedulerApi.create({ ...edit, notification_choice: { channel: 'weixin', revision: 'c7' } })
    ).resolves.toEqual(saved);
    expect(native.invoke.mock.calls.map(([command]) => command)).toEqual(['add_scheduler_task']);
  });

  it('rejects a call that omits a required top-level key before the native handler body', () => {
    expect(() => decodeNativeArguments('add_scheduler_task', { prompt: 'x' })).toThrow(
      'missing required key name'
    );
    expect(() => decodeNativeArguments('set_scheduler_task_status', { id: 't' })).toThrow(
      'missing required key status'
    );
  });

  it('previews cron, at and every_minutes through the actual native command', async () => {
    const { schedulerApi } = await import('./endpoints');
    await expect(
      schedulerApi.preview({ cron_expr: '0 9 * * 1', timezone: 'local' })
    ).resolves.toEqual({ original_native_receipt: 'preview_scheduler_task' });
    expect(native.invoke).toHaveBeenCalledExactlyOnceWith('preview_scheduler_task', {
      cronExpr: '0 9 * * 1',
      timezone: 'local',
    });
    await schedulerApi.preview({ at: '2099-01-12T15:30', timezone: '+08:00' });
    await schedulerApi.preview({ every_minutes: 30 });
    expect(native.invoke.mock.calls.slice(1)).toEqual([
      ['preview_scheduler_task', { at: '2099-01-12T15:30', timezone: '+08:00' }],
      ['preview_scheduler_task', { everyMinutes: 30, timezone: 'local' }],
    ]);
  });

  it('returns the exact version, batch binding, expiry and schedule kind from the native list', async () => {
    const { schedulerApi, taskVersion, isExactControlRevision } = await import('./endpoints');
    const listed: SchedulerTask = {
      ...task,
      expired: true,
      schedule_kind: 'once',
      binding: { state: 'legacy_reselect', description: null, problem: '请重新选择' },
      version,
    };
    native.invoke.mockResolvedValueOnce([listed]);
    const rows = await schedulerApi.list();
    expect(rows[0].version?.control_revision).toBe('9007199254740993');
    expect(taskVersion(rows[0])).toEqual(version);
    expect(rows[0].expired).toBe(true);
    expect(rows[0].schedule_kind).toBe('once');
    expect(rows[0].binding?.state).toBe('legacy_reselect');
    expect(isExactControlRevision('9007199254740993')).toBe(true);
    expect(isExactControlRevision(Number.MAX_SAFE_INTEGER)).toBe(false);
    expect(isExactControlRevision('18446744073709551616')).toBe(false);
    expect(isExactControlRevision('01')).toBe(false);
    // 旧列表行没有 version → 必须刷新后才能写。
    expect(taskVersion(task)).toBeNull();
  });

  it('sends exact decimal versions for status, run and delete without JS rounding', async () => {
    const { schedulerApi } = await import('./endpoints');
    await schedulerApi.updateStatus(task.id, false, version);
    await schedulerApi.run(task.id, version);
    await schedulerApi.delete(task.id, version);
    expect(native.invoke.mock.calls).toEqual([
      ['set_scheduler_task_status', { id: task.id, status: 'disabled', expectedVersion: version }],
      ['run_scheduler_task', { id: task.id, expectedVersion: version }],
      ['remove_scheduler_task', { id: task.id, expectedVersion: version }],
    ]);
  });

  it('sends typed edit fields and the exact version without metadata', async () => {
    const { schedulerApi } = await import('./endpoints');
    await schedulerApi.edit(version, {
      name: '新名称',
      prompt: '新提示',
      timezone: '+08:00',
      at: '2099-01-12T15:30',
    });
    await schedulerApi.edit(version, { every_minutes: 30 });
    expect(native.invoke.mock.calls).toEqual([
      [
        'edit_scheduler_task',
        {
          expectedVersion: version,
          update: {
            name: '新名称',
            prompt: '新提示',
            timezone: '+08:00',
            at: '2099-01-12T15:30',
          },
        },
      ],
      ['edit_scheduler_task', { expectedVersion: version, update: { every_minutes: 30 } }],
    ]);
  });

  it('keeps the legacy expected+edit route argument shape accepted for old clients', () => {
    expect(() =>
      decodeNativeArguments('edit_scheduler_task', { expected: task, edit })
    ).not.toThrow();
    expect(() =>
      decodeNativeArguments('edit_scheduler_task', {
        expectedVersion: version,
        update: { name: '新名称' },
      })
    ).not.toThrow();
    // 旧 expected/edit 与新 expectedVersion/update 都只是可选参数，由 Rust 校验二选一。
    const producer = commands.get('edit_scheduler_task');
    expect(producer?.signature).toContain('expected_version: Option<SchedulerTaskVersion>');
    expect(producer?.signature).toContain('update: Option<SchedulerEditInput>');
  });

  it('preserves list, status, run and delete argument names and original receipts', async () => {
    const { schedulerApi } = await import('./endpoints');
    await schedulerApi.list();
    await schedulerApi.updateStatus(task.id, false, version);
    await schedulerApi.updateStatus(task.id, true, version);
    await expect(schedulerApi.run(task.id, version)).resolves.toEqual({
      original_native_receipt: 'run_scheduler_task',
    });
    await schedulerApi.delete(task.id, version);
    expect(native.invoke.mock.calls).toEqual([
      ['list_scheduler_tasks', undefined],
      ['set_scheduler_task_status', { id: task.id, status: 'disabled', expectedVersion: version }],
      ['set_scheduler_task_status', { id: task.id, status: 'enabled', expectedVersion: version }],
      ['run_scheduler_task', { id: task.id, expectedVersion: version }],
      ['remove_scheduler_task', { id: task.id, expectedVersion: version }],
    ]);
  });

  it('passes opaque history cursor bytes unchanged, including u64 values and null', async () => {
    const { schedulerApi } = await import('./endpoints');
    await schedulerApi.history();
    await schedulerApi.history(cursor, 9);
    expect(native.invoke.mock.calls).toEqual([
      ['read_scheduler_history', { cursor: null, limit: 128 }],
      ['read_scheduler_history', { cursor, limit: 9 }],
    ]);
  });

  it('rejects an object cursor at the actual Rust String argument boundary', () => {
    expect(() => decodeNativeArguments('read_scheduler_history', { cursor: {}, limit: 9 })).toThrow(
      'expected string for cursor'
    );
  });
});

describe('scheduler REST serialization remains independent of Tauri naming', () => {
  const fetch = vi.fn();
  beforeEach(() => {
    delete window.__TAURI_INTERNALS__;
    fetch
      .mockReset()
      .mockResolvedValue({ ok: true, status: 200, json: async () => ({ success: true }) });
    vi.stubGlobal('fetch', fetch);
  });

  it('keeps create cron_expr in the real HTTP client JSON body', async () => {
    const { schedulerApi } = await import('./endpoints');
    await schedulerApi.create(edit);
    expect(fetch).toHaveBeenCalledExactlyOnceWith('/api/scheduler/tasks', {
      headers: { 'Content-Type': 'application/json' },
      method: 'POST',
      body: JSON.stringify(edit),
    });
    expect(native.invoke).not.toHaveBeenCalled();
  });

  it('preserves the snake_case edit body and opaque cursor serialization on REST', async () => {
    const { schedulerApi } = await import('./endpoints');
    await schedulerApi.edit(version, { name: '新名称' });
    await schedulerApi.history(cursor, 9);
    expect(fetch.mock.calls).toEqual([
      [
        '/api/scheduler/tasks/original-task',
        {
          headers: { 'Content-Type': 'application/json' },
          method: 'PUT',
          body: JSON.stringify({ expected_version: version, update: { name: '新名称' } }),
          signal: undefined,
        },
      ],
      [
        '/api/scheduler/history',
        {
          headers: { 'Content-Type': 'application/json' },
          method: 'POST',
          body: JSON.stringify({ cursor, limit: 9 }),
        },
      ],
    ]);
    expect(native.invoke).not.toHaveBeenCalled();
  });
});

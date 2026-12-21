/// <reference types="node" />
// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { readFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import type { ManagedChannelStatus } from './endpoints';

const native = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock('@tauri-apps/api/core', () => ({ invoke: native.invoke }));
const rustChannels = readFileSync(
  resolve(dirname(fileURLToPath(import.meta.url)), '../../../src/tauri/commands/channels.rs'),
  'utf8'
);

// Check the actual producer, not a second handwritten native schema. Every
// endpoint below traverses the real apiInvoke/tauri-bridge to this native boundary.
const commands = new Map(
  [
    ...rustChannels.matchAll(
      /#\[tauri::command(?:\(([^)]*)\))?\]\s*pub async fn (\w+)\(([\s\S]*?)\)\s*->/g
    ),
  ].map((match) => [match[2], { annotation: match[1] ?? '', signature: match[3] }] as const)
);

function checkNativeArguments(command: string, args: Record<string, unknown> = {}) {
  const producer = commands.get(command);
  expect(producer, `Actual channels.rs producer for ${command}`).toBeDefined();
  if (!producer) throw new Error(`Missing Rust command ${command}`);
  expect(producer.annotation.replace(/\s/g, '')).toBe('rename_all="snake_case"');
  const parameters = [...producer.signature.matchAll(/^\s*(\w+):\s*(.+),\s*$/gm)]
    .filter((match) => !match[2].includes('tauri::State'))
    .map((match) => ({ name: match[1], optional: match[2].startsWith('Option<') }));
  // Tauri serializes undefined away, while explicit null must reach Option fields.
  const wire = JSON.parse(JSON.stringify(args)) as Record<string, unknown>;
  expect(Object.keys(wire).every((key) => parameters.some((field) => field.name === key))).toBe(
    true
  );
  for (const parameter of parameters) {
    if (!parameter.optional) expect(wire).toHaveProperty(parameter.name);
  }
}

beforeEach(() => {
  vi.resetModules();
  native.invoke.mockReset();
  window.__TAURI_INTERNALS__ = {};
  native.invoke.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
    checkNativeArguments(command, args);
    return { original_native_receipt: command };
  });
});
afterEach(() => {
  delete window.__TAURI_INTERNALS__;
});

describe('real Weixin endpoints through the native invoke boundary', () => {
  it('keeps every channel command explicitly bound to the snake_case frontend contract', () => {
    expect([...commands.keys()].sort()).toEqual([
      'abandon_channel_recovery_input',
      'begin_qq_login',
      'begin_wecom_login',
      'begin_weixin_login',
      'cancel_qq_login',
      'cancel_wecom_login',
      'cancel_weixin_login',
      'configure_task_notification',
      'configure_wecom_notification',
      'configure_weixin_notification',
      'control_channel',
      'forget_weixin_login',
      'get_channel_configuration',
      'get_qq_login_status',
      'get_task_notification_options',
      'get_wecom_background_notification',
      'get_wecom_login_status',
      'get_weixin_login_status',
      'get_weixin_notification_configuration',
      'get_weixin_notification_result',
      'list_channel_status',
      'save_channel_configuration',
      'save_channel_session_settings',
      'verify_weixin_login',
      'wecom_notification_selection',
    ]);
    for (const producer of commands.values())
      expect(producer.annotation.replace(/\s/g, '')).toBe('rename_all="snake_case"');
  });

  it('passes the exact recovery identity and snake_case revision to the native producer', async () => {
    const { apiInvoke } = await import('../lib/tauri-bridge');
    const identity = {
      address: { workspace_id: 'original-workspace', conversation_id: 'original-conversation' },
      input_id: 'original-input',
      revision: 2,
      payload_sha256: 'original-payload-digest',
    };
    await apiInvoke('abandon_channel_recovery_input', { identity, expected_queue_revision: 9 });
    expect(native.invoke).toHaveBeenCalledExactlyOnceWith('abandon_channel_recovery_input', {
      identity,
      expected_queue_revision: 9,
    });
    // 直接对照 Rust 生产签名，不能接受旧 camelCase 或漏掉必填的版本。
    await expect(
      apiInvoke('abandon_channel_recovery_input', { identity, expectedQueueRevision: 9 })
    ).rejects.toThrow();
    await expect(apiInvoke('abandon_channel_recovery_input', { identity })).rejects.toThrow();
  });

  it('passes authorization revision, exact challenge and unmodified numeric code to Rust', async () => {
    const { weixinQrApi } = await import('./endpoints');
    await expect(weixinQrApi.begin('revision-original')).resolves.toEqual({
      original_native_receipt: 'begin_weixin_login',
    });
    await weixinQrApi.status('challenge/specific:2');
    await weixinQrApi.verify('challenge/specific:2', '004812');
    await weixinQrApi.cancel('challenge/specific:2');
    await weixinQrApi.forget('revision-original');
    expect(native.invoke.mock.calls).toEqual([
      ['begin_weixin_login', { expected_revision: 'revision-original' }],
      ['get_weixin_login_status', { challenge_id: 'challenge/specific:2' }],
      ['verify_weixin_login', { challenge_id: 'challenge/specific:2', code: '004812' }],
      ['cancel_weixin_login', { challenge_id: 'challenge/specific:2' }],
      ['forget_weixin_login', { expected_revision: 'revision-original' }],
    ]);
  });

  it('keeps an omitted status challenge optional without replacing a specified one', async () => {
    const { weixinQrApi } = await import('./endpoints');
    await weixinQrApi.status();
    await weixinQrApi.status('exact-challenge');
    expect(native.invoke.mock.calls).toEqual([
      ['get_weixin_login_status', { challenge_id: undefined }],
      ['get_weixin_login_status', { challenge_id: 'exact-challenge' }],
    ]);
  });

  it('passes original task, definition, revision and run identity for notifications', async () => {
    const { weixinNotificationApi } = await import('./endpoints');
    await weixinNotificationApi.configuration('task-original', 'definition-original');
    await weixinNotificationApi.configure(
      'task-original',
      'definition-original',
      'revision-2',
      true
    );
    await weixinNotificationApi.configure(
      'task-original',
      'definition-original',
      'revision-3',
      false
    );
    await weixinNotificationApi.result('run-original');
    expect(native.invoke.mock.calls).toEqual([
      [
        'get_weixin_notification_configuration',
        { task_id: 'task-original', definition_id: 'definition-original' },
      ],
      [
        'configure_weixin_notification',
        {
          task_id: 'task-original',
          definition_id: 'definition-original',
          expected_revision: 'revision-2',
          enabled: true,
        },
      ],
      [
        'configure_weixin_notification',
        {
          task_id: 'task-original',
          definition_id: 'definition-original',
          expected_revision: 'revision-3',
          enabled: false,
        },
      ],
      ['get_weixin_notification_result', { run_id: 'run-original' }],
    ]);
  });

  it.each([
    ['weixin', '18446744073709551615', 'applied-old', 'stop'],
    ['qqbot', null, null, 'start'],
    ['feishu', '0', null, 'reconnect'],
  ] as const)(
    'preserves %s original control revision and nullable instance fields',
    async (channel, epoch, applied, action) => {
      const { channelApi } = await import('./endpoints');
      const instance: ManagedChannelStatus = {
        id: channel,
        registered: true,
        configuration_revision: 'desired-new',
        applied_configuration_revision: applied,
        mutation_epoch: epoch,
        completed_cleanup_failures: [],
        handler_attached: true,
        active_invocations: 0,
        shutdown_settled: false,
        pump_shutdown_settled: false,
        transport: { phase: 'unknown', evidence: null, error: null, observed_at: null },
      };
      await channelApi.control(channel, 'desired-new', instance, action);
      expect(native.invoke).toHaveBeenCalledExactlyOnceWith('control_channel', {
        channel,
        expected_revision: 'desired-new',
        expected_mutation_epoch: epoch,
        expected_applied_revision: applied,
        action,
      });
    }
  );

  it('retains nested patch serde names while ordinary reads carry no authentication payload', async () => {
    const { channelApi } = await import('./endpoints');
    const patch = {
      channel: 'feishu' as const,
      expected_revision: 'patch-revision',
      enabled: true,
      app_id: 'original-app',
      secret: { action: 'preserve' as const },
      verification_token: { action: 'clear' as const },
    };
    await channelApi.configuration();
    await channelApi.status();
    await channelApi.save(patch);
    expect(native.invoke.mock.calls).toEqual([
      ['get_channel_configuration', undefined],
      ['list_channel_status', undefined],
      ['save_channel_configuration', { patch }],
    ]);
  });
});

it('binds WeCom scheduled and background targets through the native IPC signature', async () => {
  const { wecomNotificationApi } = await import('./endpoints');
  await wecomNotificationApi.background();
  await wecomNotificationApi.configure('a', { id: 't', definition_id: 'd' }, 'g', true);
  await wecomNotificationApi.configure('b', undefined, null, false);
  expect(native.invoke).toHaveBeenCalledWith('configure_wecom_notification', {
    expected_revision: 'a',
    task_id: 't',
    definition_id: 'd',
    peer: 'g',
    group: true,
    background: false,
  });
});

it('uses the native WeCom scan commands without passing credentials through the webview', async () => {
  const { wecomQrApi } = await import('./endpoints');
  await wecomQrApi.begin('original-revision');
  await wecomQrApi.status();
  await wecomQrApi.status('scan');
  await wecomQrApi.cancel('scan');
  expect(native.invoke.mock.calls).toEqual([
    ['begin_wecom_login', { expected_revision: 'original-revision' }],
    ['get_wecom_login_status', { challenge_id: undefined }],
    ['get_wecom_login_status', { challenge_id: 'scan' }],
    ['cancel_wecom_login', { challenge_id: 'scan' }],
  ]);
});

it('QQ 绑定只传本机挑战标识，关闭空闲换会话仍保留分钟数', async () => {
  const { qqQrApi, channelApi } = await import('./endpoints');
  await qqQrApi.begin('v1');
  await qqQrApi.status('local-scan');
  await qqQrApi.cancel('local-scan');
  await channelApi.saveSession('v2', false, 90);
  expect(native.invoke.mock.calls).toEqual([
    ['begin_qq_login', { expected_revision: 'v1' }],
    ['get_qq_login_status', { challenge_id: 'local-scan' }],
    ['cancel_qq_login', { challenge_id: 'local-scan' }],
    [
      'save_channel_session_settings',
      { expected_revision: 'v2', auto_reset: false, timeout_minutes: 90 },
    ],
  ]);
});

it('定时通知只提交工作区、任务身份和所选会话，不允许从前端注入账号凭据', async () => {
  const { weixinNotificationApi } = await import('./endpoints');
  await weixinNotificationApi.options('project');
  const choice = { channel: 'dingtalk', revision: 'v1', contact: 'key' } as const;
  await weixinNotificationApi.select('t', 'def', choice);
  expect(native.invoke.mock.calls).toEqual([
    ['get_task_notification_options', { workspace_id: 'project' }],
    ['configure_task_notification', { task_id: 't', definition_id: 'def', choice }],
  ]);
});

it('企微会话口令只提交本机挑战和范围，不接收机器人密钥', async () => {
  const { weixinNotificationApi } = await import('./endpoints');
  await weixinNotificationApi.wecomSelection('global', 'rev', true, 'begin');
  await weixinNotificationApi.wecomSelection('global', 'rev', true, 'status', 'slot');
  await weixinNotificationApi.wecomSelection('global', 'rev', true, 'cancel', 'slot');
  expect(native.invoke.mock.calls).toEqual(
    ['begin', 'status', 'cancel'].map((action) => [
      'wecom_notification_selection',
      {
        workspace_id: 'global',
        expected_revision: 'rev',
        group: true,
        action,
        challenge_id: action === 'begin' ? undefined : 'slot',
      },
    ])
  );
});

it('更换接收人需要暂停时原样提示，不自动暂停或重发', async () => {
  const { weixinNotificationApi } = await import('./endpoints');
  native.invoke.mockRejectedValueOnce({ message: 'pause_required: 请先明确暂停任务' });
  const choice = { channel: 'weixin', revision: 'v7' } as const;
  await expect(weixinNotificationApi.select('task', 'original', choice)).rejects.toThrow(
    'pause_required'
  );
  expect(native.invoke).toHaveBeenCalledExactlyOnceWith('configure_task_notification', {
    task_id: 'task',
    definition_id: 'original',
    choice,
  });
});

it('passes the exact task version to notification binds and omits it for legacy callers', async () => {
  const { weixinNotificationApi, wecomNotificationApi } = await import('./endpoints');
  const version = {
    task_id: 'task-original',
    definition_id: 'definition-original',
    control_revision: '9007199254740993',
  };
  const choice = { channel: 'dingtalk', revision: 'v1', contact: 'key' } as const;
  await weixinNotificationApi.select('task-original', 'definition-original', choice, version);
  await weixinNotificationApi.configure(
    'task-original',
    'definition-original',
    'revision-2',
    true,
    version
  );
  await wecomNotificationApi.configure(
    'revision-2',
    { id: 'task-original', definition_id: 'definition-original' },
    'g',
    true,
    version
  );
  expect(native.invoke.mock.calls).toEqual([
    [
      'configure_task_notification',
      {
        task_id: 'task-original',
        definition_id: 'definition-original',
        choice,
        expected_version: version,
      },
    ],
    [
      'configure_weixin_notification',
      {
        task_id: 'task-original',
        definition_id: 'definition-original',
        expected_revision: 'revision-2',
        enabled: true,
        expected_version: version,
      },
    ],
    [
      'configure_wecom_notification',
      {
        expected_revision: 'revision-2',
        task_id: 'task-original',
        definition_id: 'definition-original',
        background: false,
        peer: 'g',
        group: true,
        expected_version: version,
      },
    ],
  ]);
  native.invoke.mockClear();
  await weixinNotificationApi.select('task-original', 'definition-original', choice);
  expect(native.invoke).toHaveBeenCalledExactlyOnceWith('configure_task_notification', {
    task_id: 'task-original',
    definition_id: 'definition-original',
    choice,
  });
});

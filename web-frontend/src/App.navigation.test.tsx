// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, waitFor, within } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { Workspace } from './api/endpoints';

const mocks = vi.hoisted(() => ({
  update: vi.fn(),
  get: vi.fn(),
  exit: vi.fn(),
  create: vi.fn(),
  list: vi.fn(),
  reset: vi.fn(),
  send: vi.fn(),
}));
vi.mock('./api/endpoints', async (original) => {
  const actual = await original<typeof import('./api/endpoints')>();
  const workspace = {
    id: 'a',
    name: 'Workspace A',
    root: '/data/a',
    project_root: '/code/a',
    kind: { type: 'code' },
    metadata: { tags: [], project_location: { kind: 'local' as const, path: '/code/a' } },
    product_data_generation: 'a-v1',
    created_at: '',
    last_active: '',
  };
  return {
    ...actual,
    workspaceApi: {
      ...actual.workspaceApi,
      list: vi.fn().mockResolvedValue({ workspaces: [workspace] }),
      current: vi.fn().mockResolvedValue({ workspace }),
      exit: mocks.exit,
      createAndSwitch: mocks.create,
    },
    conversationApi: {
      ...actual.conversationApi,
      list: vi.fn(async (id: string) => [row(id)]),
      listPage: mocks.list,
      update: mocks.update,
      get: mocks.get,
      restore: vi.fn().mockResolvedValue({ success: true }),
    },
    toolExecutionApi: { ...actual.toolExecutionApi, list: vi.fn().mockResolvedValue([]) },
    taskRuntimeApi: {
      ...actual.taskRuntimeApi,
      latestRunForConversation: vi.fn().mockResolvedValue(null),
    },
    sessionApi: {
      ...actual.sessionApi,
      getLatest: vi.fn().mockResolvedValue({ found: false }),
      reset: mocks.reset,
    },
    skillsApi: {
      ...actual.skillsApi,
      list: vi.fn().mockResolvedValue({
        extension: 'skills',
        meta: { status: 'settled' },
        receipt: {
          action: 'listed',
          skills: {
            items: [
              { name: 'report', loaded: true, missing_dependencies: [] },
              { name: 'disabled', loaded: false, missing_dependencies: [] },
            ],
            omitted: 0,
          },
        },
      }),
    },
    hooksApi: {
      ...actual.hooksApi,
      list: vi.fn().mockResolvedValue({
        sources: [{ source: 'workspace_config', rule_count: 1 }],
        omitted: 0,
      }),
    },
    mcpApi: {
      ...actual.mcpApi,
      list: vi.fn().mockResolvedValue([{ name: 'stats', status: 'connected' }]),
    },
    toolsApi: {
      ...actual.toolsApi,
      list: vi.fn().mockResolvedValue([
        { name: 'read_file', enabled: true, policy_enabled: true },
        { name: 'unavailable', enabled: true, policy_enabled: false },
      ]),
    },
    pluginApi: {
      ...actual.pluginApi,
      list: vi.fn().mockResolvedValue({ plugins: [{ name: 'weekly', enabled: true }], omitted: 0 }),
      themes: vi.fn().mockResolvedValue({ themes: [], active: null }),
    },
    providerApi: {
      ...actual.providerApi,
      listProviders: vi.fn().mockResolvedValue({ providers: [] }),
      listConfigured: vi.fn().mockResolvedValue({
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
      }),
      setThinking: vi.fn().mockResolvedValue({ success: true, spec: 'auto', applied: true }),
    },
    permissionsApi: {
      ...actual.permissionsApi,
      getMode: vi.fn().mockResolvedValue({ mode: 'default' }),
    },
  };
});
vi.mock('./hooks/useTauriChat', () => ({
  useTauriChat: () => ({
    sendMessage: mocks.send,
    sendApproval: vi.fn(),
    sendInput: vi.fn(),
    sendSelection: vi.fn(),
    cancel: vi.fn(),
    queuedInputs: [],
    clearQueuedMessages: vi.fn(),
    removeQueuedMessage: vi.fn(),
    reorderQueuedMessage: vi.fn(),
    steerQueuedMessage: vi.fn(),
  }),
}));
vi.mock('./components/layout/AppLayout', () => ({
  AppLayout: ({ left, center }: { left: React.ReactNode; center: React.ReactNode }) => (
    <div>
      {left}
      {center}
    </div>
  ),
}));
vi.mock('./components/layout/ContextPane', () => ({ ContextPane: () => null }));
vi.mock('./components/task/TaskRuntimePanel', () => ({ InterruptPromptDialog: () => null }));
vi.mock('./components/Auth/RequireAuth', () => ({
  RequireAuth: ({ children }: { children: React.ReactNode }) => children,
}));
vi.mock('./components/chat/HitlDialog', () => ({ HitlDialog: () => null }));
vi.mock('./components/chat/SideConversationDialog', () => ({ SideConversationDialog: () => null }));
vi.mock('./components/analysis/AnalysisPanel', () => ({
  default: () => <div>分析工作台内容</div>,
}));
vi.mock('./components/papers/PaperPanel', () => ({ PaperPanel: () => null }));
vi.mock('./components/extract/ExtractPanel', () => ({ ExtractPanel: () => null }));
vi.mock('./components/common/CommandPalette', () => ({
  default: ({
    isOpen,
    commands,
  }: {
    isOpen: boolean;
    commands: Array<{ id: string; action: () => void }>;
  }) =>
    isOpen ? (
      <button onClick={() => commands.find((item) => item.id === 'open-analysis')?.action()}>
        命令：分析
      </button>
    ) : null,
}));

Object.defineProperty(HTMLElement.prototype, 'scrollIntoView', {
  configurable: true,
  value: vi.fn(),
});
Object.defineProperty(HTMLElement.prototype, 'scrollTo', {
  configurable: true,
  value: vi.fn(),
});
Object.defineProperty(window, 'matchMedia', {
  configurable: true,
  value: () => ({ matches: false }),
});
const { default: App } = await import('./App');
const { useWorkspaceStore } = await import('./stores/workspaceStore');
const { useConversationStore } = await import('./stores/conversationStore');
const { useChatStore } = await import('./stores/chatStore');
const { useUiStore } = await import('./stores/uiStore');
const { useWorkspaceViewStore } = await import('./stores/workspaceViewStore');
const originalClearCurrent = useConversationStore.getState().clearCurrent;

function deferred<T>() {
  let resolve: (value: T) => void = () => undefined;
  const promise = new Promise<T>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}
const workspace: Workspace = {
  id: 'a',
  name: 'Workspace A',
  root: '/data/a',
  project_root: '/code/a',
  kind: { type: 'code' },
  metadata: { tags: [], project_location: { kind: 'local' as const, path: '/code/a' } },
  product_data_generation: 'a-v1',
  created_at: '',
  last_active: '',
};
const row = (scope: string) => ({
  id: 1,
  conversation_id: `${scope}-task`,
  title: scope === 'global' ? '全局任务' : '任务 A',
  message_count: 1,
  created_at: '2026-10-25',
  updated_at: '2026-10-25',
});
afterEach(() => {
  cleanup();
  localStorage.clear();
  useConversationStore.setState({ clearCurrent: originalClearCurrent });
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});
beforeEach(() => {
  vi.clearAllMocks();
  vi.stubGlobal('requestAnimationFrame', (callback: FrameRequestCallback) => {
    callback(0);
    return 1;
  });
  mocks.list.mockImplementation(async (id: string) => ({
    items: [row(id)],
    sideConversations: [],
    nextOffset: null,
  }));
  mocks.update.mockResolvedValue({ success: true });
  mocks.get.mockResolvedValue({ messages: [{ role: 'user', content: '已保存的任务内容' }] });
  mocks.exit.mockResolvedValue({ success: true, transition: { status: 'committed' } });
  mocks.reset.mockResolvedValue({ success: true });
  mocks.send.mockResolvedValue(false);
  useWorkspaceStore.setState({ current: workspace, workspaces: [workspace], isLoading: false });
  useConversationStore.setState({
    workspaceId: 'a',
    activeId: null,
    newConversationEpoch: 0,
    taskDraftEpoch: null,
    conversations: [],
    sideConversations: [],
    isLoading: false,
  });
  useChatStore.getState().clearMessages();
  useUiStore.setState({
    navigationEpoch: 0,
    workspaceDialogOpen: false,
    settingsOpen: false,
    taskModeSelection: null,
    modeCreationTarget: null,
  });
  useWorkspaceViewStore.setState({ activeView: 'chat' });
});

async function ready(view: ReturnType<typeof render>) {
  await waitFor(() =>
    expect((view.getByRole('button', { name: '新建任务' }) as HTMLButtonElement).disabled).toBe(
      false
    )
  );
}

describe('real task and workbench navigation callbacks', () => {
  it.each([
    ['标准模式', 'general'],
    ['数据分析模式', 'data_analysis'],
    ['学术研究模式', 'research'],
    ['医学研究模式', 'medical'],
  ])('在代码项目内单独选择%s并随本次任务发送', async (name, builtin) => {
    const view = render(<App />);
    await ready(view);
    const click = (name: string) => fireEvent.click(view.getByRole('button', { name }));
    click('新建任务');
    click('代码模式');
    const picker = within(view.getByRole('dialog', { name: '选择任务模式' }));
    expect(picker.getAllByRole('button')).toHaveLength(6);
    expect(picker.getByRole('button', { name: '代码模式' }).getAttribute('aria-pressed')).toBe(
      'true'
    );
    fireEvent.click(picker.getByRole('button', { name }));
    expect(view.getByRole('button', { name })).toBeTruthy();
    await waitFor(() =>
      expect(view.getByRole('button', { name: '选择模型' }).textContent).toContain('Model')
    );
    const editor = view.getByRole('textbox', { name: '消息' });
    fireEvent.change(editor, { target: { value: '这是原文' } });
    fireEvent.keyDown(editor, { key: 'Enter' });
    await waitFor(() => expect(mocks.send).toHaveBeenCalledOnce());
    expect(mocks.send.mock.calls[0]?.[3].payload).toMatchObject({
      text: '这是原文',
      taskMode: {
        name,
        builtin,
        prompt: '',
        skills: [],
        mcp: [],
        plugins: [],
        hooks: [],
        tools: [],
      },
    });
    expect(useWorkspaceStore.getState().current?.kind).toEqual({ type: 'code' });
    click('新建任务');
    expect(view.getByRole('button', { name: '代码模式' })).toBeTruthy();
  });

  it('从新建任务选择并应用模式，保留原始消息，下一任务不自动复用', async () => {
    const view = render(<App />);
    await ready(view);
    const click = (name: string) => fireEvent.click(view.getByRole('button', { name }));
    click('新建任务');
    const draft = view.getByRole('textbox', { name: '消息' });
    fireEvent.change(draft, { target: { value: '整理周报' } });
    click('代码模式');
    click('新建模式');
    const settings = within(view.getByRole('dialog', { name: '设置' }));
    const capabilities = within(settings.getByRole('group', { name: '能力与扩展' }));
    expect(capabilities.getByRole('button', { name: '模式' }).getAttribute('aria-current')).toBe(
      'page'
    );
    expect(view.queryByRole('dialog', { name: '选择任务模式' })).toBeNull();
    const form = within(await settings.findByRole('form', { name: '新建模式' }));
    fireEvent.change(form.getByRole('textbox', { name: '模式名称' }), {
      target: { value: '周报模式' },
    });
    fireEvent.change(view.getByRole('textbox', { name: '提示词' }), {
      target: { value: '先列数据来源' },
    });
    for (const [category, name] of [
      ['技能', 'report'],
      ['MCP', 'stats'],
      ['插件', 'weekly'],
      ['Hooks', 'workspace_config'],
      ['工具调用', 'read_file'],
    ] as const) {
      fireEvent.click(form.getByRole('button', { name: category }));
      fireEvent.click(await form.findByRole('checkbox', { name }));
    }
    expect(view.queryByText('unavailable')).toBeNull();
    click('保存并使用');
    expect(view.queryByRole('dialog', { name: '设置' })).toBeNull();
    expect(view.getByRole('button', { name: '周报模式' })).toBeTruthy();
    await waitFor(() =>
      expect(view.getByRole('button', { name: '选择模型' }).textContent).toContain('Model')
    );
    const editor = view.getByRole('textbox', { name: '消息' });
    expect(editor).toBe(draft);
    expect((editor as HTMLTextAreaElement).value).toBe('整理周报');
    fireEvent.keyDown(editor, { key: 'Enter' });
    await waitFor(() => expect(mocks.send).toHaveBeenCalledOnce());
    expect(mocks.send.mock.calls[0]?.[0]).toBe('整理周报');
    expect(mocks.send.mock.calls[0]?.[3].payload.taskMode).toEqual({
      name: '周报模式',
      prompt: '先列数据来源',
      skills: ['report'],
      mcp: ['stats'],
      plugins: ['weekly'],
      hooks: ['workspace_config'],
      tools: ['read_file'],
    });
    click('新建任务');
    click('代码模式');
    expect(view.queryByRole('button', { name: /编辑模式|删除模式/ })).toBeNull();
    click('周报模式');
    act(() => useUiStore.getState().setActiveSettingsTab('modes'));
    fireEvent.click(await view.findByRole('button', { name: '编辑模式 周报模式' }));
    click('删除模式');
    click('确认删除模式');
    click('关闭设置');
    click('代码模式');
    expect(view.queryByText('周报模式')).toBeNull();
  });

  it('设置页只管理自定义模式，普通保存不改变任务，选中后修改会更新下一条消息', async () => {
    const view = render(<App />);
    await ready(view);
    const click = (name: string) => fireEvent.click(view.getByRole('button', { name }));
    click('新建任务');
    click('代码模式');
    click('学术研究模式');
    click('设置');
    click('模式');
    const settings = within(view.getByRole('dialog', { name: '设置' }));
    const builtins = within(await settings.findByRole('region', { name: '内置模式' }));
    expect(builtins.getAllByRole('listitem')).toHaveLength(5);
    expect(builtins.getByText('默认').parentElement?.textContent).toContain('代码模式');
    expect(builtins.queryByRole('button')).toBeNull();
    click('新建模式');
    const setField = (name: string, value: string) =>
      fireEvent.change(settings.getByRole('textbox', { name }), { target: { value } });
    setField('模式名称', '代码模式');
    setField('提示词', '按主题整理');
    click('保存模式');
    expect(settings.getByRole('alert').textContent).toContain('内置模式');
    setField('模式名称', '资料整理');
    click('保存模式');
    expect(settings.getByRole('button', { name: '编辑模式 资料整理' })).toBeTruthy();
    click('关闭设置');
    click('学术研究模式');
    click('资料整理');
    click('设置');
    click('模式');
    fireEvent.click(await view.findByRole('button', { name: '编辑模式 资料整理' }));
    fireEvent.change(view.getByRole('textbox', { name: '模式名称' }), {
      target: { value: '资料归档' },
    });
    fireEvent.change(view.getByRole('textbox', { name: '提示词' }), {
      target: { value: '按年份归档' },
    });
    click('保存模式');
    click('关闭设置');
    expect(view.getByRole('button', { name: '资料归档' })).toBeTruthy();
    const editor = view.getByRole('textbox', { name: '消息' });
    fireEvent.change(editor, { target: { value: '处理本月资料' } });
    fireEvent.keyDown(editor, { key: 'Enter' });
    await waitFor(() => expect(mocks.send).toHaveBeenCalledOnce());
    expect(mocks.send.mock.calls[0]?.[3].payload.taskMode).toMatchObject({
      name: '资料归档',
      prompt: '按年份归档',
    });
  });

  it('新建模式期间切换工作空间代际不会把旧草稿或模式应用到新目标', async () => {
    const view = render(<App />);
    await ready(view);
    const click = (name: string) => fireEvent.click(view.getByRole('button', { name }));
    click('新建任务');
    click('代码模式');
    click('新建模式');
    const name = await view.findByRole('textbox', { name: '模式名称' });
    fireEvent.change(name, { target: { value: '草稿模式' } });
    act(() =>
      useWorkspaceStore.setState({ current: { ...workspace, product_data_generation: 'a-v2' } })
    );
    expect(view.queryByRole('button', { name: '保存并使用' })).toBeNull();
    click('新建模式');
    expect((view.getByRole('textbox', { name: '模式名称' }) as HTMLInputElement).value).toBe('');
    expect(view.getByRole('button', { name: '保存模式' })).toBeTruthy();
    click('取消');
    click('关闭设置');
    click('代码模式');
    expect(view.queryByText('草稿模式')).toBeNull();
  });

  it('首页新建打开可输入的独立草稿，重复新建不会沿用未发送的旧内容', async () => {
    const view = render(<App />);
    await ready(view);
    const button = view.getByRole('button', { name: '新建任务' });
    const editor = () => view.getByRole('textbox', { name: '消息' }) as HTMLTextAreaElement;
    fireEvent.click(button);
    expect(document.activeElement === editor()).toBe(true);
    expect(view.getByRole('heading', { name: '这次想完成什么？' })).toBeTruthy();
    fireEvent.change(editor(), { target: { value: '旧草稿' } });
    fireEvent.click(button);
    expect(editor().value).toBe('');
    fireEvent.click(view.getByRole('button', { name: '恢复上一份未发送的草稿' }));
    expect(editor().value).toBe('旧草稿');
    expect(document.activeElement === editor()).toBe(true);
    expect(mocks.create).not.toHaveBeenCalled();
    expect(mocks.reset).not.toHaveBeenCalled();
    await waitFor(() =>
      expect(view.getByRole('button', { name: '选择模型' }).textContent).toContain('Model')
    );
    fireEvent.change(editor(), { target: { value: '创建后的第一条消息' } });
    fireEvent.keyDown(editor(), { key: 'Enter' });
    await waitFor(() => expect(mocks.send).toHaveBeenCalledOnce());
    expect(mocks.send.mock.calls[0]?.[3]).toMatchObject({
      conversationId: null,
      workspaceId: 'a',
      newConversationEpoch: 2,
      payload: { text: '创建后的第一条消息' },
    });
  });

  it('从工作台用大写快捷键新建时立即切到输入框，不等待旧任务刷新', async () => {
    useConversationStore.setState({ activeId: 'a-task' });
    useChatStore.setState({
      messages: [{ id: 'old', role: 'user', content: '原任务', timestamp: 1 }],
    });
    useWorkspaceViewStore.setState({ activeView: 'analysis' });
    const view = render(<App />);
    await ready(view);
    const refreshed = deferred<{
      items: ReturnType<typeof row>[];
      sideConversations: never[];
      nextOffset: null;
    }>();
    mocks.list.mockReturnValueOnce(refreshed.promise);
    fireEvent.keyDown(window, { key: 'O', shiftKey: true, ctrlKey: true });
    expect(useWorkspaceViewStore.getState().activeView).toBe('chat');
    expect(document.activeElement === view.getByRole('textbox', { name: '消息' })).toBe(true);
    expect(useConversationStore.getState().activeId).toBeNull();
    await act(async () =>
      refreshed.resolve({ items: [row('a')], sideConversations: [], nextOffset: null })
    );
    expect(mocks.reset).not.toHaveBeenCalled();
  });

  it('preserves the later App command workbench after the new-task list refresh finishes', async () => {
    useConversationStore.setState({ activeId: 'a-task' });
    useChatStore.setState({
      messages: [{ id: 'user', role: 'user', content: '需要保存的原任务', timestamp: 1 }],
    });
    const refreshed = deferred<{
      items: ReturnType<typeof row>[];
      sideConversations: never[];
      nextOffset: null;
    }>();
    const view = render(<App />);
    await ready(view);
    await view.findByRole('button', { name: '打开任务 任务 A，Workspace A' });
    mocks.list.mockClear();
    mocks.list.mockReturnValueOnce(refreshed.promise);
    fireEvent.click(view.getByRole('button', { name: '新建任务' }));
    await waitFor(() => expect(mocks.list).toHaveBeenCalledWith('a', 0, 50));
    fireEvent.keyDown(window, { key: 'k', metaKey: true });
    fireEvent.click(view.getByRole('button', { name: '命令：分析' }));
    expect(useWorkspaceViewStore.getState().activeView).toBe('analysis');
    await act(async () =>
      refreshed.resolve({ items: [row('a')], sideConversations: [], nextOffset: null })
    );
    expect(useWorkspaceViewStore.getState().activeView).toBe('analysis');
    expect(mocks.create).not.toHaveBeenCalled();
    expect(mocks.update).not.toHaveBeenCalled();
  });

  it('preserves the later actual ChatPanel menu workbench after a recent-task load finishes', async () => {
    const record = deferred<{ messages: Array<{ role: string; content: string }> }>();
    mocks.get.mockReturnValueOnce(record.promise);
    const view = render(<App />);
    await ready(view);
    fireEvent.click(await view.findByRole('button', { name: '打开任务 任务 A，Workspace A' }));
    await waitFor(() => expect(mocks.get).toHaveBeenCalled());
    fireEvent.click(view.getByRole('button', { name: '打开工作台菜单' }));
    expect(view.queryByRole('menuitem', { name: '工作流' })).toBeNull();
    fireEvent.click(view.getByRole('menuitem', { name: '分析' }));
    expect(useWorkspaceViewStore.getState().activeView).toBe('analysis');
    await act(async () =>
      record.resolve({ messages: [{ role: 'user', content: '旧请求的记录' }] })
    );
    expect(useWorkspaceViewStore.getState().activeView).toBe('analysis');
  });

  it('blocks the real new-task button and shortcut during global exit, then starts in global', async () => {
    const exited = deferred<{ success: boolean; transition: { status: string } }>();
    mocks.exit.mockReturnValueOnce(exited.promise);
    const view = render(<App />);
    await ready(view);
    fireEvent.click(await view.findByRole('button', { name: '打开任务 全局任务，未分组任务' }));
    await waitFor(() => expect(useWorkspaceStore.getState().isLoading).toBe(true));
    const epoch = useConversationStore.getState().newConversationEpoch;
    const button = view.getByRole('button', { name: '新建任务' }) as HTMLButtonElement;
    expect(button.disabled).toBe(true);
    fireEvent.click(button);
    fireEvent.keyDown(window, { key: 'o', shiftKey: true, metaKey: true });
    expect(useConversationStore.getState().newConversationEpoch).toBe(epoch);
    await act(async () => exited.resolve({ success: true, transition: { status: 'committed' } }));
    await waitFor(() => expect(useWorkspaceStore.getState().isLoading).toBe(false));
    expect(useWorkspaceStore.getState().current).toBeNull();
    fireEvent.click(view.getByRole('button', { name: '新建任务' }));
    expect(useConversationStore.getState().workspaceId).toBe('global');
    expect(useConversationStore.getState().newConversationEpoch).toBeGreaterThan(epoch);
    expect(mocks.create).not.toHaveBeenCalled();
  });

  it('forwards the original editor descriptor in the Hook fourth slot, retaining Domain as the third slot', async () => {
    useConversationStore.setState({ activeId: 'a-task' });
    const view = render(<App />);
    await ready(view);
    await waitFor(() =>
      expect(view.getByRole('button', { name: '选择模型' }).textContent).toContain('Model')
    );
    const input = view.getByRole('textbox', { name: '消息' }) as HTMLTextAreaElement;
    fireEvent.change(input, { target: { value: '实际普通输入' } });
    fireEvent.keyDown(input, { key: 'Enter' });
    await waitFor(() => expect(mocks.send).toHaveBeenCalledTimes(1));
    const [text, attachments, domainPlugin, submission] = mocks.send.mock.calls[0] ?? [];
    expect(text).toBe('实际普通输入');
    expect(attachments).toBeUndefined();
    expect(domainPlugin).toBeUndefined();
    expect(submission).toMatchObject({
      workspaceId: 'a',
      workspaceGeneration: 'a-v1',
      conversationId: 'a-task',
      newConversationEpoch: 0,
      payload: { text: '实际普通输入' },
    });
    expect(submission.onPersisted).toEqual(expect.any(Function));
    expect(input.value).toBe('实际普通输入');
    expect(view.queryByText('已收到')).toBeNull();
  });

  it('clears the successful local slash draft after its real deferred reset, without a persisted notice', async () => {
    useConversationStore.setState({ activeId: 'a-task' });
    const reset = deferred<{ success: boolean }>();
    mocks.reset.mockReturnValueOnce(reset.promise);
    const view = render(<App />);
    await ready(view);
    await waitFor(() =>
      expect(view.getByRole('button', { name: '选择模型' }).textContent).toContain('Model')
    );
    const input = view.getByRole('textbox', { name: '消息' }) as HTMLTextAreaElement;
    fireEvent.change(input, { target: { value: '/clear ' } });
    fireEvent.keyDown(input, { key: 'Enter' });
    await waitFor(() => expect(mocks.reset).toHaveBeenCalledWith('a', 'a-task'));
    expect(input.value).toBe('/clear ');
    expect(mocks.send).not.toHaveBeenCalled();
    await act(async () => reset.resolve({ success: true }));
    await waitFor(() => expect(input.value).toBe(''));
    expect(useConversationStore.getState().activeId).toBeNull();
    expect(view.queryByText('已收到')).toBeNull();
  });

  it('keeps a newer edit when a successful local slash handler returns late', async () => {
    useConversationStore.setState({ activeId: 'a-task' });
    const reset = deferred<{ success: boolean }>();
    mocks.reset.mockReturnValueOnce(reset.promise);
    const view = render(<App />);
    await ready(view);
    await waitFor(() =>
      expect(view.getByRole('button', { name: '选择模型' }).textContent).toContain('Model')
    );
    const input = view.getByRole('textbox', { name: '消息' }) as HTMLTextAreaElement;
    fireEvent.change(input, { target: { value: '/clear ' } });
    fireEvent.keyDown(input, { key: 'Enter' });
    await waitFor(() => expect(mocks.reset).toHaveBeenCalled());
    fireEvent.change(input, { target: { value: '清理期间继续写的新稿' } });
    await act(async () => reset.resolve({ success: true }));
    expect(input.value).toBe('清理期间继续写的新稿');
    expect(view.queryByText('已收到')).toBeNull();
  });

  it('retains an unsuccessful local-command draft instead of falling through to a model send', async () => {
    const clear = vi
      .spyOn(useConversationStore.getState(), 'clearCurrent')
      .mockRejectedValueOnce(new Error('local clear failed'));
    const view = render(<App />);
    await ready(view);
    await waitFor(() =>
      expect(view.getByRole('button', { name: '选择模型' }).textContent).toContain('Model')
    );
    const input = view.getByRole('textbox', { name: '消息' }) as HTMLTextAreaElement;
    fireEvent.change(input, { target: { value: '/clear ' } });
    fireEvent.keyDown(input, { key: 'Enter' });
    await waitFor(() => expect(clear).toHaveBeenCalled());
    await waitFor(() => expect(input.getAttribute('aria-busy')).toBe('false'));
    expect(input.value).toBe('/clear ');
    expect(mocks.send).not.toHaveBeenCalled();
    expect(view.queryByText('已收到')).toBeNull();
  });
});

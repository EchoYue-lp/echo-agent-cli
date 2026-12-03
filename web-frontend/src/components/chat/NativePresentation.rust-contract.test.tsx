// @vitest-environment jsdom
import {
  historyDomainFixture,
  historyDomainRestore,
  historyDomainWorkspace,
} from '../../testing/historyDomainFixture';
import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import cold from '../../fixtures/native-presentation-cold.json';
vi.hoisted(() =>
  Object.defineProperty(window, 'matchMedia', {
    configurable: true,
    value: () => ({ matches: false }),
  })
);
const mocks = vi.hoisted(() => ({ get: vi.fn(), restore: vi.fn(), tools: vi.fn() }));
vi.mock('../../api/endpoints', () => ({
  conversationApi: { get: mocks.get, restore: mocks.restore },
  toolExecutionApi: { list: mocks.tools },
  workspaceApi: { list: vi.fn() },
  sessionApi: { reset: vi.fn() },
}));
vi.mock('vega-embed', () => ({ default: vi.fn(async () => ({ finalize: vi.fn() })) }));
vi.mock('vega-interpreter', () => ({ expressionInterpreter: {} }));
import { useConversationStore } from '../../stores/conversationStore';
import { useWorkspaceStore } from '../../stores/workspaceStore';
import { useChatStore } from '../../stores/chatStore';
import { useSubagentRunStore } from '../../stores/subagentRunStore';
import { useToolExecutionStore } from '../../stores/toolExecutionStore';
import { useTaskRuntimeStore } from '../../stores/taskRuntimeStore';
import { ConversationTimeline } from './ConversationTimeline';
import { projectNativeTimeline } from './NativeMessageTimeline';
/** 原领域原件保留；这里只构造合成的新无图transport坐标，不签实际Rust IPC。 */
function currentDomainMessages(messages: readonly unknown[]): unknown[] {
  const object = (value: unknown): value is Record<string, unknown> =>
    value !== null && typeof value === 'object' && !Array.isArray(value);
  return messages.map((original) => {
    if (
      !object(original) ||
      !object(original.native_presentation) ||
      !Array.isArray(original.native_presentation.records)
    )
      return original;
    const records = original.native_presentation.records.map((record: unknown) => {
      if (
        !object(record) ||
        !object(record.payload) ||
        record.payload.kind !== 'subagent' ||
        !object(record.payload.data) ||
        !object(record.payload.data.event)
      )
        return record;
      const oldEvent = record.payload.data.event;
      const metadata = oldEvent.framework_event;
      if (
        !object(metadata) ||
        typeof metadata.execution_id !== 'string' ||
        metadata.execution_id !== oldEvent.subagent_run_id
      )
        throw new Error('原领域夹具缺少独立调用身份');
      const event: Record<string, unknown> = { ...oldEvent, execution_id: metadata.execution_id };
      const currentMetadata = { ...metadata };
      for (const key of ['subagent_run_id', 'task_id']) delete event[key];
      for (const key of ['task_id', 'plan_revision', 'attempt']) delete currentMetadata[key];
      event.framework_event = currentMetadata;
      return { ...record, payload: { ...record.payload, data: { ...record.payload.data, event } } };
    });
    return { ...original, native_presentation: { ...original.native_presentation, records } };
  });
}

beforeEach(() => {
  vi.clearAllMocks();
  useWorkspaceStore.setState({
    current: historyDomainWorkspace(cold.cold.source.workspace_id, 'synthetic-domain-generation'),
    isLoading: false,
  });
  useConversationStore.setState({
    workspaceId: cold.cold.source.workspace_id,
    activeId: null,
    isLoading: false,
  });
  useChatStore.getState().clearMessages();
  useSubagentRunStore.getState().clear();
  useToolExecutionStore.getState().clear();
  useTaskRuntimeStore.getState().reset();
  mocks.get.mockResolvedValue(
    historyDomainFixture(
      currentDomainMessages(cold.messages),
      cold.cold.source.workspace_id,
      cold.cold.source.conversation_id,
      'synthetic-domain-generation'
    )
  );
  mocks.restore.mockResolvedValue(
    historyDomainRestore(
      cold.cold.source.workspace_id,
      cold.cold.source.conversation_id,
      'synthetic-domain-generation'
    )
  );
  mocks.tools.mockResolvedValue([]);
});
afterEach(cleanup);
describe('原Rust领域夹具经合成当前传输身份进入store与React（非真实IPC验收）', () => {
  it('保持原cursor交错、共享补充、子运行及最终结果外的图表', async () => {
    const source = cold.cold.source;
    expect(
      await useConversationStore
        .getState()
        .loadConversation(source.conversation_id, undefined, false, undefined, false)
    ).toBe(true);
    expect(mocks.get).toHaveBeenCalledWith(source.workspace_id, source.conversation_id, {
      limit: 50,
      workspaceGeneration: 'synthetic-domain-generation',
    });
    const messages = useChatStore.getState().messages;
    expect(messages).toHaveLength(3);
    expect(
      messages.every(
        (message) => message.presentationRecords === messages.at(0)?.presentationRecords
      )
    ).toBe(true);
    const projection = projectNativeTimeline(
      messages.slice(0, 2),
      Object.values(useSubagentRunStore.getState().runs),
      useToolExecutionStore.getState().tools
    );
    expect(projection.items.map((item) => item.type)).toEqual(['body', 'process', 'body']);
    const middle = projection.items.at(1);
    expect(middle?.type === 'process' ? middle.entries.map((entry) => entry.type) : []).toEqual([
      'tool',
      'subagent',
    ]);
    render(
      <ConversationTimeline
        messages={messages}
        containerKey="actual-rust-cold"
        targetScope={{ workspaceId: source.workspace_id, conversationId: source.conversation_id }}
      />
    );
    expect(screen.getByText('最终结果独立显示')).not.toBeNull();
    expect(screen.queryByText('先核对来源')).toBeNull();
    expect(screen.getAllByRole('group', { name: '图表' })).toHaveLength(1);
    fireEvent.click(screen.getByRole('button', { name: '展开执行过程' }));
    for (const button of screen.queryAllByRole('button', { name: '展开中间过程' }))
      fireEvent.click(button);
    expect(screen.getByText('先核对来源')).not.toBeNull();
    expect(screen.getByText('已得到子运行记录')).not.toBeNull();
    expect(screen.getAllByText(/child-agent/).length).toBeGreaterThan(0);
    expect(document.body.textContent).not.toContain('do-not-copy-this-argument');
  });
});

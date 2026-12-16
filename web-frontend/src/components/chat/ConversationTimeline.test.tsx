// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { ChatMessage, NativeHistoryReadState, NativeTurnSource } from '../../types/api';
import { useChatStore } from '../../stores/chatStore';
import { useTaskRuntimeStore } from '../../stores/taskRuntimeStore';
import { useSubagentRunStore } from '../../stores/subagentRunStore';
import { useToolExecutionStore } from '../../stores/toolExecutionStore';
import { ConversationTimeline } from './ConversationTimeline';
import { NativeMessageTimeline } from './NativeMessageTimeline';
import { conversationTimeline } from '../../lib/conversationTimeline';
import {
  useConversationStore,
  type ConversationHistoryReadState,
} from '../../stores/conversationStore';

vi.hoisted(() => {
  Object.defineProperty(window, 'matchMedia', {
    configurable: true,
    value: () => ({ matches: false }),
  });
});

const source: NativeTurnSource = {
  workspace_id: 'workspace',
  conversation_id: 'conversation',
  root_turn_id: 'root',
  turn_id: 'turn',
  execution_id: 'execution',
};

function native(
  id: string,
  phase: 'reasoning' | 'commentary' | 'partial_answer' | 'final_answer',
  text: string
): ChatMessage {
  return {
    id,
    role: 'assistant',
    content: '',
    timestamp: 1,
    turnSource: source,
    assistantBlocks: [
      {
        execution_id: source.execution_id,
        publication_event_id: `event:${id}`,
        block: {
          block_id: id,
          request_id: `request:${id}`,
          sequence: 0,
          phase,
          delta: text,
          complete: true,
          provider: null,
          reasoning: null,
        },
        content: text,
      },
    ],
    executionSteps: [{ type: 'assistant', index: 0 }],
  };
}

function final(): ChatMessage {
  return {
    id: 'final',
    role: 'assistant',
    content: '最终报告',
    timestamp: 3,
    turnSource: source,
    finalAnswerConfirmed: true,
    finalAnswerExecutionId: source.execution_id,
    isStreaming: false,
  };
}

beforeEach(() => {
  useChatStore.getState().clearMessages();
  useTaskRuntimeStore.getState().reset();
  useSubagentRunStore.getState().clear();
  useToolExecutionStore.getState().clear();
});
afterEach(cleanup);

describe('可信轮次的统一过程呈现', () => {
  it('冷历史多条assistant与最终答案合为一轮，过程一次展开且原记录不变', () => {
    const thinking = native('thinking', 'reasoning', '检查实际调用路径');
    thinking.executionSteps?.push(
      ...Array.from({ length: 20 }, (_, i) => ({ type: 'tool' as const, callId: `call-${i}` }))
    );
    const messages = [
      native('first', 'commentary', '先核对配置'),
      thinking,
      native('next', 'partial_answer', '已找到配置差异'),
      final(),
    ];
    const original = JSON.stringify(messages);
    const { container } = render(
      <ConversationTimeline messages={messages} containerKey="target" />
    );
    expect(container.querySelectorAll('[aria-label="助手轮次"]')).toHaveLength(1);
    const result = screen.getByRole('region', { name: '最终结果' });
    expect(result.textContent).toContain('最终报告');
    expect(result.querySelector('button[aria-label="复制最终结果"]')).not.toBeNull();
    // 折叠摘要只统计真实已恢复的活动行：1 个思考 + 20 个工具引用。
    expect(screen.getByText('已恢复 21 项 · 部分记录未恢复')).toBeDefined();
    expect(screen.queryByText('先核对配置')).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: '展开执行过程' }));
    expect(screen.getByText('先核对配置')).toBeDefined();
    expect(screen.getByText('已找到配置差异')).toBeDefined();
    // 两段正文之间可折叠；展开后内部仍按原序平铺。
    fireEvent.click(screen.getByRole('button', { name: '展开中间过程' }));
    expect(screen.getByText('检查实际调用路径')).toBeDefined();
    expect(screen.getByText('工具记录 call-19 · 详情未恢复')).toBeDefined();
    expect(screen.getByRole('button', { name: '折叠中间过程' })).toBeDefined();
    const text = container.textContent ?? '';
    expect(text.indexOf('先核对配置')).toBeLessThan(text.indexOf('检查实际调用路径'));
    expect(text.indexOf('工具记录 call-19')).toBeLessThan(text.indexOf('已找到配置差异'));
    fireEvent.click(screen.getByRole('button', { name: '折叠执行过程' }));
    expect(screen.queryByText('先核对配置')).toBeNull();
    expect(screen.getByText('最终报告')).toBeDefined();
    expect(JSON.stringify(messages)).toBe(original);
  });

  it('keeps confirmed result actions outside the process before the final body loads', () => {
    const fork = vi.fn();
    const deferred = {
      ...final(),
      content: '',
      contentRef: { ref: 'final-body', bytes: '100' },
    };
    render(
      <ConversationTimeline
        messages={[native('progress', 'commentary', '逐步核对'), deferred]}
        containerKey="target"
        onFork={fork}
        forkReplies={new Map([[deferred.id, 'user']])}
      />
    );
    expect(screen.queryByText('逐步核对')).toBeNull();
    expect(screen.getByRole('button', { name: '复制最终结果' })).toBeDefined();
    fireEvent.click(screen.getByRole('button', { name: '分拆对话' }));
    expect(fork).toHaveBeenCalledExactlyOnceWith(deferred.id);
    fireEvent.click(screen.getByRole('button', { name: '展开执行过程' }));
    expect(screen.getByText('逐步核对')).toBeDefined();
    expect(screen.getByRole('region', { name: '最终结果' })).toBeDefined();
  });

  it('folds user metadata and offers one continuation for several history messages in the same turn', () => {
    const history: NativeHistoryReadState = {
      displayRef: 'original-history',
      state: 'partial',
      cursor: 'continuation',
      hasMore: true,
      parts: [],
      error: null,
      pendingDetailCount: 1,
      info: {
        native: true,
        canonical_ordinal: '1',
        metadata_complete: false,
        raw_blocks: null,
        approved_blocks: '1',
        metadata_extensions: { reference: { view_ref: 'metadata' }, child_count: '2' },
        execution_status: { state: 'absent' },
        publication_pending: false,
        provenance_pending: false,
      },
    };
    const messages: ChatMessage[] = [
      {
        id: 'history-input',
        role: 'user',
        content: '我保存的提问',
        timestamp: 1,
        dialogueHistory: true,
        nativeHistory: { ...history, state: 'unloaded', cursor: null },
      },
      ...['first-history', 'second-history'].map((id) => ({
        ...native(id, 'commentary', '已保存的进度'),
        dialogueHistory: true,
        nativeHistory: history,
      })),
    ];
    const load = vi.fn().mockResolvedValue(true);
    const originalLoad = useConversationStore.getState().loadNativeHistoryMessage;
    useConversationStore.setState({ loadNativeHistoryMessage: load });
    try {
      const { container } = render(
        <ConversationTimeline messages={messages} containerKey="target" />
      );
      const inputDetails = screen.getByText('消息详情').closest('details');
      expect(inputDetails?.open).toBe(false);
      expect(container.textContent!.indexOf('我保存的提问')).toBeLessThan(
        container.textContent!.indexOf('消息详情')
      );
      expect(screen.queryByRole('button', { name: '读取原输入与附件' })).toBeNull();
      expect(screen.queryByText('来源详情')).toBeNull();
      if (!inputDetails) throw new Error('missing input disclosure');
      inputDetails.open = true;
      fireEvent(inputDetails, new Event('toggle'));
      expect(screen.getByRole('button', { name: '读取原输入与附件' })).toBeDefined();
      inputDetails.open = false;
      fireEvent(inputDetails, new Event('toggle'));
      fireEvent.click(screen.getByRole('button', { name: '展开执行过程' }));
      const continuation = screen.getByRole('button', { name: '加载更多执行过程' });
      expect(screen.queryByText('仍有已批准正文或活动尚未读取')).toBeNull();
      expect(screen.getByText('执行详情').closest('details')?.open).toBe(false);
      fireEvent.click(continuation);
      expect(load.mock.calls).toEqual([
        ['first-history', false],
        ['second-history', false],
      ]);
    } finally {
      useConversationStore.setState({ loadNativeHistoryMessage: originalLoad });
    }
  });

  it('运行中的公开正文按原序保留，思考逐项成行，仅块完成或裸候选不折叠整轮', () => {
    const messages = [
      native('first', 'commentary', '正在检查'),
      native('one', 'reasoning', '思考一'),
      native('two', 'reasoning', '思考二'),
      native('next', 'partial_answer', '继续验证'),
      native('candidate', 'final_answer', '未发布候选'),
    ];
    render(<ConversationTimeline messages={messages} containerKey="target" />);
    expect(screen.getByText('正在检查')).toBeDefined();
    expect(screen.getByText('继续验证')).toBeDefined();
    fireEvent.click(screen.getByRole('button', { name: '展开中间过程' }));
    expect(screen.getAllByRole('button', { name: /展开思考/ })).toHaveLength(2);
    expect(screen.queryByRole('button', { name: '展开执行过程' })).toBeNull();
    expect(screen.queryByText('未发布候选')).toBeNull();
    // 两个思考块各自一行；行内先显示公开预览，展开后才显示完整原文。
    expect(screen.getByText('思考一')).toBeDefined();
    expect(screen.getByText('思考二')).toBeDefined();
    fireEvent.click(screen.getByRole('button', { name: '展开思考 1/2' }));
    expect(screen.getByRole('button', { name: '折叠思考 1/2' })).toBeDefined();
  });

  it('补入同一过程更早的事件时保留展开、原入口和焦点', () => {
    const later = native('later', 'reasoning', '已加载的思考');
    const earlier = native('earlier', 'reasoning', '补入的早期思考');
    const { rerender } = render(<NativeMessageTimeline messages={[later]} />);
    const button = screen.getByRole('button', { name: '展开思考' });
    fireEvent.click(button);
    act(() => button.focus());
    rerender(<NativeMessageTimeline messages={[earlier, later]} />);
    // 同一原始块的自有行保持展开与焦点；补入的早期事件独立成行，不抢原状态。
    expect(screen.getByRole('button', { name: '折叠思考 2/2' })).toBe(button);
    expect(document.activeElement).toBe(button);
    expect(screen.getByRole('button', { name: '展开思考 1/2' })).toBeDefined();
    expect(screen.getAllByText('已加载的思考').length).toBeGreaterThan(0);
    expect(screen.getByText('补入的早期思考')).toBeDefined();
  });

  it('没有聊天 cursor 的目标更新进入明确归属的运行活动区域', () => {
    useTaskRuntimeStore.setState({
      activeRun: {
        run_id: 'run-1',
        workspace_id: 'workspace',
        conversation_id: 'conversation',
        status: 'running',
      } as never,
      events: [
        {
          seq: '1',
          run_id: 'run-1',

          step_id: null,
          event_type: 'run_goal_updated',
          payload: { new_goal_revision: 2, new_goal: '让登录更安全', reason: '用户调整范围' },
          timestamp: '2026-01-01T00:00:00Z',
        },
      ] as never,
    });
    render(
      <ConversationTimeline
        messages={[native('body', 'commentary', '普通进度'), final()]}
        containerKey="target"
        targetScope={{ workspaceId: 'workspace', conversationId: 'conversation' }}
      />
    );
    expect(screen.getByText('运行活动 · 轮次位置未记录 · 运行 run-1')).toBeDefined();
    expect(screen.getByText('目标已更新 · 第 2 版')).toBeDefined();
    // 运行级事实不写进任何一条助手轮次的过程行。
    expect(screen.queryByText('普通进度')).toBeNull();
  });

  it('运行活动只展示与目标会话匹配的已加载运行', () => {
    useTaskRuntimeStore.setState({
      activeRun: {
        run_id: 'run-other',
        workspace_id: 'workspace',
        conversation_id: 'other-conversation',
        status: 'running',
      } as never,
      events: [
        {
          seq: '1',
          run_id: 'run-other',

          step_id: null,
          event_type: 'run_goal_updated',
          payload: { new_goal_revision: 5 },
          timestamp: '2026-01-01T00:00:00Z',
        },
      ] as never,
    });
    render(
      <ConversationTimeline
        messages={[native('body', 'commentary', '普通进度')]}
        containerKey="target"
        targetScope={{ workspaceId: 'workspace', conversationId: 'conversation' }}
      />
    );
    expect(screen.queryByText('目标已更新 · 第 5 版')).toBeNull();
    expect(screen.queryByLabelText('运行活动 · 轮次位置未记录')).toBeNull();
  });

  it('缺坐标、不同execution及新用户边界不靠相同正文猜组', () => {
    const a = native('a', 'commentary', '相同正文');
    const b = { ...native('b', 'commentary', '相同正文'), turnSource: undefined };
    const c = {
      ...native('c', 'commentary', '相同正文'),
      turnSource: { ...source, execution_id: 'other' },
    };
    const user: ChatMessage = { id: 'user', role: 'user', content: '下一项', timestamp: 2 };
    const projection = conversationTimeline([a, b, c, user, final()], 'target');
    expect(projection.map((item) => item.kind)).toEqual([
      'turn',
      'message',
      'turn',
      'message',
      'message',
    ]);
    render(<ConversationTimeline messages={[a, b, c, user, final()]} containerKey="target" />);
    expect(screen.getByText('最终报告')).toBeDefined();
    expect(screen.getAllByText('轮次关联未恢复')).toHaveLength(2);
  });

  it('整轮收起后显式错误和最终答案均可见', () => {
    const failed = {
      ...native('failure', 'commentary', '错误前的进度'),
      content: '[Error] 保存未确认',
      failureNotice: '保存未确认',
    };
    render(<ConversationTimeline messages={[failed, final()]} containerKey="target" />);
    expect(screen.getByText('[Error] 保存未确认')).toBeDefined();
    expect(screen.queryByText('错误前的进度')).toBeNull();
    expect(screen.getByText('最终报告')).toBeDefined();
  });
});

it('lets the user collapse the process between two public model outputs without hiding either output', () => {
  render(
    <ConversationTimeline
      containerKey="fold"
      messages={[
        native('before', 'commentary', '第一段模型正文'),
        native('reason', 'reasoning', '中间思考'),
        native('after', 'commentary', '第二段模型正文'),
      ]}
    />
  );
  expect(screen.getByText('第一段模型正文')).toBeDefined();
  expect(screen.getByText('第二段模型正文')).toBeDefined();
  const toggle = screen.getByRole('button', { name: '展开中间过程' });
  expect(screen.queryByText('中间思考')).toBeNull();
  fireEvent.click(toggle);
  expect(screen.getByText('中间思考')).toBeDefined();
  fireEvent.click(screen.getByRole('button', { name: '折叠中间过程' }));
  expect(screen.queryByText('中间思考')).toBeNull();
  expect(screen.getByText('第一段模型正文')).toBeDefined();
  expect(screen.getByText('第二段模型正文')).toBeDefined();
});

// ── 历史分页呈现 ──

function pagedHistory(
  overrides: Partial<ConversationHistoryReadState> = {}
): ConversationHistoryReadState {
  return { ...baseHistoryState(), ...overrides };
}

function baseHistoryState(): ConversationHistoryReadState {
  return {
    conversationId: 'conversation',
    workspaceId: 'global',
    snapshotId: 'snapshot-1',
    hasMore: true,
    nextBeforeId: '5',
    pages: 1,
    loadingOlder: false,
    olderError: null,
    snapshotStale: false,
    presentationComplete: true,
    pendingDetailCount: 0,
    windowLimited: false,
    oldestMessageId: null,
    restore: 'ready',
    restoreError: null,
  };
}

function historyMessage(id: string, content: string, role: 'user' | 'assistant' = 'user') {
  return { id, role, content, timestamp: 1 } as ChatMessage;
}

function bindHistory(overrides: Partial<ConversationHistoryReadState> = {}) {
  useConversationStore.setState({
    activeId: 'conversation',
    history: pagedHistory(overrides),
  });
}

afterEach(() => {
  useConversationStore.setState({
    activeId: null,
    history: {
      conversationId: null,
      workspaceId: 'global',
      snapshotId: null,
      hasMore: false,
      nextBeforeId: null,
      pages: 0,
      loadingOlder: false,
      olderError: null,
      snapshotStale: false,
      presentationComplete: true,
      pendingDetailCount: 0,
      windowLimited: false,
      oldestMessageId: null,
      restore: 'idle',
      restoreError: null,
    },
  });
});

describe('历史分页呈现', () => {
  it('分页边界存在时提供向前加载，点击走真实分页动作', () => {
    const loadEarlierHistory = vi.fn().mockResolvedValue(true);
    useConversationStore.setState({ loadEarlierHistory });
    bindHistory();
    render(
      <ConversationTimeline
        messages={[historyMessage('newest', '最近一页')]}
        containerKey="conversation"
      />
    );
    fireEvent.click(screen.getByRole('button', { name: '加载更早消息' }));
    expect(loadEarlierHistory).toHaveBeenCalledTimes(1);
    expect(screen.queryByText('已到最早记录')).toBeNull();
  });

  it('读取旧页进行中显示进度，失败后可重试且不清空已装载正文', () => {
    const retryEarlierHistory = vi.fn().mockResolvedValue(true);
    useConversationStore.setState({ retryEarlierHistory });
    bindHistory({ loadingOlder: true });
    const { rerender } = render(
      <ConversationTimeline
        messages={[historyMessage('newest', '已装载正文')]}
        containerKey="conversation"
      />
    );
    expect(screen.getByText('正在读取更早消息…')).toBeDefined();
    expect(screen.getByText('已装载正文')).toBeDefined();
    expect(screen.queryByRole('button', { name: '加载更早消息' })).toBeNull();

    bindHistory({ olderError: '读取旧页失败', pages: 2 });
    rerender(
      <ConversationTimeline
        messages={[historyMessage('newest', '已装载正文')]}
        containerKey="conversation"
      />
    );
    expect(screen.getByText('读取更早消息失败：读取旧页失败')).toBeDefined();
    expect(screen.getByText('已装载正文')).toBeDefined();
    fireEvent.click(screen.getByRole('button', { name: '重试加载更早消息' }));
    expect(retryEarlierHistory).toHaveBeenCalledTimes(1);
  });

  it('快照失效时只提示重新打开会话，不提供使用旧游标的重试', () => {
    bindHistory({
      olderError: '历史快照已变化，请重新打开会话以继续读取',
      snapshotStale: true,
      hasMore: false,
      nextBeforeId: null,
      pages: 2,
    });
    render(
      <ConversationTimeline
        messages={[historyMessage('newest', '正文')]}
        containerKey="conversation"
      />
    );
    expect(screen.getByText('历史快照已变化，请重新打开会话以继续读取')).toBeDefined();
    expect(screen.queryByRole('button', { name: '重试加载更早消息' })).toBeNull();
    expect(screen.queryByRole('button', { name: '加载更早消息' })).toBeNull();
  });

  it('正文可读但模型恢复中或失败时分别呈现且不冒充可发送', () => {
    bindHistory({ restore: 'restoring', pages: 1 });
    const { rerender } = render(
      <ConversationTimeline
        messages={[historyMessage('m', '可读正文')]}
        containerKey="conversation"
      />
    );
    expect(screen.getByText('会话上下文恢复中：正文可读，暂不能发送')).toBeDefined();
    expect(screen.getByText('可读正文')).toBeDefined();

    bindHistory({ restore: 'failed', restoreError: '上下文缺失', pages: 1 });
    rerender(
      <ConversationTimeline
        messages={[historyMessage('m', '可读正文')]}
        containerKey="conversation"
      />
    );
    expect(
      screen.getByText('会话上下文恢复失败：仅可阅读，暂时不能发送（上下文缺失）')
    ).toBeDefined();
    expect(screen.getByText('可读正文')).toBeDefined();
  });

  it('局部页明确标注工具/子代理详情未加载，不报告为完整历史', () => {
    bindHistory({ presentationComplete: false, pendingDetailCount: 2 });
    render(
      <ConversationTimeline messages={[historyMessage('m', '正文')]} containerKey="conversation" />
    );
    expect(screen.getByText('部分工具或子代理详情尚未加载 · 2 项；不代表完整历史')).toBeDefined();
  });

  it('后端未提供分页边界时不显示分页控件（保持旧全量读取行为）', () => {
    useConversationStore.setState({
      activeId: 'conversation',
      history: {
        ...baseHistoryState(),
        snapshotId: null,
        pages: 1,
        hasMore: false,
        nextBeforeId: null,
        restore: 'ready',
      },
    });
    render(
      <ConversationTimeline messages={[historyMessage('m', '正文')]} containerKey="conversation" />
    );
    expect(screen.queryByText('已到最早记录')).toBeNull();
    expect(screen.queryByText('加载更早消息')).toBeNull();
  });

  it('到达最早记录与视图上限分别呈现', () => {
    bindHistory({ hasMore: false, nextBeforeId: null, pages: 3 });
    const { rerender } = render(
      <ConversationTimeline messages={[historyMessage('m', '正文')]} containerKey="conversation" />
    );
    expect(screen.getByText('已到最早记录')).toBeDefined();

    bindHistory({
      hasMore: false,
      nextBeforeId: null,
      pages: 20,
      windowLimited: true,
      olderError: '已达历史视图内存上限，停止继续向前读取',
    });
    rerender(
      <ConversationTimeline messages={[historyMessage('m', '正文')]} containerKey="conversation" />
    );
    expect(
      screen.getByText('已达历史视图内存上限，更早记录未继续装载；已加载页面保留')
    ).toBeDefined();
  });

  it('超预算正文显示未加载提示，读取成功后替换为完整正文', () => {
    const loadHistoryMessageContent = vi.fn().mockResolvedValue(true);
    useConversationStore.setState({ loadHistoryMessageContent });
    bindHistory({ pages: 1 });
    const oversized: ChatMessage = {
      ...historyMessage('oversized', ''),
      role: 'assistant',
      contentRef: { ref: 'content-1', bytes: '2048' },
      contentLoadState: 'unloaded',
    };
    const { rerender } = render(
      <ConversationTimeline messages={[oversized]} containerKey="conversation" />
    );
    expect(screen.getByText('正文未随历史页下发（2.0 KiB）')).toBeDefined();
    fireEvent.click(screen.getByRole('button', { name: '读取完整正文' }));
    expect(loadHistoryMessageContent).toHaveBeenCalledWith('oversized');

    rerender(
      <ConversationTimeline
        messages={[
          {
            ...oversized,
            content: '后端读回的完整正文',
            contentLoadState: 'loaded',
          },
        ]}
        containerKey="conversation"
      />
    );
    expect(screen.queryByText('正文未随历史页下发（2.0 KiB）')).toBeNull();
    expect(screen.getByText('后端读回的完整正文')).toBeDefined();
  });

  it('读取全文失败时保留引用并允许重试', () => {
    bindHistory({ pages: 1 });
    const failed: ChatMessage = {
      ...historyMessage('oversized', ''),
      role: 'assistant',
      contentRef: { ref: 'content-1', bytes: '1048576' },
      contentLoadState: 'failed',
    };
    render(<ConversationTimeline messages={[failed]} containerKey="conversation" />);
    expect(screen.getByText('正文未随历史页下发（1.0 MiB），读取失败')).toBeDefined();
    expect(screen.getByRole('button', { name: '重试读取完整正文' })).toBeDefined();
  });
});

it('向前插入旧页后按原消息位移补偿滚动位置', () => {
  const container = document.createElement('div');
  container.style.overflowY = 'auto';
  document.body.appendChild(container);
  const rect = (top: number) =>
    ({ top, bottom: top + 20, left: 0, right: 0, width: 100, height: 20, x: 0, y: top }) as DOMRect;
  const spy = vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockImplementation(function (
    this: HTMLElement
  ) {
    const id = this.dataset.historyMessageId;
    // 插入更早一页后锚点行整体下移 200px，模拟真实文档流位移。
    const prepended = container.querySelector('[data-history-message-id="older"]') !== null;
    if (id === 'anchor') return rect(prepended ? 320 : 120);
    if (id === 'older') return rect(80);
    return rect(0);
  });

  try {
    const { rerender } = render(
      <ConversationTimeline messages={[historyMessage('anchor', '锚点正文')]} containerKey="c" />,
      { container }
    );
    container.scrollTop = 0;
    rerender(
      <ConversationTimeline
        messages={[historyMessage('older', '更早正文'), historyMessage('anchor', '锚点正文')]}
        containerKey="c"
      />
    );
    // 锚点元素下移 200px，滚动容器补偿同样的位移，视线保持不动。
    expect(container.scrollTop).toBe(200);
    expect(screen.getByText('更早正文')).toBeDefined();
  } finally {
    spy.mockRestore();
    container.remove();
  }
});

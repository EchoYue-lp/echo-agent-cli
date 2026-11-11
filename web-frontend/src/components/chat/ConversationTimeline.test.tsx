// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { ChatMessage, NativeTurnSource } from '../../types/api';
import { useChatStore } from '../../stores/chatStore';
import { useTaskRuntimeStore } from '../../stores/taskRuntimeStore';
import { useSubagentRunStore } from '../../stores/subagentRunStore';
import { useToolExecutionStore } from '../../stores/toolExecutionStore';
import { ConversationTimeline } from './ConversationTimeline';
import { NativeMessageTimeline } from './NativeMessageTimeline';
import { conversationTimeline } from '../../lib/conversationTimeline';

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
    expect(screen.getByText('最终报告')).toBeDefined();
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
          task_id: null,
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
          task_id: null,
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

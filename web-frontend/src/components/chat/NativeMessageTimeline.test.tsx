import { ConversationTimeline } from './ConversationTimeline';
// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

vi.hoisted(() => {
  Object.defineProperty(window, 'matchMedia', {
    configurable: true,
    value: () => ({ matches: false }),
  });
});
import { useChatStore } from '../../stores/chatStore';
import { useTaskRuntimeStore } from '../../stores/taskRuntimeStore';
import { useSubagentRunStore } from '../../stores/subagentRunStore';
import { useToolExecutionStore } from '../../stores/toolExecutionStore';
import type { AssistantMessageBlock, ChatMessage, HitlRequestIdentity } from '../../types/api';
import { MessageBubble } from './MessageBubble';
import { NativeMessageTimeline } from './NativeMessageTimeline';
import { chatMessagesToSaved } from '../../stores/conversationStore';
import { presentationRecordFromEnvelope } from '../../lib/nativePresentation';

function block(
  block_id: string,
  phase: AssistantMessageBlock['phase'],
  delta: string,
  sequence: number,
  complete = true
): AssistantMessageBlock {
  return {
    block_id,
    request_id: 'request',
    sequence,
    phase,
    delta,
    complete,
    provider: 'fixture',
    reasoning: null,
  };
}

describe('原生消息时间线', () => {
  beforeEach(() => {
    useChatStore.getState().clearMessages();
    useTaskRuntimeStore.getState().reset();
    useSubagentRunStore.getState().clear();
    useToolExecutionStore.getState().clear();
    useChatStore.getState().startAssistantMessage('native');
  });
  afterEach(cleanup);

  it('正文、工具和后续正文按原序显示，Reasoning 独立折叠', () => {
    const store = useChatStore.getState();
    store.appendAssistantBlock('native', block('r', 'reasoning', '原生思考摘要', 0));
    store.appendAssistantBlock('native', block('a', 'commentary', '先检查文件。', 1));
    store.recordToolStart('native', 'tool-1');
    store.appendAssistantBlock('native', block('b', 'partial_answer', '发现配置冲突。', 2));
    const message = useChatStore.getState().messages.at(-1);
    if (!message) throw new Error('missing assistant');
    const { container } = render(<MessageBubble message={message} />);
    for (const button of screen.getAllByRole('button', { name: '展开中间过程' }))
      fireEvent.click(button);
    const text = container.textContent ?? '';
    expect(text.indexOf('先检查文件。')).toBeLessThan(text.indexOf('详情未恢复'));
    expect(text.indexOf('详情未恢复')).toBeLessThan(text.indexOf('发现配置冲突。'));
    // 行内先显示公开预览，完整原文默认收起；展开后同一文本出现两处。
    expect(screen.getByText('原生思考摘要')).toBeTruthy();
    expect(screen.queryByRole('button', { name: '折叠思考' })).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: '展开思考' }));
    expect(screen.getAllByText('原生思考摘要')).toHaveLength(2);
    expect(message.content).toBe('');
    expect(message.isStreaming).toBe(true);
  });

  it('没有父执行见证的计划提交在同root续接中只显示一次运行活动', () => {
    const message: ChatMessage = {
      id: 'task-revision-message',
      role: 'assistant',
      content: '',
      timestamp: 1,
      turnSource: {
        workspace_id: 'w',
        conversation_id: 'c',
        root_turn_id: 't',
        turn_id: 't',
        execution_id: 'e',
      },
      assistantBlocks: [
        {
          block: {
            block_id: 'body',
            request_id: 'r',
            sequence: 0,
            phase: 'commentary',
            delta: '提交后继续',
            complete: true,
            provider: null,
            reasoning: null,
          },
          content: '提交后继续',
          journal_source: { stream_id: 'stream', sequence: 2 },
        },
      ],
      executionSteps: [{ type: 'assistant', index: 0 }],
      presentationRecords: [
        {
          cursor: { stream_id: 'stream', sequence: 1 },
          event_id: 'revision-event',
          content_hash: 'hash',
          timestamp: '2026-01-01T00:00:00Z',
          scope: {
            workspace_id: 'w',
            conversation_id: 'c',
            root_turn_id: 't',
            turn_id: 't',
            message_id: 't',
          },
          payload: {
            kind: 'task_revision',
            data: {
              event: {
                workspace_id: 'w',
                conversation_id: 'c',
                run_id: 'run-1',
                scope: 'run',
                task_id: null,
                subagent_run_id: null,
                event: 'plan_revision_committed',
                agent: null,
                payload: { revision: 2, task_count: 6 },
                framework_event: null,
              },
            },
          },
        },
      ],
    };
    const continuation: ChatMessage = {
      ...message,
      id: 'continuation',
      turnSource: {
        ...message.turnSource!,
        turn_id: 'continuation',
        execution_id: 'next-execution',
      },
    };
    render(<ConversationTimeline messages={[message, continuation]} containerKey="original" />);
    expect(screen.getAllByText('计划已提交 · 第 2 版，共 6 项')).toHaveLength(1);
    expect(screen.getByLabelText('任务运行活动 · 轮次位置未记录')).toBeTruthy();
  });

  it('真实人工请求成为提问行，只在原队列仍存在时可打开原弹窗', () => {
    const identity: HitlRequestIdentity = {
      request_id: 'req-1',
      response_target: 'target-1',
      scope: {
        workspace_id: 'w',
        host_generation: 'g',
        conversation_id: 'c',
        root_turn_id: 't',
        turn_id: 't',
      },
      kind: 'input',
    };
    useChatStore.getState().enqueueHitlRequest({
      kind: 'input',
      identity,
      requestId: 'req-1',
      prompt: '是否保留旧配置？',
    });
    const message: ChatMessage = {
      id: 'question-message',
      role: 'assistant',
      content: '',
      timestamp: 1,
      turnSource: {
        workspace_id: 'w',
        conversation_id: 'c',
        root_turn_id: 't',
        turn_id: 't',
        execution_id: 'e',
      },
      assistantBlocks: [
        {
          block: {
            block_id: 'body',
            request_id: 'r',
            sequence: 0,
            phase: 'commentary',
            delta: '等待你的决定',
            complete: true,
            provider: null,
            reasoning: null,
          },
          content: '等待你的决定',
          journal_source: { stream_id: 'stream', sequence: 3 },
        },
      ],
      executionSteps: [{ type: 'assistant', index: 0 }],
      presentationRecords: [
        {
          cursor: { stream_id: 'stream', sequence: 2 },
          event_id: 'question-event',
          content_hash: 'hash',
          timestamp: '2026-01-01T00:00:00Z',
          scope: {
            workspace_id: 'w',
            conversation_id: 'c',
            root_turn_id: 't',
            turn_id: 't',
            message_id: 't',
          },
          payload: {
            kind: 'question_request',
            data: { request_id: 'req-1', identity, prompt: '是否保留旧配置？' },
          },
        },
      ],
    };
    expect(useChatStore.getState().pendingHitlRequests).toHaveLength(1);
    render(<NativeMessageTimeline message={message} />);
    expect(screen.getByText('补充信息 · 是否保留旧配置？')).toBeTruthy();
    expect(screen.getByText('等待你回答')).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: /补充信息/ }));
    expect(useChatStore.getState().focusedHitlIdentity).toEqual(identity);
  });

  it.each([
    [undefined, '请求已结束 · 结果未记录'],
    ['approved', '已批准'],
    ['rejected', '已拒绝'],
    ['cancelled', '已取消'],
    ['timed_out', '已超时'],
    ['unavailable', '请求未完成'],
  ] as const)('请求释放后按原记录显示结果：%s', (outcome, label) => {
    const identity: HitlRequestIdentity = {
      request_id: 'req-2',
      response_target: 'target-2',
      scope: {
        workspace_id: 'w',
        host_generation: 'g',
        conversation_id: 'c',
        root_turn_id: 't',
        turn_id: 't',
      },
      kind: 'approval',
    };
    const message: ChatMessage = {
      id: 'released-question',
      role: 'assistant',
      content: '',
      timestamp: 1,
      turnSource: {
        workspace_id: 'w',
        conversation_id: 'c',
        root_turn_id: 't',
        turn_id: 't',
        execution_id: 'e',
      },
      assistantBlocks: [
        {
          block: {
            block_id: 'body',
            request_id: 'r',
            sequence: 0,
            phase: 'commentary',
            delta: '已结束等待',
            complete: true,
            provider: null,
            reasoning: null,
          },
          content: '已结束等待',
          journal_source: { stream_id: 'stream', sequence: 6 },
        },
      ],
      executionSteps: [{ type: 'assistant', index: 0 }],
      presentationRecords: [
        {
          cursor: { stream_id: 'stream', sequence: 2 },
          event_id: 'question-request',
          content_hash: 'hash',
          timestamp: '2026-01-01T00:00:00Z',
          scope: {
            workspace_id: 'w',
            conversation_id: 'c',
            root_turn_id: 't',
            turn_id: 't',
            message_id: 't',
          },
          payload: {
            kind: 'question_request',
            data: { request_id: 'req-2', identity, prompt: '是否执行破坏性命令？' },
          },
        },
        ...[undefined, outcome, undefined].map((value, index) => ({
          cursor: { stream_id: 'stream', sequence: index + 3 },
          event_id: `question-released-${index}`,
          content_hash: 'hash',
          timestamp: '2026-01-01T00:00:00Z',
          scope: {
            workspace_id: 'w',
            conversation_id: 'c',
            root_turn_id: 't',
            turn_id: 't',
            message_id: 't',
          },
          payload: {
            kind: 'question_released' as const,
            data: { identity, ...(value ? { outcome: value } : {}) },
          },
        })),
      ],
    };
    if (outcome === 'approved') {
      const cold = message.presentationRecords?.find(
        (record) => record.payload.kind === 'question_request'
      );
      if (!cold || cold.payload.kind !== 'question_request')
        throw new Error('missing cold request');
      cold.payload.data.prompt = `\uFEFF${'🙂'.repeat(499)}…`;
      const live = presentationRecordFromEnvelope({
        schema_version: 1,
        event_id: 'live-question',
        content_hash: 'live-hash',
        stream_id: 'stream',
        sequence: 1,
        timestamp: '2026-01-01T00:00:00Z',
        workspace_id: 'w',
        conversation_id: 'c',
        root_turn_id: 't',
        turn_id: 't',
        message_id: 't',
        payload: {
          source: 'approval_request',
          event: {
            request_id: identity.request_id,
            identity,
            tool_name: 'shell',
            args: {},
            prompt: `\u0085  \uFEFF${'🙂'.repeat(501)}  \u0085`,
          },
        },
      });
      if (!live || live.payload.kind !== 'question_request')
        throw new Error('missing live request');
      expect(live.payload.data.prompt).toBe(cold.payload.data.prompt);
      expect([...live.payload.data.prompt]).toHaveLength(501);
      message.presentationRecords?.push(live);
    }
    const { rerender } = render(<NativeMessageTimeline message={message} />);
    fireEvent.click(screen.getByRole('button', { name: '展开中间过程' }));
    expect(screen.getAllByText(/^操作确认 · /)).toHaveLength(1);
    if (outcome !== 'approved')
      expect(screen.getByText('操作确认 · 是否执行破坏性命令？')).toBeTruthy();
    expect(screen.getByText(label)).toBeTruthy();
    expect(screen.queryByText('已回答')).toBeNull();
    if (outcome !== 'approved') expect(screen.queryByText('已批准')).toBeNull();
    if (outcome === 'approved') {
      const release = message.presentationRecords?.find(
        (record) => record.payload.kind === 'question_released'
      );
      if (!release || release.payload.kind !== 'question_released')
        throw new Error('missing release fixture');
      rerender(
        <NativeMessageTimeline
          message={{
            ...message,
            presentationRecords: [
              ...(message.presentationRecords ?? []),
              {
                ...release,
                event_id: 'conflicting-outcome',
                cursor: { stream_id: 'stream', sequence: 7 },
                payload: { kind: 'question_released', data: { identity, outcome: 'rejected' } },
              },
            ],
          }}
        />
      );
      expect(screen.getByText('请求结果冲突')).toBeTruthy();
      expect(screen.queryByText('已批准')).toBeNull();
    }
  });

  it('候选块即便 complete 也不公开最终正文或赋予分叉资格', () => {
    const store = useChatStore.getState();
    store.appendAssistantBlock('native', block('candidate', 'final_answer', '尚未校验的候选', 0));
    store.settleAssistantMessage('native');
    const message = useChatStore.getState().messages.at(-1);
    if (!message) throw new Error('missing assistant');
    const { rerender } = render(<MessageBubble message={message} onFork={vi.fn()} />);
    expect(screen.queryByText('尚未校验的候选')).toBeNull();
    expect(screen.queryByRole('button', { name: '分叉会话' })).toBeNull();
    store.applyFinalAnswer('native', '运行时确认后的最终回答');
    const confirmed = useChatStore.getState().messages.at(-1);
    if (!confirmed) throw new Error('missing confirmed assistant');
    rerender(<MessageBubble message={confirmed} onFork={vi.fn()} />);
    expect(screen.queryByText('尚未校验的候选')).toBeNull();
    expect(screen.getByText('运行时确认后的最终回答')).toBeTruthy();
    expect(screen.getByRole('button', { name: '分叉会话' })).toBeTruthy();
  });

  it('增量身份不混请求，完成后拒绝迟到增量，序列与原始字段无损进入 UI DTO', () => {
    const store = useChatStore.getState();
    store.appendAssistantBlock('native', block('same', 'commentary', '开始', 4, false));
    store.appendAssistantBlock('native', block('same', 'commentary', '继续', 4));
    store.appendAssistantBlock('native', block('same', 'commentary', '迟到', 4));
    store.appendAssistantBlock('native', {
      ...block('same', 'unknown', '另一请求', 0),
      request_id: 'other',
    });
    const message = useChatStore.getState().messages.at(-1);
    expect(message?.assistantBlocks?.map((view) => view.content)).toEqual(['开始继续', '另一请求']);
    const saved = chatMessagesToSaved(useChatStore.getState().messages).at(0);
    expect(saved?.assistant_blocks).toEqual(message?.assistantBlocks);
    expect(saved?.execution_steps).toEqual([
      { type: 'assistant', index: 0 },
      { type: 'assistant', index: 1 },
    ]);
    // DTO 往返证明不等同于后端持久化资格；后端仍须消费 canonical 来源。
  });

  it('最终发布幂等且拒绝空内容，不用后续冲突回答改写已发布正文', () => {
    const store = useChatStore.getState();
    store.applyFinalAnswer('native', '');
    expect(useChatStore.getState().messages.at(-1)?.finalAnswerConfirmed).not.toBe(true);
    store.applyFinalAnswer('native', '最终报告');
    store.applyFinalAnswer('native', '冲突报告');
    expect(useChatStore.getState().messages.at(-1)?.content).toBe('最终报告');
  });

  it('首块前失败不会开放分叉，只有隐藏候选时不留下空壳', () => {
    const store = useChatStore.getState();
    store.projectAssistantError('native', '首请求失败');
    store.settleAssistantMessage('native');
    const failed = useChatStore.getState().messages.at(-1);
    if (!failed) throw new Error('missing failed assistant');
    const { rerender, container } = render(<MessageBubble message={failed} onFork={vi.fn()} />);
    expect(screen.queryByRole('button', { name: '分叉会话' })).toBeNull();
    rerender(
      <MessageBubble
        message={{
          ...failed,
          content: '',
          assistantBlocks: [
            { block: block('candidate', 'final_answer', '未通过', 0), content: '未通过' },
          ],
        }}
      />
    );
    expect(screen.getByRole('alert').textContent).toContain('首请求失败');
    rerender(
      <MessageBubble
        message={{
          ...failed,
          content: '',
          failureNotice: undefined,
          assistantBlocks: [
            { block: block('candidate', 'final_answer', '未通过', 0), content: '未通过' },
          ],
        }}
      />
    );
    expect(container.childElementCount).toBe(0);
  });

  it('工具前typed Reasoning空delta逐项成行并仅呈现thinking和公开summary，Unknown保普通正文', () => {
    const signed = {
      ...block('mixed-original-reasoning-0', 'reasoning', '', 0),
      request_id: 'resource-chain-request-1',
      reasoning: { type: 'signed', thinking: '原签名推理🙂', signature: 'native-copy-signature' },
    };
    const redacted = {
      ...block('mixed-original-reasoning-1', 'reasoning', '', 1),
      request_id: 'resource-chain-request-1',
      reasoning: { type: 'redacted', data: 'native-copy-redacted' },
    };
    const opaque = {
      ...block('mixed-original-reasoning-2', 'reasoning', '', 2),
      request_id: 'resource-chain-request-1',
      reasoning: {
        type: 'opaque',
        provider: 'responses',
        id: 'native-copy-opaque',
        data: 'native-copy-encrypted',
        summary: ['native-copy-summary'],
      },
    };
    const body = {
      ...block(
        'mixed-original-unknown-body',
        'unknown',
        '先读取原文件与附件，再确认工具返回的完整结果。',
        3
      ),
      request_id: 'resource-chain-request-1',
    };
    const message = {
      id: 'mixed-cold-history',
      timestamp: 0,
      role: 'assistant' as const,
      content: '',
      finalAnswerConfirmed: false,
      isStreaming: false,
      assistantBlocks: [signed, redacted, opaque, body].map((native) => ({
        block: native,
        content: native.delta,
      })),
      executionSteps: [
        { type: 'assistant' as const, index: 0 },
        { type: 'assistant' as const, index: 1 },
        { type: 'assistant' as const, index: 2 },
        { type: 'assistant' as const, index: 3 },
        { type: 'tool' as const, callId: 'resource-chain-call' },
      ],
    };
    const original = JSON.stringify(message);
    const { container } = render(<NativeMessageTimeline message={message} />);
    expect(screen.getByText(body.delta)).toBeTruthy();
    // 两个公开 Reasoning 各自成行：行内只有 96 字预览，完整原文默认收起。
    for (const button of screen.getAllByRole('button', { name: '展开中间过程' }))
      fireEvent.click(button);
    expect(screen.getByText('原签名推理🙂')).toBeTruthy();
    expect(screen.getByText('native-copy-summary')).toBeTruthy();
    const foldButtons = screen.getAllByRole('button', { name: /^展开思考/ });
    expect(foldButtons).toHaveLength(2);
    for (const button of foldButtons) fireEvent.click(button);
    expect(screen.getAllByText('原签名推理🙂')).toHaveLength(2);
    expect(screen.getAllByText('native-copy-summary')).toHaveLength(2);
    expect(screen.queryByText('native-copy-signature')).toBeNull();
    expect(screen.queryByText('native-copy-redacted')).toBeNull();
    expect(screen.queryByText('native-copy-encrypted')).toBeNull();
    expect(screen.queryByText('native-copy-opaque')).toBeNull();
    const displayed = container.textContent ?? '';
    for (const privateValue of [
      'native-copy-signature',
      'native-copy-redacted',
      'native-copy-encrypted',
      'native-copy-opaque',
    ]) {
      expect(displayed).not.toContain(privateValue);
    }
    expect(displayed.indexOf('原签名推理🙂')).toBeLessThan(displayed.indexOf(body.delta));
    expect(displayed.indexOf('native-copy-summary')).toBeLessThan(displayed.indexOf(body.delta));
    expect(displayed.indexOf(body.delta)).toBeLessThan(displayed.indexOf('详情未恢复'));
    expect(JSON.stringify(message)).toBe(original);
    expect(message.assistantBlocks.map((view) => view.block.phase)).toEqual([
      'reasoning',
      'reasoning',
      'reasoning',
      'unknown',
    ]);
    expect(message.finalAnswerConfirmed).toBe(false);
  });
});

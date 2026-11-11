import { renderToStaticMarkup } from 'react-dom/server';
import { beforeEach, describe, expect, it } from 'vitest';
import { useSubagentRunStore } from '../../stores/subagentRunStore';
import type { ChatMessage } from '../../types/api';
import { MessageBubble } from './MessageBubble';

describe('MessageBubble completed execution', () => {
  beforeEach(() => {
    useSubagentRunStore.getState().clear();
  });

  it('keeps native Reasoning collapsed before the confirmed final result', () => {
    const message: ChatMessage = {
      id: 'assistant-finished',
      role: 'assistant',
      content: '最终结果正文',
      timestamp: 1,
      isStreaming: false,
      assistantBlocks: [
        {
          block: {
            block_id: 'reason',
            request_id: 'native-request',
            sequence: 0,
            phase: 'reasoning',
            delta: '不应默认展开的思考',
            complete: true,
            provider: null,
            reasoning: null,
          },
          content: '不应默认展开的思考',
        },
      ],
      executionSteps: [
        { type: 'assistant', index: 0 },
        { type: 'tool', callId: 'task-execute-call' },
      ],
    };
    useSubagentRunStore.getState().ingest({
      kind: 'subagent',
      workspace_id: 'workspace-1',
      conversation_id: 'conversation-1',
      subagent_run_id: 'task-1:1:1',
      run_id: 'run-1',
      task_id: 'task-1',
      agent: 'explorer',
      event: 'completed',
      message_id: message.id,
      summary: '不应默认展开的 Subagent 结果',
    });

    const markup = renderToStaticMarkup(<MessageBubble message={message} />);

    // 最终正文未确认发布时，思考行保持收起，只显示公开原文预览。
    expect(markup).toContain('aria-label="展开思考"');
    expect(markup).not.toContain('aria-label="折叠思考"');
    expect(markup).toContain('不应默认展开的思考');
    expect(markup).toContain('最终结果正文');
    expect(markup).not.toContain('不应默认展开的 Subagent 结果');
  });

  it('labels an internal Agent instruction instead of presenting it as user-authored', () => {
    const message: ChatMessage = {
      id: 'internal-agent-message',
      role: 'user',
      content: '检查这个替代方案',
      internalAgent: true,
      timestamp: 1,
    };

    const markup = renderToStaticMarkup(<MessageBubble message={message} />);

    expect(markup).toContain('Agent 内部消息');
    expect(markup).toContain('检查这个替代方案');
    expect(markup).not.toContain('aria-label="编辑"');
  });
});

// @vitest-environment jsdom
import { act, cleanup, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
vi.hoisted(() =>
  Object.defineProperty(window, 'matchMedia', {
    configurable: true,
    value: () => ({ matches: false }),
  })
);
import { useChatPreviewStore } from '../../stores/chatPreviewStore';
import { useWorkspaceStore } from '../../stores/workspaceStore';
import { useConversationStore } from '../../stores/conversationStore';
import { useChatStore } from '../../stores/chatStore';
import { useTaskRuntimeStore } from '../../stores/taskRuntimeStore';
import { useSubagentRunStore } from '../../stores/subagentRunStore';
import { useToolExecutionStore } from '../../stores/toolExecutionStore';
import {
  previewBegin,
  previewText,
  previewOwner,
  previewCanonical,
} from '../../testing/chatPreviewFixture';
import { MessageBubble } from './MessageBubble';
import { ConversationTimeline } from './ConversationTimeline';
import { AssistantPreview } from './AssistantPreview';
import type { ChatMessage } from '../../types/api';

const message: ChatMessage = {
  id: previewOwner.message_id,
  role: 'assistant',
  content: '',
  timestamp: 1,
  isStreaming: true,
};
beforeEach(() => {
  useChatPreviewStore.setState(useChatPreviewStore.getInitialState(), true);
  useChatStore.getState().clearMessages();
  useTaskRuntimeStore.getState().reset();
  useSubagentRunStore.getState().clear();
  useToolExecutionStore.getState().clear();
  useWorkspaceStore.setState({ current: null, isLoading: false });
  useConversationStore.setState({ workspaceId: 'global', activeId: previewOwner.conversation_id });
  useChatPreviewStore.getState().arm(previewOwner);
  useChatPreviewStore.getState().accept(previewBegin());
});
afterEach(cleanup);

describe('temporary assistant preview rendering', () => {
  it('shows an owned pending-dispatch preview even while canonical assistant-row creation is blocked', () => {
    render(<ConversationTimeline messages={[]} containerKey="pending-dispatch" />);
    act(() => {
      useChatPreviewStore.getState().accept(previewText());
    });
    expect(screen.getByText('临时中文🙂')).toBeTruthy();
    expect(useChatStore.getState().messages).toEqual([]);
  });

  it('renders a plain temporary response in the real MessageBubble before canonical content exists', () => {
    render(<MessageBubble message={message} />);
    expect(screen.queryByText('临时中文🙂')).toBeNull();
    act(() => {
      useChatPreviewStore.getState().accept(previewText());
    });
    expect(screen.getByText('临时中文🙂')).toBeTruthy();
    expect(screen.getByText('生成中 · 尚未确认')).toBeTruthy();
    expect(message.content).toBe('');
    expect(message.finalAnswerConfirmed).toBeUndefined();
    expect(screen.queryByRole('button', { name: '复制' })).toBeNull();
    act(() => useChatPreviewStore.getState().canonical(previewCanonical()));
    expect(screen.queryByText('临时中文🙂')).toBeNull();
  });

  it('renders only once in the original native turn group, outside persisted native blocks', () => {
    const native: ChatMessage = {
      ...message,
      turnSource: {
        workspace_id: 'global',
        conversation_id: previewOwner.conversation_id,
        root_turn_id: previewOwner.message_id,
        turn_id: previewOwner.turn_id,
        execution_id: 'execution-original',
      },
    };
    useChatPreviewStore.getState().accept(previewText());
    render(<ConversationTimeline messages={[native]} containerKey="original" />);
    expect(screen.getAllByText('临时中文🙂')).toHaveLength(1);
    expect(screen.getAllByLabelText('正在生成的临时回复')).toHaveLength(1);
    expect(native.assistantBlocks).toBeUndefined();
  });

  it('never turns typed plaintext into HTML or Markdown actions', () => {
    useChatPreviewStore.getState().accept(previewText('<img src=x onerror=alert(1)> **plain**'));
    const view = render(<AssistantPreview messageIds={[message.id]} />);
    expect(view.container.querySelector('img')).toBeNull();
    expect(view.container.querySelector('strong')).toBeNull();
    expect(screen.getByText('<img src=x onerror=alert(1)> **plain**')).toBeTruthy();
  });

  it('hides immediately when the selected conversation changes even before listener cleanup', () => {
    useChatPreviewStore.getState().accept(previewText());
    render(<AssistantPreview messageIds={[message.id]} />);
    expect(screen.getByText('临时中文🙂')).toBeTruthy();
    act(() => useConversationStore.setState({ activeId: 'other-conversation' }));
    expect(screen.queryByText('临时中文🙂')).toBeNull();
  });
});

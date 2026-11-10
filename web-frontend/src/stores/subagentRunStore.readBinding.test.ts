import { beforeEach, describe, expect, it } from 'vitest';
import {
  readInputForScope,
  useSubagentRunStore,
  type SubagentReadBinding,
} from './subagentRunStore';

const binding: SubagentReadBinding = {
  workspaceId: 'ws',
  workspaceGeneration: 'gen-1',
  conversationId: 'conv-1',
  status: 'incomplete',
  reasons: ['展示补充只包含事件前缀'],
};

describe('子智能体读取绑定', () => {
  beforeEach(() => {
    useSubagentRunStore.setState({ runs: {}, readBinding: null });
  });

  it('未读到绑定或范围不一致时退化为加载中', () => {
    expect(
      readInputForScope(null, {
        workspaceId: 'ws',
        workspaceGeneration: 'gen-1',
        conversationId: 'conv-1',
      }).status
    ).toBe('loading');
    expect(
      readInputForScope(binding, {
        workspaceId: 'ws',
        workspaceGeneration: 'gen-2',
        conversationId: 'conv-1',
      }).status
    ).toBe('loading');
    expect(
      readInputForScope(binding, {
        workspaceId: 'ws',
        workspaceGeneration: 'gen-1',
        conversationId: null,
      }).status
    ).toBe('loading');
  });

  it('范围一致时原样返回完整性原因', () => {
    expect(
      readInputForScope(binding, {
        workspaceId: 'ws',
        workspaceGeneration: 'gen-1',
        conversationId: 'conv-1',
      })
    ).toEqual({ status: 'incomplete', reasons: ['展示补充只包含事件前缀'] });
  });

  it('切换会话时 clear 同时丢弃集合与绑定', () => {
    useSubagentRunStore.getState().setReadBinding(binding);
    expect(useSubagentRunStore.getState().readBinding).toEqual(binding);
    useSubagentRunStore.getState().clear();
    expect(useSubagentRunStore.getState().readBinding).toBeNull();
    expect(useSubagentRunStore.getState().runs).toEqual({});
  });
});

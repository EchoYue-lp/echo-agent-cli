import { beforeEach, describe, expect, it } from 'vitest';
import {
  readInputForScope,
  ingestSubagentExecEvent,
  useSubagentRunStore,
  type SubagentReadBinding,
} from './subagentRunStore';
import { subagentHeaderLabel, summarizeSubagents } from '../lib/conversationRuntimePresentation';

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

  it('事件明细超过上限后仍保留当前读取批次的缺口', () => {
    const scope = {
      workspaceId: 'ws',
      workspaceGeneration: 'gen-1',
      conversationId: 'conv-1',
    };
    useSubagentRunStore.getState().setReadBinding({ ...scope, status: 'complete', reasons: [] });
    const event = {
      kind: 'subagent' as const,
      run_id: 'run-1',
      subagent_run_id: 'child-1',
      workspace_id: 'ws',
      conversation_id: 'conv-1',
      agent: 'explorer',
    };
    useSubagentRunStore.getState().ingest({ ...event, event: 'subagent_stream_gap' });
    for (let index = 0; index < 301; index += 1)
      useSubagentRunStore.getState().ingest({ ...event, event: 'isolation_observed' });
    const state = useSubagentRunStore.getState();
    const records = Object.values(state.runs);
    expect(records[0]?.events.some((entry) => entry.event === 'subagent_stream_gap')).toBe(false);
    const summary = summarizeSubagents(records, scope, readInputForScope(state.readBinding, scope));
    expect(subagentHeaderLabel(summary)).toBe('子智能体状态不完整');
    expect(summary.precise).toBe(false);
  });

  it('先恢复任务终态再补日志缺口时保留终态并提示不完整', () => {
    const scope = {
      workspaceId: 'ws',
      workspaceGeneration: 'gen-1',
      conversationId: 'conv-1',
    };
    useSubagentRunStore.getState().setReadBinding({ ...scope, status: 'complete', reasons: [] });
    useSubagentRunStore.getState().ingest({
      kind: 'subagent',
      run_id: 'run-1',
      subagent_run_id: 'child-1',
      workspace_id: 'ws',
      conversation_id: 'conv-1',
      agent: 'explorer',
      event: 'completed',
      summary: '持久化任务快照中的结果',
    });
    ingestSubagentExecEvent(
      {
        workspace_id: 'ws',
        conversation_id: 'conv-1',
        run_id: 'run-1',
        scope: 'subagent',
        task_id: null,
        subagent_run_id: 'child-1',
        event: 'subagent_stream_gap',
        agent: 'explorer',
        payload: { stream_id: 'framework-stream', requested_after: 0, available_from: 10 },
        framework_event: null,
      },
      {
        event_id: 'gap-1',
        stream_id: 'chat-stream',
        sequence: 11,
        timestamp: '2026-11-10T08:00:00Z',
      }
    );
    const state = useSubagentRunStore.getState();
    const records = Object.values(state.runs);
    expect(records[0]?.status).toBe('completed');
    const summary = summarizeSubagents(records, scope, readInputForScope(state.readBinding, scope));
    expect(subagentHeaderLabel(summary)).toBe('子智能体状态不完整');
    expect(summary.running).toBe(0);
  });
});

import { beforeEach, describe, expect, it } from 'vitest';
import type { ExecEvent, SubagentEventMetadata } from '../generated';
import {
  ingestSubagentExecEvent,
  subagentRunStoreKey,
  subagentExecutionEventFromWire,
  useSubagentRunStore,
} from './subagentRunStore';

function metadata(sequence = 1): SubagentEventMetadata {
  return {
    schema_version: 1,
    event_id: `event-${sequence}`,
    content_hash: `hash-${sequence}`,
    sequence,
    stream_id: 'child-stream',
    turn_id: 'parent-turn',
    message_id: 'parent-message',
    execution_id: 'child-execution',
    parent_event_id: 'parent-tool-event',
    timestamp: '2026-11-16T10:00:00Z',
    parent_agent: 'Echo',
    agent_name: 'explorer',
    parent_execution_id: 'parent-execution',
    agent_path: 'root/explorer',

    agent_session_id: 'stable-child-session',
    child_conversation_id: 'child-conversation',
    child_turn_id: 'actual-child-turn',
    child_message_id: 'actual-child-message',
  };
}
function started(): ExecEvent {
  return {
    workspace_id: 'workspace',
    conversation_id: 'parent-conversation',
    run_id: 'parent-run',
    scope: 'subagent',
    execution_id: 'child-execution',

    event: 'started',
    agent: 'explorer',
    payload: { task: '先等待子会话HITL' },
    framework_event: metadata(),
  };
}
const key = subagentRunStoreKey('parent-run', 'child-execution');
beforeEach(() => useSubagentRunStore.getState().clear());
describe('child HITL target projection', () => {
  it('captures real child target on DispatchStarted before the agent_tool result or terminal event', () => {
    ingestSubagentExecEvent(started());
    const run = useSubagentRunStore.getState().runs[key];
    expect(run).toMatchObject({
      status: 'running',
      conversationId: 'parent-conversation',
      agentSessionId: 'stable-child-session',
      childConversationId: 'child-conversation',
      childTurnId: 'actual-child-turn',
      childMessageId: 'actual-child-message',
    });
    expect(run?.outcome).toBeUndefined();
    expect(run).not.toHaveProperty('taskId');
  });
  it('routes the notification by its parent address and retains the child native owner', () => {
    const event = started();
    event.event = 'note';
    event.payload = {
      kind: 'native_agent_event',
      agent_envelope: {
        schema_version: 1,
        event_id: 'child-native-event',
        content_hash: 'child-native-hash',
        sequence: 7,
        stream_id: 'child-stream',
        conversation_id: 'child-conversation',
        run_id: 'parent-run',
        turn_id: 'actual-child-turn',
        message_id: 'actual-child-message',
        execution_id: 'child-execution',
        parent_event_id: 'parent-tool-event',
        timestamp: '2026-11-16T10:00:01Z',
        payload: { type: 'cancelled' },
      },
    };
    const projected = subagentExecutionEventFromWire(event);
    expect(projected?.conversation_id).toBe('parent-conversation');
    expect(projected?.framework_event?.child_conversation_id).toBe('child-conversation');
    expect(projected?.agent_envelope?.conversation_id).toBe('child-conversation');
  });
  it('restores the target from canonical lifecycle replay without borrowing the parent conversation', () => {
    const ev = started();
    ingestSubagentExecEvent(ev, {
      event_id: 'canonical-event',
      stream_id: 'parent-journal',
      sequence: '1',
      timestamp: '2026-11-16T10:00:00Z',
    });
    expect(useSubagentRunStore.getState().runs[key]?.childConversationId).toBe(
      'child-conversation'
    );
  });
  it('does not invent missing child coordinates or accept metadata for another execution', () => {
    const ev = started();
    ev.framework_event = { ...metadata(), child_turn_id: null };
    ingestSubagentExecEvent(ev);
    expect(useSubagentRunStore.getState().runs[key]?.childConversationId).toBeUndefined();
    useSubagentRunStore.getState().clear();
    ev.framework_event = { ...metadata(), execution_id: 'another-execution' };
    ingestSubagentExecEvent(ev);
    expect(useSubagentRunStore.getState().runs[key]?.agentSessionId).toBeUndefined();
  });
  it('retires a conflicting target instead of directing an existing card at a new child', () => {
    ingestSubagentExecEvent(started());
    const ev = started();
    ev.framework_event = { ...metadata(2), child_conversation_id: 'replaced-child' };
    ingestSubagentExecEvent(ev);
    expect(useSubagentRunStore.getState().runs[key]).toMatchObject({
      childTargetConflict: true,
      childConversationId: 'child-conversation',
    });
  });
});

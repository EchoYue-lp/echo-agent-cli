import { expect, it } from 'vitest';
import { bindToolExecutionScope, toolExecutionScope } from './toolExecutionScope';
import type { ToolExecution } from '../types/api';

const summary: ToolExecution = {
  id: 'original-detail',
  detail_ref: 'original-detail',
  database_id: 'original-database',
  workspace_id: 'original-workspace',
  conversation_id: 'original-conversation',
  owner: { kind: 'chat', message_id: 'original-message' },
  call_id: 'original-call',
  name: 'shell',
  args_preview: '',
  status: 'succeeded',
  started_at: 1,
};
const scope = {
  workspaceId: 'original-workspace',
  workspaceGeneration: 'captured-original-generation',
};
it('requires the actual database receipt and captured page generation before exposing canonical details', () => {
  expect(toolExecutionScope(summary)).toBeUndefined();
  const [bound] = bindToolExecutionScope(
    [summary],
    scope,
    'original-conversation',
    'original-database'
  );
  expect(toolExecutionScope(bound!)).toEqual({
    ...scope,
    conversationId: 'original-conversation',
    databaseId: 'original-database',
  });
  expect(toolExecutionScope({ ...bound!, database_id: undefined })).toBeUndefined();
});
it('rejects foreign namespace or database proof instead of binding a target generation to it', () => {
  expect(() =>
    bindToolExecutionScope(
      [summary],
      { workspaceId: 'target', workspaceGeneration: 'target-generation' },
      'original-conversation',
      'original-database'
    )
  ).toThrow();
  expect(() =>
    bindToolExecutionScope([summary], scope, 'original-conversation', 'replacement-database')
  ).toThrow();
});

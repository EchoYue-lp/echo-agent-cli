import { describe, expect, it } from 'vitest';
import type { ToolExecution } from '../types/api';
import { parseWorkArrangementResult } from './workArrangementPresentation';

const tool: ToolExecution = {
  id: 'detail-todo',
  database_id: 'original-db',
  workspace_generation: 'original-generation',
  workspace_id: 'workspace-1',
  call_id: 'call-todo',
  owner: { kind: 'chat', message_id: 'message-1' },
  conversation_id: 'conversation-1',
  run_id: 'run-1',
  name: 'todo_update',
  args_preview: '',
  status: 'succeeded',
  started_at: 1000,
  finished_at: 2000,
  detail_ref: 'detail-todo',
};

function item() {
  return {
    owner: {
      database_id: 'original-db',
      product_data_generation: 'product-generation',
      scope_id: 'workspace-1',
      scope_generation: 'product-generation',
      owner_run_id: 'run-1',
      owner_conversation_id: 'conversation-1',
    },
    revision: '18446744073709551615',
    todo_id: 'todo-1',
    content: '主 Agent 完成检查；同一清单可参考多个调用。',
    status: 'completed',
  };
}

describe('ordinary work-arrangement presentation', () => {
  it('preserves exact revision and progress without inventing a task or executor', () => {
    const view = parseWorkArrangementResult(JSON.stringify(item()), tool);
    expect(view.items[0]?.revision).toBe('18446744073709551615');
    expect(view.items[0]?.status).toBe('completed');
    expect(view.items[0]).not.toHaveProperty('task_id');
    expect(view.items[0]).not.toHaveProperty('executor');
    expect(view.items[0]).not.toHaveProperty('run_status');
  });

  it('keeps the owner conversation as a source when a legitimate child uses the same run', () => {
    const view = parseWorkArrangementResult(JSON.stringify(item()), {
      ...tool,
      conversation_id: 'independent-child-session',
    });
    expect(view.items[0]?.owner.owner_conversation_id).toBe('conversation-1');
  });

  it.each(['database_id', 'scope_id', 'scope_generation', 'owner_run_id'] as const)(
    'rejects a result from another %s',
    (field) => {
      const value = item();
      value.owner[field] = 'another-owner';
      expect(() => parseWorkArrangementResult(JSON.stringify(value), tool)).toThrow(/作用域/);
    }
  );

  it.each(['database_id', 'workspace_generation', 'conversation_id', 'run_id'] as const)(
    'does not treat missing original %s proof as an empty list',
    (field) => {
      expect(() =>
        parseWorkArrangementResult(JSON.stringify(item()), { ...tool, [field]: undefined })
      ).toThrow(/尚未就绪/);
    }
  );

  const unsafeNumericRevision: unknown = JSON.parse('18446744073709551615');
  it.each([unsafeNumericRevision, '18446744073709551616', '01', '0', '-1', '1.0'])(
    'rejects an imprecise or invalid revision %s',
    (revision) => {
      expect(() =>
        parseWorkArrangementResult(JSON.stringify({ ...item(), revision }), tool)
      ).toThrow(/精确修订/);
    }
  );

  it('keeps an explicitly empty page and a partial page distinct', () => {
    const listTool = { ...tool, name: 'todo_list' };
    expect(
      parseWorkArrangementResult(JSON.stringify({ items: [], next_after_id: null }), listTool)
    ).toEqual({ items: [], nextAfterId: null });
    const partial = parseWorkArrangementResult(
      JSON.stringify({ items: [item()], next_after_id: 'todo-1' }),
      listTool
    );
    expect(partial.items).toHaveLength(1);
    expect(partial.nextAfterId).toBe('todo-1');
    expect(() => parseWorkArrangementResult('{"items":[]}', listTool)).toThrow(/不完整/);
  });

  it('rejects duplicate rows and mixed owner provenance in one page', () => {
    const listTool = { ...tool, name: 'todo_list' };
    expect(() =>
      parseWorkArrangementResult(
        JSON.stringify({ items: [item(), item()], next_after_id: null }),
        listTool
      )
    ).toThrow(/重复/);
    const second = item();
    second.todo_id = 'todo-2';
    second.owner.owner_conversation_id = 'unrelated-source';
    expect(() =>
      parseWorkArrangementResult(
        JSON.stringify({ items: [item(), second], next_after_id: null }),
        listTool
      )
    ).toThrow(/不同归属/);
  });

  it('cannot interpret an Agent outcome, formal task result, or running tool as work progress', () => {
    expect(() =>
      parseWorkArrangementResult('{"status":"completed","terminal":"failed"}', tool)
    ).toThrow();
    expect(() =>
      parseWorkArrangementResult(JSON.stringify(item()), { ...tool, name: 'agent_tool' })
    ).toThrow(/不是工作安排/);
    expect(() =>
      parseWorkArrangementResult(JSON.stringify(item()), { ...tool, status: 'running' })
    ).toThrow(/尚未就绪/);
  });
});

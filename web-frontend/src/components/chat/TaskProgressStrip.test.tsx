// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { TaskProgressStrip } from './TaskProgressStrip';
import { conversationTaskProgress } from '../../lib/conversationRuntimePresentation';
import type { WorkTodo } from '../../types/ordinaryWork';
import type { TaskRun } from '../../generated';
const run = { run_id: 'run', workspace_id: 'workspace', status: 'running' } as TaskRun;
function todo(index: number): WorkTodo {
  return {
    owner: {
      database_id: 'db',
      product_data_generation: 'product',
      scope_generation: 'product',
      scope_id: 'workspace',
      owner_run_id: 'run',
      owner_conversation_id: 'conversation',
    },
    revision: String(index + 1),
    todo_id: `todo-${index}`,
    content: `工作安排${index}`,
    status: index % 3 === 0 ? 'completed' : index % 3 === 1 ? 'in_progress' : 'pending',
  };
}
afterEach(cleanup);
describe('ordinary work arrangement strip', () => {
  it('works without a plan, executor or claim and does not create task-control buttons', () => {
    const todos = [todo(0), todo(1)];
    render(<TaskProgressStrip progress={conversationTaskProgress(run, todos)} todos={todos} />);
    fireEvent.click(screen.getByRole('button', { name: '展开' }));
    expect(screen.getByText('工作安排0')).toBeTruthy();
    expect(screen.getByText('已勾选完成')).toBeTruthy();
    expect(screen.queryByText(/计划|claim|执行者/)).toBeNull();
    expect(screen.queryByRole('checkbox')).toBeNull();
  });
  it('keeps large lists bounded while preserving the original scale and showing more on demand', () => {
    const todos = Array.from({ length: 1000 }, (_, index) => todo(index));
    render(<TaskProgressStrip progress={conversationTaskProgress(run, todos)} todos={todos} />);
    expect(screen.queryAllByRole('listitem')).toHaveLength(0);
    fireEvent.click(screen.getByRole('button', { name: '展开' }));
    expect(screen.getAllByRole('listitem')).toHaveLength(20);
    fireEvent.click(screen.getByRole('button', { name: '显示更多（剩余 980）' }));
    expect(screen.getAllByRole('listitem')).toHaveLength(40);
  });
  it('does not turn an incomplete current page into an exact complete list', () => {
    const more = vi.fn();
    const todos = [todo(0)];
    render(
      <TaskProgressStrip
        progress={conversationTaskProgress(run, todos, true)}
        todos={todos}
        onMore={more}
      />
    );
    fireEvent.click(screen.getByRole('button', { name: '展开' }));
    fireEvent.click(screen.getByRole('button', { name: '继续读取工作安排' }));
    expect(more).toHaveBeenCalledOnce();
  });
  it('scopes work progress to its real owner and never interprets an invocation outcome as a todo state', () => {
    const a = todo(0);
    const other = { ...todo(1), owner: { ...a.owner, owner_run_id: 'another-run' } };
    expect(conversationTaskProgress(run, [a, other]).total).toBe(1);
    expect(conversationTaskProgress(run, [a]).counts).toEqual({
      pending: 0,
      in_progress: 0,
      completed: 1,
    });
    expect(conversationTaskProgress(null, [a]).state).toBe('hidden');
  });
});

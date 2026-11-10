// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import type { TodoItem, TodoStatus } from '../../generated';
import {
  emptyTodoCounts,
  type ConversationTaskProgress,
} from '../../lib/conversationRuntimePresentation';
import { TaskProgressStrip } from './TaskProgressStrip';

function todo(index: number, status: TodoStatus): TodoItem {
  return {
    id: `todo-${index}`,
    run_id: 'run-1',
    task_id: `task-${index}`,
    title: `任务 ${index} 中文 🧭`,
    status,
    retry_count: 0,
    max_retries: 1,
    owner_agent: null,
    started_at: null,
    completed_at: null,
    summary: null,
  };
}

function ready(overrides: Partial<ConversationTaskProgress> = {}): ConversationTaskProgress {
  return {
    state: 'ready',
    counts: { ...emptyTodoCounts(), completed: 2, running: 1, pending: 3 },
    total: 6,
    ...overrides,
  };
}

afterEach(cleanup);

describe('任务条', () => {
  it('没有当前任务时不渲染', () => {
    const { container } = render(
      <TaskProgressStrip
        progress={{ state: 'hidden', counts: emptyTodoCounts(), total: 0 }}
        todos={[]}
        onLocateTask={() => {}}
      />
    );
    expect(container.textContent).toBe('');
  });

  it('计划尚未产生时提示生成中', () => {
    render(
      <TaskProgressStrip
        progress={{ state: 'generating', counts: emptyTodoCounts(), total: 0 }}
        todos={[]}
        onLocateTask={() => {}}
      />
    );
    expect(screen.getByText('任务计划生成中')).toBeTruthy();
  });

  it('计划与 Goal 版本不一致时提示待同步且不展示旧完成率', () => {
    render(
      <TaskProgressStrip
        progress={{ state: 'stale', counts: emptyTodoCounts(), total: 0 }}
        todos={[todo(1, 'completed')]}
        onLocateTask={() => {}}
      />
    );
    expect(screen.getByText('目标已更新，计划待同步')).toBeTruthy();
    expect(screen.queryByText(/已完成/)).toBeNull();
    expect(screen.queryByRole('button', { name: /展开/ })).toBeNull();
  });

  it('折叠时只显示非零统计，展开后列出任务并可定位', () => {
    const onLocateTask = vi.fn();
    render(
      <TaskProgressStrip
        progress={ready()}
        todos={[todo(1, 'completed'), todo(2, 'running'), todo(3, 'pending')]}
        onLocateTask={onLocateTask}
      />
    );
    expect(screen.getByText('2 已完成')).toBeTruthy();
    expect(screen.getByText('1 进行中')).toBeTruthy();
    expect(screen.getByText('3 待处理')).toBeTruthy();
    expect(screen.queryByText('任务 1 中文 🧭')).toBeNull();

    const toggle = screen.getByRole('button', { name: /展开/ });
    expect(toggle.getAttribute('aria-expanded')).toBe('false');
    fireEvent.click(toggle);
    expect(screen.getByRole('button', { name: /收起/ }).getAttribute('aria-expanded')).toBe('true');
    fireEvent.click(screen.getByRole('button', { name: /任务 2 中文 🧭/ }));
    expect(onLocateTask).toHaveBeenCalledWith('task-2');
  });

  it('任务很多时只渲染第一页并可继续加载', () => {
    const todos = Array.from({ length: 25 }, (_, index) => todo(index + 1, 'pending'));
    render(
      <TaskProgressStrip
        progress={ready({ counts: { ...emptyTodoCounts(), pending: 25 }, total: 25 })}
        todos={todos}
        onLocateTask={() => {}}
      />
    );
    fireEvent.click(screen.getByRole('button', { name: /展开/ }));
    expect(screen.getAllByRole('listitem')).toHaveLength(20);
    fireEvent.click(screen.getByRole('button', { name: /显示更多/ }));
    expect(screen.getAllByRole('listitem')).toHaveLength(25);
  });
});

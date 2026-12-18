// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, within } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import type { Workspace } from '../../api/endpoints';
import {
  summarizeSubagents,
  type SubagentReadInput,
  type SubagentRuntimeRecord,
} from '../../lib/conversationRuntimePresentation';
import { ConversationRuntimeHeader } from './ConversationRuntimeHeader';

const scope = {
  workspaceId: 'ws',
  workspaceGeneration: 'gen-1',
  conversationId: 'conv-1',
};

function workspace(kind: string): Workspace {
  return {
    id: 'ws',
    name: '工作区',
    root: '/tmp/ws',
    kind: { type: kind },
    metadata: { tags: [], project_location: 'local' },
    product_data_generation: 'gen-1',
    created_at: '2026-11-10T00:00:00Z',
    last_active: '2026-11-10T00:00:00Z',
  } as unknown as Workspace;
}

function subagent(overrides: Partial<SubagentRuntimeRecord> = {}): SubagentRuntimeRecord {
  return {
    subagentRunId: 'run-1:task-a:1:1',
    runId: 'run-1',
    workspaceId: 'ws',
    conversationId: 'conv-1',
    status: 'running',
    agent: 'coder',
    task: '重构会话面板',
    startedAt: 1_000,
    ...overrides,
  };
}

function renderHeader(options: {
  kind?: string | null;
  switching?: boolean;
  records?: SubagentRuntimeRecord[];
  read?: SubagentReadInput;
}) {
  const records = options.records ?? [];
  const summary = summarizeSubagents(records, scope, options.read ?? { status: 'complete' });
  const onOpenSubagent = vi.fn();
  render(
    <ConversationRuntimeHeader
      workspace={options.kind === null ? null : workspace(options.kind ?? 'code')}
      switching={options.switching}
      summary={summary}
      runs={records}
      onOpenSubagent={onOpenSubagent}
    />
  );
  return { onOpenSubagent };
}

afterEach(cleanup);

describe('顶部专业模式', () => {
  it('全局无工作区时展示标准模式', () => {
    renderHeader({ kind: null });
    expect(screen.getByRole('button', { name: '标准模式' })).toBeTruthy();
  });

  it.each([
    ['general', '标准模式'],
    ['code', '代码模式'],
    ['data_analysis', '数据分析模式'],
    ['data', '数据分析模式'],
    ['research', '学术研究模式'],
    ['medical', '医学研究模式'],
  ])('%s 显示为 %s', (kind, label) => {
    renderHeader({ kind });
    expect(screen.getByRole('button', { name: label })).toBeTruthy();
  });

  it('未知类型不静默落回标准模式', () => {
    renderHeader({ kind: 'quantum' });
    expect(screen.getByRole('button', { name: '模式待识别' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: '标准模式' })).toBeNull();
  });

  it('切换未完成时不显示上一个专业模式', () => {
    renderHeader({ kind: 'code', switching: true });
    expect(screen.getByRole('button', { name: '正在切换' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: '代码模式' })).toBeNull();
  });

  it('点击展开所有内置模式，Escape 关闭并收回焦点', () => {
    renderHeader({ kind: 'code' });
    const trigger = screen.getByRole('button', { name: '代码模式' });
    fireEvent.click(trigger);
    const picker = within(screen.getByRole('dialog', { name: '选择任务模式' }));
    for (const name of [
      '标准模式',
      '代码模式',
      '数据分析模式',
      '学术研究模式',
      '医学研究模式',
      '新建模式',
    ]) {
      expect(picker.getByRole('button', { name })).toBeTruthy();
    }
    fireEvent.keyDown(document, { key: 'Escape' });
    expect(screen.queryByRole('dialog', { name: '选择任务模式' })).toBeNull();
    expect(document.activeElement).toBe(trigger);
  });
});

describe('顶部子智能体摘要', () => {
  it('完整冷读取后出现事件缺口时不再宣称精确运行数或运行状态', () => {
    renderHeader({ records: [subagent({ events: [{ event: 'subagent_stream_gap' }] })] });
    fireEvent.click(screen.getByRole('button', { name: '子智能体状态不完整' }));
    const dialog = screen.getByRole('dialog', { name: '子智能体运行状态' });
    expect(within(dialog).getByText(/子智能体事件流存在缺口/)).toBeTruthy();
    expect(within(dialog).queryByRole('heading', { name: '运行中' })).toBeNull();
    expect(within(dialog).getByText('运行状态待确认')).toBeTruthy();
  });

  it('完整读取且无记录时隐藏入口', () => {
    renderHeader({ records: [] });
    expect(screen.queryByRole('button', { name: /子智能体/ })).toBeNull();
  });

  it('显示运行中数量，弹层按组列出执行实例', () => {
    const records = [
      subagent(),
      subagent({ subagentRunId: 'run-1:task-b:1:1', status: 'failed', agent: 'reviewer' }),
    ];
    renderHeader({ records });
    const trigger = screen.getByRole('button', { name: '子智能体：1 运行中' });
    fireEvent.click(trigger);
    const dialog = screen.getByRole('dialog', { name: '子智能体运行状态' });
    expect(within(dialog).getByRole('heading', { name: '运行中' })).toBeTruthy();
    expect(within(dialog).getByRole('heading', { name: '需要关注' })).toBeTruthy();
    expect(within(dialog).getByText('coder')).toBeTruthy();
  });

  it('读取不完整时提示已知记录，不冒精确计数', () => {
    renderHeader({
      records: [subagent()],
      read: { status: 'incomplete', reasons: ['历史记录缺少展示补充'] },
    });
    const trigger = screen.getByRole('button', { name: '子智能体状态不完整' });
    fireEvent.click(trigger);
    expect(screen.getByText(/以下为已知记录/)).toBeTruthy();
    expect(screen.getByText(/历史记录缺少展示补充/)).toBeTruthy();
  });

  it('点击某行打开精确 run/execution 详情', () => {
    const { onOpenSubagent } = renderHeader({
      records: [subagent()],
    });
    fireEvent.click(screen.getByRole('button', { name: '子智能体：1 运行中' }));
    fireEvent.click(screen.getByText('coder'));
    expect(onOpenSubagent).toHaveBeenCalledWith('run-1', 'run-1:task-a:1:1');
  });

  it('超过一页时折叠，可继续显示后续记录', () => {
    const records = Array.from({ length: 25 }, (_, index) =>
      subagent({
        subagentRunId: `run-1:task-${index}:1:1`,
        task: `任务 ${index}`,
        status: 'completed',
      })
    );
    renderHeader({ records });
    fireEvent.click(screen.getByRole('button', { name: '子智能体：已结束' }));
    expect(screen.getAllByRole('listitem')).toHaveLength(20);
    fireEvent.click(screen.getByRole('button', { name: /显示更多/ }));
    expect(screen.getAllByRole('listitem')).toHaveLength(25);
  });
});

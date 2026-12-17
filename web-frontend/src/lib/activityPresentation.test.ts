import { describe, expect, it } from 'vitest';
import {
  ACTIVITY_KIND_LABELS,
  REASONING_PREVIEW_CHARS,
  activityCountLabel,
  formatToolSummary,
  previewText,
  reasoningPreview,
  toolActionLabel,
  toolActivityKind,
  toolStatusView,
} from './activityPresentation';

describe('activity kinds', () => {
  it('exposes the confirmed activity labels', () => {
    expect(ACTIVITY_KIND_LABELS).toEqual({
      reasoning: '思考',
      tool: '工具',
      task: '任务',
      goal: '目标',
      subagent: '子智能体',
      question: '提问',
      edit: '编辑',
      read: '读取',
      search: '搜索',
      wait: '等待消息',
      message: '发送消息',
    });
  });
});

describe('tool action mapping', () => {
  it.each([
    ['shell', '运行命令', 'tool'],
    ['apply_patch', '应用补丁', 'edit'],
    ['write_file', '写入文件', 'edit'],
    ['read_file', '读取文件', 'read'],
    ['grep', '搜索内容', 'search'],
    ['web_fetch', '获取网页', 'tool'],
    ['todo_update', '更新工作安排', 'tool'],
    ['todo_list', '读取工作安排', 'read'],
    ['agent_tool', '派发子智能体', 'subagent'],
    ['agent_wait', '等待结果', 'wait'],
    ['agent_message', '发送消息', 'message'],
    ['agent_followup', '追加消息', 'message'],
    ['subagent_message', '子智能体消息', 'message'],
    ['human_in_loop', '提问', 'question'],
  ])('%s → %s', (name, action, kind) => {
    expect(toolActionLabel(name)).toBe(action);
    expect(toolActivityKind(name)).toBe(kind);
  });

  it('keeps the original name for unknown extension and MCP tools', () => {
    expect(toolActionLabel('mcp__custom__lookup')).toBe('mcp__custom__lookup');
    expect(toolActivityKind('mcp__custom__lookup')).toBe('tool');
  });

  it('keeps ordinary work-list reads distinct from updates', () => {
    expect(toolActionLabel('todo_list')).not.toBe(toolActionLabel('todo_update'));
  });
  it('does not give the removed built-in web_search a product action label', () => {
    // Echo 不再注册内置 web_search；MCP/扩展搜索工具保留真实暴露名。
    expect(toolActionLabel('web_search')).toBe('web_search');
    expect(toolActivityKind('web_search')).toBe('tool');
  });
  it.each(['task_create', 'task_update', 'task_list', 'task_execute'])(
    'does not give the retired graph tool %s a product action label',
    (name) => {
      expect(toolActionLabel(name)).toBe(name);
      expect(toolActivityKind(name)).toBe('tool');
    }
  );
});

describe('formatToolSummary', () => {
  it('prefers the bounded display detail derived from the full invocation', () => {
    expect(formatToolSummary('shell', 'cargo test', '{"command":"cargo test"}')).toBe(
      '运行命令 · cargo test'
    );
  });

  it('falls back to the original argument preview without parsing it', () => {
    expect(formatToolSummary('mcp__custom__lookup', null, '{"query":"abc"}')).toBe(
      'mcp__custom__lookup · {"query":"abc"}'
    );
    expect(formatToolSummary('shell', null, null)).toBe('运行命令');
  });

  it('collapses whitespace and bounds the detail', () => {
    expect(formatToolSummary('shell', '  printf\n\nhello  ')).toBe('运行命令 · printf hello');
    const long = formatToolSummary('shell', 'a'.repeat(400));
    expect(Array.from(long).length).toBe('运行命令 · '.length + 161);
    expect(long.endsWith('…')).toBe(true);
  });
});

describe('previewText', () => {
  it('limits by Unicode characters and appends an ellipsis', () => {
    const preview = previewText('你🙂'.repeat(80), 10);
    expect(Array.from(preview)).toHaveLength(11);
    expect(preview.endsWith('…')).toBe(true);
  });

  it('keeps short text intact and ignores blank input', () => {
    expect(previewText('  短文本  ')).toBe('短文本');
    expect(previewText(' \n\t ')).toBe('');
  });
});

describe('reasoningPreview', () => {
  it('uses the first non-empty segment and strips display markdown', () => {
    const content = '\n\n## 分析\n\n**先检查** `配置文件` 是否一致。\n\n第二段不应出现在预览里。';
    expect(reasoningPreview(content)).toBe('先检查 配置文件 是否一致。');
  });

  it('never exceeds the preview budget for long reasoning', () => {
    const preview = reasoningPreview('思考'.repeat(200));
    expect(Array.from(preview)).toHaveLength(REASONING_PREVIEW_CHARS + 1);
    expect(preview.endsWith('…')).toBe(true);
  });

  it('returns an empty preview when no public text exists', () => {
    expect(reasoningPreview('   ')).toBe('');
    expect(reasoningPreview('```\n```')).toBe('');
  });
});

describe('toolStatusView', () => {
  it.each([
    ['running', '执行中', 'running'],
    ['succeeded', '已完成', 'success'],
    ['failed', '失败', 'error'],
    ['cancelled', '已取消', 'neutral'],
    ['timed_out', '超时', 'error'],
    ['interrupted', '已中断', 'warning'],
    ['unknown', '状态未知', 'warning'],
  ])('%s → %s', (status, text, tone) => {
    expect(toolStatusView(status as never)).toEqual({ text, tone });
  });

  it('marks a record without a recovered execution as unrecovered', () => {
    expect(toolStatusView(null)).toEqual({ text: '状态未恢复', tone: 'warning' });
    expect(toolStatusView(undefined)).toEqual({ text: '状态未恢复', tone: 'warning' });
  });
});

describe('activityCountLabel', () => {
  it('reports recovered rows and an explicit gap', () => {
    expect(activityCountLabel(6)).toBe('6 项活动');
    expect(activityCountLabel(6, true)).toBe('已恢复 6 项 · 部分记录未恢复');
  });
});

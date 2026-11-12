// 平铺活动流的纯展示映射。
//
// 这里只把「已经发生的事实」格式化成固定词汇 + 原文字段，不读取运行状态机，
// 不解析被截断的参数预览，也不调用模型补写摘要。相同事实必须得到相同文字，
// 因此所有函数保持确定性：输入相同，输出相同。
import type { ToolExecution } from '../types/api';

/** 活动短标签。标签是轻量行内文字，不是独立标题。 */
export type ActivityKind =
  | 'reasoning'
  | 'tool'
  | 'task'
  | 'goal'
  | 'subagent'
  | 'question'
  | 'edit'
  | 'read'
  | 'search'
  | 'wait'
  | 'message';

export const ACTIVITY_KIND_LABELS: Record<ActivityKind, string> = {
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
};

export type ActivityStatusTone = 'running' | 'success' | 'error' | 'warning' | 'neutral';

export interface ActivityStatusView {
  text: string;
  tone: ActivityStatusTone;
}

/** 行内摘要的文字上限（Unicode 字符数）。 */
export const TOOL_SUMMARY_DETAIL_CHARS = 160;
/** 思考预览的文字上限（Unicode 字符数）。 */
export const REASONING_PREVIEW_CHARS = 96;

/** 工具名 → 类别与动作。未知工具保留原名，映射本身不授予来源或成功资格。 */
const TOOL_ACTIVITY: Record<string, { kind: ActivityKind; action: string }> = {
  shell: { kind: 'tool', action: '运行命令' },
  read_file: { kind: 'read', action: '读取文件' },
  read_artifact: { kind: 'read', action: '读取产物' },
  write_file: { kind: 'edit', action: '写入文件' },
  edit_file: { kind: 'edit', action: '编辑文件' },
  apply_patch: { kind: 'edit', action: '应用补丁' },
  list_dir: { kind: 'read', action: '列出目录' },
  glob: { kind: 'search', action: '查找文件' },
  grep: { kind: 'search', action: '搜索内容' },
  code_search: { kind: 'search', action: '搜索代码' },
  web_search: { kind: 'search', action: '搜索网页' },
  web_fetch: { kind: 'tool', action: '获取网页' },
  create_terminal: { kind: 'tool', action: '打开终端' },
  remember: { kind: 'tool', action: '写入记忆' },
  recall: { kind: 'tool', action: '回忆记忆' },
  search_memory: { kind: 'search', action: '搜索记忆' },
  forget: { kind: 'tool', action: '遗忘记忆' },
  task_create: { kind: 'task', action: '创建任务' },
  task_update: { kind: 'task', action: '更新任务' },
  task_list: { kind: 'task', action: '读取任务' },
  task_execute: { kind: 'task', action: '执行任务' },
  agent_tool: { kind: 'subagent', action: '派发子智能体' },
  agent_wait: { kind: 'wait', action: '等待结果' },
  agent_message: { kind: 'message', action: '发送消息' },
  agent_followup: { kind: 'message', action: '追加消息' },
  subagent_message: { kind: 'message', action: '子智能体消息' },
  human_in_loop: { kind: 'question', action: '提问' },
};

export function toolActivityKind(name: string): ActivityKind {
  return TOOL_ACTIVITY[name]?.kind ?? 'tool';
}

/** 精确动作映射；未知工具与扩展/MCP 工具保留原调用名。 */
export function toolActionLabel(name: string): string {
  return TOOL_ACTIVITY[name]?.action ?? name;
}

/**
 * 按 Unicode 字符截断并归一化空白。禁止按字节或 UTF-16 码元切分，
 * 否则中文和 emoji 会被切坏。
 */
export function previewText(text: string, limit = REASONING_PREVIEW_CHARS): string {
  const normalized = text.replace(/\s+/g, ' ').trim();
  if (!normalized) return '';
  const characters = Array.from(normalized);
  if (characters.length <= limit) return normalized;
  return `${characters.slice(0, limit).join('')}…`;
}

function stripLightMarkdown(markdown: string): string {
  return markdown
    .replace(/\r\n?/g, '\n')
    .replace(/^[ \t]*(?:[-*+]|\d+[.)])[ \t]+/gm, '')
    .replace(/^[ \t]*>[ \t]?/gm, '')
    .replace(/^[ \t]*#{1,6}[ \t]+/gm, '')
    .replace(/```[^\n]*/g, '')
    .replace(/\*\*|__|~~|`/g, '')
    .replace(/!\[([^\]]*)\]\([^)]*\)/g, '$1')
    .replace(/\[([^\]]+)\]\([^)]*\)/g, '$1');
}

/**
 * 思考预览：首个非空文本片段，去掉展示用 Markdown 标记后限 96 字符。
 * 这是原文预览，不是对整段语义的总结；完整原文仍由原 Markdown 组件展示。
 */
export function reasoningPreview(content: string, limit = REASONING_PREVIEW_CHARS): string {
  const paragraphs = content
    .replace(/\r\n?/g, '\n')
    .split(/\n[ \t]*\n/)
    .map((segment) => segment.trim())
    .filter(Boolean);
  // 只有标题或代码围栏的段落不构成可读预览，继续找第一段正文。
  const firstSegment =
    paragraphs.find(
      (segment) => !/^#{1,6}[ \t]+\S+$/.test(segment) && !segment.startsWith('```')
    ) ??
    paragraphs[0] ??
    '';
  return previewText(stripLightMarkdown(firstSegment), limit);
}

/**
 * 工具活动行摘要。优先使用后端从完整调用派生的有界字段；旧记录缺失时
 * 回退到既有的 `args_preview`，绝不尝试把它解析成 JSON。
 */
export function formatToolSummary(
  name: string,
  displayDetail?: string | null,
  argsPreview?: string | null
): string {
  const action = toolActionLabel(name);
  const detail =
    previewText(displayDetail ?? '', TOOL_SUMMARY_DETAIL_CHARS) ||
    previewText(argsPreview ?? '', TOOL_SUMMARY_DETAIL_CHARS);
  return detail ? `${action} · ${detail}` : action;
}

/** 执行状态文案。状态永远来自原 ToolExecution，不从摘要文字反推。 */
export function toolStatusView(
  status: ToolExecution['status'] | null | undefined
): ActivityStatusView {
  switch (status) {
    case 'running':
      return { text: '执行中', tone: 'running' };
    case 'succeeded':
      return { text: '已完成', tone: 'success' };
    case 'failed':
      return { text: '失败', tone: 'error' };
    case 'cancelled':
      return { text: '已取消', tone: 'neutral' };
    case 'timed_out':
      return { text: '超时', tone: 'error' };
    case 'interrupted':
      return { text: '已中断', tone: 'warning' };
    case 'unknown':
      return { text: '状态未知', tone: 'warning' };
    default:
      return { text: '状态未恢复', tone: 'warning' };
  }
}

/** 折叠摘要里的活动计数文案：只统计真实已恢复的行。 */
export function activityCountLabel(count: number, partial = false): string {
  if (partial) return `已恢复 ${count} 项 · 部分记录未恢复`;
  return `${count} 项活动`;
}

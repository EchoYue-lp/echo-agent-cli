import type { ToolExecution } from '../types/api';

export type WorkTodoStatus = 'pending' | 'in_progress' | 'completed';

/** 只读结果视图，不能用于结算 Agent、正式节点、Goal 或投递。 */
export interface WorkTodoView {
  owner: {
    database_id: string;
    product_data_generation: string;
    scope_id: string;
    scope_generation: string;
    owner_run_id: string;
    owner_conversation_id: string;
  };
  revision: string;
  todo_id: string;
  content: string;
  status: WorkTodoStatus;
}

export interface WorkArrangementView {
  items: WorkTodoView[];
  /** 这里只显示本次工具读到的一页，不合成一个完整的当前清单。 */
  nextAfterId: string | null;
}

function record(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function nonempty(value: unknown): value is string {
  return typeof value === 'string' && value.trim().length > 0;
}

export function isWorkArrangementTool(name: string): boolean {
  return name === 'todo_update' || name === 'todo_list';
}

function parseTodo(value: unknown, tool: ToolExecution): WorkTodoView {
  if (!record(value) || !record(value.owner)) throw new Error('工作安排缺少原归属');
  const owner = value.owner;
  if (
    !nonempty(owner.database_id) ||
    !nonempty(owner.product_data_generation) ||
    !nonempty(owner.scope_id) ||
    !nonempty(owner.scope_generation) ||
    !nonempty(owner.owner_run_id) ||
    !nonempty(owner.owner_conversation_id) ||
    owner.database_id !== tool.database_id ||
    owner.scope_id !== tool.workspace_id ||
    owner.scope_generation !== owner.product_data_generation ||
    owner.owner_run_id !== tool.run_id
  )
    throw new Error('工作安排不属于原工具调用的作用域');
  // 持久scope代际沿后端原product generation见证；host generation只用于
  // 上游详情读取/迟到隔离，不能拿它与持久代际相比或冒作新的live DB验证。
  // 子会话可以在原 TaskRun 中工作，owner conversation 是来源关系，
  // 不能用当前 GUI 焦点或 child conversation 替换它。
  if (
    typeof value.revision !== 'string' ||
    !/^[1-9]\d*$/.test(value.revision) ||
    value.revision.length > 20 ||
    BigInt(value.revision) > 18_446_744_073_709_551_615n
  )
    throw new Error('工作安排缺少精确修订');
  if (
    !nonempty(value.todo_id) ||
    Array.from(value.todo_id).length > 256 ||
    !nonempty(value.content) ||
    Array.from(value.content).length > 4096 ||
    (value.status !== 'pending' && value.status !== 'in_progress' && value.status !== 'completed')
  )
    throw new Error('工作安排内容或进度无效');
  return {
    owner: {
      database_id: owner.database_id,
      product_data_generation: owner.product_data_generation,
      scope_id: owner.scope_id,
      scope_generation: owner.scope_generation,
      owner_run_id: owner.owner_run_id,
      owner_conversation_id: owner.owner_conversation_id,
    },
    revision: value.revision,
    todo_id: value.todo_id,
    content: value.content,
    status: value.status,
  };
}

/** 只消费沿原工具详情取得的完整 data，不解析参数预览或拼接输出猜测结果。 */
export function parseWorkArrangementResult(json: string, tool: ToolExecution): WorkArrangementView {
  if (!isWorkArrangementTool(tool.name)) throw new Error('这不是工作安排工具');
  if (
    tool.status !== 'succeeded' ||
    !nonempty(tool.database_id) ||
    !nonempty(tool.workspace_generation) ||
    !nonempty(tool.conversation_id) ||
    !nonempty(tool.run_id)
  )
    throw new Error('工作安排原工具结果尚未就绪');
  const value: unknown = JSON.parse(json);
  if (tool.name === 'todo_update') return { items: [parseTodo(value, tool)], nextAfterId: null };
  if (
    !record(value) ||
    !Array.isArray(value.items) ||
    value.items.length > 256 ||
    (value.next_after_id !== null &&
      (!nonempty(value.next_after_id) || Array.from(value.next_after_id).length > 256))
  )
    throw new Error('工作安排页面不完整');
  const items = value.items.map((item: unknown) => parseTodo(item, tool));
  const ids = new Set(items.map((item) => item.todo_id));
  if (ids.size !== items.length) throw new Error('工作安排页面含重复项');
  const original = items[0]?.owner;
  if (original && items.some((item) => JSON.stringify(item.owner) !== JSON.stringify(original)))
    throw new Error('工作安排页面混用了不同归属');
  return { items, nextAfterId: value.next_after_id as string | null };
}

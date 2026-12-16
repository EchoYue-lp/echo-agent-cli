import type { ProductDataScope, ToolExecutionReadScope } from '../api/endpoints';
import type { ToolExecution } from '../types/api';

/** Never infer physical authority from current UI focus or a parsed opaque ref. */
export function toolExecutionScope(tool: ToolExecution): ToolExecutionReadScope | undefined {
  if (!tool.database_id || !tool.workspace_generation || !tool.conversation_id) return;
  return {
    workspaceId: tool.workspace_id,
    workspaceGeneration: tool.workspace_generation,
    databaseId: tool.database_id,
    conversationId: tool.conversation_id,
  };
}

export function bindToolExecutionScope(
  tools: readonly ToolExecution[],
  scope: ProductDataScope,
  conversationId: string,
  databaseId: string | undefined
): ToolExecution[] {
  return tools.map((tool) => {
    if (
      tool.workspace_id !== scope.workspaceId ||
      tool.conversation_id !== conversationId ||
      !databaseId ||
      tool.database_id !== databaseId
    )
      throw new Error('工具摘要不属于原工作区代次、会话或物理数据库');
    return { ...tool, workspace_generation: scope.workspaceGeneration };
  });
}

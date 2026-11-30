import type { Workspace } from '../api/endpoints';

/** Synthetic transport envelope for older Rust domain fixtures; not actual IPC qualification. */
export function historyDomainFixture(
  messages: readonly unknown[],
  workspaceId: string,
  conversationId: string,
  generation: string
) {
  return {
    messages,
    workspace_id: workspaceId,
    workspace_generation: generation,
    conversation_id: conversationId,
    tool_summaries: [],
    history: {
      snapshot_id: `synthetic-domain:${workspaceId}:${conversationId}:${generation}`,
      has_more: false,
      next_before_id: null,
    },
  };
}

export function historyDomainRestore(
  workspaceId: string,
  conversationId: string,
  generation: string,
  snapshotId = `synthetic-domain:${workspaceId}:${conversationId}:${generation}`
) {
  return {
    success: true,
    workspace_id: workspaceId,
    workspace_generation: generation,
    conversation_id: conversationId,
    snapshot_id: snapshotId,
    readiness: 'ready',
    message_count: 0,
  };
}

export function historyDomainWorkspace(id: string, generation: string): Workspace {
  return {
    id,
    name: 'Synthetic domain fixture',
    root: '/synthetic',
    kind: { type: 'local' },
    metadata: { tags: [], project_location: { kind: 'local', path: '/synthetic' } },
    product_data_generation: generation,
    created_at: '2026-11-14T00:00:00Z',
    last_active: '2026-11-14T00:00:00Z',
  };
}

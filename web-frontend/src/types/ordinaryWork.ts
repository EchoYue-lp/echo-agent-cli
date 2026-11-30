import type { WorkTodoView } from '../lib/workArrangementPresentation';
export type WorkTodo = WorkTodoView;
export interface WorkTodoPage {
  items: WorkTodo[];
  next_after_id: string | null;
}
export interface AgentInvocation {
  owner: WorkTodo['owner'];
  revision: string;
  execution_id: string;
  session_id: string;
  agent_id: string;
  agent_role: string;
  conversation_id: string;
  parent_run_id: string;
  parent_execution_id: string | null;
  turn_id: string;
  status: 'accepted' | 'running' | 'paused' | 'settled';
  outcome: 'completed' | 'failed' | 'cancelled' | 'interrupted' | 'unknown' | 'rejected' | null;
  result: {
    source_execution_id: string;
    source_event_id: string | null;
    content_id: string;
    byte_length: string;
    sha256: string;
  } | null;
}
export interface AgentInvocationPage {
  items: AgentInvocation[];
  next_after_id: string | null;
}

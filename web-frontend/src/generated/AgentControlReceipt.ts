import type { AgentTarget } from './AgentTarget';
export type AgentControlReceipt = {
  operation: string;
  target: AgentTarget;
  status: string;
  phase: string;
  outcome: string | null;
  duplicate: boolean;
  message_id: string | null;
  command_id: string | null;
  cursor: string | null;
  detail: string | null;
};

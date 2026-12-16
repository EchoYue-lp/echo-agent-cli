import type { AgentTarget } from './AgentTarget';
export type AgentInspectResponse = {
  target: AgentTarget;
  status: string;
  phase: string | null;
  outcome: string | null;
  summary: string | null;
  cursor: string;
  needs_attention: boolean;
};

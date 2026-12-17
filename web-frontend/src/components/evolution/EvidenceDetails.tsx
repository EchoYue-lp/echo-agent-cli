import type { EvidenceCandidate } from '../../types/api';
const sources = {
  background_reviewer: '后台回顾',
  trigger_detector: '行为观察',
  auto_memory: '自动记忆',
  memory_reviewer: '记忆审查',
};

export function EvidenceDetails({ candidate }: { candidate: EvidenceCandidate }) {
  return (
    <details className="mt-3 text-xs text-[var(--text-secondary)]">
      <summary className="cursor-pointer font-medium hover:text-[var(--text-primary)]">
        查看依据（{candidate.evidence.length}）
      </summary>
      {candidate.evidence.map((item, i) => (
        <blockquote
          key={i}
          className="my-2 break-words border-l-2 border-[var(--border-primary)] pl-3 leading-5"
        >
          <div className="text-[var(--text-tertiary)]">
            {[
              sources[item.source] ?? item.source,
              item.source_role,
              item.source_memory_key,
              item.source_run_id,
            ]
              .filter(Boolean)
              .join(' · ')}
          </div>
          {item.quote}
        </blockquote>
      ))}
      {candidate.action.kind === 'merge_memories' && (
        <ul>
          {candidate.action.proposal.members.map((member) => (
            <li key={member.key} className="mt-2 break-words">
              {member.content}
            </li>
          ))}
        </ul>
      )}
      <p className="mt-2 break-all text-[var(--text-tertiary)]">
        {candidate.scope.id} · {candidate.candidate_id}
      </p>
    </details>
  );
}

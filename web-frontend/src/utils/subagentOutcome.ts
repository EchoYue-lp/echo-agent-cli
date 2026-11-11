import type { SubagentOutcome } from '../generated';
import type { SubagentRunState } from '../stores/subagentRunStore';

export interface SubagentOutcomePresentation {
  /** Readable body shown by default in the summary, detail and native blocks. */
  text: string;
  /**
   * Exact terminal `## Result` section, kept only when it belongs to this
   * run's runtime-parsed outcome. The detail view shows it as raw/copyable
   * evidence; ordinary text never receives this field.
   */
  envelope?: string;
  /**
   * A Result-shaped JSON block exists but cannot be tied to this run's parsed
   * outcome (incomplete tail, parse failure or a different attempt). The raw
   * text stays visible and the UI shows a short unrecognized note.
   */
  unrecognizedEnvelope?: boolean;
}

interface TerminalContract {
  /** Text before the terminal `## Result` heading. */
  body: string;
  /** Heading plus the fenced JSON block, exactly as they appeared. */
  raw: string;
  parsed: Record<string, unknown>;
}

function parseTerminalContract(output: string): TerminalContract | null {
  const normalized = output.replace(/\r\n/g, '\n').replace(/\s+$/, '');
  if (!normalized) return null;
  const lines = normalized.split('\n');
  let heading = -1;
  for (let index = lines.length - 1; index >= 0; index -= 1) {
    if (lines[index]?.trim() === '## Result') {
      heading = index;
      break;
    }
  }
  if (heading < 0) return null;
  const tail = lines
    .slice(heading + 1)
    .join('\n')
    .trim();
  const fenced = tail.match(/^```json\s*\n([\s\S]*?)\n```$/i);
  if (!fenced?.[1]) return null;
  let parsed: unknown;
  try {
    parsed = JSON.parse(fenced[1]);
  } catch {
    return null;
  }
  if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return null;
  return {
    body: lines.slice(0, heading).join('\n').trim(),
    raw: lines.slice(heading).join('\n').trim(),
    parsed: parsed as Record<string, unknown>,
  };
}

/** A terminal `## Result` section that starts a JSON fence, even if truncated. */
function hasTerminalResultAttempt(output: string): boolean {
  const normalized = output.replace(/\r\n/g, '\n').replace(/\s+$/, '');
  if (!normalized) return false;
  const lines = normalized.split('\n');
  for (let index = lines.length - 1; index >= 0; index -= 1) {
    if (lines[index]?.trim() !== '## Result') continue;
    const tail = lines
      .slice(index + 1)
      .join('\n')
      .trim();
    return tail === '' || tail.startsWith('```');
  }
  return false;
}

/** The shape the framework's Result parser understands, not just "has summary". */
function looksLikeResultContract(parsed: Record<string, unknown>): boolean {
  return typeof parsed.contract_version === 'number' && typeof parsed.summary === 'string';
}

/**
 * A trusted envelope must agree with the runtime outcome that was parsed from
 * this exact run/execution. A matching version + terminal status + summary ties
 * the text block to that outcome; a same-named section or a different attempt
 * cannot satisfy it.
 */
function matchesParsedOutcome(parsed: Record<string, unknown>, outcome: SubagentOutcome): boolean {
  const version = parsed.contract_version;
  const summary = parsed.summary;
  return (
    typeof version === 'number' &&
    typeof summary === 'string' &&
    version === outcome.contract_version &&
    parsed.status === outcome.status &&
    summary.trim() === outcome.summary.trim()
  );
}

/**
 * Stage a partial terminal contract while the run is still streaming.
 *
 * Only a tail that has clearly entered the Result section is withheld: a full
 * `## Result` heading followed by an empty/opening fence or JSON, or a partially
 * typed heading. Any other text (including user-facing prose named "Result")
 * stays untouched. The projection is rebuildable and never changes run.events.
 */
export function stageStreamingResultTail(text: string): string {
  const normalized = text.replace(/\r\n/g, '\n');
  if (!normalized) return normalized;
  const lines = normalized.split('\n');
  for (let index = lines.length - 1; index >= 0; index -= 1) {
    if (lines[index]?.trim() !== '## Result') continue;
    const tail = lines
      .slice(index + 1)
      .join('\n')
      .trim();
    const candidateTail = tail === '' || /^```(?:json)?\s*$/i.test(tail) || /^```json/i.test(tail);
    return candidateTail ? lines.slice(0, index).join('\n').replace(/\s+$/, '') : normalized;
  }
  const lastLine = lines[lines.length - 1]?.trim() ?? '';
  if (lastLine.startsWith('#') && '## Result'.startsWith(lastLine)) {
    return lines.slice(0, -1).join('\n').replace(/\s+$/, '');
  }
  return normalized;
}

export function subagentOutcomePresentation(run: SubagentRunState): SubagentOutcomePresentation {
  const output = run.finalOutput ?? '';
  const contract = parseTerminalContract(output);
  if (
    contract &&
    run.outcome &&
    matchesParsedOutcome(contract.parsed, run.outcome) &&
    (contract.body.length > 0 || run.outcome.summary.trim().length > 0)
  ) {
    return {
      text: contract.body || run.outcome.summary.trim(),
      envelope: contract.raw,
    };
  }
  const text = output.trim() || run.outcome?.summary.trim() || '';
  const terminal = run.status !== 'running';
  if (
    (terminal || run.outcome) &&
    ((contract && looksLikeResultContract(contract.parsed)) || hasTerminalResultAttempt(output))
  ) {
    return { text, unrecognizedEnvelope: true };
  }
  return { text };
}

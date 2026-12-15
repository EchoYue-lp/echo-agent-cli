export interface ThinkingLevelOption {
  id: string;
  label: string;
}

const LEVEL_LABELS: Record<string, string> = {
  none: '关闭',
  minimal: '最低',
  low: '低',
  medium: '中',
  high: '高',
  xhigh: '很高',
  max: '最高',
};

export function isKnownThinkingLevel(value: string): boolean {
  return value === 'auto' || Boolean(LEVEL_LABELS[value]);
}

function isToggle(levels: readonly string[]) {
  return levels.length === 2 && levels[0] === 'none' && levels[1] === 'high';
}

export function thinkingSummary(levels: readonly string[], model: string) {
  if (isToggle(levels)) return '思考开关';
  if (levels.length === 0) return /^kimi-k2\.7(?:-|$)/i.test(model) ? '始终思考' : '思考自动';
  return `思考 ${levels.length} 档`;
}

export function thinkingLevelOptions(levels: readonly string[], model = ''): ThinkingLevelOption[] {
  const fixed = /^kimi-k2\.7(?:-|$)/i.test(model) && !levels.length;
  const automatic = fixed
    ? '始终思考'
    : /^(glm-5\.[234]|kimi-k3)/i.test(model) && levels.includes('max')
      ? '自动（最高）'
      : /^deepseek-(flash|v4)/i.test(model) && levels.includes('high') && levels.includes('max')
        ? '自动（高）'
        : '自动';
  return [
    { id: 'auto', label: automatic },
    ...levels.map((id) => ({
      id,
      label: isToggle(levels) && id === 'high' ? '开启' : (LEVEL_LABELS[id] ?? id),
    })),
  ];
}

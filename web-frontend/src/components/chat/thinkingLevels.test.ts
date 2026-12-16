import { describe, expect, it } from 'vitest';
import { isKnownThinkingLevel, thinkingLevelOptions } from './thinkingLevels';

describe('thinking level options', () => {
  it('preserves all six GPT-5.6 levels without merging max into xhigh', () => {
    expect(thinkingLevelOptions(['none', 'low', 'medium', 'high', 'xhigh', 'max'])).toEqual([
      { id: 'auto', label: '自动' },
      { id: 'none', label: '关闭' },
      { id: 'low', label: '低' },
      { id: 'medium', label: '中' },
      { id: 'high', label: '高' },
      { id: 'xhigh', label: '很高' },
      { id: 'max', label: '最高' },
    ]);
  });

  it('returns only auto for unknown or model-managed profiles', () => {
    expect(thinkingLevelOptions([])).toEqual([{ id: 'auto', label: '自动' }]);
  });

  it('does not recognize the unsupported ultra alias', () => {
    expect(isKnownThinkingLevel('max')).toBe(true);
    expect(isKnownThinkingLevel('ultra')).toBe(false);
  });
});

it('shows effective provider modes without synthetic levels', () => {
  const labels = (model: string, levels: string[]) =>
    thinkingLevelOptions(levels, model).map((item) => item.label);
  expect(labels('glm-5.4', ['low', 'high', 'max'])).toEqual(['自动（最高）', '低', '高', '最高']);
  expect(labels('glm-5.2', ['none', 'high', 'max'])).toEqual([
    '自动（最高）',
    '关闭',
    '高',
    '最高',
  ]);
  expect(labels('kimi-k3.1-pro', ['low', 'high', 'max'])).toEqual([
    '自动（最高）',
    '低',
    '高',
    '最高',
  ]);
  expect(labels('kimi-k2.7-code', [])).toEqual(['始终思考']);
  expect(labels('kimi-k2.6', ['none', 'high'])).toEqual(['自动', '关闭', '开启']);
  expect(labels('deepseek-flash', ['none', 'low', 'high', 'max'])).toEqual([
    '自动（高）',
    '关闭',
    '低',
    '高',
    '最高',
  ]);
});

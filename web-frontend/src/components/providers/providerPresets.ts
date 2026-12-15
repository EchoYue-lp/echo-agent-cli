import type { ModelProviderView } from '../../generated';

type ProviderPreset = {
  id: string;
  name: string;
  baseUrl: string;
  keyEnv: string;
  models: readonly string[];
};

export const glmCodingBase = 'https://open.bigmodel.cn/api/coding/paas/v4';

// Stable API IDs are independent of the editable display name. Effective
// thinking options come from the Rust model profile on every config reload.
export const providerPresets: readonly ProviderPreset[] = [
  {
    id: 'moonshot',
    name: 'Kimi',
    baseUrl: 'https://api.moonshot.cn/v1',
    keyEnv: 'MOONSHOT_API_KEY',
    models: [
      'kimi-k3.1-pro',
      'kimi-k3.1-pro-highspeed',
      'kimi-k3',
      'kimi-k2.7-code',
      'kimi-k2.7-code-highspeed',
      'kimi-k2.6',
    ],
  },
  {
    id: 'zhipu',
    name: 'GLM',
    baseUrl: 'https://open.bigmodel.cn/api/paas/v4',
    keyEnv: 'ZHIPU_API_KEY',
    models: [
      'glm-5.4',
      'glm-5.3',
      'glm-5.3-flash',
      'glm-5.3-flashx',
      'glm-5.2',
      'glm-5.1',
      'glm-5',
      'glm-5-turbo',
      'glm-5v-turbo',
      'glm-4.7',
      'glm-4.6',
      'glm-4.5',
    ],
  },
  {
    id: 'deepseek',
    name: 'DeepSeek',
    baseUrl: 'https://api.deepseek.com',
    keyEnv: 'DEEPSEEK_API_KEY',
    models: ['deepseek-flash', 'deepseek-v4-pro'],
  },
];

export function presetFor(provider: ModelProviderView) {
  return providerPresets.find(
    (item) =>
      item.id === provider.id &&
      (provider.base_url.replace(/\/+$/, '') === item.baseUrl ||
        (item.id === 'zhipu' && provider.base_url.replace(/\/+$/, '') === glmCodingBase))
  );
}

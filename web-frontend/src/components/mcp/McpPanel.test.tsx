// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { mcpApi } from '../../api/endpoints';
import { McpPanel } from './McpPanel';

vi.mock('../../api/endpoints', async (importOriginal) => {
  const original = await importOriginal<typeof import('../../api/endpoints')>();
  return {
    ...original,
    mcpApi: {
      ...original.mcpApi,
      getConfig: vi.fn(),
      list: vi.fn(),
      upsert: vi.fn(),
    },
  };
});

const setInput = (label: string, value: string) => {
  fireEvent.change(screen.getByLabelText(label), { target: { value } });
};

beforeEach(() => {
  vi.resetAllMocks();
  vi.mocked(mcpApi.getConfig).mockResolvedValue({ mcpServers: {} });
  vi.mocked(mcpApi.list).mockResolvedValue([]);
  vi.mocked(mcpApi.upsert).mockResolvedValue({ success: true });
});

afterEach(cleanup);

describe('MCP settings', () => {
  it('opens the form by default and saves STDIO arguments and environment separately', async () => {
    render(<McpPanel />);
    expect(await screen.findByRole('heading', { name: '连接自定义 MCP' })).toBeTruthy();
    setInput('名称', 'filesystem');
    fireEvent.change(screen.getByPlaceholderText('例如 npx 或 /usr/local/bin/my-mcp'), {
      target: { value: 'npx' },
    });
    setInput('参数 1', '-y');
    fireEvent.click(screen.getByRole('button', { name: '添加参数' }));
    setInput('参数 2', 'unused');
    fireEvent.click(screen.getByRole('button', { name: '删除参数第 2 项' }));
    setInput('环境变量 1 键', 'MODE');
    setInput('环境变量 1 值', 'read');
    setInput('环境变量透传 1', 'LOCAL_TOKEN');
    setInput('工作目录', '/project');
    fireEvent.click(screen.getByRole('button', { name: '保存' }));

    await waitFor(() =>
      expect(mcpApi.upsert).toHaveBeenCalledWith(expect.anything(), 'filesystem', {
        command: 'npx',
        args: ['-y'],
        env: { MODE: 'read' },
        env_passthrough: ['LOCAL_TOKEN'],
        cwd: '/project',
      })
    );
  });

  it('switches to HTTP and saves variable names without credentials from the host environment', async () => {
    render(<McpPanel />);
    fireEvent.click(await screen.findByRole('button', { name: 'Streamable HTTP' }));
    setInput('名称', 'remote');
    setInput('URL', 'https://example.invalid/mcp');
    fireEvent.change(screen.getByPlaceholderText('MCP_BEARER_TOKEN'), {
      target: { value: 'SERVICE_TOKEN' },
    });
    setInput('HTTP 请求头 1 键', 'X-Mode');
    setInput('HTTP 请求头 1 值', 'read');
    setInput('从环境变量读取的请求头 1 键', 'X-Account');
    setInput('从环境变量读取的请求头 1 值', 'SERVICE_ACCOUNT');
    fireEvent.click(screen.getByRole('button', { name: '保存' }));

    await waitFor(() =>
      expect(mcpApi.upsert).toHaveBeenCalledWith(expect.anything(), 'remote', {
        url: 'https://example.invalid/mcp',
        bearer_token_env_var: 'SERVICE_TOKEN',
        headers: { 'X-Mode': 'read' },
        env_http_headers: { 'X-Account': 'SERVICE_ACCOUNT' },
      })
    );
  });

  it('keeps redacted values and SSE transport when editing a disabled legacy entry', async () => {
    vi.mocked(mcpApi.getConfig).mockResolvedValue({
      mcpServers: {
        legacy: {
          url: 'https://example.invalid/sse?token=<redacted>',
          transport: 'sse',
          headers: { Authorization: 'Bearer <redacted>' },
          disabled: true,
        },
      },
    });
    vi.mocked(mcpApi.upsert).mockRejectedValue(new Error('配置写入失败'));
    render(<McpPanel />);
    fireEvent.click(await screen.findByRole('button', { name: '编辑 legacy' }));
    expect(screen.getByRole('button', { name: 'SSE' }).getAttribute('aria-pressed')).toBe('true');
    fireEvent.click(screen.getByRole('button', { name: '保存' }));

    expect((await screen.findByRole('alert')).textContent).toBe('配置写入失败');
    expect(screen.getByRole('heading', { name: '编辑 MCP 服务器' })).toBeTruthy();
    expect(mcpApi.upsert).toHaveBeenCalledWith(
      expect.anything(),
      'legacy',
      expect.objectContaining({
        url: 'https://example.invalid/sse?token=<redacted>',
        transport: 'sse',
        headers: { Authorization: 'Bearer <redacted>' },
        disabled: true,
      })
    );
  });
});

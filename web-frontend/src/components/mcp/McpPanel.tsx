import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { ChevronDown, Pencil, Plus, Power, RefreshCw, Trash2 } from 'lucide-react';
import { extensionRequestScope, mcpApi, mcpConfigDisposition } from '../../api/endpoints';
import type { McpConfig, McpServerEntry, TauriMcpServerInfo } from '../../types/api';
import { useWorkspaceStore } from '../../stores/workspaceStore';
import {
  McpServerForm,
  mcpInput,
  mcpPrimary,
  mcpSecondary,
  serverTransport,
} from './McpServerForm';

type Scope = ReturnType<typeof extensionRequestScope>;
type Editing = { name: string; server: McpServerEntry };
type Mutation = () => ReturnType<typeof mcpApi.upsert>;
type Notice = { type: 'success' | 'error'; text: string };

const transportNames = { stdio: 'STDIO', http: 'Streamable HTTP', sse: 'SSE' };

function errorText(error: unknown) {
  return error instanceof Error ? error.message : String(error);
}

export function McpPanel() {
  const workspace = useWorkspaceStore((state) => state.current);
  const scope = useMemo(() => extensionRequestScope(workspace), [workspace]);
  return <ScopedMcpPanel key={JSON.stringify(scope)} scope={scope} />;
}

function ScopedMcpPanel({ scope }: { scope: Scope }) {
  const [config, setConfig] = useState<McpConfig>();
  const [servers, setServers] = useState<TauriMcpServerInfo[]>([]);
  const [editing, setEditing] = useState<Editing | 'new' | null>(null);
  const [busy, setBusy] = useState(false);
  const saving = useRef(false);
  const [notice, setNotice] = useState<Notice>();
  const mounted = useRef(false);
  const loadRevision = useRef(0);
  const [loading, setLoading] = useState(true);

  const refresh = useCallback(
    async (revealEmptyForm = false) => {
      const revision = ++loadRevision.current;
      setLoading(true);
      const [stored, active] = await Promise.allSettled([mcpApi.getConfig(), mcpApi.list(scope)]);
      if (!mounted.current || revision !== loadRevision.current) return;
      setLoading(false);
      if (stored.status === 'fulfilled') {
        setConfig(stored.value);
        if (revealEmptyForm && Object.keys(stored.value.mcpServers).length === 0) setEditing('new');
      } else {
        setNotice({ type: 'error', text: errorText(stored.reason) });
      }
      if (active.status === 'fulfilled') setServers(active.value);
      else if (stored.status === 'fulfilled')
        setNotice({ type: 'error', text: errorText(active.reason) });
    },
    [scope]
  );

  useEffect(() => {
    mounted.current = true;
    void refresh(true);
    return () => {
      mounted.current = false;
    };
  }, [refresh]);

  async function mutate(action: Mutation, onCommitted?: () => void) {
    if (saving.current) return;
    saving.current = true;
    setBusy(true);
    setNotice(undefined);
    let timeout: ReturnType<typeof setTimeout> | undefined;
    try {
      const result = await Promise.race([
        action(),
        new Promise<never>((_, reject) => {
          timeout = setTimeout(
            () => reject(new Error('保存超时，请刷新列表确认配置状态。')),
            20_000
          );
        }),
      ]);
      const disposition = mcpConfigDisposition(result);
      if (disposition.status === 'failed') throw new Error(disposition.message);
      if (!mounted.current) return;
      onCommitted?.();
      setNotice({
        type: 'success',
        text: disposition.status === 'pending' ? '配置已保存，连接状态正在更新。' : '配置已保存。',
      });
      await refresh();
    } finally {
      clearTimeout(timeout);
      saving.current = false;
      if (mounted.current) setBusy(false);
    }
  }

  function run(action: Mutation) {
    void mutate(action).catch((error: unknown) => {
      if (mounted.current) setNotice({ type: 'error', text: errorText(error) });
    });
  }

  const configuredNames = Object.keys(config?.mcpServers ?? {});
  const names = [...new Set([...configuredNames, ...servers.map((server) => server.name)])].sort(
    (left, right) => left.localeCompare(right)
  );

  return (
    <div className="space-y-6">
      {notice && (
        <p
          role={notice.type === 'error' ? 'alert' : 'status'}
          className={`rounded-lg px-3 py-2 text-sm ${
            notice.type === 'error'
              ? 'bg-[var(--color-error-bg)] text-[var(--color-error)]'
              : 'bg-[var(--bg-hover)] text-[var(--text-secondary)]'
          }`}
        >
          {notice.text}
        </p>
      )}

      {editing && (
        <McpServerForm
          key={editing === 'new' ? 'new' : `edit:${editing.name}`}
          original={editing === 'new' ? undefined : editing}
          configuredNames={configuredNames}
          busy={busy}
          onCancel={() => setEditing(null)}
          onSave={(name, server) =>
            mutate(
              () => mcpApi.upsert(scope, name, server),
              () => setEditing(null)
            )
          }
        />
      )}

      <section>
        <div className="mb-3 flex flex-wrap items-center justify-between gap-2">
          <h3 className="text-sm font-semibold text-[var(--text-primary)]">MCP 服务器</h3>
          <div className="flex items-center gap-1">
            <button
              type="button"
              className={mcpSecondary}
              aria-label="刷新 MCP 服务器"
              onClick={() => void refresh()}
              disabled={busy || loading}
            >
              <RefreshCw size={16} className={loading ? 'animate-spin' : undefined} />
            </button>
            {!editing && config && (
              <button
                type="button"
                className={mcpPrimary}
                disabled={busy}
                onClick={() => setEditing('new')}
              >
                <Plus size={16} /> 添加服务器
              </button>
            )}
          </div>
        </div>
        {names.length === 0 && !editing && (
          <p className="rounded-lg bg-[var(--bg-hover)] px-4 py-4 text-sm text-[var(--text-secondary)]">
            {loading ? '正在加载服务器…' : '暂无 MCP 服务器'}
          </p>
        )}
        {names.length > 0 && (
          <ul className="divide-y divide-[var(--border-primary)] rounded-lg border border-[var(--border-primary)]">
            {names.map((name) => {
              const entry =
                config && Object.hasOwn(config.mcpServers, name)
                  ? config.mcpServers[name]
                  : undefined;
              const active = servers.find((server) => server.name === name);
              const enabled = entry ? !entry.disabled : active?.enabled !== false;
              const status = !enabled
                ? '已停用'
                : active?.status === 'connected'
                  ? '已连接'
                  : active?.status === 'error'
                    ? '连接失败'
                    : '未连接';
              const transport = entry ? transportNames[serverTransport(entry)] : active?.transport;
              return (
                <li key={name} className="px-3 py-2.5">
                  <div className="flex items-center gap-2">
                    <div className="min-w-0 flex-1">
                      <p className="truncate text-sm font-medium text-[var(--text-primary)]">
                        {name}
                      </p>
                      <p className="text-xs text-[var(--text-secondary)]">
                        {[transport, status].filter(Boolean).join(' · ')}
                      </p>
                    </div>
                    {entry && (
                      <>
                        <button
                          type="button"
                          aria-label={`编辑 ${name}`}
                          className={mcpSecondary}
                          disabled={busy}
                          onClick={() => {
                            setNotice(undefined);
                            setEditing({ name, server: entry });
                          }}
                        >
                          <Pencil size={15} />
                        </button>
                        <button
                          type="button"
                          aria-label={`${enabled ? '停用' : '启用'} ${name}`}
                          className={mcpSecondary}
                          disabled={busy || editing !== null}
                          onClick={() => run(() => mcpApi.toggle(scope, name, !enabled))}
                        >
                          <Power size={15} />
                        </button>
                        <button
                          type="button"
                          aria-label={`删除 MCP 配置 ${name}`}
                          className={mcpSecondary}
                          disabled={busy || editing !== null}
                          onClick={() => run(() => mcpApi.disconnect(scope, name))}
                        >
                          <Trash2 size={15} />
                        </button>
                      </>
                    )}
                  </div>
                  {active && <ConnectionDetails server={active} />}
                </li>
              );
            })}
          </ul>
        )}
      </section>

      {config && (
        <details className="border-t border-[var(--border-primary)] pt-4">
          <summary className="cursor-pointer text-sm text-[var(--text-secondary)]">
            高级 · 编辑 JSON
          </summary>
          <AdvancedConfig
            key={JSON.stringify(config)}
            config={config}
            busy={busy || editing !== null}
            save={(document) => mutate(() => mcpApi.updateConfig(scope, document))}
          />
        </details>
      )}
    </div>
  );
}

function ConnectionDetails({ server }: { server: TauriMcpServerInfo }) {
  if (!server.tools?.length && !server.error && !server.connected_at) return null;
  return (
    <details className="mt-2 text-xs text-[var(--text-secondary)]">
      <summary className="inline-flex cursor-pointer items-center gap-1">
        <ChevronDown size={14} /> 连接详情
        {server.tool_count ? ` · ${server.tool_count} 个工具` : ''}
      </summary>
      {server.connected_at && (
        <p className="mt-2">{new Date(server.connected_at).toLocaleString()}</p>
      )}
      {server.error && <p className="mt-2 break-words text-[var(--color-error)]">{server.error}</p>}
      {server.tools?.map((tool) => (
        <p key={tool.name} className="mt-1 break-words">
          <code>{tool.name}</code> {tool.description}
        </p>
      ))}
    </details>
  );
}

function AdvancedConfig({
  config,
  busy,
  save,
}: {
  config: McpConfig;
  busy: boolean;
  save: (document: McpConfig) => Promise<void>;
}) {
  const [text, setText] = useState(() => JSON.stringify(config, null, 2));
  const [error, setError] = useState('');
  function parse(): McpConfig {
    const document = JSON.parse(text);
    const entries = document?.mcpServers;
    if (!entries || typeof entries !== 'object' || Array.isArray(entries)) {
      throw new Error('JSON 必须包含 mcpServers 对象。');
    }
    return document;
  }
  return (
    <div className="mt-3 space-y-2">
      <label className="block text-sm text-[var(--text-primary)]">
        MCP 配置（JSON）
        <textarea
          spellCheck={false}
          className={`${mcpInput} mt-2 block h-64 min-h-48 resize-y font-mono`}
          value={text}
          onChange={(event) => {
            setText(event.target.value);
            setError('');
          }}
        />
      </label>
      {error && (
        <p role="alert" className="text-sm text-[var(--color-error)]">
          {error}
        </p>
      )}
      <div className="flex flex-wrap justify-end gap-2">
        <button
          type="button"
          className={mcpSecondary}
          disabled={busy}
          onClick={() => {
            setText(JSON.stringify(config, null, 2));
            setError('');
          }}
        >
          重置
        </button>
        <button
          type="button"
          className={mcpSecondary}
          disabled={busy}
          onClick={() => {
            try {
              setText(JSON.stringify(parse(), null, 2));
              setError('');
            } catch (error) {
              setError(errorText(error));
            }
          }}
        >
          格式化 JSON
        </button>
        <button
          type="button"
          className={mcpPrimary}
          disabled={busy}
          onClick={() => {
            try {
              setError('');
              void save(parse()).catch((error: unknown) => setError(errorText(error)));
            } catch (error) {
              setError(errorText(error));
            }
          }}
        >
          保存 JSON
        </button>
      </div>
    </div>
  );
}

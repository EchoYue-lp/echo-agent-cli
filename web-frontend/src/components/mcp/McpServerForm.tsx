import { useId, useState, type FormEvent, type ReactNode } from 'react';
import { Plus, Trash2 } from 'lucide-react';
import type { McpServerEntry } from '../../types/api';

export const mcpInput =
  'min-h-11 w-full min-w-0 rounded-lg border border-[var(--border-primary)] bg-[var(--bg-input)] px-3 py-2.5 text-sm text-[var(--text-primary)] outline-none placeholder:text-[var(--text-tertiary)] focus:border-[var(--border-focus)] focus:ring-2 focus:ring-[var(--accent-bg)]';

export const mcpSecondary =
  'inline-flex min-h-9 items-center justify-center gap-1.5 rounded-lg px-3 py-1.5 text-sm text-[var(--text-secondary)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] disabled:opacity-50';

export const mcpPrimary =
  'inline-flex min-h-10 items-center justify-center gap-2 rounded-lg bg-[var(--accent)] px-4 py-2 text-sm font-medium text-[var(--text-on-accent)] hover:brightness-95 disabled:cursor-not-allowed disabled:opacity-50';

type Transport = 'stdio' | 'http' | 'sse';
type Row = { id: string; key: string; value: string; keepEmpty?: boolean };
const row = (key = '', value = '', keepEmpty = false): Row => ({
  id: crypto.randomUUID(),
  key,
  value,
  keepEmpty,
});

function rows(entries?: Record<string, string>): Row[] {
  const values = Object.entries(entries ?? {}).map(([key, value]) => row(key, value));
  return values.length ? values : [row()];
}

function Section({ children }: { children: ReactNode }) {
  return (
    <div className="border-t border-[var(--border-primary)] px-2 py-4 sm:px-3">{children}</div>
  );
}

function Field({ label, children, hint }: { label: string; children: ReactNode; hint?: string }) {
  return (
    <label className="block space-y-2">
      <span className="block text-sm font-medium text-[var(--text-primary)]">{label}</span>
      {children}
      {hint && <span className="block text-xs text-[var(--text-secondary)]">{hint}</span>}
    </label>
  );
}

function Rows({
  title,
  action,
  values,
  onChange,
  keyPlaceholder,
  valuePlaceholder,
  maskValue,
}: {
  title: string;
  action: string;
  values: Row[];
  onChange: (value: Row[]) => void;
  keyPlaceholder: string;
  valuePlaceholder?: string;
  maskValue?: boolean;
}) {
  function change(id: string, field: 'key' | 'value', value: string) {
    onChange(values.map((item) => (item.id === id ? { ...item, [field]: value } : item)));
  }

  return (
    <fieldset className="min-w-0 space-y-2.5">
      <legend className="mb-2 text-sm font-medium text-[var(--text-primary)]">{title}</legend>
      {values.map((item, index) => (
        <div key={item.id} className="flex items-start gap-2">
          <div
            className={
              valuePlaceholder ? 'grid min-w-0 flex-1 gap-2 sm:grid-cols-2' : 'min-w-0 flex-1'
            }
          >
            <input
              className={mcpInput}
              aria-label={`${title} ${index + 1}${valuePlaceholder ? ' 键' : ''}`}
              placeholder={keyPlaceholder}
              value={item.key}
              onChange={(event) => change(item.id, 'key', event.target.value)}
            />
            {valuePlaceholder && (
              <input
                className={mcpInput}
                aria-label={`${title} ${index + 1} 值`}
                placeholder={valuePlaceholder}
                type={maskValue ? 'password' : 'text'}
                autoComplete="off"
                value={item.value}
                onChange={(event) => change(item.id, 'value', event.target.value)}
              />
            )}
          </div>
          <button
            type="button"
            aria-label={`删除${title}第 ${index + 1} 项`}
            className={`${mcpSecondary} min-h-11 shrink-0 px-2 hover:text-[var(--color-error)]`}
            onClick={() => onChange(values.filter((candidate) => candidate.id !== item.id))}
          >
            <Trash2 size={16} />
          </button>
        </div>
      ))}
      <button
        type="button"
        onClick={() => onChange([...values, row()])}
        className={`${mcpSecondary} w-full bg-[var(--bg-hover)] hover:brightness-95`}
      >
        <Plus size={16} /> {action}
      </button>
    </fieldset>
  );
}

function keyedRows(values: Row[], title: string, caseInsensitive = false) {
  const entries: [string, string][] = [];
  const keys = new Set<string>();
  for (const item of values) {
    const key = item.key.trim();
    if (!key && !item.value) continue;
    const identity = caseInsensitive ? key.toLowerCase() : key;
    if (!key) throw new Error(`请填写${title}的键名。`);
    if (keys.has(identity)) throw new Error(`${title}中存在重复的键名。`);
    keys.add(identity);
    entries.push([key, item.value]);
  }
  return Object.fromEntries(entries);
}

export function serverTransport(server?: McpServerEntry): Transport {
  if (!server || server.command) return 'stdio';
  return (server.type ?? server.transport) === 'sse' ? 'sse' : 'http';
}

export function McpServerForm({
  original,
  configuredNames,
  busy,
  onCancel,
  onSave,
}: {
  original?: { name: string; server: McpServerEntry };
  configuredNames: string[];
  busy: boolean;
  onCancel?: () => void;
  onSave: (name: string, entry: McpServerEntry) => Promise<void>;
}) {
  const server = original?.server;
  const initialTransport = serverTransport(server);
  const [name, setName] = useState(original?.name ?? '');
  const [transport, setTransport] = useState<Transport>(initialTransport);
  const [command, setCommand] = useState(server?.command ?? '');
  const [args, setArgs] = useState(() =>
    server?.args?.length ? server.args.map((value) => row(value, '', true)) : [row()]
  );
  const [env, setEnv] = useState(() => rows(server?.env));
  const [passthrough, setPassthrough] = useState(() =>
    server?.env_passthrough?.length ? server.env_passthrough.map((value) => row(value)) : [row()]
  );
  const [cwd, setCwd] = useState(server?.cwd ?? '');
  const [url, setUrl] = useState(server?.url ?? '');
  const [bearer, setBearer] = useState(server?.bearer_token_env_var ?? '');
  const [headers, setHeaders] = useState(() => rows(server?.headers));
  const [envHeaders, setEnvHeaders] = useState(() => rows(server?.env_http_headers));
  const [error, setError] = useState('');
  const transportId = useId();

  async function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (busy) return;
    setError('');
    try {
      const serverName = name.trim();
      if (!serverName || (!original && configuredNames.includes(serverName))) {
        throw new Error(serverName ? '这个服务器名称已存在。' : '请填写服务器名称。');
      }
      const entry: McpServerEntry =
        transport === 'stdio'
          ? {
              command: command.trim(),
              args: args
                .filter((argument) => argument.keepEmpty || argument.key)
                .map((argument) => argument.key),
              env: keyedRows(env, '环境变量'),
              env_passthrough: [
                ...new Set(passthrough.map((item) => item.key.trim()).filter(Boolean)),
              ],
              cwd: cwd.trim() || undefined,
            }
          : {
              url: url.trim(),
              transport: transport === 'sse' ? 'sse' : undefined,
              bearer_token_env_var: bearer.trim() || undefined,
              headers: keyedRows(headers, 'HTTP 请求头', true),
              env_http_headers: keyedRows(envHeaders, '从环境变量读取的请求头', true),
            };
      if (entry.url) {
        // The redacted renderer snapshot retains the original URL spelling.
        let parsed: URL;
        try {
          parsed = new URL(entry.url);
        } catch {
          throw new Error('请输入有效的 MCP URL。');
        }
        if (!['https:', 'http:'].includes(parsed.protocol))
          throw new Error('URL 必须使用 HTTP 或 HTTPS。');
        if (entry.url.includes('<redacted>') && entry.url !== server?.url) {
          throw new Error('修改此 URL 时，请填写完整地址和所需的查询参数。');
        }
      }
      if (
        entry.env_http_headers &&
        Object.values(entry.env_http_headers).some((value) => !value.trim())
      ) {
        throw new Error('请填写请求头对应的环境变量名称。');
      }
      if (entry.env_http_headers) {
        entry.env_http_headers = Object.fromEntries(
          Object.entries(entry.env_http_headers).map(([key, value]) => [key, value.trim()])
        );
      }
      if (server?.disabled) entry.disabled = true;
      if (server?.type && transport === initialTransport) entry.type = server.type;
      await onSave(serverName, entry);
    } catch (failure) {
      setError(failure instanceof Error ? failure.message : String(failure));
    }
  }

  return (
    <form onSubmit={(event) => void submit(event)} className="text-[var(--text-primary)]">
      <h3 className="mb-5 text-lg font-semibold">
        {original ? '编辑 MCP 服务器' : '连接自定义 MCP'}
      </h3>
      <fieldset disabled={busy} className="min-w-0">
        <div className="px-2 pb-4 sm:px-3">
          <Field label="名称">
            <input
              className={mcpInput}
              placeholder="MCP 服务器名称"
              value={name}
              readOnly={Boolean(original)}
              required
              onChange={(event) => setName(event.target.value)}
            />
          </Field>
        </div>

        <Section>
          <div className="flex flex-wrap items-center justify-between gap-3">
            <div>
              <div id={transportId} className="text-sm font-medium">
                连接类型
              </div>
              <p className="mt-1 text-xs text-[var(--text-secondary)]">
                选择 Echo 连接服务器的方式
              </p>
            </div>
            <div
              aria-labelledby={transportId}
              role="group"
              className="flex flex-wrap gap-1 rounded-xl bg-[var(--bg-hover)] p-1"
            >
              {(
                ['stdio', 'http', ...(initialTransport === 'sse' ? ['sse'] : [])] as Transport[]
              ).map((option) => (
                <button
                  key={option}
                  type="button"
                  aria-pressed={transport === option}
                  onClick={() => {
                    setTransport(option);
                    setError('');
                  }}
                  className={`rounded-lg px-3 py-1.5 text-sm transition-colors ${
                    transport === option
                      ? 'bg-[var(--bg-primary)] font-medium text-[var(--text-primary)] shadow-sm'
                      : 'text-[var(--text-secondary)] hover:text-[var(--text-primary)]'
                  }`}
                >
                  {option === 'stdio' ? 'STDIO' : option === 'http' ? 'Streamable HTTP' : 'SSE'}
                </button>
              ))}
            </div>
          </div>
        </Section>

        {transport === 'stdio' ? (
          <>
            <Section>
              <Field label="启动命令" hint="填写可执行文件名或路径，参数逐项填在下方。">
                <input
                  className={mcpInput}
                  placeholder="例如 npx 或 /usr/local/bin/my-mcp"
                  value={command}
                  required
                  onChange={(event) => setCommand(event.target.value)}
                />
              </Field>
            </Section>
            <Section>
              <Rows
                title="参数"
                action="添加参数"
                values={args}
                onChange={setArgs}
                keyPlaceholder="例如 --stdio"
              />
            </Section>
            <Section>
              <Rows
                title="环境变量"
                action="添加环境变量"
                values={env}
                onChange={setEnv}
                keyPlaceholder="变量名"
                valuePlaceholder="值"
                maskValue
              />
            </Section>
            <Section>
              <Rows
                title="环境变量透传"
                action="添加透传变量"
                values={passthrough}
                onChange={setPassthrough}
                keyPlaceholder="Echo 启动环境中的变量名"
              />
            </Section>
            <Section>
              <Field label="工作目录">
                <input
                  className={mcpInput}
                  placeholder="/path/to/project"
                  value={cwd}
                  onChange={(event) => setCwd(event.target.value)}
                />
              </Field>
            </Section>
          </>
        ) : (
          <>
            <Section>
              <Field label="URL">
                <input
                  className={mcpInput}
                  inputMode="url"
                  placeholder="https://mcp.example.com/mcp"
                  value={url}
                  required
                  onChange={(event) => setUrl(event.target.value)}
                />
              </Field>
            </Section>
            <Section>
              <Field label="Bearer Token 环境变量" hint="填写 Echo 启动环境中的变量名。">
                <input
                  className={mcpInput}
                  placeholder="MCP_BEARER_TOKEN"
                  value={bearer}
                  onChange={(event) => setBearer(event.target.value)}
                />
              </Field>
            </Section>
            <Section>
              <Rows
                title="HTTP 请求头"
                action="添加请求头"
                values={headers}
                onChange={setHeaders}
                keyPlaceholder="请求头名称"
                valuePlaceholder="值"
                maskValue
              />
            </Section>
            <Section>
              <Rows
                title="从环境变量读取的请求头"
                action="添加变量请求头"
                values={envHeaders}
                onChange={setEnvHeaders}
                keyPlaceholder="请求头名称"
                valuePlaceholder="环境变量名"
              />
            </Section>
          </>
        )}
      </fieldset>

      {error && (
        <p role="alert" className="my-2 px-2 text-sm text-[var(--color-error)]">
          {error}
        </p>
      )}
      <div className="flex justify-end gap-2 border-t border-[var(--border-primary)] pt-4">
        {onCancel && (
          <button type="button" className={mcpSecondary} disabled={busy} onClick={onCancel}>
            取消
          </button>
        )}
        <button
          type="submit"
          className={mcpPrimary}
          disabled={busy || !name.trim() || !(transport === 'stdio' ? command.trim() : url.trim())}
        >
          {busy ? '保存中…' : '保存'}
        </button>
      </div>
    </form>
  );
}

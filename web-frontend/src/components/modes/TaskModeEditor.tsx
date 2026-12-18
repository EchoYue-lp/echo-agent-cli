import { useEffect, useRef, useState } from 'react';
import {
  ArrowLeft,
  BookOpen,
  Cable,
  Check,
  Puzzle,
  SlidersHorizontal,
  Waypoints,
} from 'lucide-react';
import {
  extensionRequestScope,
  hooksApi,
  mcpApi,
  pluginApi,
  skillsApi,
  toolsApi,
  type Workspace,
} from '../../api/endpoints';
import type { TaskMode } from '../../generated/TaskMode';
import { productDataScope } from '../../lib/productDataScope';
import { emptyMode } from '../../lib/taskModes';
import { BUILTIN_MODES } from '../../lib/workspaceKinds';

const categories = [
  { key: 'skills', label: '技能', icon: BookOpen, hint: '运行时在当前会话激活所选 Skill。' },
  {
    key: 'mcp',
    label: 'MCP',
    icon: Cable,
    hint: '要求所选 MCP 服务已连接。工具调用仍受下方清单限制。',
  },
  { key: 'plugins', label: '插件', icon: Puzzle, hint: '绑定所选插件与依赖的当前版本。' },
  {
    key: 'hooks',
    label: 'Hooks',
    icon: Waypoints,
    hint: '要求这些 Hook 已注册，按原有事件规则触发。',
  },
  {
    key: 'tools',
    label: '工具调用',
    icon: SlidersHorizontal,
    hint: '留空沿用现有权限。选择后只允许调用所选工具，仍需遵守审批规则。',
  },
] as const;
type Category = (typeof categories)[number]['key'];
type Catalog = { names: string[]; omitted?: number; failed?: boolean };
async function fetchCatalog(category: Category, workspace: Workspace | null): Promise<Catalog> {
  const scope = extensionRequestScope(workspace);
  switch (category) {
    case 'skills': {
      const result = await skillsApi.list(scope);
      if (
        result.extension !== 'skills' ||
        result.meta.status === 'failed' ||
        result.receipt?.action !== 'listed'
      )
        throw new Error('未取得技能列表');
      const { items, omitted } = result.receipt.skills;
      return {
        names: items
          .filter((skill) => skill.loaded && !skill.missing_dependencies.length)
          .map((skill) => skill.name),
        omitted,
      };
    }
    case 'mcp':
      return {
        names: (await mcpApi.list(scope))
          .filter((server) => server.status === 'connected')
          .map((server) => server.name),
      };
    case 'plugins': {
      const { plugins, omitted } = await pluginApi.list(scope);
      return {
        names: plugins.filter((plugin) => plugin.enabled).map((plugin) => plugin.name),
        omitted,
      };
    }
    case 'hooks': {
      const { sources, omitted } = await hooksApi.list(scope);
      return {
        names: sources.filter((item) => item.rule_count > 0).map((item) => item.source),
        omitted,
      };
    }
    case 'tools':
      return {
        names: (await toolsApi.list(productDataScope(workspace)))
          .filter((tool) => tool.enabled && tool.policy_enabled)
          .map((tool) => tool.name),
      };
  }
}

export function TaskModeEditor({
  workspace,
  initial,
  modes,
  onClose,
  onSave,
  applyOnSave,
}: {
  applyOnSave: boolean;
  workspace: Workspace | null;
  initial: TaskMode | null;
  modes: TaskMode[];
  onClose: () => void;
  onSave: (mode: TaskMode | null) => void;
}) {
  const [form, setForm] = useState<TaskMode>(initial ?? emptyMode);
  const [catalog, setCatalog] = useState<Partial<Record<Category, Catalog>>>({});
  const [category, setCategory] = useState<Category>('skills');
  const [query, setQuery] = useState('');
  const [refresh, setRefresh] = useState(0);
  const [error, setError] = useState('');
  const [deleting, setDeleting] = useState(false);
  const nameInput = useRef<HTMLInputElement>(null);
  const title = initial ? '编辑模式' : '新建模式';
  useEffect(() => {
    nameInput.current?.focus();
  }, []);
  useEffect(() => {
    let live = true;
    for (const { key } of categories) {
      void fetchCatalog(key, workspace)
        .catch(() => ({ names: [], failed: true }))
        .then((result) => {
          if (live) setCatalog((previous) => ({ ...previous, [key]: result }));
        });
    }
    return () => {
      live = false;
    };
  }, [workspace, refresh]);

  const current = catalog[category];
  const choices = Array.from(new Set([...form[category], ...(current?.names ?? [])])).filter(
    (name) => name.toLowerCase().includes(query.trim().toLowerCase())
  );
  const missing = categories.find(({ key }) =>
    form[key].some((value) => !catalog[key]?.names.includes(value))
  );
  const save = (remove: boolean) => {
    try {
      if (remove) {
        onSave(null);
        return;
      }
      const name = form.name.trim();
      if (!name) {
        nameInput.current?.focus();
        throw new Error('请填写模式名称');
      }
      if (BUILTIN_MODES.some((item) => item.label === name))
        throw new Error('该名称已用于内置模式，请更换名称');
      if (
        modes.some(
          (mode) => mode.name !== initial?.name && mode.name.toLowerCase() === name.toLowerCase()
        )
      )
        throw new Error('已有同名模式，请更换名称');
      if (!form.prompt.trim() && !categories.some(({ key }) => form[key].length))
        throw new Error('请填写提示词或至少选择一项能力');
      if (missing)
        throw new Error('请检查「' + missing.label + '」中的不可用选项，刷新后重试或移除该选项');
      onSave({ ...form, name, prompt: form.prompt.trim() });
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : '无法保存模式');
    }
  };
  return (
    <form
      aria-label={title}
      className="space-y-3"
      onSubmit={(event) => {
        event.preventDefault();
        save(false);
      }}
    >
      <header className="flex items-center gap-2">
        <button
          type="button"
          aria-label="返回模式列表"
          onClick={onClose}
          className="rounded-md p-1 text-[var(--text-secondary)] hover:bg-[var(--bg-hover)]"
        >
          <ArrowLeft size={16} />
        </button>
        <h2>{title}</h2>
      </header>
      <label className="block text-xs font-medium">
        模式名称
        <input
          ref={nameInput}
          maxLength={48}
          value={form.name}
          placeholder="例如，周报助手"
          onChange={(e) => setForm({ ...form, name: e.target.value })}
          className="mt-1.5 block w-full"
        />
      </label>
      <label className="block text-xs font-medium">
        提示词
        <textarea
          className="mt-1.5 block w-full resize-y"
          maxLength={4000}
          rows={3}
          placeholder="描述任务的处理步骤、输出格式和注意事项。请勿填写密钥。"
          value={form.prompt}
          onChange={(e) => setForm({ ...form, prompt: e.target.value })}
        />
      </label>
      <div className="flex flex-wrap items-center justify-between gap-2 break-all text-xs font-medium">
        <span>可用能力 · {workspace?.name ?? '未分组任务'}</span>
        <button
          type="button"
          className="text-[var(--accent)]"
          onClick={() => {
            setCatalog({});
            setRefresh((v) => v + 1);
          }}
        >
          刷新列表
        </button>
      </div>
      <div className="rounded-xl border border-[var(--border-secondary)]">
        <div className="flex flex-wrap border-b border-[var(--border-secondary)] px-1">
          {categories.map(({ key, label, icon: Icon }) => (
            <button
              type="button"
              key={key}
              aria-label={label}
              aria-pressed={category === key}
              onClick={() => {
                setCategory(key);
                setQuery('');
              }}
              className={
                'flex flex-1 items-center justify-center gap-1 whitespace-nowrap border-b-2 px-2 py-2.5 text-xs ' +
                (category === key
                  ? 'border-[var(--accent)] text-[var(--accent)]'
                  : 'border-transparent text-[var(--text-secondary)] hover:bg-[var(--bg-hover)]')
              }
            >
              <Icon size={13} aria-hidden />
              {label}
              {form[key].length > 0 && <span className="text-[10px]">{form[key].length}</span>}
            </button>
          ))}
        </div>
        <div className="p-3 text-xs text-[var(--text-secondary)]">
          <p>{categories.find((item) => item.key === category)?.hint}</p>
          <label className="my-2 block">
            <input
              type="search"
              aria-label="筛选能力"
              placeholder="搜索已启用的能力"
              className="w-full bg-transparent outline-none"
              value={query}
              onChange={(e) => setQuery(e.target.value)}
            />
          </label>
          <div className="max-h-36 min-h-10 overflow-y-auto" aria-live="polite">
            {!current ? (
              <p className="py-4 text-center">正在读取…</p>
            ) : (
              <>
                {current.failed ? (
                  <p role="alert">读取失败，请刷新列表</p>
                ) : (
                  !choices.length && (
                    <p className="py-5 text-center">
                      {query ? '没有匹配项' : '暂无可用项，可在设置中启用后刷新'}
                    </p>
                  )
                )}
                {choices.map((name) => {
                  const checked = form[category].includes(name);
                  return (
                    <label
                      key={name}
                      className="flex cursor-pointer items-center gap-2 rounded-md px-2 py-1.5 hover:bg-[var(--bg-hover)]"
                    >
                      <input
                        type="checkbox"
                        checked={checked}
                        disabled={!checked && form[category].length >= 128}
                        onChange={() =>
                          setForm({
                            ...form,
                            [category]: checked
                              ? form[category].filter((v) => v !== name)
                              : [...form[category], name],
                          })
                        }
                      />
                      <span className="break-all">{name}</span>
                      {!current.names.includes(name) && (
                        <span className="text-[var(--color-error)]">不可用</span>
                      )}
                    </label>
                  );
                })}
                {!!current.omitted && <p>列表另有 {current.omitted} 项未返回</p>}
              </>
            )}
          </div>
        </div>
      </div>
      <p className="text-xs text-[var(--text-tertiary)]">
        模式保存在本机当前工作空间。已发送和排队中的消息保持原模式。
      </p>
      {error && (
        <p role="alert" className="text-sm text-[var(--color-error)]">
          {error}
        </p>
      )}
      <footer className="sticky bottom-0 flex flex-wrap items-center justify-end gap-2 border-t border-[var(--border-secondary)] bg-[var(--settings-content-bg)] py-3 text-sm">
        {initial && (
          <button
            type="button"
            className="mr-auto text-[var(--color-error)]"
            onClick={() => (deleting ? save(true) : setDeleting(true))}
          >
            {deleting ? '确认删除模式' : '删除模式'}
          </button>
        )}
        <button type="button" onClick={onClose} className="btn btn-secondary">
          取消
        </button>
        <button type="submit" className="btn btn-primary">
          <Check size={14} />
          {applyOnSave ? '保存并使用' : '保存模式'}
        </button>
      </footer>
    </form>
  );
}

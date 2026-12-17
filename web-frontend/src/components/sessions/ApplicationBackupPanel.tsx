import { useState } from 'react';
import { applicationBackupApi, type ApplicationBackupRestore } from '../../api/endpoints';
import { productDataScope } from '../../lib/productDataScope';
import { errorMessage, fileSystem, isTauri } from '../../lib/tauri-bridge';
import { useWorkspaceStore } from '../../stores/workspaceStore';

const dependencyStatus = {
  present: '原路径存在',
  missing: '缺失',
  reconnect_required: '需要重新连接',
  unverified: '未能确认',
  informational: '说明',
} satisfies Record<ApplicationBackupRestore['external_dependencies'][number]['status'], string>;

/**
 * 应用数据备份与恢复表单。备份与恢复只通过原 applicationBackupApi 执行；
 * 外部项目、用户数据库和远端环境仅按恢复回执展示为依赖，不补造恢复结果。
 */
export function ApplicationBackupPanel() {
  const workspace = useWorkspaceStore((state) => state.current);
  const [packageRoot, setPackageRoot] = useState('');
  const [destination, setDestination] = useState('');
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [created, setCreated] = useState<string | null>(null);
  const [restored, setRestored] = useState<ApplicationBackupRestore | null>(null);

  if (!isTauri()) {
    return (
      <p role="status" className="text-sm text-[var(--text-secondary)]">
        应用数据备份与恢复仅支持 Echo 桌面应用。
      </p>
    );
  }

  const run = async (operation: 'create' | 'restore') => {
    const target = destination.trim();
    const source = packageRoot.trim();
    const scope = productDataScope(workspace);
    setError(null);
    setCreated(null);
    setRestored(null);
    setPending(true);
    try {
      if (operation === 'create') {
        setCreated(await applicationBackupApi.create(scope, target));
      } else {
        setRestored(await applicationBackupApi.restore(source, target));
      }
    } catch (failure) {
      setError(errorMessage(failure));
    } finally {
      setPending(false);
    }
  };

  const selectPackage = async () => {
    try {
      const path = await fileSystem.selectDirectory('选择应用数据备份包');
      if (path) setPackageRoot(path);
    } catch (failure) {
      setError(errorMessage(failure));
    }
  };

  return (
    <fieldset
      disabled={pending}
      className="space-y-2 rounded-lg border border-[var(--border-primary)] p-3 text-xs"
    >
      <legend className="px-1 text-sm font-semibold">应用数据备份</legend>
      <p>
        备份范围为{workspace ? `工作区「${workspace.name}」` : '全局会话'}。恢复将数据安装到新目录。
      </p>
      <label className="block">
        <span>新目标目录</span>
        <input
          className="mt-1 block w-full rounded border border-[var(--border-primary)] bg-[var(--bg-primary)] px-2 py-1.5"
          value={destination}
          onChange={(event) => setDestination(event.target.value)}
          placeholder="输入尚不存在的目录的绝对路径"
        />
      </label>
      <button
        type="button"
        className="restore-btn rounded-md px-2 py-1"
        disabled={!destination.trim()}
        onClick={() => void run('create')}
      >
        创建备份
      </button>
      <div className="flex items-end gap-2">
        <label className="min-w-0 flex-1">
          <span>备份包目录</span>
          <input
            className="mt-1 block w-full rounded border border-[var(--border-primary)] bg-[var(--bg-primary)] px-2 py-1.5"
            value={packageRoot}
            onChange={(event) => setPackageRoot(event.target.value)}
          />
        </label>
        <button
          type="button"
          className="restore-btn rounded-md px-2 py-1"
          onClick={() => void selectPackage()}
        >
          选择目录
        </button>
        <button
          type="button"
          className="restore-btn rounded-md px-2 py-1"
          disabled={!packageRoot.trim() || !destination.trim()}
          onClick={() => void run('restore')}
        >
          恢复备份
        </button>
      </div>
      <div role="status" className="break-all">
        {pending && '正在处理应用数据…'}
        {created && `备份已创建于 ${created}`}
        {restored && `应用数据已恢复到 ${restored.data_root}`}
      </div>
      {error && (
        <p role="alert" className="break-words">
          {error}
        </p>
      )}
      {restored && restored.external_dependencies.length > 0 && (
        <div className="space-y-1">
          <h4 className="font-semibold">外部依赖</h4>
          <ul className="space-y-1">
            {restored.external_dependencies.map((dependency) => (
              <li
                className="break-all"
                key={JSON.stringify([dependency.kind, dependency.location, dependency.reason])}
              >
                <strong>{dependencyStatus[dependency.status]}</strong> · {dependency.location}
                <div>{dependency.reason}</div>
              </li>
            ))}
          </ul>
        </div>
      )}
    </fieldset>
  );
}

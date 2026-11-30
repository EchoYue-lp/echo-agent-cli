import { useCallback, useEffect, useState } from 'react';
import { Save, RotateCcw, Plus, Clock } from 'lucide-react';
import {
  applicationBackupApi,
  sessionApi,
  type ApplicationBackupRestore,
} from '../../api/endpoints';
import { productDataScope } from '../../lib/productDataScope';
import { errorMessage, fileSystem, isTauri } from '../../lib/tauri-bridge';
import type { SnapshotInfo } from '../../types/api';
import { useConversationStore } from '../../stores/conversationStore';
import { useWorkspaceStore } from '../../stores/workspaceStore';

const dependencyStatus = {
  present: '原路径存在',
  missing: '缺失',
  reconnect_required: '需要重新连接',
  unverified: '未能确认',
  informational: '说明',
} satisfies Record<ApplicationBackupRestore['external_dependencies'][number]['status'], string>;

function ApplicationBackupPanel() {
  const workspace = useWorkspaceStore((state) => state.current);
  const [packageRoot, setPackageRoot] = useState('');
  const [destination, setDestination] = useState('');
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [created, setCreated] = useState<string | null>(null);
  const [restored, setRestored] = useState<ApplicationBackupRestore | null>(null);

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

export function SessionsPanel() {
  const [snapshots, setSnapshots] = useState<SnapshotInfo[]>([]);
  const [loading, setLoading] = useState(false);
  const [msg, setMsg] = useState<string | null>(null);
  const workspaceId = useConversationStore((state) => state.workspaceId);
  const conversationId = useConversationStore((state) => state.activeId);

  const load = useCallback(async () => {
    setLoading(true);
    try {
      if (!conversationId) {
        setSnapshots([]);
      } else {
        const data = await sessionApi.listCheckpoints(workspaceId, conversationId);
        setSnapshots(data);
      }
    } catch (e) {
      console.error(e);
    }
    setLoading(false);
  }, [conversationId, workspaceId]);

  useEffect(() => {
    load();
  }, [load]);

  const create = async () => {
    setLoading(true);
    setMsg(null);
    try {
      if (!conversationId) throw new Error('请先选择一个会话');
      const res = await sessionApi.createCheckpoint(workspaceId, conversationId);
      setMsg(res.success ? `检查点已创建：${res.snapshot_id?.slice(0, 8)}...` : '失败');
      await load();
    } catch (e: unknown) {
      setMsg(`错误：${e instanceof Error ? e.message : '未知'}`);
    }
    setLoading(false);
  };

  const restore = async (id: string) => {
    setLoading(true);
    setMsg(null);
    try {
      if (!conversationId) throw new Error('请先选择一个会话');
      const res = await sessionApi.restoreCheckpoint(workspaceId, conversationId, id);
      setMsg(res.success ? `已恢复到 ${res.restored_to?.slice(0, 8)}...` : '恢复失败');
    } catch (e: unknown) {
      setMsg(`错误：${e instanceof Error ? e.message : '未知'}`);
    }
    setLoading(false);
  };

  const formatTime = (ts: number) => {
    const d = new Date(ts * 1000);
    return d.toLocaleString();
  };

  return (
    <div className="p-3 space-y-3">
      {isTauri() && <ApplicationBackupPanel />}
      <div className="flex items-center justify-between">
        <h3 className="text-sm font-semibold" style={{ color: 'var(--text-primary)' }}>
          会话检查点 ({snapshots.length})
        </h3>
        <button
          onClick={create}
          disabled={loading || !conversationId}
          className="flex items-center gap-1 rounded-lg px-2.5 py-1 text-xs font-medium transition-colors"
          style={{ background: 'var(--accent)', color: 'var(--text-on-accent)' }}
        >
          <Plus size={12} />
          创建
        </button>
      </div>

      {msg && (
        <div
          className="rounded-lg px-3 py-2 text-xs"
          style={{
            background: 'var(--accent-bg)',
            color: 'var(--accent)',
          }}
        >
          {msg}
        </div>
      )}

      {loading && snapshots.length === 0 && (
        <div className="py-8 text-center text-xs" style={{ color: 'var(--text-tertiary)' }}>
          <div className="spinner mx-auto mb-2" />
          加载中...
        </div>
      )}

      {snapshots.length === 0 && !loading && (
        <div className="py-8 text-center text-xs" style={{ color: 'var(--text-tertiary)' }}>
          <Save size={24} className="mx-auto mb-2" />
          暂无检查点
          <br />
          点击"创建"保存当前会话状态
        </div>
      )}

      {snapshots.map((s) => (
        <div
          key={s.id}
          className="rounded-lg border p-3 transition-colors"
          style={{
            borderColor: 'var(--border-primary)',
            background: 'var(--bg-primary)',
          }}
        >
          <div className="flex items-center justify-between">
            <div className="min-w-0 flex-1">
              <div className="flex items-center gap-2">
                <Save size={12} style={{ color: 'var(--accent)' }} />
                <span
                  className="truncate font-mono text-xs font-medium"
                  style={{ color: 'var(--text-primary)' }}
                >
                  {s.id.slice(0, 12)}...
                </span>
              </div>
              <div
                className="mt-1 flex items-center gap-3 text-[11px]"
                style={{ color: 'var(--text-tertiary)' }}
              >
                <span className="flex items-center gap-1">
                  <Clock size={10} />
                  {formatTime(s.created_at)}
                </span>
                <span>迭代：{s.iteration}</span>
              </div>
            </div>
            <button
              onClick={() => restore(s.id)}
              disabled={loading}
              className="restore-btn flex items-center gap-1 rounded-md px-2 py-1 text-[11px] font-medium transition-colors"
            >
              <RotateCcw size={10} />
              恢复
            </button>
          </div>
        </div>
      ))}
    </div>
  );
}

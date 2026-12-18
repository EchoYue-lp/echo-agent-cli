import { StatCard } from './StatCard';
import { Clock, Pin, Play, RefreshCw, Sparkles } from 'lucide-react';
import type { CuratorStatus, CuratorTransition } from '../../types/api';

export function SkillMaintenance({
  curatorLoading,
  curatorMsg,
  curatorStatus,
  transitions,
  runCurator,
}: {
  curatorLoading: boolean;
  curatorMsg: string | null;
  curatorStatus: CuratorStatus | null;
  transitions: CuratorTransition[];
  runCurator: () => Promise<void>;
}) {
  return (
    <section>
      <div className="flex items-center justify-between mb-3">
        <div className="flex items-center gap-2">
          <Sparkles size={14} style={{ color: 'var(--accent)' }} />
          <h3 className="text-sm font-semibold" style={{ color: 'var(--text-primary)' }}>
            技能策展
          </h3>
        </div>
        <span className="text-[10px]" style={{ color: 'var(--text-tertiary)' }}>
          Active → Stale → Archived
        </span>
      </div>

      {curatorStatus && (
        <div className="grid grid-cols-5 gap-2 mb-3">
          <StatCard label="总计" value={curatorStatus.total} />
          <StatCard label="活跃" value={curatorStatus.active} color="var(--color-success)" />
          <StatCard label="过时" value={curatorStatus.stale} color="var(--color-warning, orange)" />
          <StatCard label="归档" value={curatorStatus.archived} color="var(--text-tertiary)" />
          <StatCard label="已固定" value={curatorStatus.pinned} icon={<Pin size={10} />} />
        </div>
      )}

      {curatorStatus?.last_run_at && (
        <div
          className="flex items-center gap-1.5 mb-3 text-[10px]"
          style={{ color: 'var(--text-tertiary)' }}
        >
          <Clock size={10} />
          上次运行: {new Date(curatorStatus.last_run_at).toLocaleString()}
        </div>
      )}

      <button
        onClick={runCurator}
        disabled={curatorLoading}
        className="flex w-full items-center justify-center gap-2 rounded-lg py-2.5 text-xs font-medium transition-colors"
        style={{
          background: curatorLoading ? 'var(--border-primary)' : 'var(--action-run)',
          color: curatorLoading ? 'var(--text-tertiary)' : 'var(--text-on-run)',
        }}
      >
        {curatorLoading ? (
          <>
            <RefreshCw size={12} className="animate-spin" /> 运行中...
          </>
        ) : (
          <>
            <Play size={12} /> 运行策展
          </>
        )}
      </button>

      {curatorMsg && (
        <div
          className="mt-2 rounded-lg px-3 py-2 text-xs"
          style={{
            background: curatorMsg.startsWith('Error')
              ? 'var(--color-error-bg, rgba(239,68,68,0.1))'
              : 'var(--accent-bg)',
            color: curatorMsg.startsWith('Error') ? 'var(--color-error)' : 'var(--accent)',
          }}
        >
          {curatorMsg}
        </div>
      )}

      {transitions.length > 0 && (
        <div className="mt-2 rounded-lg border" style={{ borderColor: 'var(--border-primary)' }}>
          <div className="border-b px-3 py-2" style={{ borderColor: 'var(--border-primary)' }}>
            <span className="text-[11px] font-medium" style={{ color: 'var(--text-secondary)' }}>
              状态变更 ({transitions.length})
            </span>
          </div>
          <div className="divide-y" style={{ borderColor: 'var(--border-primary)' }}>
            {transitions.map((t, i) => (
              <div
                key={i}
                className="flex items-center justify-between px-3 py-2 text-xs"
                style={{ color: 'var(--text-secondary)' }}
              >
                <span className="font-medium" style={{ color: 'var(--text-primary)' }}>
                  {t.skill}
                </span>
                <span className="font-mono text-[10px]">
                  {t.from} → {t.to}
                </span>
              </div>
            ))}
          </div>
        </div>
      )}

      {!curatorStatus && (
        <div className="py-4 text-center text-xs" style={{ color: 'var(--text-tertiary)' }}>
          <Sparkles size={20} className="mx-auto mb-1" />
          尚无策展数据。
        </div>
      )}
    </section>
  );
}

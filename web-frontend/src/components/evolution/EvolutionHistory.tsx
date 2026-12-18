import { StatCard } from './StatCard';
import { AlertTriangle, Clock, Database, RefreshCw } from 'lucide-react';
import type { DashboardMetrics } from '../../types/api';

export function EvolutionHistory({
  dashboard,
  loadingDashboard,
  loadDashboard,
  triggerDelivery,
}: {
  dashboard: DashboardMetrics | null;
  loadingDashboard: boolean;
  loadDashboard: () => Promise<void>;
  triggerDelivery: {
    pending: number;
    failures: number;
    rejected: number;
    last_error?: string | null;
  } | null;
}) {
  return (
    <section>
      <div className="flex items-center justify-between mb-3">
        <div className="flex items-center gap-2">
          <Database size={14} style={{ color: 'var(--accent)' }} />
          <h3 className="text-sm font-semibold" style={{ color: 'var(--text-primary)' }}>
            进化概览
          </h3>
        </div>
        <button
          onClick={loadDashboard}
          disabled={loadingDashboard}
          className="flex items-center gap-1 text-[10px] font-medium transition-colors"
          style={{ color: 'var(--accent)' }}
        >
          <RefreshCw size={10} className={loadingDashboard ? 'animate-spin' : ''} />
          刷新
        </button>
      </div>

      {dashboard ? (
        <>
          <div className="mb-3 max-w-36">
            <StatCard
              label="总记忆"
              value={dashboard.total_memories}
              icon={<Database size={10} />}
            />
          </div>

          {triggerDelivery &&
            (triggerDelivery.pending > 0 ||
              triggerDelivery.failures > 0 ||
              triggerDelivery.rejected > 0) && (
              <div
                className="mb-3 flex items-start gap-1.5 rounded-md border px-2.5 py-2 text-[10px]"
                style={{
                  borderColor: 'var(--color-warning, orange)',
                  color: 'var(--text-secondary)',
                }}
              >
                <AlertTriangle
                  size={10}
                  className="mt-0.5 shrink-0"
                  style={{ color: 'var(--color-warning, orange)' }}
                />
                <span>
                  记忆候选投递: {triggerDelivery.pending} 条待处理，
                  {triggerDelivery.failures} 次失败，{triggerDelivery.rejected} 条未接管
                  {triggerDelivery.last_error ? `。最近错误: ${triggerDelivery.last_error}` : ''}
                </span>
              </div>
            )}

          {dashboard.tool_diagnostics.repeated_failures.length > 0 && (
            <div
              className="mb-3 space-y-1 rounded-md border px-2.5 py-2"
              style={{
                borderColor: 'var(--color-warning, orange)',
                color: 'var(--text-secondary)',
              }}
            >
              {dashboard.tool_diagnostics.repeated_failures.map((failure) => (
                <div
                  key={`${failure.tool_name}-${failure.error_class}-${failure.pattern}`}
                  className="flex items-start gap-1.5 text-[10px]"
                >
                  <AlertTriangle
                    size={10}
                    className="mt-0.5 shrink-0"
                    style={{ color: 'var(--color-warning, orange)' }}
                  />
                  <span className="min-w-0 truncate">
                    {failure.tool_name} 在 {failure.distinct_run_count} 个任务中重复失败
                  </span>
                </div>
              ))}
            </div>
          )}

          {/* 按记忆类型分布 */}
          {Object.keys(dashboard.memory_by_type).length > 0 && (
            <div
              className="rounded-lg border mb-2"
              style={{ borderColor: 'var(--border-primary)' }}
            >
              <div className="border-b px-3 py-2" style={{ borderColor: 'var(--border-primary)' }}>
                <span
                  className="text-[11px] font-medium"
                  style={{ color: 'var(--text-secondary)' }}
                >
                  按类型分布
                </span>
              </div>
              <div
                className="max-h-40 overflow-y-auto divide-y"
                style={{ borderColor: 'var(--border-primary)' }}
              >
                {Object.entries(dashboard.memory_by_type)
                  .sort(([, a], [, b]) => b.count - a.count)
                  .map(([type, s]) => (
                    <div
                      key={type}
                      className="flex items-center justify-between px-3 py-1.5 text-xs"
                      style={{ color: 'var(--text-secondary)' }}
                    >
                      <span className="truncate" style={{ maxWidth: '140px' }}>
                        {type}
                      </span>
                      <div className="flex items-center gap-3 shrink-0">
                        <span>{s.count} 条</span>
                        <span title="活跃 / 归档" style={{ color: 'var(--text-tertiary)' }}>
                          {s.active_count}/{s.archived_count}
                        </span>
                        <span
                          title="平均置信度"
                          className="font-mono"
                          style={{ color: 'var(--accent)' }}
                        >
                          {s.avg_confidence.toFixed(2)}
                        </span>
                      </div>
                    </div>
                  ))}
              </div>
            </div>
          )}

          {/* 最近变更活动 */}
          {dashboard.recent_activities.length > 0 && (
            <div className="rounded-lg border" style={{ borderColor: 'var(--border-primary)' }}>
              <div className="border-b px-3 py-2" style={{ borderColor: 'var(--border-primary)' }}>
                <span
                  className="text-[11px] font-medium"
                  style={{ color: 'var(--text-secondary)' }}
                >
                  最近变更
                </span>
              </div>
              <div
                className="max-h-32 overflow-y-auto divide-y"
                style={{ borderColor: 'var(--border-primary)' }}
              >
                {dashboard.recent_activities.slice(0, 6).map((a, i) => (
                  <div
                    key={i}
                    className="flex items-center gap-2 px-3 py-1.5 text-xs"
                    style={{ color: 'var(--text-secondary)' }}
                  >
                    <span
                      className="rounded-md px-1.5 py-0.5 text-[9px] shrink-0"
                      style={{
                        background: 'var(--bg-hover)',
                        color: 'var(--text-tertiary)',
                      }}
                    >
                      {a.activity_type}
                    </span>
                    <span className="truncate">{a.description || '—'}</span>
                  </div>
                ))}
              </div>
            </div>
          )}

          {dashboard.generated_at && (
            <div
              className="flex items-center gap-1.5 mt-1 text-[10px]"
              style={{ color: 'var(--text-tertiary)' }}
            >
              <Clock size={10} />
              生成于 {new Date(dashboard.generated_at).toLocaleString()}
            </div>
          )}
        </>
      ) : (
        <div className="py-4 text-center text-xs" style={{ color: 'var(--text-tertiary)' }}>
          {loadingDashboard ? (
            <RefreshCw size={16} className="mx-auto mb-1 animate-spin" />
          ) : (
            <Database size={20} className="mx-auto mb-1" />
          )}
          {loadingDashboard ? '加载中...' : '暂无变更记录。'}
        </div>
      )}
    </section>
  );
}

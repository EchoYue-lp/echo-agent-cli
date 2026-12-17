import { lazy, Suspense, useEffect, useState } from 'react';
import { Activity, ShieldCheck } from 'lucide-react';
import { ErrorBoundary } from '../common/ErrorBoundary';
import type { SettingsSection } from '../../stores/uiStore';

// 运行观测与审计各自保留原页面与按需加载，合并页只统一入口和内部 tab。
const ObservabilityPanel = lazy(() =>
  import('../observability/ObservabilityPanel').then((module) => ({
    default: module.ObservabilityPanel,
  }))
);
const AuditPanel = lazy(() =>
  import('../audit/AuditPanel').then((module) => ({ default: module.AuditPanel }))
);

type DiagnosticsSection = Extract<SettingsSection, 'observability' | 'audit'>;

const sections: ReadonlyArray<{
  id: DiagnosticsSection;
  label: string;
  icon: typeof Activity;
}> = [
  { id: 'observability', label: '运行观测', icon: Activity },
  { id: 'audit', label: '审计', icon: ShieldCheck },
];

export function RunDiagnosticsPanel({ initialSection }: { initialSection?: string }) {
  const [section, setSection] = useState<DiagnosticsSection>(() =>
    initialSection === 'audit' ? 'audit' : 'observability'
  );

  useEffect(() => {
    if (initialSection === 'observability' || initialSection === 'audit') {
      setSection((current) => (current === initialSection ? current : initialSection));
    }
  }, [initialSection]);

  const ActivePanel = section === 'audit' ? AuditPanel : ObservabilityPanel;
  return (
    <div className="space-y-4">
      <div
        role="tablist"
        aria-label="运行诊断分类"
        className="flex items-center gap-1 border-b border-[var(--border-secondary)]"
      >
        {sections.map(({ id, label, icon: Icon }) => {
          const active = section === id;
          return (
            <button
              key={id}
              type="button"
              role="tab"
              id={`run-diagnostics-tab-${id}`}
              aria-selected={active}
              aria-controls={`run-diagnostics-panel-${id}`}
              onClick={() => setSection(id)}
              className={`flex items-center gap-1.5 rounded-t-md border-b-2 px-3 py-2 text-xs font-medium transition-colors focus-visible:outline-2 focus-visible:outline-[var(--accent)] ${
                active
                  ? 'border-[var(--accent)] text-[var(--text-primary)]'
                  : 'border-transparent text-[var(--text-secondary)] hover:text-[var(--text-primary)]'
              }`}
            >
              <Icon size={13} />
              {label}
            </button>
          );
        })}
      </div>
      {sections.map(({ id }) => (
        <div
          key={id}
          role="tabpanel"
          id={`run-diagnostics-panel-${id}`}
          aria-labelledby={`run-diagnostics-tab-${id}`}
          hidden={section !== id}
        >
          {section === id && (
            <ErrorBoundary
              key={section}
              fallback={
                <div role="alert" className="space-y-2 text-sm text-[var(--text-secondary)]">
                  <p>此子页面加载失败。你可以切换其它分类，或刷新页面后再试。</p>
                  <button
                    type="button"
                    className="btn btn-secondary"
                    onClick={() => window.location.reload()}
                  >
                    刷新页面
                  </button>
                </div>
              }
            >
              <Suspense
                fallback={
                  <div
                    role="status"
                    className="flex min-h-40 items-center justify-center text-sm text-[var(--text-secondary)]"
                  >
                    正在加载…
                  </div>
                }
              >
                <ActivePanel />
              </Suspense>
            </ErrorBoundary>
          )}
        </div>
      ))}
    </div>
  );
}

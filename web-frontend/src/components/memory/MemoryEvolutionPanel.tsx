import { lazy, Suspense, useEffect, useState } from 'react';
import { Brain, Sparkles } from 'lucide-react';
import { ErrorBoundary } from '../common/ErrorBoundary';
import type { SettingsSection } from '../../stores/uiStore';

// 两个旧页面继续按需加载；合并页只提供统一的 tab 容器，不改变各自 API 与状态权威。
const MemoryPanel = lazy(() =>
  import('./MemoryPanel').then((module) => ({ default: module.MemoryPanel }))
);
const EvolutionPanel = lazy(() =>
  import('../evolution/EvolutionPanel').then((module) => ({ default: module.EvolutionPanel }))
);

type MemoryEvolutionSection = Extract<SettingsSection, 'memory' | 'evolution'>;

const sections: ReadonlyArray<{
  id: MemoryEvolutionSection;
  label: string;
  icon: typeof Brain;
}> = [
  { id: 'memory', label: '记忆', icon: Brain },
  { id: 'evolution', label: '自进化', icon: Sparkles },
];

export function MemoryEvolutionPanel({ initialSection }: { initialSection?: string }) {
  const [section, setSection] = useState<MemoryEvolutionSection>(() =>
    initialSection === 'evolution' ? 'evolution' : 'memory'
  );

  useEffect(() => {
    if (initialSection === 'memory' || initialSection === 'evolution') {
      setSection((current) => (current === initialSection ? current : initialSection));
    }
  }, [initialSection]);

  const ActivePanel = section === 'evolution' ? EvolutionPanel : MemoryPanel;
  return (
    <div className="space-y-4">
      <div
        role="tablist"
        aria-label="记忆与自进化分类"
        className="flex items-center gap-1 border-b border-[var(--border-secondary)]"
      >
        {sections.map(({ id, label, icon: Icon }) => {
          const active = section === id;
          return (
            <button
              key={id}
              type="button"
              role="tab"
              id={`memory-evolution-tab-${id}`}
              aria-selected={active}
              aria-controls={`memory-evolution-panel-${id}`}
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
          id={`memory-evolution-panel-${id}`}
          aria-labelledby={`memory-evolution-tab-${id}`}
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

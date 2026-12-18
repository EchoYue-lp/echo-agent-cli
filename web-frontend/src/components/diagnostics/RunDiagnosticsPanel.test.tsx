// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';

vi.mock('../observability/ObservabilityPanel', () => ({
  ObservabilityPanel: () => <div>运行观测内容</div>,
}));
vi.mock('../audit/AuditPanel', () => ({ AuditPanel: () => <div>审计日志内容</div> }));

import { RunDiagnosticsPanel } from './RunDiagnosticsPanel';

afterEach(cleanup);

it('merges run observability and audit records behind internal tabs', async () => {
  render(<RunDiagnosticsPanel />);
  expect(screen.getByRole('tablist', { name: '运行诊断分类' })).toBeTruthy();
  const observabilityTab = screen.getByRole('tab', { name: '运行观测' });
  const auditTab = screen.getByRole('tab', { name: '审计' });
  expect(observabilityTab.getAttribute('aria-selected')).toBe('true');
  expect(await screen.findByText('运行观测内容')).toBeTruthy();
  expect(screen.queryByText('审计日志内容')).toBeNull();

  fireEvent.click(auditTab);
  expect(auditTab.getAttribute('aria-selected')).toBe('true');
  expect(await screen.findByText('审计日志内容')).toBeTruthy();
  expect(screen.queryByText('运行观测内容')).toBeNull();
});

it('opens the audit tab for legacy audit entry links', async () => {
  render(<RunDiagnosticsPanel initialSection="audit" />);
  expect(screen.getByRole('tab', { name: '审计' }).getAttribute('aria-selected')).toBe('true');
  expect(await screen.findByText('审计日志内容')).toBeTruthy();
});

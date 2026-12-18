// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';

vi.mock('./MemoryPanel', () => ({ MemoryPanel: () => <div>记忆面板内容</div> }));
vi.mock('../evolution/EvolutionPanel', () => ({
  EvolutionPanel: () => <div>自进化面板内容</div>,
}));

import { MemoryEvolutionPanel } from './MemoryEvolutionPanel';

afterEach(cleanup);

it('combines memory and self-evolution behind accessible internal tabs', async () => {
  render(<MemoryEvolutionPanel />);
  const tablist = screen.getByRole('tablist', { name: '记忆与自进化分类' });
  const memoryTab = screen.getByRole('tab', { name: '记忆' });
  const evolutionTab = screen.getByRole('tab', { name: '自进化' });
  expect(memoryTab.getAttribute('aria-selected')).toBe('true');
  expect(evolutionTab.getAttribute('aria-selected')).toBe('false');
  expect(await screen.findByText('记忆面板内容')).toBeTruthy();
  expect(screen.queryByText('自进化面板内容')).toBeNull();

  fireEvent.click(evolutionTab);
  expect(evolutionTab.getAttribute('aria-selected')).toBe('true');
  expect(await screen.findByText('自进化面板内容')).toBeTruthy();
  expect(screen.queryByText('记忆面板内容')).toBeNull();
  expect(tablist).toBeTruthy();
});

it('can open the self-evolution tab directly through the legacy section hint', async () => {
  render(<MemoryEvolutionPanel initialSection="evolution" />);
  expect(screen.getByRole('tab', { name: '自进化' }).getAttribute('aria-selected')).toBe('true');
  expect(await screen.findByText('自进化面板内容')).toBeTruthy();
});

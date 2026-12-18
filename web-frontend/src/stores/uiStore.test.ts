// @vitest-environment jsdom
import { beforeEach, describe, expect, it } from 'vitest';

Object.defineProperty(window, 'matchMedia', {
  configurable: true,
  value: () => ({ matches: false }),
});

const { useUiStore } = await import('./uiStore');

describe('settings navigation', () => {
  beforeEach(() => {
    useUiStore.setState({
      settingsOpen: false,
      activeSettingsTab: 'providers',
      activeSettingsSection: null,
    });
  });

  it('打开设置直接进入模型页', () => {
    useUiStore.getState().openSettings();

    expect(useUiStore.getState().settingsOpen).toBe(true);
    expect(useUiStore.getState().activeSettingsTab).toBe('providers');
  });

  it('keeps direct model settings navigation explicit', () => {
    useUiStore.getState().setActiveSettingsTab('providers');

    expect(useUiStore.getState().settingsOpen).toBe(true);
    expect(useUiStore.getState().activeSettingsTab).toBe('providers');
    expect(useUiStore.getState().activeSettingsSection).toBeNull();
  });

  it.each([
    ['sessions', 'backup', null],
    ['archives', 'backup', null],
    ['compress', 'diagnostics', 'observability'],
    ['audit', 'diagnostics', 'audit'],
    ['observability', 'diagnostics', 'observability'],
    ['evolution', 'memory', 'evolution'],
  ] as const)(
    'maps legacy settings id %s to %s without losing its section hint',
    (legacy, mapped, section) => {
      useUiStore.getState().setActiveSettingsTab(legacy);

      expect(useUiStore.getState().settingsOpen).toBe(true);
      expect(useUiStore.getState().activeSettingsTab).toBe(mapped);
      expect(useUiStore.getState().activeSettingsSection).toBe(section);
    }
  );

  it('falls back to the model page for unknown settings ids', () => {
    useUiStore.getState().setActiveSettingsTab('lsp' as never);

    expect(useUiStore.getState().activeSettingsTab).toBe('providers');
    expect(useUiStore.getState().activeSettingsSection).toBeNull();
  });
});

describe('workspace reconnect presentation intent', () => {
  it('carries only target id and generation and clears it on cancellation or a new create intent', () => {
    const target = { workspaceId: 'ubuntu-project', workspaceGeneration: 'original-generation' };
    useUiStore.getState().openWorkspaceDialog('ssh', target);
    expect(useUiStore.getState().workspaceDialogOpen).toBe(true);
    expect(useUiStore.getState().workspaceDialogReconnect).toEqual(target);
    useUiStore.getState().closeWorkspaceDialog();
    expect(useUiStore.getState().workspaceDialogReconnect).toBeNull();
    useUiStore.getState().openWorkspaceDialog('ssh', target);
    useUiStore.getState().openWorkspaceDialog('new_local');
    expect(useUiStore.getState().workspaceDialogReconnect).toBeNull();
  });
});

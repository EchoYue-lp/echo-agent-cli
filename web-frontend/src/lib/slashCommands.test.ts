import { describe, expect, it, vi } from 'vitest';
import {
  SLASH_COMMANDS,
  dispatchGuiSlashCommand,
  filterCommands,
  type GuiSlashHandlers,
} from './slashCommands';

function handlers() {
  return {
    clear: vi.fn(),
    goal: vi.fn(),
    side: vi.fn(),
    tasks: vi.fn(),
    analysis: vi.fn(),
    research: vi.fn(),
    files: vi.fn(),
    extract: vi.fn(),
  } satisfies GuiSlashHandlers;
}

describe('GUI slash command registry', () => {
  it('dispatches every visible command to a real GUI handler', async () => {
    for (const command of SLASH_COMMANDS) {
      const commandHandlers = handlers();
      await expect(dispatchGuiSlashCommand(command.name, commandHandlers)).resolves.toBe(true);
      expect(commandHandlers[command.target]).toHaveBeenCalledOnce();
    }
  });

  it('keeps unsupported chat-like commands out of the palette', async () => {
    expect(filterCommands('/model')).toEqual([]);
    expect(filterCommands('/git')).toEqual([]);
    await expect(dispatchGuiSlashCommand('/unknown', handlers())).resolves.toBe(false);
  });

  it.each(['/workflow', '/workflows run old-id', '/WORKFLOW create 名称\n节点'])(
    'rejects the retired graph command %s without invoking a handler',
    async (input) => {
      const commandHandlers = handlers();
      expect(filterCommands('/workflow')).toEqual([]);
      await expect(dispatchGuiSlashCommand(input, commandHandlers)).rejects.toThrow('已退役');
      for (const handler of Object.values(commandHandlers)) expect(handler).not.toHaveBeenCalled();
    }
  );

  it('dispatches aliases to the same handler', async () => {
    const commandHandlers = handlers();
    await expect(dispatchGuiSlashCommand('/papers', commandHandlers)).resolves.toBe(true);
    expect(commandHandlers.research).toHaveBeenCalledOnce();
  });

  it('opens Goal and Side locally and preserves argument case and multiline text', async () => {
    const commandHandlers = handlers();
    await expect(dispatchGuiSlashCommand('/goal', commandHandlers)).resolves.toBe(true);
    expect(commandHandlers.goal).toHaveBeenCalledWith('');
    await expect(dispatchGuiSlashCommand('/SIDE 中文 Goal\n第二行', commandHandlers)).resolves.toBe(
      true
    );
    expect(commandHandlers.side).toHaveBeenCalledWith('中文 Goal\n第二行');
    await expect(dispatchGuiSlashCommand('/goalfoo text', commandHandlers)).resolves.toBe(false);
    await expect(dispatchGuiSlashCommand('/tasks text', commandHandlers)).resolves.toBe(false);
  });
});

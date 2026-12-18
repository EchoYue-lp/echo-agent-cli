// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import { emptyMode, modeStorageKey, savedModes, saveMode } from './taskModes';

const key = modeStorageKey(null);
const mode = { ...emptyMode, name: '资料整理', prompt: '按主题归档' };

afterEach(() => {
  vi.restoreAllMocks();
  localStorage.clear();
});

describe('本机自定义模式', () => {
  it('兼容原来的工作空间存储，编辑不改变其他模式的顺序', () => {
    const other = { ...mode, name: '简报' };
    localStorage.setItem('echo.task-modes.v1.["global","global"]', JSON.stringify([mode, other]));
    const modes = savedModes(key);
    expect(modes).toEqual([mode, other]);
    const renamed = { ...mode, name: '归档' };
    saveMode(key, modes ?? [], mode, renamed);
    expect(savedModes(key)).toEqual([renamed, other]);
  });

  it.each(['{', '[{}]', JSON.stringify([{ ...mode, builtin: 'code' }])])(
    '无法解析的记录不会被新模式覆盖 (%#)',
    (original) => {
      localStorage.setItem(key, original);
      expect(savedModes(key)).toBeNull();
      expect(() => saveMode(key, [], null, mode)).toThrow('模式列表已变化');
      expect(localStorage.getItem(key)).toBe(original);
    }
  );

  it('拒绝用旧列表覆盖另一个窗口的修改', () => {
    const original = saveMode(key, [], null, mode);
    const edited = { ...mode, prompt: '按日期归档' };
    saveMode(key, original, mode, edited);
    expect(() => saveMode(key, original, mode, null)).toThrow('模式列表已变化');
    expect(savedModes(key)).toEqual([edited]);
  });

  it('本机写入失败时保留原记录', () => {
    const original = saveMode(key, [], null, mode);
    vi.spyOn(Storage.prototype, 'setItem').mockImplementation(() => {
      throw new Error('quota exceeded');
    });
    expect(() => saveMode(key, original, mode, null)).toThrow('保存失败');
    expect(savedModes(key)).toEqual(original);
  });
});

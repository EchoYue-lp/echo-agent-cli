import { useEffect, useState } from 'react';
import { FolderOpen, HardDrive } from 'lucide-react';
import { ApplicationBackupPanel } from './ApplicationBackupPanel';
import { errorMessage, fileSystem, isTauri, system } from '../../lib/tauri-bridge';

/** Echo application data entry point shown under Settings > 数据. */
export function EchoDataPanel() {
  const [dataRoot, setDataRoot] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    if (!isTauri()) {
      setDataRoot('桌面应用可查看本地数据目录');
      return;
    }
    let active = true;
    void system
      .getInfo()
      .then((info) => {
        if (active) setDataRoot(info.data_root || null);
      })
      .catch((failure: unknown) => {
        if (active) setError(errorMessage(failure));
      });
    return () => {
      active = false;
    };
  }, []);

  const openDataRoot = async () => {
    if (!dataRoot || !isTauri()) return;
    try {
      setError(null);
      await fileSystem.openPath(dataRoot);
    } catch (failure) {
      setError(errorMessage(failure));
    }
  };

  return (
    <div className="space-y-4">
      <div className="flex items-start justify-between gap-4">
        <div>
          <h3 className="text-sm font-semibold text-[var(--text-primary)]">Echo 数据管理</h3>
          <p className="mt-1 text-xs text-[var(--text-tertiary)]">
            管理 Echo 的本地应用数据。删除会话请使用“归档数据管理”，避免误删其他应用数据。
          </p>
        </div>
        <HardDrive size={18} className="shrink-0 text-[var(--text-tertiary)]" />
      </div>

      <section className="space-y-2 rounded-lg border border-[var(--border-primary)] p-3">
        <h4 className="text-sm font-semibold text-[var(--text-primary)]">应用数据文件夹</h4>
        <p className="text-xs text-[var(--text-tertiary)]">
          会话、工作区状态和 Echo 配置保存在这个目录中。
        </p>
        <div className="flex items-center gap-2">
          <code className="min-w-0 flex-1 break-all rounded bg-[var(--bg-hover)] px-2 py-1.5 text-xs text-[var(--text-secondary)]">
            {dataRoot ?? '正在读取…'}
          </code>
          <button
            type="button"
            className="flex shrink-0 items-center gap-1 rounded-md px-2 py-1.5 text-xs text-[var(--text-secondary)] hover:bg-[var(--bg-hover)] hover:text-[var(--text-primary)] disabled:opacity-50"
            disabled={!dataRoot || !isTauri()}
            onClick={() => void openDataRoot()}
            title="在文件管理器中打开应用数据文件夹"
          >
            <FolderOpen size={13} />
            打开
          </button>
        </div>
        {error && <p className="text-xs text-[var(--color-error)]">{error}</p>}
      </section>

      <ApplicationBackupPanel />
    </div>
  );
}

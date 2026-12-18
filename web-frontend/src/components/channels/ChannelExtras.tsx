import { useState } from 'react';
import { Minus, Plus } from 'lucide-react';
import { channelApi, type ManagedChannelsConfiguration } from '../../api/endpoints';

export function SessionSettings({
  config,
  onSaved,
}: {
  config: ManagedChannelsConfiguration;
  onSaved: (c: ManagedChannelsConfiguration) => void;
}) {
  const original = config.session;
  const [enabled, toggle] = useState(original.auto_reset ?? true);
  const [duration, setDuration] = useState(String(original.timeout_minutes));
  const [unit, setUnit] = useState(original.timeout_minutes % 60 === 0 ? 60 : 1);
  const [busy, pending] = useState(false);
  const [error, setError] = useState(false);
  const [saved, success] = useState(false);
  const minutes = Number(duration);
  const valid = Number.isSafeInteger(minutes) && minutes >= 1 && minutes <= 525600;
  const dirty = minutes !== original.timeout_minutes || enabled !== (original.auto_reset ?? true);
  async function save() {
    if (!valid || !dirty || busy) return;
    pending(true);
    setError(false);
    try {
      const next = await channelApi.saveSession(config.revision, enabled, minutes);
      onSaved(next);
      success(true);
    } catch {
      setError(true);
    } finally {
      pending(false);
    }
  }
  return (
    <section className="im-entry im-session" aria-label="上下文管理">
      <div className="im-line">
        <div>
          <h3>空闲后开启新对话</h3>
          <p>
            {enabled
              ? '超过设定时间后，下一条消息开启新对话。进行中的任务不受影响。'
              : '不再根据空闲时长自动开启新对话。'}
          </p>
        </div>
        <input
          type="checkbox"
          role="switch"
          className="im-switch"
          checked={enabled}
          aria-label="空闲后开启新对话"
          disabled={busy}
          onChange={(e) => {
            toggle(e.target.checked);
            if (!valid) setDuration(String(original.timeout_minutes));
          }}
        />
      </div>
      {enabled && (
        <div className="im-line im-stepper">
          <span>空闲时长</span>
          <div className="flex items-center gap-1.5">
            <button
              className="im-secondary"
              aria-label="缩短空闲时长"
              disabled={busy || minutes <= unit}
              onClick={() => setDuration(String(minutes - unit))}
            >
              <Minus size={15} />
            </button>
            <input
              type="number"
              min="1"
              step="1"
              max={525600 / unit}
              aria-label="空闲时长"
              disabled={busy}
              value={duration === '' ? '' : minutes / unit}
              onChange={(e) =>
                setDuration(e.target.value === '' ? '' : String(e.target.valueAsNumber * unit))
              }
            />
            <button
              className="im-secondary"
              aria-label="延长空闲时长"
              disabled={busy || minutes + unit > 525600}
              onClick={() => setDuration(String(minutes + unit))}
            >
              <Plus size={15} />
            </button>
            <select
              aria-label="空闲时长单位"
              disabled={busy}
              value={unit}
              onChange={(e) => {
                const u = Number(e.target.value);
                if (minutes % u) setDuration(String(Math.ceil(minutes / u) * u));
                setUnit(u);
              }}
            >
              <option value={60}>小时</option>
              <option value={1}>分钟</option>
            </select>
          </div>
        </div>
      )}
      {dirty && (
        <div className="im-line wrap mt-3">
          <small>
            {valid ? '新设置将在各渠道下次连接时生效。' : '请输入 1 至 525600 分钟的整数时长。'}
          </small>
          <button className="im-primary" disabled={busy || !valid} onClick={() => void save()}>
            保存设置
          </button>
        </div>
      )}
      {saved && !dirty && <p role="status">已保存，各渠道下次连接时生效。</p>}
      {error && <p role="alert">保存未确认，请重新载入配置后重试。</p>}
    </section>
  );
}

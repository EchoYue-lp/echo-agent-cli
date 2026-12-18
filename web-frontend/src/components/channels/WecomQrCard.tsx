import { useEffect, useLayoutEffect, useRef, useState } from 'react';
import { QrCode } from 'lucide-react';
import {
  qqQrApi,
  wecomQrApi,
  type ManagedChannelStatus,
  type WecomQrStatus,
} from '../../api/endpoints';

const labels: Record<WecomQrStatus['phase'], string> = {
  idle: '用企业微信扫一扫，在手机上确认后自动保存凭据并连接。',
  generating: '正在获取二维码…',
  waiting_scan: '请用企业微信扫一扫，二维码 5 分钟内有效。',
  waiting_confirmation: '已扫码，请在企业微信中确认。',
  saving: '正在保存授权并启动连接…',
  authorized: '机器人凭据已保存，请查看连接状态。',
  cancelled: '已取消扫码。',
  expired: '二维码已过期，请重新获取。',
  failed: '未完成扫码，请重新获取二维码。',
  stale: '配置已变更，请重新载入机器人配置。',
};

function active(phase: WecomQrStatus['phase']) {
  return ['generating', 'waiting_scan', 'waiting_confirmation', 'saving'].includes(phase);
}

type Props = {
  qq?: boolean;
  onManual?: () => void;
  revision: string;
  busy: boolean;
  edited: boolean;
  status?: ManagedChannelStatus;
  onScanning: (value: boolean) => void;
  onAuthorized: () => Promise<void>;
};

export function WecomQrCard({
  qq = false,
  onManual,
  revision,
  busy,
  edited,
  status,
  onScanning,
  onAuthorized,
}: Props) {
  const api = qq ? qqQrApi : wecomQrApi;
  const label = qq ? 'QQ' : '企业微信';
  const [scan, setScan] = useState<WecomQrStatus | null>(null);
  const [pending, setPending] = useState(false);
  const [error, setError] = useState('');
  const version = useRef(0);
  const action = useRef(false);
  const published = useRef<string | undefined>(undefined);
  const refresh = useRef(onAuthorized);
  refresh.current = onAuthorized;
  const phase = scan?.phase ?? 'idle';
  const running = active(phase);
  const challenge = scan?.challenge_id;
  const needsRead = scan === null || running;
  const attached = status?.handler_attached;

  useLayoutEffect(() => {
    onScanning(pending || running);
  }, [onScanning, pending, running]);

  // 扫码由原生运行时持有。重新打开设置页时接回进行中的扫码，不重新发起授权。
  useEffect(() => {
    const request = ++version.current;
    let alive = true;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const read = async (id?: string) => {
      try {
        const next = await api.status(id);
        if (!alive || request !== version.current || action.current) return;
        if (id && next.challenge_id !== id) {
          setScan(null);
          return;
        }
        setError('');
        setScan(
          !id && next.phase === 'stale' && next.configuration_revision !== revision
            ? { phase: 'idle', configuration_revision: revision }
            : next
        );
        if (active(next.phase)) timer = setTimeout(() => void read(next.challenge_id), 1200);
      } catch {
        if (!alive || request !== version.current) return;
        setError('暂时无法读取机器人扫码状态，正在重试。');
        // 另一窗口可能已经换码，下一次按运行时当前状态恢复。
        timer = setTimeout(() => void read(), 2000);
      }
    };
    if (!pending && needsRead) void read(challenge);
    return () => {
      alive = false;
      if (timer) clearTimeout(timer);
    };
  }, [api, challenge, needsRead, pending, revision]);

  useEffect(() => {
    if (phase !== 'authorized' || !scan?.challenge_id || published.current === scan.challenge_id)
      return;
    published.current = scan.challenge_id;
    if (scan.configuration_revision === revision) return;
    if (edited) {
      setError('凭据已保存，当前有未保存的修改，请重新载入机器人配置。');
      return;
    }
    const original = version.current;
    void refresh.current().catch(() => {
      if (original === version.current) setError('凭据已保存，请重新载入机器人配置。');
    });
  }, [phase, scan?.challenge_id, scan?.configuration_revision, revision, edited]);

  async function perform(cancel: boolean, manual = false) {
    if (action.current || (cancel && !scan?.challenge_id)) return;
    action.current = true;
    const previous = scan?.challenge_id;
    ++version.current;
    setError('');
    setPending(true);
    setScan(null);
    try {
      const next = cancel && previous ? await api.cancel(previous) : await api.begin(revision);
      if (cancel && next.challenge_id !== previous) {
        setError('二维码已更新，请检查当前授权状态。');
        setScan(null);
      } else if (manual && (next.phase === 'cancelled' || next.phase === 'expired')) {
        onScanning(false);
        onManual?.();
      } else setScan(next);
    } catch {
      setScan(running ? null : { phase: 'failed', configuration_revision: revision });
      setError(
        cancel
          ? '未确认取消结果，请检查授权状态。'
          : '无法开始扫码，请先断开连接并重新载入机器人配置。'
      );
    } finally {
      action.current = false;
      setPending(false);
    }
  }

  const automatic = useRef(qq);
  useEffect(() => {
    if (!scan || !automatic.current) return;
    automatic.current = false;
    if (!active(scan.phase) && !attached && !edited && !busy && scan.phase !== 'authorized')
      void perform(false);
  });
  const showQr =
    !error && (phase === 'waiting_scan' || phase === 'waiting_confirmation') && scan?.qr_svg;
  if (attached && !running && !pending) {
    return error || scan?.error ? (
      <p role="alert" className="text-xs text-[var(--color-error-text)]">
        {error || scan?.error}
      </p>
    ) : null;
  }
  return (
    <div className="space-y-2 rounded-lg border border-[var(--border-primary)] p-3 text-xs">
      <div className="flex flex-wrap items-center gap-3">
        <button
          type="button"
          className="inline-flex items-center gap-2 rounded-md bg-[var(--accent)] px-3 py-2 font-medium text-[var(--text-on-accent)] disabled:opacity-50"
          disabled={pending || busy || phase === 'saving' || !!attached || edited}
          onClick={() => void perform(false)}
        >
          <QrCode size={16} aria-hidden="true" />
          {running || phase === 'expired' || phase === 'failed'
            ? '重新获取二维码'
            : '扫码连接' + label}
        </button>
        {running && phase !== 'saving' && (
          <button
            type="button"
            className="underline"
            disabled={pending}
            onClick={() => void perform(true)}
          >
            取消{label}扫码
          </button>
        )}
      </div>
      <p role="status" className="text-[var(--text-secondary)]">
        {pending
          ? '正在处理扫码请求…'
          : running
            ? labels[phase].replaceAll('企业微信', label)
            : edited
              ? '请先保存或重新载入手动配置，再扫码。'
              : labels[phase].replaceAll('企业微信', label)}
      </p>
      {showQr && (
        <img
          src={`data:image/svg+xml;charset=utf-8,${encodeURIComponent(showQr)}`}
          alt={label + '连接二维码'}
          draggable={false}
          referrerPolicy="no-referrer"
          className="mx-auto aspect-square w-56 max-w-full rounded bg-white"
        />
      )}
      {running && (
        <p className="text-[var(--text-secondary)]">
          请勿分享二维码。
          {qq ? '扫码成功后使用 QQ 长连接。' : '换绑会清空原成员和群 ID，保留对话范围。'}
        </p>
      )}
      {onManual && (
        <button
          type="button"
          className="im-link"
          disabled={pending || busy || phase === 'saving' || (running && !challenge)}
          onClick={() => {
            if (running) void perform(true, true);
            else onManual();
          }}
        >
          更多连接方式
        </button>
      )}
      {(error || scan?.error) && (
        <p role="alert" className="text-[var(--color-error-text)]">
          {error || scan?.error}
        </p>
      )}
    </div>
  );
}

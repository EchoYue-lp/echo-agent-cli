import { useEffect, useRef, useState } from 'react';
import { ChevronDown, QrCode } from 'lucide-react';
import { Card } from '../common/Card';

import type {
  ManagedChannelsConfiguration,
  ManagedChannelStatus,
  WeixinQrApi,
  WeixinQrPhase,
  WeixinQrStatus,
} from '../../api/endpoints';
export type { WeixinQrApi, WeixinQrPhase, WeixinQrStatus } from '../../api/endpoints';

const PHASE_LABELS: Record<WeixinQrPhase, string> = {
  idle: '用手机微信扫码即可连接。',
  waiting_scan: '请用微信扫描二维码',
  waiting_confirmation: '已扫码，请在手机上确认',
  need_verify_code: '请填写手机上显示的数字校验码',
  expired: '二维码已过期，请重新获取',
  verification_blocked: '数字校验暂不可用，请重新扫码',
  authorized: '授权已保存',
  cancelled: '扫码已取消',
  failed: '授权未完成，请重试',
};

function isActive(phase: WeixinQrPhase): boolean {
  return (
    phase === 'waiting_scan' || phase === 'waiting_confirmation' || phase === 'need_verify_code'
  );
}

export function WeixinQrCard({
  api,
  expectedRevision,
  onChanged,
  account,
  connection,
  connectionLabel,
  onControl,
  startOnOpen = false,
}: {
  api: WeixinQrApi;
  startOnOpen?: boolean;
  expectedRevision: string;
  onChanged: () => void | Promise<void>;
  account?: ManagedChannelsConfiguration['weixin'];
  connection?: ManagedChannelStatus;
  connectionLabel?: string;
  onControl?: (action: 'start' | 'stop' | 'reconnect') => Promise<void>;
}) {
  const [status, setStatus] = useState<WeixinQrStatus | null>(null);
  const [code, setCode] = useState('');
  const [busy, setBusy] = useState(false);
  const [controlling, setControlling] = useState(false);
  const [controlError, setControlError] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const current = useRef<WeixinQrStatus | null>(null);
  const generation = useRef(0);
  const mounted = useRef(false);
  const operationPending = useRef(false);
  const changed = useRef(onChanged);
  const authorizationObserved = useRef<string | null>(null);
  changed.current = onChanged;

  function publish(next: WeixinQrStatus) {
    const previous = current.current;
    current.current = next;
    setStatus(next);
    setError(null);
    if (next.phase !== 'need_verify_code') setCode('');
    if (next.phase === 'authorized' && previous !== null && previous.phase !== 'authorized') {
      const identity = JSON.stringify([next.configuration_revision, next.account_id]);
      if (authorizationObserved.current !== identity) {
        authorizationObserved.current = identity;
        const observedGeneration = generation.current;
        // A config refresh must not convert a saved authorization into a transport Ready claim.
        void Promise.resolve()
          .then(() => {
            if (mounted.current && observedGeneration === generation.current)
              return changed.current();
          })
          .catch(() => {
            if (mounted.current && observedGeneration === generation.current)
              setError('授权已保存，渠道状态刷新失败，请重新载入渠道页。');
          });
      }
    }
  }

  useEffect(() => {
    // 清理时推进同一 ref 的最新代次，不回写 effect 启动时的旧值。
    const invalidate = () => ++generation.current;
    mounted.current = true;
    invalidate();
    operationPending.current = false;
    current.current = null;
    setStatus(null);
    setCode('');
    setBusy(false);
    setError(null);
    setControlError(false);
    let active = true;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let pendingGeneration: number | undefined;
    const poll = async () => {
      if (!operationPending.current && pendingGeneration !== generation.current) {
        const requestGeneration = generation.current;
        pendingGeneration = requestGeneration;
        const challenge = current.current?.challenge_id;
        try {
          const next = await api.status(challenge);
          if (
            active &&
            requestGeneration === generation.current &&
            (!challenge || next.challenge_id === challenge)
          )
            publish(next);
        } catch {
          // IPC failures may contain request material. Only the dedicated DTO exposes diagnostics.
          if (active && requestGeneration === generation.current)
            setError('无法读取微信授权状态，请稍后重试。');
        } finally {
          if (pendingGeneration === requestGeneration) pendingGeneration = undefined;
        }
      }
    };
    const tick = () => {
      void poll();
      // An unresponsive old IPC must not suspend observation of its replacement challenge.
      if (active) timer = setTimeout(tick, 2000);
    };
    tick();
    return () => {
      active = false;
      mounted.current = false;
      invalidate();
      if (timer) clearTimeout(timer);
    };
  }, [api, expectedRevision]);

  async function perform(action: 'begin' | 'verify' | 'cancel' | 'forget') {
    if (operationPending.current || controlling) return;
    const previous = current.current;
    const challenge = previous?.challenge_id;
    if ((action === 'verify' || action === 'cancel') && !challenge) return;
    const submittedCode = code.trim();
    if (action === 'verify' && !/^[0-9]+$/.test(submittedCode)) {
      setError('请输入手机上显示的数字校验码。');
      return;
    }
    const requestGeneration = ++generation.current;
    operationPending.current = true;
    setBusy(true);
    setError(null);
    setCode('');
    if (action === 'begin' || action === 'forget') {
      // A superseded QR must disappear immediately, including while the replacement IPC is pending.
      current.current = null;
      setStatus(null);
    }
    const stillCurrent = () => mounted.current && requestGeneration === generation.current;
    try {
      const revision = previous?.configuration_revision ?? expectedRevision;
      let next: WeixinQrStatus;
      if (action === 'forget') {
        await api.forget(revision);
        if (!stillCurrent()) return;
        authorizationObserved.current = null;
        await changed.current();
        if (!stillCurrent()) return;
        next = await api.status();
      } else if (action === 'begin') {
        next = await api.begin(revision);
      } else if (action === 'verify' && challenge) {
        next = await api.verify(challenge, submittedCode);
      } else if (action === 'cancel' && challenge) {
        next = await api.cancel(challenge);
      } else {
        return;
      }
      if (!stillCurrent()) return;
      if (
        (action === 'verify' || action === 'cancel') &&
        next.challenge_id &&
        next.challenge_id !== challenge
      ) {
        setError('扫码状态已更新，请重新载入渠道页。');
        return;
      }
      publish(next);
    } catch {
      if (stillCurrent()) setError('微信授权操作未确认，请检查当前状态后重试。');
    } finally {
      if (stillCurrent()) {
        operationPending.current = false;
        setBusy(false);
      }
    }
  }

  const requested = useRef(startOnOpen);
  useEffect(() => {
    if (!requested.current || !status) return;
    requested.current = false;
    if (!status.has_credential && !isActive(status.phase) && !busy && !account?.has_credential)
      void perform('begin');
  });
  const activeChallenge = !!status?.challenge_id && isActive(status.phase);
  const qrVisible = status?.qr_svg && activeChallenge;
  const hasCredential = status?.has_credential ?? account?.has_credential;
  const accountId = status ? status.account_id : account?.account_id;
  const transport = connection?.transport;
  const ready = transport?.phase === 'ready' && transport.evidence === 'weixin_authenticated_poll';
  const attached =
    ready ||
    transport?.phase === 'connecting' ||
    (connection?.handler_attached && transport?.phase !== 'stopped');
  const locked = busy || controlling;
  const canConnect = !!account?.enabled && !!account?.has_credential && !!connection && !!onControl;
  const showConnection =
    hasCredential || attached || connection?.registered || transport?.phase === 'failed';
  const showScan = activeChallenge || (!hasCredential && !ready);
  const badge = ready ? '已连接' : transport?.phase === 'stopped' ? '未连接' : connectionLabel;
  const phaseLabel =
    status && (status.phase === 'idle' ? showScan : status.phase !== 'authorized' || !ready)
      ? PHASE_LABELS[status.phase]
      : null;
  const buttonClass =
    'rounded-md border border-[var(--border-primary)] px-3 py-1.5 text-xs disabled:opacity-50';
  const linkClass =
    'rounded-md px-2 py-1.5 text-xs text-[var(--accent)] hover:bg-[var(--accent-bg)] disabled:opacity-50';

  async function control(action: 'start' | 'stop' | 'reconnect') {
    if (!onControl || locked || activeChallenge) return;
    setControlling(true);
    setControlError(false);
    try {
      await onControl(action);
    } catch {
      setControlError(true);
    } finally {
      setControlling(false);
    }
  }

  return (
    <Card as="section" className="space-y-3 p-4" aria-label="个人微信">
      <div className="flex flex-wrap items-center gap-2">
        <h3 className="font-medium">个人微信</h3>
        {showConnection && badge && (
          <span
            role="status"
            className={
              ready
                ? 'rounded-full bg-[var(--color-success-bg)] px-2 py-1 text-xs text-[var(--color-success-text)]'
                : 'text-xs text-[var(--text-secondary)]'
            }
          >
            {badge}
          </span>
        )}
        {onControl && connection && showConnection && !activeChallenge && (
          <button
            type="button"
            className={linkClass + ' ml-auto'}
            disabled={locked || (!attached && !canConnect)}
            onClick={() => void control(attached ? 'stop' : 'start')}
          >
            {attached ? '断开微信' : '连接微信'}
          </button>
        )}
      </div>
      {hasCredential && accountId && (
        <p className="break-all text-sm select-text">账号：{accountId}</p>
      )}
      <div
        role="region"
        aria-label="微信连接状态"
        className="space-y-1 text-xs text-[var(--text-secondary)] empty:hidden"
      >
        {controlError && (
          <p role="alert" className="text-[var(--color-error-text)]">
            微信连接操作失败，请检查连接状态后重试。
          </p>
        )}
        {transport?.error && (
          <p role="alert" className="text-[var(--color-error-text)]">
            {transport.error}
          </p>
        )}
        {connection?.completed_cleanup_failures.map((failure, index) => (
          <p key={index} role="status" className="text-[var(--color-warning-text)]">
            上次清理已结算，保留失败记录：{failure}
          </p>
        ))}
        {showConnection && !activeChallenge && (
          <details className="group">
            <summary className="inline-flex cursor-pointer list-none items-center gap-1 py-1 text-xs hover:text-[var(--accent)]">
              账号与连接管理
              <ChevronDown aria-hidden="true" size={14} className="group-open:rotate-180" />
            </summary>
            <div className="space-y-2 pt-1">
              {hasCredential && <p>本机已保存授权</p>}
              {connectionLabel && <p>微信连接：{connectionLabel}</p>}
              {transport?.observed_at && (
                <p>观察于 {new Date(transport.observed_at).toLocaleString()}</p>
              )}
              <div className="flex flex-wrap items-center gap-2">
                {canConnect && (
                  <button
                    type="button"
                    className={buttonClass}
                    disabled={locked}
                    onClick={() => void control('reconnect')}
                  >
                    重新连接
                  </button>
                )}
                {hasCredential && (
                  <button
                    type="button"
                    className={buttonClass}
                    disabled={locked}
                    onClick={() => void perform('begin')}
                  >
                    重新扫码
                  </button>
                )}
                {status?.has_credential && (
                  <button
                    type="button"
                    className="rounded-md px-2 py-1.5 text-xs text-[var(--color-error-text)] disabled:opacity-50"
                    disabled={locked}
                    onClick={() => void perform('forget')}
                  >
                    清除本机微信授权
                  </button>
                )}
              </div>
            </div>
          </details>
        )}
      </div>
      {phaseLabel && (
        <p role="status" className="text-xs text-[var(--text-secondary)]">
          {phaseLabel}
        </p>
      )}
      {!status && (busy || !hasCredential) && (
        <p role="status" className="text-xs text-[var(--text-secondary)]">
          {busy ? '正在处理授权' : '正在读取授权状态'}
        </p>
      )}
      {qrVisible && (
        <img
          alt="微信登录二维码"
          className="mx-auto aspect-square w-56 max-w-full rounded bg-white p-2"
          src={`data:image/svg+xml;charset=utf-8,${encodeURIComponent(status?.qr_svg ?? '')}`}
          draggable={false}
          referrerPolicy="no-referrer"
        />
      )}
      {status?.phase === 'need_verify_code' && (
        <form
          className="space-y-2"
          onSubmit={(event) => {
            event.preventDefault();
            void perform('verify');
          }}
        >
          <label className="block text-xs">
            手机数字校验码
            <input
              type="text"
              inputMode="numeric"
              autoComplete="off"
              spellCheck={false}
              aria-label="微信数字校验码"
              className="mt-1 w-full rounded border border-[var(--border-primary)] bg-transparent p-2 text-sm"
              value={code}
              disabled={locked}
              onChange={(event) => setCode(event.target.value)}
            />
          </label>
          <button type="submit" className={buttonClass} disabled={locked || !code.trim()}>
            提交数字校验码
          </button>
        </form>
      )}
      {(error || status?.error) && (
        <p role="alert" className="text-xs text-[var(--color-error-text)]">
          {error ?? status?.error}
        </p>
      )}
      {showScan && (
        <div className="flex flex-wrap items-center gap-2">
          <button
            type="button"
            className="inline-flex items-center gap-2 rounded-md bg-[var(--accent)] px-3 py-2 text-xs font-medium text-[var(--text-on-accent)] disabled:opacity-50"
            disabled={locked}
            onClick={() => void perform('begin')}
          >
            <QrCode size={16} aria-hidden="true" />
            {activeChallenge ? '刷新微信二维码' : '获取微信二维码'}
          </button>
          {activeChallenge && (
            <button
              type="button"
              className={linkClass}
              disabled={locked}
              onClick={() => void perform('cancel')}
            >
              取消微信扫码
            </button>
          )}
        </div>
      )}
    </Card>
  );
}

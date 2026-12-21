import { useState, useEffect, useRef } from 'react';
import {
  weixinNotificationApi,
  type WeixinNotificationResult as NotificationResult,
} from '../../api/endpoints';

/** 05d: one observation of the original run's notification state, lifted to the
 * task row so "发送结果未知" is a distinct row state (not a task status). */
export interface NotificationObservation {
  runId: string;
  outcome: string | null;
  phase: string | null;
  configured: boolean;
}
export const notificationNames = {
  dingtalk: '钉钉',
  weixin: '微信',
  wecom: '企业微信',
  feishu: '飞书',
  qqbot: 'QQ',
} as const;
function canonical(value: string | null | undefined): string {
  return (value ?? '').replace(/([a-z])([A-Z])/g, '$1_$2').toLowerCase();
}

function receiptLabel(result: NotificationResult): string {
  if (!result.configured) return '本次运行未配置微信结果通知';
  switch (canonical(result.outcome)) {
    case 'completed':
      return '微信已接受结果通知';
    case 'failed':
      return '微信结果通知失败';
    case 'cancelled':
      return '微信结果通知已取消';
    case 'dropped':
      return '微信结果通知未发送';
    case 'outcome_unknown':
      return '微信发送结果未知，请勿直接重发';
  }
  if (result.outcome) return '微信投递结果尚未识别';
  switch (canonical(result.phase)) {
    case 'awaiting_result':
      return '等待本次任务结果后发送微信通知';
    case 'persisted':
      return '微信通知已准入，尚未确认发送';
    case 'claimed':
      return '微信通知等待发送';
    case 'effect_started':
      return '微信发送已开始，结果待确认';
    case 'turn_settled':
      return '微信通知已结算，结果未确认';
    default:
      return '微信通知处理中，平台结果待确认';
  }
}

/** Observe only the original run's journal projection; task completion is a separate fact. */
export function WeixinNotificationResult({
  runId,
  hideUnconfigured = false,
  workspaceId,
  onObservation,
}: {
  runId: string;
  hideUnconfigured?: boolean;
  workspaceId?: string;
  onObservation?: (observation: NotificationObservation) => void;
}) {
  const [result, setResult] = useState<NotificationResult | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [reload, setReload] = useState(0);
  const observation = useRef(onObservation);
  observation.current = onObservation;
  useEffect(() => {
    let active = true;
    let timer: ReturnType<typeof setTimeout> | undefined;
    setResult(null);
    setError(null);
    const read = async () => {
      try {
        const next = workspaceId
          ? await weixinNotificationApi.result(runId, workspaceId)
          : await weixinNotificationApi.result(runId);
        if (!active) return;
        if (next.run_id !== runId) {
          setError('微信通知记录与本次运行不匹配，请重新读取。');
          return;
        }
        setResult(next);
        observation.current?.({
          runId: next.run_id,
          outcome: next.outcome ?? null,
          phase: next.phase ?? null,
          configured: next.configured,
        });
        if (next.configured && !next.outcome && canonical(next.phase) !== 'turn_settled')
          timer = setTimeout(() => void read(), 2000);
      } catch {
        if (active) setError('无法确认本次通知结果，请重新读取。');
      }
    };
    void read();
    return () => {
      active = false;
      if (timer) clearTimeout(timer);
    };
  }, [runId, workspaceId, reload]);

  const visibleResult = result?.run_id === runId ? result : null;
  if (hideUnconfigured && !error && !visibleResult?.configured) return null;
  return (
    <div className="space-y-1 text-xs" aria-label="本次运行通知">
      <p
        role="status"
        style={{
          color: ['failed', 'outcome_unknown', 'dropped'].includes(
            canonical(visibleResult?.outcome)
          )
            ? 'var(--color-error-text)'
            : undefined,
        }}
      >
        {visibleResult
          ? receiptLabel(visibleResult).replace(
              '微信',
              notificationNames[visibleResult.channel ?? 'weixin']
            )
          : '正在读取本次通知结果'}
      </p>
      {visibleResult?.reason && (
        <p className="text-[var(--text-secondary)]">
          {visibleResult.channel === 'weixin' && visibleResult.reason === 'Weixin rejected send: -2'
            ? '微信拒绝了这次发送（-2）。请在手机上给 Echo 发一条消息，然后重新绑定微信会话，或改用其他渠道。'
            : visibleResult.reason}
        </p>
      )}
      {error && (
        <>
          <p role="alert" className="text-[var(--color-error-text)]">
            {error}
          </p>
          <button
            type="button"
            className="underline"
            onClick={() => setReload((value) => value + 1)}
          >
            重新读取通知结果
          </button>
        </>
      )}
    </div>
  );
}

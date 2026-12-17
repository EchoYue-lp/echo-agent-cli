import type { ManagedChannelId, ManagedChannelStatus } from '../../api/endpoints';

export const channels = {
  weixin: {
    name: '个人微信',
    description: '微信扫码，在聊天里给 Echo 发任务、收回复。',
    guide: '用手机微信扫描二维码并确认。如手机要求数字校验，按提示在 Echo 中填写。',
  },
  wecom: {
    name: '企业微信',
    description: '通过单聊或群内 @ 机器人与 Echo 协作。',
    guide: '选择允许对话的成员范围，保存后扫码，或手动填写 Bot ID 和密钥。群内的回复对全群可见。',
  },
  qqbot: {
    name: 'QQ 机器人',
    description: '扫码绑定 QQ 机器人，随时查看任务进度。',
    guide:
      '使用手机 QQ 扫码绑定，或从 QQ 开放平台获取 App ID 和 App Secret，手动选择消息接收方式。',
  },
  feishu: {
    name: '飞书',
    description: '在飞书中与机器人对话，或在群里 @ 它。',
    guide:
      '为飞书自建应用启用机器人并订阅接收消息事件。长连接只需应用凭据。回调模式还要填写 Verification Token，加密事件需填 Encrypt Key。',
  },
  dingtalk: {
    name: '钉钉',
    description: '连接企业内部机器人，在钉钉里发起任务。',
    guide:
      '为企业内部应用添加机器人。推荐 Stream 模式，填写 Client ID 和 Client Secret。加密 URL 回调还需 Token 和 AES Key。',
  },
} as const;
export type Entry = keyof typeof channels;
export const entries = Object.keys(channels) as Entry[];
export function channelReady(s?: ManagedChannelStatus) {
  if (!s?.handler_attached || s.transport.phase !== 'ready') return false;
  const evidence: Record<ManagedChannelId, string[]> = {
    weixin: ['weixin_authenticated_poll'],
    wecom: ['wecom_subscribed'],
    qqbot: ['qq_session_ready', 'qq_session_resumed'],
    feishu: ['feishu_websocket_handshake'],
    dingtalk: ['dingtalk_stream_connected'],
  };
  return evidence[s.id].includes(s.transport.evidence ?? '');
}

export function Brand({ id }: { id: Entry }) {
  return (
    <svg viewBox="0 0 40 40" width="35" height="35" className="shrink-0" aria-hidden>
      {id === 'weixin' && (
        <>
          <path
            fill="#0abe66"
            d="M2 15C2 8 9 3 16 3s14 5 14 12-7 12-14 12l-5-1-6 3 2-6a11 11 0 0 1-5-8Z"
          />
          <g fill="white">
            <circle cx="11" cy="13" r="1.7" />
            <circle cx="21" cy="13" r="1.7" />
          </g>
          <path
            fill="#dae0e3"
            stroke="var(--bg-primary)"
            strokeWidth="1.4"
            d="M15 24a12 10 0 1 1 20 7l1 5-5-3C22 36 15 30 15 24Z"
          />
          <g fill="#616975">
            <circle cx="23" cy="22" r="1.4" />
            <circle cx="31" cy="22" r="1.4" />
          </g>
        </>
      )}
      {id === 'wecom' && (
        <>
          <path
            d="M30 16A13.6 11.5 0 1 0 9 26l-1 5 7-3"
            stroke="#1783ee"
            strokeWidth="4"
            strokeLinecap="round"
            fill="none"
          />
          <path d="M17 25c3-5 9-5 13-2l-5 4Z" fill="#ffb820" />
          <path d="M25 22c2-8 8-7 9-2l-2 5Z" fill="#0db78a" />
          <path d="M29 25c8-4 11 2 6 5l-6-2Z" fill="#2784f7" />
          <path d="M28 27c7 7 0 11-3 3Z" fill="#f57c12" />
        </>
      )}
      {id === 'qqbot' && (
        <>
          <ellipse cx="13" cy="33" rx="8" ry="3.4" fill="#ffb533" />
          <ellipse cx="27" cy="33" rx="8" ry="3.4" fill="#ffb533" />
          <path
            d="M20 2C12 2 9 9 9 15 1 24 2 31 8 27q2 7 12 7t12-7c6 4 7-3-1-12C31 9 28 2 20 2"
            fill="#252731"
            stroke="#999"
            strokeWidth=".5"
          />
          <g fill="white">
            <ellipse cx="20" cy="24" rx="9" ry="8.5" />
            <ellipse cx="16" cy="11" rx="2.6" ry="4" />
            <ellipse cx="24" cy="11" rx="2.6" ry="4" />
          </g>
          <ellipse cx="17" cy="12" rx="1.2" ry="1.8" />
          <ellipse cx="23" cy="12" rx="1.2" ry="1.8" />
          <ellipse cx="20" cy="16" rx="7.3" ry="2.3" fill="#ffbc31" />
          <path
            d="M9 19Q20 24 31 19M13 22v6"
            stroke="#ed3b3b"
            strokeWidth="4.5"
            strokeLinecap="round"
            fill="none"
          />
        </>
      )}
      {id === 'feishu' && (
        <>
          <path d="M6 5h12q4 0 7 4l7 9-10 6Z" fill="#02c8ae" />
          <path d="M3 13q6 7 17 10C25 19 31 9 39 13L29 30Q19 39 7 32 0 26 3 13" fill="#3875fc" />
          <path d="M11 20q10 6 15-3t13-4l-7 12Q22 30 11 20Z" fill="#1351b9" />
        </>
      )}
      {id === 'dingtalk' && (
        <>
          <circle cx="20" cy="20" r="19" fill="#1687fb" />
          <path
            d="M8 8q11 5 22 7 1 0 0 2l-5 8 3-.3L17 35l3-8-5-.5 1.7-3Q13 23 11 19l8 .4q-8-2-9-6l10 2Q11 13 8 8"
            fill="white"
          />
        </>
      )}
    </svg>
  );
}

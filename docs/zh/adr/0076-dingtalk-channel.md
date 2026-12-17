# ADR 0076 钉钉 Stream 渠道

- 状态：已实施（本地源码与聚焦测试）
- 日期：2026-12-16
- 相关：ADR 0073（企业微信）、框架 ADR 0120（钉钉 Stream 长连接）

## 背景

Echo 的 IM 渠道已支持 QQ、飞书、个人微信和企业微信。钉钉企业内部应用机器人可以通过 Stream 模式由本机主动建立 WebSocket，不需要公网回调地址；框架已按[钉钉 Stream 协议](https://open.dingtalk.com/document/direction/stream-mode-protocol-access-description)提供 `DingTalkChannel` 和 `DingTalkConfig`。应用需要提供配置、连接控制、状态投影和界面，复用现有 `ChannelRuntime`、会话隔离、输入泵、HITL 和发送回执，不新建第二套执行或调度路径。

## 决策

- `ChannelsConfig` 新增 `dingtalk: { enabled, client_id, client_secret }`，旧配置缺省为空且不启用。GUI 通过现有渠道配置版本和 owned save 写入本机配置，普通查询只返回 Client ID 和是否存在密钥；Debug 输出隐藏密钥。支持 `DINGTALK_CLIENT_ID` / `DINGTALK_CLIENT_SECRET` 环境变量覆盖。
- 渠道运行时新增 `dingtalk` 管理项，启动、停止、重连、配置保存与状态观察沿用原管理操作和 `ChannelTransportEvidence::DingTalkStreamConnected`。保存配置与启动连接保持分离；只有传输观察为 Ready 且携带该证据时，界面才显示“钉钉 Stream 长连接已确认”。
- 界面在 IM 渠道页提供钉钉卡片，填写 Client ID 与 Client Secret、启用配置、保存和明确清除密钥，并分别展示连接状态、观察时间、清理失败记录与活跃调用。配置保存、连接就绪、平台接纳和用户收到仍分别确认。
- 入站只处理单聊和群内 @ 机器人的文字入口（含富文本文字与语音识别结果）。发送者优先以 `staff:<senderStaffId>` 命名空间隔离，缺失时使用 `sender:<senderId>`；群聊按 `conversationId` 区分会话。回复通过随消息下发的短期 `sessionWebhook` 以 Markdown 发送，它只保存在当前实例内存中，过期或换实例后失效。应用继续按现有渠道字节预算分块和限流，并在停止时关闭准入、结算原发送与 dispatch owner。

## 影响与边界

后续[定时通知渠道决策](0078-scheduled-notification-channels.md)已更新下述定时任务限制。

- 钉钉暂不作为定时任务或后台任务的通知目的地，也不支持主动推送、互动卡片、媒体上传或媒体收发。`sessionWebhook` 的短期性和实例内存归属使其不适合被冻结为持久通知目标；选择“source”并试图绑定钉钉任务时会得到当前通知配置错误，任务保持未启用。
- 真实钉钉企业应用、权限范围和手机收件不在本 ADR 的本地验收内。框架本地 fixture 覆盖连接注册、WebSocket 回调、ACK、会话 Webhook 回复与排重；应用测试用本地 HTTP、WebSocket 和模拟模型覆盖配置隐藏、校验、连接状态映射、单聊与群聊、重复回调、原会话答复和生命周期收尾；前端组件测试覆盖钉钉保存与证据门槛。真实环境仍需单独验收。

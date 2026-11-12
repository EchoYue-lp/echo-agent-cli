---
title: IM 公开正文与可靠发送
artifact: design
carrier: markdown
---

## 问题与目标

用户在 2026-11-12 确认实施本会话完整方案。IM 自动聊天只呈现 LLM 公开正文、HITL 和必要失败/取消通知，不转发思考、工具直播、内部状态或用量。不同公开消息不要求合并。当前 64 槽原始事件队列在慢 HTTP 时填满并取消原执行；累计原始事件预算同样错误地终止业务，随后 sink 拒绝使工具结果与 GUI 历史失去投影。

目标是将原执行接受、公开消息选择、网络投递分开：网络慢只增加待发送内容，不取消执行、不丢后续工具结算、不以发送失败改写业务结果。

## 目标行为

公开 Commentary/PartialAnswer 沿原消息/block 边界呈现；最终回答只采用原运行时确认的 FinalAnswer。Unknown、reasoning 和 final 候选不取得新的公开资格。正文分段仅服从平台长度和既有完整脱敏边界，不将不同消息拼为一条。确认正文与物理结算分别保留，多 execution 的合法最终回答不相互吞并。

IM 不显示原始 ToolCall/ToolResult、Subagent 工具直播、usage、压缩或内部执行状态；它们仍进入共享日志、工具详情和 GUI。主动命令的响应与既有附件能力保持各自原入口。

## 范围与非目标

修改 Eclip app-core 渠道投影、日志读取/投递派生事实、原渠道服务持有关系、HITL 可用性查询和 GUI 历史 owner 关联。优先复用框架现有 journal/delivery 能力，不引入 SQLite、新业务状态机、通用 executor 或新的 IM 平台协议。

本次实现和本地隔离验证不启动用户 App、不操作 GUI、不发送真实 IM、不读取或打印凭据；不改变依赖风险接受、提交/推送/合并或发布权威。既有未提交 infra/factory.rs 改动不属于本次写入。

## 系统边界

原 Agent/TaskRuntime/foreground owner 继续拥有工具副作用、取消、物理结算和输入去重。ChatEventLog 继续是应用事件事实来源。IM 是原日志的可恢复派生投影，不能拥有第二份任务状态。ChannelHumanLoopProvider/dispatcher 继续拥有审批身份、一次答复和期限。渠道插件继续拥有实际 HTTP 与平台回执。

## 核心结构与数据流

完整事件先通过原持久化和工具投影。IM 仅选择公开正文/HITL/必要结算通知，并保留 workspace、conversation、root/turn、execution/block、event ID 等原身份。原始事件不进入网络速度约束下的 64 槽队列；通知只表示持久事实已推进，允许合并唤醒，正文继续留在原日志中。

连续读取从指定 sequence 向前推进并校验 journal generation、保留 floor 和顺序；不能把现有最近 4096 条 replay 当成完整分页。派生读取进度只在对应事实处理完成后推进，重复读取幂等，未覆盖事实不能被裁剪。待发内容和发送结果复用现有文件日志；投影可从原记录恢复，不重执行工具。

投影读取位置与单消息/分段的发送结果分别记录。消息及分段身份、正文摘要和冻结目的地在首次网络尝试前固定；HITL 优先不能将较早正文误判为已发送。平台 Accepted、Rejected、Unknown 保持不同事实；Started 后缺结果恢复为 Unknown，不能盲目自动重发。平台确认不证明手机已收到。

发送者属于原渠道服务并参与关闭/join。它不阻塞业务执行结算和下一输入准入，但待发工作仍保持原 session/reply fence。普通正文保序；每次网络 admission 重新选择有效 HITL，不能预灌普通正文堵住底层 FIFO。始终使用原 workspace/account/generation/peer/context，不借当前 GUI 焦点或后继输入上下文。

## 异常和边界场景

HITL 发送前向原 owner 核验 response_target+scope 仍 pending，原 deadline 不因排队续期。GUI 已答、取消或过期后抑制尚未发送的提示；已开始 HTTP 保留真实回执，晚到答复仍拒绝。HITL 不可达不能默认批准。

实时呈现关闭、通知丢失、发送限流/失败不截断原日志或工具结算；真实存储失败保具体原因。用户取消仍使用原 token 和物理收尾。真正退出禁止新的网络副作用，等待已开始 HTTP 与原执行实际结算并保留未发送事实；隐藏窗口继续后台服务。

GUI 冷恢复沿准确保存或原 publication 可核验的 owner/call 关联工具，不按时间、文本或相邻消息猜测；重复/错误 owner 继续拒绝。无原事实的历史保持 unknown。

## 关键取舍

删除原始事件数量与累计字节对业务执行的取消权；保留有限驻留内存、平台长度、速率与既有脱敏。可靠性不依赖文本合并，也不改成无界内存队列。应用 adapter 的接受表示日志/投影已接受，网络送达单独记录。

参考 Claude Agent SDK 的控制请求与消息流显式路由（https://github.com/anthropics/claude-agent-sdk-python/blob/main/src/claude_agent_sdk/_internal/query.py），以及 Tokio watch 保留最新通知值（https://docs.rs/tokio/latest/tokio/sync/watch/index.html）。本项目已有文件 journal，故复用原事实与游标，不复制执行权威。

## 复用与实现约束

复用 ChatEventLog、框架 SegmentedFileEventJournal/Delivery、native publication、原 HITL pending、WeixinDeliveryHandle 和 ApplicationLifecycleOwner；Tokio watch/Notify 足以合并唤醒。最小自定义代码只负责公开内容选择、连续日志读取、原身份投递投影和原 service 下的发送协调。无新依赖。正文的跨片段脱敏资格不能由任意定时 flush 绕过。

## 验收标准

1. 超过 64、2048 和 4096 条原始事件及超过 512KiB 时，不因 IM 速度或原始累计预算取消业务；慢读取保持有限批次且无静默跳过。
2. 不公开 reasoning、工具原始结果、内部状态和 usage；不同公开消息保边界，超长 UTF-8 正确分段，候选不得冒充最终正文。
3. 可控 HTTP 暂停期间继续记录真实工具结果、结算和后继输入；恢复后按原身份处理待发内容。
4. HITL 优先、GUI 抢答、取消、过期、旧 target、跨 generation 和网络已开始竞态均保持一次答复与原期限。
5. 分别保存 Accepted/Rejected/Unknown；崩溃恢复不盲目重发，不重复工具副作用。
6. 通知合并/等待竞态、连续两轮、多个 execution、真实 gap、journal 重开和关闭保持原 owner 与完整终态。
7. 真实 canonical 文件重开经 Tauri/前端恢复成功、失败、取消工具状态；错误 owner 与重复 call_id 仍拒绝。

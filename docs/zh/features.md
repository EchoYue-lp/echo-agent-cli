# Echo 功能总览

2026-12-19 专项已在当前工作树接入统一任务管理、按版本更新、冻结通知目标、子调用身份和终态通知义务，并拆分运行时、渠道、聊天记录和审核模块。格式 11 的表结构保持不变，内容引用盘点为只读能力，尚无生产清理入口。统一验收和原规模性能单独记录。详见 [ADR 0082](adr/0082-architecture-boundaries.md)。

2026-11-20：本页按当前源码与已确认的个人桌面合同列出功能。Echo 无应用 DAG 或 Workflow 图执行；主 Agent 维护普通 Todo、直接工作或按需委派。当前源码功能、性能、真实 GUI/Provider 与发布资格分别验收，源码存在不代表完整通过。当前边界见 [ADR 0072](adr/0072-personal-desktop-lightweight-execution.md)。

GUI是当前唯一产品主入口；IM收发与cron后台触发继续保留。独立TUI、REPL、CLI/JSONL
及standalone channels入口已退出；GUI内置终端、Agent shell、MCP、Task/Subagent、附件、
记忆和共享恢复继续原owner。历史来源枚举不表示仍有独立产品入口。源码可达、focused、
native与发布各自验收，文稿同步不把保留能力统称“全验收通过”。

## Agent 与会话

打开历史会话时，主聊天先显示问题和已确认的回答。含工具调用的消息优先用原请求记录关联轮次，展开执行过程后再读取详情。缺少可核验的请求记录时，沿用原有分片校验。

从「最近任务」打开 IM 或定时任务，可在主聊天查看原会话的问题和已确认回复。IM 按原渠道会话保留多轮对话，定时任务按每次触发独立记录。运行状态变化会触发会话重读，任务状态和通知投递结果不能代替回复正文。

输入框右下角的方块用于停止当前生成。点击后显示停止中的指示，直到后端返回。需要稍后继续同一目标时，请使用任务面板中的「暂停」。

聊天 Token 不再根据旧 ThinkStart/ThinkEnd 改写为 Reasoning。运行等待行显示实际
模型或工具操作、耗时与最后事件时间；UI 计时器不会生成助手正文或完成事实。
原生消息分层与60秒安全点报告策略按各自真实源码和回执验收；已有接缝/focused不代新版原生验收，
详见 [ADR 0057](./adr/0057-native-messages-and-progress-policy.md)。

| 能力           | 当前实现                                                                                                                                                                                                                                 | 主要依据                                                                                                                 |
| -------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------ |
| 流式对话       | GUI与channel共享 `drive_chat` 与 typed `TurnOutcome`                                                                                                                                                                                     | `echo-agent-app-core/src/chat_driver.rs`                                                                                 |
| 多会话 Agent   | `AgentPool` 按 conversation 维护 Agent，忙会话不会被驱逐                                                                                                                                                                                 | `echo-agent-app-core/src/agent_pool/pool.rs`                                                                             |
| Channel 会话   | app-core 原 owner 管理 sender-scoped 产品 ID 与 incarnation Agent/checkpoint/cache ID，reset 保留历史                                                                                                                                    | `echo-agent-app-core/src/channel_runtime.rs`、`channel_runtime/input_pump.rs`                                            |
| 前台 turn 控制 | admission、steer、cancel、settlement 由 app-core 统一拥有                                                                                                                                                                                | `echo-agent-app-core/src/foreground_turn.rs`                                                                             |
| 会话追加输入   | 保留交互surface共用 durable frontier、tracked drain 与 exact terminal                                                                                                                                                                    | `echo-agent-app-core/src/conversation_input.rs`                                                                          |
| 会话历史       | 同 owner 的 SQLite 会话/运行存储分别保存消息与当前窗口，应用按原 workspace/scope 投影                                                                                                                                                              | `echo-agent-app-core/src/workspace/runtime.rs`                                                                           |
| 对话标题 | 新建普通对话时由已配置的默认模型概括首条输入，标题最多 10 个字符。侧边栏标题可双击，或右键选择“重命名”。 | `src/tauri/commands/conversations.rs`、`web-frontend/src/components/layout/LeftSidebar.tsx` |
| 分叉会话       | GUI 将已确认的最终结果独立展示于可展开的执行过程下方，提供“复制最终结果 / 重新生成 / 分拆对话”；Fork 包含该回复所在的完整回合和工具记录，打开带 `(branch)` 标题的独立普通会话，刷新当前工作区列表并保留原会话；后续回合及隐藏内部消息不复制。编辑/重新生成仍在目标用户回合前分叉并重发 | `src/tauri/commands/conversations.rs`、`web-frontend/src/components/chat/ChatPanel.tsx`                                  |
| 支线对话       | GUI 专属侧栏布局；committed context 快照、一级 Subagent 关系、独立模型/turn 与隐藏内部消息，channel无专用入口                                                                                                                            | `echo-agent-app-core/src/side_conversation.rs`、`web-frontend/src/components/chat/SideConversationDialog.tsx`            |
| 会话归档       | 侧边栏只显示未归档会话；左侧列表“已归档会话”入口复用原归档面板恢复或永久删除                                                                                                                                                             | `echo-agent-app-core/src/conversation_archive.rs`、`web-frontend/src/components/sessions/ArchivedConversationsPanel.tsx` |
| 附件与长输入   | 上传文件、长粘贴和超预算文本落到 workspace artifact，再按引用读取                                                                                                                                                                        | `echo-agent-app-core/src/attachments.rs`                                                                                 |
| 上下文压缩     | summary/hybrid/sliding/adaptive 策略、默认 token 近期窗口、跨 surface focus/cancel 与 goal/recovery 投影；GUI 入口位于聊天输入框上下文用量区域的“上下文压缩”按钮                                                                         | `echo-agent-app-core/src/manual_compression.rs`                                                                          |

GUI 聊天正文沿同一内容列直接对齐，不再为助手消息预留机器人头像列。历史中没有正文、
附件、思考、已恢复工具步骤、关联 Subagent 或内部消息标记的空记录不占消息行；流式
等待仍由聊天页既有状态行呈现，正文到达后继续显示原内容与完成操作。工具、思考和
Subagent 继续使用原有可展开执行过程，附件、错误、内部消息标记、复制、重新生成及分叉
入口保持可见或按原状态开放。界面整理沿用原历史与工具状态恢复，不推断缺失的执行结果。

工具历史保留原始调用、请求参数和记录正文，执行状态以同一工作空间、会话和消息的
真实摘要为依据。缺少精确状态时明确显示“历史执行状态未恢复”，不按输出文字猜成功
或失败。未关联的工具结果保留独立工具记录，可展开、复制原文，不作为助手回复参与
分叉或 Subagent 归属。损坏记录加载失败时保留当前对话与原文件，并提示重试。

历史消息行标识与运行时工具 owner 分别保留。没有思考或正文块的原生工具回复通过其模型
请求号与原 ToolPending 发布记录恢复轮次；同一已确认来源内的唯一原 ToolCall 展示引用再
补齐工具 owner。原请求索引按固定批次补建，不能以缺少前缀的缓存证明来源。
调用重复、来源冲突或原前缀不完整时继续标明缺失，不从工具结果文字推断成功。

## 主 Agent、Todo 与普通委派

| 能力 | 当前职责 | 主要依据 |
| --- | --- | --- |
| 工作安排 | 主 Agent 自行执行或委派，普通 Todo 无节点、依赖、执行者或 claim | `tasks/task_runtime/task_tools.rs`、`work_arrangement.rs` |
| 会话 Todo | 同一 conversation 跨 Run 共享列表，勾选不创造调用或目标成功 | `tasks/task_runtime/work_arrangement.rs` |
| 普通子调用 | 稳定 session 可多次 execution，子上下文独立，沿原角色/工具/深度与数据库 owner | `agent_pool/`、`delegation_scope.rs` |
| 消息与控制 | 前台等待结果，后台 accepted；消息在原安全边界消费，取消等待物理退出 | `agent_control.rs`、`foreground_turn.rs` |
| 结果保存 | 原执行路径直接保存 ToolCall/Run/子调用结果，UI/Trace 只观察 | `chat_resources.rs`、`tool_execution_projection.rs` |
| 中断接续 | 无实际 owner 的旧活动运行标 Interrupted，新 Run 读取已存记录继续；不自动重发未知写入 | `tasks/task_runtime/boot_reconciler.rs` |
| 后台 command cell | 保留 bounded admission、typed cursor wait、原 owner 取消与物理收尾 | framework cell runtime、`command_cells.rs` |

Echo 不注册或消费 task_create/task_update/task_list/task_execute、PlanTask、图 claim 或 Workflow 图执行，也不把普通 Todo 编译为另一工作流。用户提出的检查和 Review 仍应真实执行并保存结果；Goal 完成是主 Agent 的判断，取消通用 Goal/Review/pin 证明门禁。Framework 独立可选 DAG 和合理存储能力继续保留。

## 工具与扩展

| 能力             | 当前实现                                                                                                                          | 主要依据                                               |
| ---------------- | --------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------ |
| 文件与代码修改   | canonical transactional `apply_patch`，不保留平行编辑工具                                                                         | `echo-agent` tool registry                             |
| Workspace diff   | 显式 workspace generation、已验证 Git ref、app-core 统一结构化 hunk，Tauri 仅映射 wire DTO                                        | `echo-agent-app-core/src/diff.rs`                      |
| 代码执行与分析   | `run_code` 使用 EKO 锁定的 Python analytics runtime                                                                               | `echo-agent-app-core/src/analysis_runtime.rs`          |
| Terminal         | 本地/系统 OpenSSH 交互终端与 Agent shell 分离；源码已准备，原生/远端待验                                                          | `echo-agent-app-core/src/terminal.rs`                  |
| Browser/Chrome   | 托管 Chromium、Chrome extension backend、tab/session/observation 与保留入口／Subagent的同owner控制                                | Browser runtime + Extension dispatcher                 |
| 网页访问         | 仅保留已知 URL 抓取 `web_fetch`/`web_extract`；内置 `web_search` 已移除；用户 MCP 搜索按实际注册保留；Provider 原生搜索未实现    | `echo-agent-app-core/src/infra/factory.rs`、`tool_exposure.rs` |
| 结构化抽取       | pooled Agent `extract_json`、JSON Schema 输入/输出验证、typed 多 surface outcome                                                  | `echo-agent-app-core/src/structured_extraction.rs`     |
| MCP              | 一份用户 `mcp.json`、真实 reconcile、scope-keyed health、plugin name ownership                                                    | `McpConfigRuntime` + Extension control                 |
| Tool output      | 原执行路径直存、summary/detail 分离、opaque detail ref 和有界 cursor 读取                                                              | `echo-agent-app-core/src/tool_execution_projection.rs` |
| Agent 协作控制面 | discriminated Conversation/TaskSubagent target、bounded list/inspect/message/followup/wait/interrupt                              | `echo-agent-app-core/src/agent_control.rs`             |
| Hooks/Webhooks   | 生命周期事件、command/Subagent/MCP actions、配置热重载                                                                            | `echo-agent-app-core/src/hook_config_loader.rs`        |
| Plugins          | framework prepared generation、captured target fanout、typed generation receipt、Subagents/scope-qualified monitors/themes/styles | `echo-agent-app-core/src/plugin_runtime/runtime.rs`    |
| Skills           | 递归发现、安装、启停、upstream staging sync、flat policy 原子写与即时 reconcile                                                   | `skills_hub/` + `extension_control/skills.rs`          |

Echo 不提供内置联网搜索。框架 `web` feature 仍提供网页抓取与搜索实现，但 Echo 在所有真实
Agent 装配点通过 `remove_tool` 移除内置 `web_search`，不注册它，也不把它放入首轮可见工具。
系统提示明确要求模型不得虚构搜索；已知 URL 使用 `web_fetch`/`web_extract`，搜索能力由用户
配置的 MCP 搜索工具提供。Provider 原生搜索需要单独的 Provider 验证，本阶段未实现。

初始工具面保留文件、Shell、普通 Todo、Run 控制、六个定时工具及 `web_fetch`。目录、diff、记忆检索和命令单元枚举/订阅通过 `tool_search` 按需发现，仍在原工具目录中。后台命令 `wait` 与 `stop_cell` 保持首轮可见。每个实际应用模型请求检查 16000 字节和估算 4000 token 预算，超过时明确失败，不隐藏已选工具后继续。

### Extension Control Authority

Agent 间通信和协作组编排由 AI 使用工具自动完成，GUI 不提供人工消息、组管理或协作动态控制台。用户通过 Sidechat/Forkchat 参与独立探索，现有对话与任务/Subagent 视图继续呈现执行和结果；模型工具、消息结算及其它 surface 的控制能力保留。

`ExtensionControlService` 是 Skills、Plugins、MCP、Hooks、Browser 的 EKO mutation
admission，并把真实执行委托给既有 specialist owner。它不建立第二套 registry、manager 或
store。

- Skill 使用 version 3 `{enabled}` flat policy、atomic commit、typed settled/degraded receipt 与
  caller-drop owned settlement；GUI/headless boot、workspace load 和下一 mutation 都重新读取
  policy 并 reconcile，不保留 repair debt。
- GUI使用generated typed generic IPC，channel使用同一app-core authority与terminal settlement；
  canonical journal/replay仍保留，但不再提供独立JSONL stdout产品。
- Browser的保留命令面沿GUI与channel的原权限、session和owner可达；不保留console控制器。
- MCP health 由 Extension control 按 authority scope 维护；Hook project identity 来自
  captured workspace root，不使用 process cwd。
- Plugin portable components 只由 framework prepare/apply；EKO mutation 使用一次捕获的
  workspace/ABA target cut。cold workspace 继承 committed framework generation，monitor key 按 target scope 隔离；所有 surface 收到 overall
  status 以及 previous/candidate generation 的逐 target typed receipt。

完整合同见 [Extension Control ADR](./adr/0012-extension-control-authority.md) 和
[framework prepared Plugin generation ADR](./adr/0022-framework-prepared-plugin-generations.md)。

## 专业工作台

| 能力         | 当前实现                                                                                                                       | 主要依据                                                                      |
| ------------ | ------------------------------------------------------------------------------------------------------------------------------ | ----------------------------------------------------------------------------- |
| 数据分析     | file-backed analysis、脚本执行、数据/图表/report artifact                                                                      | `echo-agent-app-core/src/analysis.rs`                                         |
| 学术研究     | paper library、scholarly search、Zotero、Europe PMC、citation audit/export                                                     | `echo-agent-app-core/src/research.rs`                                         |
| 医学研究     | PICO/PECO、screening、RoB、GRADE、PRISMA、适用性风险                                                                           | `web-frontend/src/components/papers/ReviewWorkbench.tsx`                      |
| Sandbox      | GUI 已挂载配置、可用性检查和真实本地 sandbox execution                                                                         | `src/tauri/commands/panels.rs`                                                |
| 定时任务     | 标准 Cron/单次/间隔、任务时区与真实 next_run、工作区归属、Agent `schedule_*` 工具、按任务选择接收渠道及成功与失败结果通知             | `echo-agent-app-core/src/scheduler/`、`web-frontend/src/components/scheduler/` |
| 记忆与自进化 | generation-bound layered memory、safe-point hot projection、`/reflect`、Review Inbox、Curator、rule/Skill promotion、dashboard | `echo-agent-app-core/src/evolution/`、`echo-agent-app-core/src/reflection.rs` |

GUI 设置已挂载渠道与定时任务页面，配置、控制及历史继续使用原 ChannelRuntime、scheduler
和 TaskRuntime 权威。IM handler由app-core的ChannelRuntime及原management/input-pump/outbound拥有；这不表示真实平台
收发、GUI/IM 人工请求组合、隐藏/退出/重启及完整产品验收均已通过。边界见
[IM/cron owner 决策](./adr/0053-im-cron-gui-control.md)。

定时任务可通过自然语言由 Agent 创建、修改、暂停/恢复、删除或立即运行；每项任务绑定创建时的
会话工作区与任务时区，执行时间由后端计算。创建任务必须先绑定已验证的 IM 通知目的地，否则
保持未启用；支持个人微信本人与企业微信。任务到期按冻结的 occurrence 工作区执行，不因 GUI
焦点改道；应用退出、关机或休眠期间错过的触发不补执行。成功与失败执行共用独立结果通知账本，
失败通知只在已被接纳后参与恢复，不回填升级前的历史失败。新建任务或修改通知时可选钉钉、微信、企业微信和飞书。QQ 可以绑定创建或修改任务时的原会话。飞书私聊需要原发送者的 open_id。实际投递受机器人权限和平台额度限制，回执未知时请先核实，Echo 不会自动重发。
定时存储复用框架 `SqliteScheduleStore`，Echo 只注入业务 scope。详见
[定时任务与 Agent 工具](./guides/scheduled-agent-tasks.md) 与
[ADR 0075](./adr/0075-scheduled-task-agent-and-im-delivery.md)。

## 配置与可观测性

- 动态 Provider 和模型配置支持 Chat Completions、Responses、Anthropic 三种协议，
  以及 text/image/audio/video 输入能力。详见 [Provider 架构](./architecture/providers.md)。
- GUI、IM与cron共享模型、thinking profile、permission mode、
  TaskRuntime 与 Extension authority。
- 桌面与IM的权限、审批和附件沿原绑定；cron保持原执行策略，不从入口退役获得新许可。
  HITL请求/回答仍按原配对身份处理，取消或过期不补授权；不保留JSONL one-shot控制器。
- Browser session、approval receipt、普通 Subagent event 和 workspace 删除投影均使用
  `(workspace, conversation)` 地址；同名 conversation 不会跨 workspace 混写或误删。
- Trace、usage/cache、context budget、Tool/Subagent execution 与 TaskRuntime event 均有
  typed projection；长输出按需加载，不进入首屏完整状态。
- 应用结构化状态使用 SQLite 当前业务表与必要历史，无内部 JSONL 回读；配置、凭据、AGENTS/Skill/Hook 源和托管大文件继续各自职责。默认应用备份不承诺完整外部项目环境恢复。

设置页使用统一的表单字号、间距、控件高度与错误反馈，基础配置常显，QQ、飞书、钉钉、个人微信和企业微信
继续在独立 IM 渠道页管理。导航按“基础、能力与扩展、智能与自动化、高级（默认折叠）”组织，默认
可见 11 个入口。“模式”页用于查看内置模式和管理自定义模式。自进化集中展示学习建议，并可分别管理长期记忆、协作规则、技能和变更记录。运行诊断保留观测和审计。

在“记忆与自进化”的“运行回顾”中，已有审查编号时点“查询回执”可核对原运行是否已结束、中断或仍待确认。查询只读原工作区和代次的记录，不重跑模型或重复采纳建议。审查已结束也不代表记忆已保存。
数据备份与恢复、沙箱和 Worktree 位于高级分组。模型编辑沿原弹窗设置初始焦点，按 Esc 关闭后回到
触发按钮；取消和保存失败保留原来的草稿与写入规则。界面排版调整不改变配置含义、默认值或保存接口。

会话检查点从设置页移至左侧会话列表的“会话检查点”弹层，沿用原创建、列表和恢复能力；左侧列表
底部“已归档会话”打开原归档面板。上下文压缩从设置页移至聊天输入框的上下文用量区域。旧设置 ID
继续兼容映射到对应新入口，不产生空白设置页。

## 个人微信

打开 **IM 渠道 → 个人微信**。首次使用时点击“获取微信二维码”，用手机微信扫码并确认。如需数字校验，按提示输入校验码。确认微信鉴权轮询成功后，卡片显示“已连接”。授权已保存但连接已断开时，可以直接点“连接微信”。

展开 **账号与连接管理** 可查看授权状态和最近观察时间、重新连接、重新扫码或清除本机授权。断开连接会保留授权。连接异常和消息接收错误会直接显示在卡片上。

## 企业微信

1. 在 Echo 打开 **IM 渠道 → 企业微信 → 扫码连接企业微信**。用手机上的企业微信扫一扫，按提示确认智能机器人授权。Echo 会保存凭据、启用该渠道并发起长连接。二维码仅供本人使用，Echo 最多等待 5 分钟。关闭面板后可重新打开继续查看，也可取消或重新获取二维码。
2. 等待页面显示 **企业微信长连接已认证**，在企微向机器人发送一条新文字消息，或在群里 @ 机器人提问。默认允许所有能联系机器人的成员使用 Echo。更新前被拦下的文字不会自动重放。
3. 在 **谁可以对话** 中按需调整范围。在线时点 **保存并重连企业微信**，Echo 会断开原连接，保存权限后按新配置连接。等待认证成功后再发送消息。

| 对话范围 | 单聊 | 群里 @ 机器人 |
| --- | --- | --- |
| 所有成员（默认） | 所有成员 | 所有成员 |
| 仅单聊 | 所有成员 | 关闭 |
| 指定成员和群 | 需添加成员并勾选单聊 | 成员和群都要在名单内 |

选择“指定成员和群”后可以从近期联系人中添加，也可以手填 ID。空成员名单会阻止所有对话。旧版已扫码、单聊开关关闭且两份名单为空的配置会采用“所有成员”，已有名单的配置保留限制。扫码换绑保留范围选择，清除原成员和群 ID。

**获准成员可以使用 Echo 的本机工具**，原工具审批设置继续生效。按提示发送带目标的 `/reply`，使用 `/stop` 停止当前执行。群内消息、回复及审批内容可能被全群看到。

展开 **手动配置与连接详情** 可设置 Bot ID、长连接密钥和启动选项。凭据保存在本机，请限制配置文件访问权限。一个机器人只保留一个有效连接。若被其他实例替换，检查复用该 Bot ID 的客户端后再重连。

在定时任务卡片点击 **更换**，可单独选择机器人单聊或群聊。Echo 会恢复有交互记录的企微会话，也可用五分钟有效的口令指定目标。详见[推送设置](adr/0080-scheduled-recipient-switch.md)。非定时后台任务的通知可在定时任务页底部展开 **后台任务通知** 单独配置。仅能选择已获授权并与机器人有过交互的会话。更换账号或密钥后请重新配置目标。详见 [ADR 0073](adr/0073-wecom.md)。

## IM 渠道

点击侧栏的 **IM 渠道**。总览显示五个消息渠道，连接时再填写凭据。个人微信用手机确认，QQ 可扫码或手动连接。企微可选择谁能对话，扫码前请确认授权范围。飞书、钉钉与 QQ 支持长连接和 URL 回调。在 **设置 → 定时任务** 逐项选择接收会话和查看投递记录。通过对话新建时，Agent 会询问缺少的通知信息。选择稍后设置会保留暂停任务。**空闲后开启新对话** 默认一小时，可切换分钟或关闭，保存后下次连接生效。

详见[连接与会话设置](adr/0077-im-channel-setup.md)。

## 钉钉

1. 在钉钉开发者后台创建企业内部应用机器人，消息接收模式选择 Stream，记录应用的 Client ID 与 Client Secret。
2. 在 Echo 打开 **IM 渠道 → 钉钉**，填写 **Client ID** 与 **Client Secret**，点击 **保存并连接**。高级设置可独立保存。使用加密 URL 回调时还需填写 Token、AES Key 和监听信息。
3. 等待页面显示 **钉钉 Stream 长连接已确认**，在钉钉单聊中直接向机器人发送文字，或在群里 @ 机器人提问。群内回复对群成员可见，群成员各自拥有独立会话上下文。

钉钉渠道只处理单聊和群内 @ 机器人的文字入口（含富文本文字与语音识别结果），回复通过平台随消息下发的短期 `sessionWebhook` 以 Markdown 发送。该地址只保存在当前连接实例的内存中，过期或重建渠道实例后需要重新发消息；定时任务可通过独立的机器人主动通知接口发送给员工或群。后台任务仍使用企业微信。详见[定时通知渠道](adr/0078-scheduled-notification-channels.md)。修改凭据后，点击 **保存并重连**。有未保存的修改时，仍可断开旧连接。网络中断后应用会自动重新注册。实际连接与发送结果分别以传输状态、发送回执和钉钉端收件为准；本仓的本地 fixture 验证不代表真实企业应用验收。详见 [ADR 0076](adr/0076-dingtalk-channel.md)。

## CommandCell 观察

`watch_cell` 启动有界的 framework deterministic watcher，并立即返回 EKO durable receipt。
watcher retained cell、按 typed cursor drain 到真实终态，再向全部 surface 发布唯一 Ready fact；它不
派发 Subagent，也不依赖 model/provider output。`interrupt_command_cell_watch` 只取消观察意图，
绝不隐式停止 command 本身。

EKO 不再随应用捆绑 Skill，也不维护默认启用集、方法论 baseline 或内置 catalog。
SkillsHub 管理用户安装到 `~/.echo/skills/` 的独立 Skill；当前项目
`<project>/.echo/skills/` 由项目运行时直接发现；Plugin 中的 Skill 由插件 generation 提供。
`enabled-skills.json` 只记录用户 Skill 的启用选择，禁用项不会注册
progressive activation entry 或 IntentRouter 候选。

外部 `SKILL.md` 仍由 framework 的 agentskills.io 标准解析器和 validator 统一处理，
Hooks 继续属于 application/plugin configuration。仓库根 `.agents/skills/` 是开发本项目时
使用的 Agent 指导，不属于 EKO 产品运行时；当前项目 `AGENTS.md` 会作为项目 instruction
projection 参与每个 Agent。详见 ADR
[0041](./adr/0041-external-only-skills.md)。

### 退役的 LSP 消费者

EKO 不再请求框架 LSP feature、注册语言服务器工具或暴露 LSP 命令/设置/IPC。
旧配置与插件声明给出明确退休诊断，不删除用户文件；混合插件保留合法组件及原发布/清理
收据。框架 A2A/LSP 的删除与组合验证按各自仓库独立验收。EKO 的独立 TUI、REPL、
CLI/JSONL 产品入口也已退出；GUI 内置终端、Agent shell、IM、cron、MCP 与 Subagent
继续保留。源码退出不代表本轮删后 Rust、原生或发布验收已完成。

### 自动协作通信的时间线呈现

AI向其它会话发送的消息显示紧凑发送记录，typed目标可点击打开。来自其它Agent的输入显示来源、原始正文与投递观察，右对齐并支持展开全文；这不会赋予用户身份、Goal权限或本人编辑操作。输入来源由当前写路径耐久保存，新版本重载与Fork继续保留，旧wrapper不做兼容解码。这里只呈现既有自动协作事实，不提供手工收件人、组或收据管理页面。

### 会话按模型调用保存

一次提问可能包含多次模型调用。每次调用独立保存，工具前后的说明和答复分别保留。流式预览在内存中更新，历史按完整内容块和工具结果读取。只有已经确认的最终回复进入主聊天。中断后可继续使用已写入的会话，尚未提交的预览可能丢失。未知结果的外部操作需要核实。

Echo 的 TranscriptStore 选择在模型调用内部合并同块增量。较长的块正文、思考文本和助手正文复用 SQLite 文本内容池，原始和批准视图沿用各自的顺序。历史首屏先读取已确认的答复和轮次，展开时再读取详情。已有会话不会自动回填或改写。

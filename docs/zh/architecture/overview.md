# Echo 架构说明

## 薄宿主与执行内核

桌面、IM 和定时触发共用一套应用装配。入口先按工作区和代次取得原控制租约，再由领域服务处理用户请求。已接纳的操作始终绑定原数据库和原运行时。切换焦点不会转移已开始的工作。

| 组件 | 职责 |
| --- | --- |
| `ApplicationServices` 与 `AppState` | 装配对象、安装能力、关闭接纳、广播取消和等待原生命周期回执 |
| `WorkspaceAccess` 与 `WorkspaceService` | 读取、控制、创建、关联、删除和切换工作区 |
| `ModelConfigService`、`ConversationService`、`TaskRuntimeService` | 模型配置发布、用户输入、归档、任务恢复和通知协调 |
| `AgentDirectory`、`AgentDeliveryService` 与 `AgentControlService` | 核实目标和来源，持久接纳投递，处理控制和恢复 |
| `ScheduleService` 与 `ChannelRuntime` | 调度策略、通知目标、投递资格和实际渠道 |
| `echo_agent::execution` | 通用执行身份、资源租约、取消和回放原语 |
| `echo_agent::sqlite` | 执行回执、工具分块、命令快照、短事务和内容校验 |

新库分别保存产品事实和执行事实，详见 [SQLite 格式 12](sqlite-tables.md) 与 [ADR 0083](../adr/0083-thin-host-execution-kernel.md)。调度定义与 YAML 通知配置继续分步保存。只读盘点不会删除内容。

## 历史实现说明

下文保留早期阶段的实现背景。当前职责和表名以上述决定及格式 12 清单为准。

2026-11-18 当前执行合同：Echo 采用已确认的个人桌面轻量设计。主 Agent 根据真实结果判断完成，取消通用 Goal/Review/产物证明门禁；原执行路径保存 Run/ToolCall/子调用结果，UI、Trace、异步通知不拥有终态。Todo 按 conversation 共享跨 Run，同一会话新 Run 可继续更新；失去 owner 的旧活动运行标 Interrupted，新 Run 接续，不重发未知写入。保权限、角色/深度、HITL、实际 EOF、原 scope/数据库/产品代际、raw/approved、opaque/native 与必要入口去重。默认备份只含 SQLite 和应用托管文件，外部项目/用户库/远端为依赖。包在恢复安装时完整校验；安装后普通可写根不对照旧快照 SHA、不新增全量启动扫描，历史文件按清单在读取时校验。Framework 独立可选 DAG/存储合同保留。源码与验收仍进行中，旧段落中的通用证明/精确续跑要求及旧通过数字仅保历史切点。详见[ADR 0072](../adr/0072-personal-desktop-lightweight-execution.md)。

本文说明当前SQLite业务表源码和正在实施的GUI/IM/cron统一运行上下文。通用ReAct、模型、工具、DAG/Subagent、存储trait等由echo-agent维护；产品scope、HITL策略、路径根、界面、投递与生命周期由app-core装配。当前新源尚待统一编译、生产链路与性能验收，本文不把设计方向或旧局部通过写成完成。

2026-11-16 最新确认：Echo 退出应用通用 DAG，以主 Agent、普通 Todo、按需委派和真实目标验收组织工作。此为当前实施目标，图专用工具、schema/IPC/UI及恢复退役尚在功能开发；Framework独立可选DAG继续保留，旧图通过不能签新应用资格。见[ADR 0071](../adr/0071-main-agent-without-app-dag.md)。

## 产品边界

Echo 是运行在用户机器上的本地个人助理。已批准目标只有 GUI 产品主入口，继续保留 IM 消息与
cron 后台触发。GUI 内置终端、Agent shell、桌面启动参数和独立 SDK Host stdio 均继续保留。

当前维护的任务触发面是GUI、IM与cron。独立TUI/REPL/CLI/JSONL产品入口不属于保留目标；GUI内置终端、Agent shell、桌面启动和独立SDK Host stdio继续保留。历史入口材料不能反向要求三套任务状态权威。

| 层 | 职责 |
| --- | --- |
| echo-agent | AgentTurnDriver、ReAct、模型协议、tools、通用DAG/Subagent、memory/store trait、MCP/workflow |
| echo-agent-app-core | TaskRuntime、ConversationInput/occurrence接纳、workspace运行owner、HITL/投递/恢复、产品SQLite装配 |
| src/tauri 与 web-frontend | typed IPC、GUI输入/流式展示和交互投影；不自行推断执行成功 |
| src-tauri | 桌面进程、窗口和平台生命周期 |

产品scope、review/worktree策略与数据根留应用；通用机制按独立复用语义放框架，不因只有一个外部消费者而复制。

## App-Core模块与Facade

echo-agent-app-core::api是Tauri、渠道、示例和集成测试的受控导入边界，负责re-export，不另建runtime/store/DAG/retry/terminal owner。state/workspace/infra分别保原应用聚合、固定scope资源与factory；TaskRuntime store/SQL adapter拥有轻量运行与调用当前记录，执行适配只复用原driver和产品策略；图专用adapter按本轮目标退役。AgentRouter、ChatEventLog、工具repo与Trace各保其事实边界。

AgentPool继续复用Framework KeyedExecutionAdmission的keyed lease、并发与retirement；应用补原workspace generation、Agent创建和产品回执。文件/内存存储是Framework合理公开选项，Echo正常装配明确注入SQLite，不能借默认构造留下JSONL回退。

## 运行时所有权

三种触发共享原执行链；下图是收敛后的职责关系，当前源码接线仍在Build：

```text
GUI / IM / cron
                  |
                  v
       echo-agent-app-core services
  AppState / AgentRuntime / drive_chat / TaskRuntime
                  |
                  v
       echo-agent framework primitives
 ReactAgent / tools / stores / DAG / Subagent / MCP
```

### 进程级所有者

`AgentRuntime::bootstrap` 建立所有 surface 共享的模型、HITL、prompt、MCP、Plugin、
基础Agent资源。GUI/IM/cron沿原app-core owner和shutdown顺序；各入口不维护第二份恢复资源清单。

`ApplicationLifecycleOwner` 在 runtime bootstrap 成功后立即接管进程资源。关闭先同步停止
所有 admission 并广播取消，再等待已接受的 foreground、TaskRun、Agent delivery、pool 和后台
服务。GUI/headless 的失败统一返回 typed aggregate receipt；bootstrap 中途失败使用同一 owner
回滚，不依赖入口维护第二份资源清单。详细取舍见
[ADR 0004](../adr/0004-application-lifecycle-supervisor.md)。

进程级唯一服务包括：

- `ForegroundTurnControl`：前台 turn admission、exact cancel 和 typed settlement。
- `AgentRouter`：跨 workspace/conversation endpoint、durable inbox 和 Agent group。
- `AgentControlService`：模型协作的 routing service。它只接受带 discriminator 的
  `ConversationTarget` / `TaskSubagentTarget`，把 message/follow-up/wait/interrupt 分别
  交给AgentRouter、Task当前控制或SubagentControlService；不拥有 mailbox、TaskRun
  graph、重试循环或终态 reducer。控制工具由 `state/agent_control.rs` 在所属 ToolManager
  上一次绑定，因而GUI/IM/cron使用同一schema、authority和真实身份校验。
- `PluginRuntimeService`：保存 framework `PreparedPluginSet` 与 apply receipt，负责 Echo
  Subagent/monitor/theme/style policy、target publication 和偏好持久化；portable component
  的解析、apply 与 rollback 只走 framework authority。
- `McpConfigRuntime`：用户 `mcp.json` 的唯一写入与连接 reconciliation。
- `ExtensionControlService`：在当前 workspace generation 上协调 Skills、Hooks、MCP、
  Plugin，是所有产品 surface 共享的 Echo mutation admission。
- `StructuredExtractionService`：沿原显式 runtime address 调用框架 `extract_json`，保原工具、模型与 typed outcome。应用 Workflow catalog、图执行、IPC 和工作台入口已退出；Framework 独立 Graph 不受影响。

启动恢复复用AppState的conversation continuation、BackgroundTaskService的后台run和原scope owner；归属由捕获的context固定，producer lease与原互斥规则不分叉。TaskRuntime当前表恢复通过同一个store-scoped
reconciler 的 owned singleflight 执行并只缓存成功结果；首个 caller 退出不取消恢复。普通Chat/TaskRun的恢复先核原physical owner intent与process epoch；同epoch未ACK或另一handle仍持原执行时保护其事实，不能仅以本handle空active集合关掉原等待。真正owner loss再沿各领域原恢复合同记Interrupted/Unknown，不重派结果未知效果。

跨会话 live delivery 与 CommandCellWatch handoff 都使用 framework tracked steer receipt。mailbox acceptance
不是消费完成。副作用前先写 DeliveryStarted/EffectStarted，receipt 到达 Accepted/Drained 后分别写
MailboxAccepted/Drained；owner loss 没有 typed terminal 时禁止重放。Agent inbox使用SQL delivery/attempt当前行和稳定FIFO/claim/attempt，未知效果由原回执观察，不从分段文件重建。Conversation/workspace 删除通过
retirement guard 清理对应 inbox。完整取舍见
[ADR 0011](../adr/0011-boot-inbox-recovery-authority.md)。

`watch_cell` 的 exact owner 与 terminal truth 来自 durable TaskRuntime/Chat cell projection；live active
set 只表示本进程仍持有资源。已在 watch 前完成的 retained cell 继续走 framework `CommandCellWatcher`，
立即读取 retry-safe terminal 并发布真实 typed Ready。watcher 持有 observation lease、按 byte cursor
drain，不调用模型也不占用 Subagent capacity。TaskRun 用 durable run identity 加 cell
`turn_id` 校验 resume/continuation current turn；普通 Chat 使用 conversation/root。durable read 前先取得
不暴露内容的 observation lease，live owner 失配时再二读 durable state，从而同时闭合 terminal-history prune 与
snapshot/live owner 窗口，不重跑 cell，也不从 active set 反推 terminal。

### Workspace runtime

WorkspaceRuntimeRegistry拥有已加载host；每个host绑定原workspace incarnation和不可变产品根。WorkspaceResources构造一个businessDB，注入SqliteConversationStore、SqliteRuntimeStateStore、SqliteMemoryKv、TaskRuntimeStore、ChatEventLog、ToolExecutionRepository、SqliteRunStore与删除协调。producer lease早于恢复，基础reader/backup仍shared。

ScopedChatRuntime把原DB/代际、conversation/runtime/task、工具、Chat、Trace、artifact配置和product_data_root传到GUI/IM/cron。product_data_root与工具cwd/SSH位置分别表达；原文/上传/产物经captured路径API，不由入口拼接或随UI焦点改投。retaining只共享Chat cache/广播和原DB能力，I/O receipt保到真实操作结束，cache不能永久占请求guard。

WorkspaceExecutionRuntime在host内持primary Agent/Pool、TaskRuntime和Review等原资源。后台global服务继续使用固定原global context，不需要跟随前台选择。

command-cell默认资源从已注入conversation数据库取原owner；W日志的for_chat_events是薄绑定，保原kernel/cancel/watch/shutdown。AppState装配返回Result并按same_owner物理Arc核验，失败沿compose回滚，不另建command执行owner。

HITL缓存只持最小ChannelHitlContext（id/generation、tools、base log）；不强持State、pool、primary或永久请求lease。common Agent只装turn-owned弱HLP，当前ChatResources/实际请求持原provider到结算；普通async日志读取仍retaining原IOreceipt，GUI cleanup empty保原语义。store-backed ChatCompleted在Task结果/终态提交且原Completed确认后才发Webhook；可选确认读取失败不发hook，不更改已提交执行结果。这些短后继尚待本轮类型与运行验证。

HITL等待直接存当前SQL行并真实FK保留原source，sealed receipt绑定原scope/generation/pair。GUI重新展示的操作资格来自SQL pending与原sender/expiry交集，先小metadata页、再显式原source详情；历史replay不能造活按钮，Unknown只读。None清理不等于完成，Some原owner选答不被后续观察失败撤回。Task snapshot原bodyFK/独立revision witness丢失明确拒绝，Task进度读current索引，不靠历史修复。

后台读取冷工作区或离线SSH工作区的已接纳输入，只打开本机已有产品库并验证Core/Chat当前表与索引，不加载Pool、MCP、Review或SSH执行；缺坏状态不补建为空。薄日志保原I/O/数据库lease，publication锁限定在scope捕获及实际blocking open。provider稳定input ID直接点查current；显式Task run ID用小header定位唯一原scope/conversation后，才捕获完整上下文并核current执行条件。无ID沿原捕获上下文，未绑定时固定global。registry发现保留completeness，已知manifest缺坏或读取失败不能作为输入不存在的证明，也不授予执行权。

### Memory generation 与模型 safe point

每个 global/workspace `ReviewIntegration` 拥有一个 generation-bound
`Arc<MemoryLayerManager>` 和一个共享 `HotMemoryProjectionSource`。primary、已有 pool Agent 与
未来创建的 pool Agent 都在每次 pre-model safe point 从同一个 source 读取不可变 snapshot；
memory mutation settlement 只读一次磁盘并原子发布，不逐 Agent 加锁或执行 I/O。

公开 receipt 同时携带 authority scope、workspace generation、SHA-256 content revision、
changed、settled/degraded、当前 primary/pool/future binding 以及 pending repair debt。durable
write 成功但 projection 失败时不回滚事实；下一次 settlement 修复同一 debt。bootstrap 在首次
turn admission 前完成初始发布，workspace retirement 会清空 targets 并 fence 旧 lease。

`/reflect`、remember/forget、evidence、TaskRuntime、Dreaming 与模型工具写入都复用同一个
manager/service；GUI/IM/cron只作触发和typed receipt适配层。完整取舍见
[ADR 0024](../adr/0024-generation-bound-hot-memory-projection.md)。

当前 runtime reliability 工作正在把剩余 Tauri 查询、控制、事件、恢复和删除路径都
收敛到显式 workspace/conversation identity；详见
[`design/specs/runtime-reliability.md`](../../../design/specs/runtime-reliability.md)。

### Workspace product data

文件、研究和分析入口都显式携带 `workspace_id` 与由 workspace `created_at`、
`project_root_revision` 组成的 generation，
并通过 `ScopedWorkspaceControl` 固定同一个 host incarnation 到操作 settlement。研究和
分析/原文/附件/产物按captured product_data_root与artifact配置取根；工具和文件浏览经原execution target/project_root。不能将cwd、global执行根与产品存储根合成一个字段，linked/SSH项目也不移动本机产品资料。

同步文件 I/O 统一进入 `AgentRuntime` 创建并由 `ApplicationLifecycleOwner` 关闭/等待的
per-application `ProductDataIoService`，不占用 Tokio async executor thread。进程级 semaphore
只提供总容量限制，不拥有 operation 生命周期。phase one 拒绝新的直接 I/O 与 flow；已接纳的
多阶段 producer 通过 shared flow receipt 继续 nested safe-point I/O。caller drop 后既有 owner 仍由
对应 AppState generation 等待到稳定 settlement。
分析运行由 app-owned supervisor 持有 exact workspace receipt；`run` admission 不阻塞
GUI/channel event loop，`wait/cancel` 使用同一 receipt 完成 framework draining 与 join。
cleanup 失败时 owner 不释放，因此任何 surface 的删除都会一致地返回 busy。
详细方案与取舍见
[Workspace-scoped product-data I/O ADR](../adr/0006-scoped-product-data-io.md)。

## 三种触发的共同执行链

| 入口 | 当前复用链 | 入口差异 |
| --- | --- | --- |
| GUI | send_chat→ConversationInput→foreground owner→chat_driver→AgentTurnDriver | 输入/流式展示、HITL/steer/stop交互 |
| IM | channel消息identity→ConversationInput/原渠道接纳→同foreground driver→AgentTurnDriver | 认证、收发/送达、session连接与重连 |
| cron | definition/occurrence admit+claim→受监督TaskRun→unattended owner→同AgentTurnDriver | 任务时区/工作区归属、计划时间/missed-run、成功与失败结果通知；不复制GUI队列 |

共同运行上下文是原owner的载体，不是第二执行器。输入/occurrence、run/turn、attempt与delivery各保原身份；映射原RunTurnBinder后执行。有人值守与无人值守策略可不同，状态权威、取消和恢复合同不分叉。

定时任务由框架调度器产生标准 Cron、单次或间隔 occurrence；Echo 在通用 `metadata` 中保存
`workspace_id` 与 `schedule_kind`，触发时按冻结 occurrence 解析原工作区运行时，GUI 焦点不能
改道。Agent 的六个 `schedule_*` 工具只调用原 SchedulerRunner、通知服务和当前 ChatResources，
不创建第二调度器或 TaskRun。新通知以稳定 `task_id` 绑定个人微信/企业微信，失败执行沿同一
DeliveryLedger/TaskRuntime journal 投递；飞书和 QQ 通过原会话的渠道实例投递。通用 SQLite 调度存储
已下沉 framework，Echo 仅注入业务 scope。见 [ADR 0075](../adr/0075-scheduled-task-agent-and-im-delivery.md)。

正常流程是接纳与最小登记→取得执行权/按需排队→Agent即时stream→微批与关键保存→提交结果/Task终态→发布完成/按需delivery。恢复是中断分支，stop/cancel可在执行中发生，重连只属渠道；设置和历史浏览不是新任务。原TurnReceipt的真实outcome必须检查，不能将Ok(Failed)忽略后归因为“没有工具投影”。

共享ChatJournalSession正在落64条/256KiB/首条16ms微批上限，尚待实测；只有普通未complete assistant增量批写，工具关键结果/HITL/暂停/terminal要求flush确认。Task原Note/native_fact按同组先提交，再按原事务提交Chat batch，分别确认、不伪称两个事务原子。原5000条、顺序/来源/SHA/大结果与时间预算保持。结果和Task terminal原同事务提交后才发布任务完成；delivery重试不能重跑执行。

### Tool result 与 artifact 投影

Framework `ToolResult` 是 tool terminal 的唯一事实，完整 spill 输出通过类型化
`ToolResult.artifact` 传递。执行内核无损持久化调用与结果，Echo 的 `ToolExecutionRepository` 绑定产品展示，
并在读取或向 channel 暴露 artifact 前验证 registered root、retention、文件身份、大小与摘要。
GUI detail cursor 和 retention/cleanup 仍属于应用策略。GUI/IM/cron不从
metadata 重建 artifact，也不以本地路径存在性推断另一个 terminal 状态。详细取舍见
[Typed tool artifact projection ADR](../adr/0018-typed-tool-artifact-projection.md)。

## 主 Agent 与轻量 TaskRun 数据流

GUI/IM/cron 经原共享接纳、轻量 TaskRun 和 AgentTurnDriver 运行。主模型理解目标、维护可选方案/Todo、自行调用工具或按需委派，读取真实结果后改变安排；Todo 不要求依赖、执行者、节点或 claim。一项 Todo 可由多个调用完成，同一子会话可跨父 Turn 继续。

TaskRuntimeStore 保留轻量 Run、Goal/要求/证据、continuation、调用/消息与原操作回执；Echo 退役 PlanTask、依赖、正式 SubagentRun、图 claim/plan revision和节点自动重试/按图恢复。Framework 的 TaskSpec/TaskExecution/TaskClaim 和原 DAG 内核只供独立消费者，不由应用默认初始化或隐藏开关重新调用。

Todo 当前值、session/invocation、Turn、TaskRun、Goal 与 delivery 分别表达事实。主 Agent 依据目标和真实结果判断完成；明确要求的测试或 Review 仍实际执行并保留原结果。取消通用 Goal completion gate、Review/head 封存和产物来源 pin，已知失败、未运行检查或 UNKNOWN 如实报告；模型可能误判，不宣称机器证明全部要求满足。

后台调用先 accepted，消息在原安全边界消费；入队不等于已读或立即中断工具。原 scope/数据库/ToolRepo/Trace/可信根/模型/HITL/lifecycle一次捕获，子调用使用自己的窗口和请求身份，运行中不追随 GUI 焦点。恢复直接读取 SQLite 当前值和窗口，由主模型安排后续工作，不重放已完成效果或自动把未知调用当空闲。

原长程 RunTurn、budget、provider retry、boot admission、后台 command cell与 ForegroundTurnLease 继续按真实非图用途保留。outer operation settlement、active/root控制身份、暂停取消、物理 EOF和未结算资源保活不因去图被删除。

详细表/字段退役与当前权威见[持久化说明](./persistence.md)和[ADR0071](../adr/0071-main-agent-without-app-dag.md)。图专用旧源码/测试/失败保全，仍成立的数据/来源/HTTP/HITL/only-once/规模与预算映射到无图真实载体；当前实现、固定源统一功能、备份和性能分别取证，不据文档标完成。

## SQLite业务存储与文件职责

Echo正常内部结构化业务只采用当前SQLite业务表，使用原Scope/代际/CAS和内容引用；当前格式8required memory_kv_head是当前键语义代际权威，旧7/6先拒、不迁用户数据。通用journal是Framework独立可选能力，不是应用全部存储的父契约。

默认用户根与工作区根按最新AGENTS及原路径API解析，EKO_DATA_DIR保留技术覆盖。原文/附件/产物从原runtime的product_data_root/artifact配置取根；项目代码/工具cwd和SSH执行位置分别管理。可信源文件、配置、凭据、普通日志和大型产物继续文件职责，用户自有JSONL及外部stdio协议不属于内部状态后端。

数据根/旧用户数据采用与GUI自动操作不由本轮装配简化授权。初始化失败不从旧JSONL或换扩展名日志恢复；备份/外部资源和新根性能分别实际验收，不能从索引或helper推断完成。

## 扩展与专业能力

- Provider/模型：Provider 保存连接与认证，模型保存协议、输入模态和上下文参数。
- MCP：用户配置与 Plugin receipt 共享 name ownership，用户配置优先。
- Plugin：framework 从根 `plugin.json` 和固定组件目录生成不可变 prepared generation；Echo
  在 captured workspace target 上补充产品组件，完整验证后才替换 live generation。rollback
  使用 exact apply receipt，不重读旧文件。
- Skill：用户安装、当前项目 `.echo/skills/` 与 Plugin generation 提供的外部 Skill 都通过
  framework loader；SkillsHub 负责用户 artifact 的 discovery/install/sync，不拥有第二份
  live registry。
- 分析/研究：计划、脚本、数据、source/evidence/review/report 都保存为可检查 artifact。
- Memory/evolution：workspace-bound layered memory、Review Inbox、shared hot projection 与
  `/reflect` 是应用策略；写入需要可追溯证据，并返回 generation-bound settlement receipt。

完整的已实现能力与代码入口见 [功能总览](../features.md)。

### Extension Control Authority

扩展控制按四层分工：

| 层                 | 唯一职责                                                                             |
| ------------------ | ------------------------------------------------------------------------------------ |
| framework          | Skill/Hook registry、MCP/LSP 协议与通用 manager                                      |
| specialist runtime | Plugin scan/wiring、MCP reconcile、Hook/Browser 实际执行                         |
| Echo app-core       | workspace generation capture、mutation admission、配置文件、生命周期和 typed receipt |
| surface            | 参数转换和 receipt 渲染                                                              |

`enabled-skills.json` 是外部 Skill 启停的唯一持久事实，version 3 只保存 `{enabled}` flat
map。Skill settlement 在 extension mutation 锁内原子写，再向 global seed、已加载
workspace、existing AgentPool 和 future Agent reconcile。target 失败返回带逐 target 错误的
typed `Degraded` receipt，不回滚已经提交的配置，也不保留 generation CAS、operation
identity 或 repair debt。

配置损坏或不可读时回退空集合。文件已写但运行时未同步完成的窗口，由下一次 Skill 操作、
restart 或 workspace load 重新读取 flat policy 并收敛。Echo 不再扫描源码树内置目录、加载
Tauri Skill resource、生成默认启用集或注入方法论 baseline。install/uninstall/sync 的 artifact
结果与 runtime settlement 保持分离，surface 不私下重试。

service 接受 operation 后由应用 lifecycle 持有到 settlement；caller drop 不能取消已经接受的
提交或 fanout。shutdown 先关闭 admission，再等待已接受 operation。完整决策见
[ADR 0012](../adr/0012-extension-control-authority.md)。

version 3 flat policy、`atomic_write`、ProductData-owned `SkillSyncReceipt` 和带
workspace generation 的 target receipt 已进入生产路径。GUI/headless bootstrap 在 Agent
delivery recovery 前调用 on-load reconcile，workspace create/switch settlement 也执行同一
收敛路径。

`ExtensionCommandDispatcher` 提供 Skills/Plugins/MCP/Hooks/Browser 的 surface-neutral
request/receipt。GUI使用typed Tauri IPC；IM/后台适配使用同一app-core service的typed receipt和原terminal settlement，不恢复退役的JSONL产品入口。MCP health 按 authority scope 保存，Hook 使用 captured project root，
Browser 继续通过现有入口共用该实现；LSP 消费已退出，不要求扩张待退役终端入口。

Plugin 与 MCP mutation 在 admission 时一次捕获 global seed 和全部 loaded workspace target；
receipt 固定 scope、workspace generation、previous/candidate prepared generation、typed
settled/degraded status 与 bounded diagnostics；Tauri/frontend 只做无损 wire projection。
fanout 不再从 `AppState` 重新枚举 follower。cold workspace 从 authority 当前 framework
generation/revision 起步，再加入该 target 的 Project/Local overlay；monitor scheduler key 带
target scope。旧 `.lsp.yaml` 仅保留退休诊断，不触发语言服务或 Plugin 重载。
详见 [ADR 0022](../adr/0022-framework-prepared-plugin-generations.md)。

普通Chat的Framework envelope由app-core共享sink/Session做SQLite持久化与surface投影，
但通用 turn summary 不在应用重复折叠。`AgentTurnDriver` 返回的 `TurnReceipt` 是 typed
terminal、provider usage、context compaction 次数、final answer/message identity、sequence
和 elapsed time 的唯一权威，并贯穿 chat、continuation 与 TaskRuntime lifecycle；Echo 不再
定义 `ChatTurnOutcome` 包装，Task/Webhook 只在最终边界读取所需字段。
`ChatEventLog` 继续只拥有 workspace stream identity、语义 retention pin 与产品恢复事实，
sequence/来源与保留沿业务表当前记录和原内容合同；不再依赖Framework file journal/segment恢复。

## 不变量

- GUI为产品主入口，IM/cron共享原核心；独立终端产品入口不在保留目标，合法GUI终端/Agent shell/SDK stdio职责保持。
- plan approval 不进入 TaskRun 状态机；plan 是 artifact，批准由 prompt/permission 驱动。
- current workspace 只表示 UI focus，不是已接受 operation 的路由依据。
- Framework 独立 Task DAG 保持唯一内核；Echo 不消费图。保留的调用重试、取消、实体 revision 仍各只有原权威，不重建应用调度器。
- 通用 turn terminal 与 accounting 只能来自 framework `TurnReceipt`，surface/event sink 不重复推断。
- Echo内部业务明确注入SQLite；Framework合理文件/内存选项独立保留。
- 只有 Subagent 术语，不建立第二种执行角色概念。


## 产品收敛边界

目标数据流为 GUI / IM / cron 进入既有 app-core 服务和 framework Agent / Task / Subagent。
ConversationStore与TaskRuntime当前表分别拥有会话和任务状态，前端只做投影；Echo默认同owner SQLite，独立Framework消费者按业务trait选择其它后端。

GUI 保留 Side Conversation 导航与并行面板。IM 保留普通 conversation、Subagent 和已有 fork
行为，不新增 Side Conversation 专用 wire contract。终端专属命令可以随入口退出，共享语义
必须由保留的 owner 继续提供。

隐藏 GUI 窗口只改变可见性；真正退出关闭准入并等待生命周期结算。重启沿既有 IM identity、
cron occurrence 和 TaskRuntime 恢复规则处理，不重放结果未知的副作用，不承诺进程退出后继续
运行。GUI 管理和原生生命周期验收仍是后续工作，见[源码处置清单](./runtime.md#产品收敛处置清单)。

撤销 A2A/LSP 必须先让 Echo/SDK 消费者解除依赖，再删框架；新增通用 API 仍先交付框架。
Echo CI 跟踪 framework main，SDK Host 独立精确 pin 不由顶层 gitlink 替代。
MCP、其它合法插件组件、本地终端控制与 SDK Host stdio 保留。此次具名能力退役不授权按应用
调用数量随意删除框架公开 API。


### GUI 视觉基础组件

GUI 沿用 `:root` / `.dark` 语义变量统一表面、辅助文字、控件对比度、边框和层级。
`uiStore` 继续拥有主题状态，插件主题仍通过同一根节点上的 inline 变量覆盖。
Card、状态徽标、开关和品牌图标消费这些变量；状态徽标同时用文字、不同图标和颜色表达。

Agent 与上下文面板统一使用 52px 标题节奏和 32px 图标控件。左栏保持 264px，与既有右栏
尺寸计算一致；context target、resize 偏好与持续挂载的主会话不变。Modal 的遮罩模糊和表面
阴影只属于呈现，portal、嵌套栈、inert、焦点恢复、Tab、Escape 继续由现有实现拥有。
Tauri 模式使用既有 `VITE_EKO_TAURI` 检测标记。

侧栏与设置使用可读标签，并在键盘聚焦时显示行内操作。设置页面沿用原 tab 注册表按需加载；
取消总览页，打开设置直接进入模型页。分类导航使用紧凑行距，内容与导航分别滚动，关闭按钮
统一位于右上角。设置按“基础、能力与扩展、智能与自动化、高级”组织，默认可见 11 个入口。
“模式”页与任务选择器共享内置模式和当前工作空间的自定义列表，任务选择按工作空间代际、会话与新建草稿隔离。
高级组默认收起，直接打开其设置项时自动展示该组。自进化按建议、长期记忆、规则、技能和变更分区，运行诊断整合观测和审计。数据备份与恢复、沙箱和 Worktree 位于高级组。旧设置 ID
兼容映射到新入口，不产生空白设置页。会话检查点改由左侧会话入口打开弹层，已归档会话和上下文
压缩分别移至左侧会话列表与聊天输入框上下文用量区域；备份/恢复抽出为高级设置页。等待或加载
失败时，导航、关闭控件和主工作区保持挂载；可选择其它设置项，或刷新应用后重新加载对应模块。

浏览器隔离夹具的主题/布局截图与原生 Tauri 窗口验收分别取证。视觉层不新增 chat、HITL、
任务、终端或插件执行状态，也不引入新组件框架或主题 store。


### LSP 消费边界

primary bootstrap 与 scoped AgentPool 构造不再安装五个 LSP 工具或 manager。
`PluginRuntimeService` 独立保存 project-root 锁，仍在原发布成功/失败收敛点更新根目录。
MCP ownership token、生命周期 rollback、monitor 替换和 parked cleanup receipt 继续由原 owner 结算。

混合 prepared generation 只对已退役 LSP 组件诊断容忍，其它组件失败仍按原策略拒绝。
reload 收据报告退役组件，合法 Skill/MCP/Subagent/monitor/theme/style 继续处理。
完整通用冻结诊断（含 Warning）在既有收据文案中保留原严重程度与来源身份；
Echo 不依赖 LSP 专属 document、字段或方法。晚到文件变化不改变已准备代的收据，
cache invalidate 仍由原框架 integrator 拥有。
旧配置识别仅供诊断；设置保留 lazy 与局部 ErrorBoundary，旧 `overview` 或未知 `lsp` 键回到模型页，旧 typed/invoke
请求通过既有 unsupported/serde 边界明确失败。

## 工作空间与任务导航

工作空间、项目与工程是现有 Workspace 的同一概念。侧栏分别提供“新建任务”“最近任务”和“工作空间”。新建任务在所选工作空间打开普通 Conversation 草稿，不新建目录，也不停止其它会话的后台执行。最近任务按需、有界读取现有工作空间会话，最多同时两次元数据查询；归档和 Side Conversation 仍保留原有呈现入口。最近任务不替代 TaskRun 的执行任务图。

主输入区左下为工作空间选择与权限，右下为真实配置的模型选择。工作空间菜单可搜索已登记项目，并复用原来源表单选择现有本地文件夹、新建文件夹或 SSH 设备与远程目录。远程项目显示已验证执行位置，不以本机产品资料目录冒充。IM 渠道、定时任务、终端、设置、HITL 与执行任务详情继续经原入口访问。大尺寸主输入使用显式 variant，Subagent 输入保持紧凑布局。

对话运行时仍可追加输入。出现“已收到”表示这条输入已保存，输入框会清除本次仍未改动的文字和附件，不必等待模型或工具处理结束；它不表示输入已经执行或任务已经完成。附件准备或输入准入失败会保留原稿，未修改原稿的重试沿用同一次提交。处理中的重复发送不会新建第二条相同提交。切换任务、重新打开会话或编辑了新稿后，迟到结果不会清掉新稿。停止仍使用独立的停止操作。

工作空间与会话 store 及后端生命周期继续拥有事实；导航仅以临时界面意图与已有工作空间 generation 丢弃被新选择取代的返回，不增加第二任务 store、最近任务数据库、权限模型或 SSH owner。

创建或打开工作空间时，原 registry 的返回同时更新当前选择和侧栏清单；相同 ID 使用新的
product-data generation。创建成功但进入失败时仅保留清单事实，不切换当前工作空间；晚于新选择返回的旧结果不能覆盖它。

默认桌面首屏使用既有系统字体回退栈，不默认请求远程字体；用户自行配置的主题字体不受影响。

### 正式 TaskRun 历史

“任务运行”打开当前 Workspace 的原上下文面板与正式执行历史，区别于侧栏普通“新建任务/最近任务”会话。历史行选中精确持久 run，包括同会话中的较旧运行；“当前会话运行”显式返回跟随该会话。状态筛选的有限页、可见读取错误、原任务详情与类型化操作回执共用 TaskRuntime 事实，下一页或未读事件尾部不会被说成完整清单。

选择历史不改变当前聊天的进度、失败或消息关联；详情控制作用于正在显示的 run，待回答的聊天 Continue 仍绑定原运行。


## 当前源码与验收切点

本轮共享上下文/Chat日志/Trace/根配置、runtime cron、Session微批和Task direct_result/nativepoint仍在Build。此页更新架构事实与已确认合同，没有运行或签新增编译/三入口/A2/5000条/HTTP/HITL/once/性能通过。既有夹具首先必须符合真实producer/owner/FK/输入来源，任何失败分别归因，原SHA/来源/预算不放宽。旧通过/失败按其source保留；五计划ready、最终新根/备份/性能/精确依赖/Review和人工GUI/Provider/手机/mainCI/发布仍独立。

当前State sqlite完整lib566项通过、0失败（含已有库12项），原raw无warning；TS current九文件216项通过、类型检查/lint自然0，均只签各自受测切点。Core lib+tests检查自然0/1 warning后，production lib后继自然0且无warning，新NoRun仍在进行，不能推定应用运行通过。原A2压力、cron/cell和旧编译失败保留待复验；真实RPC/wire、GUI、新根/一致备份独立进程、代表性能、完整门禁及正式依赖仍未取得。source审查与本次文档同步不代替上述资格，五计划保持ready。

## 当前预览装配与资格（2026-11-16）

GUI可选typed临时preview已在源码接入原producer/driver、journal观察与foreground取消包装，经过独立非持久`chat://preview`进入ephemeral视图。scope/代际/数据库与execution/request/block取原上下文；原Task resume/retry的日志也取captured runtime。Tauri活surface持AppHandle，producer emitter只弱持；optional预算或UI发送失败不阻canonical。每request锁native/legacy单一稳定文本来源，非空Guard、JSON、opaque/signed/redacted或工具/隐藏/未知内容不提前显示；观察退役与同源canonical替换防晚片段复活，不改变SQL批准、HLPReady/HITL、恢复或TaskCompleted。Review manager缺原EvolutionStore在cache前失败，不进入文件默认，两正常bootstrap保持原SQL。

Framework10/echo_core3、TS r71六focused237/lint0与r72受影响42/tsc0各保原切点。r76显式AppCore opt1候选非pressure31项通过，含Review正1/负2、Hub9/event1/foreground2/terminal SQL15及默认2MiB managed1；候选20s压力父仍101，Cargo/profile未采用，不泛签默认opt0。r77默认Root GUI lib+tests只取得type0/无warning（含Fresh真实Tauri测试依赖）；r78 Chat计时两文件Source已应用但未typed/run、无性能收益，不能续r77票。Review两方与TS Source PASS0不代表真实链路，App/GUI/9wire/全文npm及34项最终门禁/默认压力/精确风险仍待。r65旧f43a源的新根、备份/独立恢复与100k五重复性能通过，P95 n5、准备约1434s和DB/WAL空间见持久化说明，不续新preview；r68 type0、r70/r73失败保留，人工GUI/Provider/SDK/mainCI/Git等资格独立，五计划ready。

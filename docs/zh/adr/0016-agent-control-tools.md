# ADR 0016：统一模型 Agent 协作控制面

## 背景

Iteration 3 需要让模型直接发现、检查、消息协作、等待和中断 Agent，同时保持
Conversation Agent 与 TaskRun 内 Subagent 的语义边界。仓库已经有 `AgentRouter` 的
durable inbox、`SubagentControlService` 的 exact-attempt guidance/interrupt、以及
`TaskRuntimeStore` 的事件 journal；再建 mailbox、store、执行器或状态 reducer 会制造
第二事实源。

参考依据包括本仓库已固定的一手实现对照：Claude Code 的 subagent/消息工具采用显式
目标和 bounded 结果，OpenAI Codex app-server/exec 采用 Thread/Turn/Item 生命周期、事件
游标和 wait/interrupt 控制；本阶段只采纳这些跨实现稳定语义，不依赖未公开实现细节。

## 决策

在 `echo-agent-app-core::agent_control` 增加一个 application routing service：

- `ConversationTarget { workspace_id, conversation_id, workspace_generation? }` 只路由
  `AgentRouter`；
- `TaskSubagentTarget { workspace_id, run_id, task_id, plan_revision, execution_id,
  attempt, workspace_generation? }` 只路由 workspace-scoped `SubagentControlService`；
- 注册 `agent_list`、`agent_inspect`、`agent_message`、`agent_followup`、`agent_wait`、
  `agent_interrupt` 六个模型工具；既有 `agent_tool` 继续作为一次有界 dispatch，不新增
  `agent_spawn`；
- message/follow-up/interrupt 在进入 owner 前验证 discriminator、revision、attempt 和
  workspace incarnation；不匹配时返回 typed fail-closed error；
- `agent_wait` 只读取现有 router/task event cursor，返回 bounded event summaries，不能
  代替 TaskRun/Subagent terminal authority；取消和超时是 wait 结果，不是任务终态；
- TaskRuntime 提供 `RuntimeEventQuery { after_sequence, limit, execution_id, event_types }`
  和 bounded `SubagentRunSnapshot` 查询。journal 在单次 replay 边界执行 limit，过滤时以
  固定大小 page 前进；`execution_id` 与 event kind 在 store 内过滤，不会让大量无关事件
  占满 service query 的 limit。Subagent list 仅保留有界 attempt map，exact-attempt inspect/control
  只重建目标 execution，不先构造完整 `Vec<SubagentRun>`；
- Conversation `agent_message`/`agent_followup` 先通过绑定 workspace 的
  `ConversationStore` 验证持久化会话，再以 `message_id` 复用 router exact-once 语义；router
  的 `target.json` 单独不能制造会话。`agent_message` 只持久化信息、不自动启动 turn，
  `agent_followup` 才复用 AppState delivery supervisor wake。TaskSubagent command 以
  `command_id` 复用其 workspace `SubagentControlService` durable receipt，并在 duplicate
  replay 前校验 command kind/content；
- 工具通过 `AppState::register_agent_control_tools` 在共享 ToolManager 上注册，故
  GUI/TUI/CLI/channel、global pool 与 workspace pool 共用同一套 schema 和
  router/registry authority；每个 pool 绑定自己的 TaskRuntimeStore，follow-up 复用 AppState
  的既有 delivery supervisor wake。每个注册的 `AgentControlService` 是单 workspace
  scope：global primary 与各 workspace pooled primary 分别绑定自己的 TaskRuntimeStore /
  ConversationStore；跨 workspace target 不在 service 内动态 retarget，而是 typed
  `target_unavailable` fail-closed，调用方必须先取得目标 workspace 的 scoped primary。

## 分层与取舍

通用框架能力仍留在 `echo-agent`（tracked steer、Subagent executor、Tool trait）；EKO
产品策略与 target discriminator 留在 application；service 只转换输入、注入 metadata、
调用既有 service。没有新增 task graph mutation API，因此模型仍必须通过
`task_update(base_revision)` 修改正式图。

## 影响

模型获得统一且有界的协作控制面；surface 不再需要各自解析 Agent 地址或实现第二套
list/message/wait。Conversation 的存在性由绑定 workspace `ConversationStore` 判定，Router
只负责 inbox/journal；list 会过滤 router-only phantom target，并为每个列出的 target
写入当前 workspace generation（global 使用固定 `global`）。WorkspaceRegistry generation
读取通过 blocking boundary 完成。TaskRuntime 的所有读操作经
`TaskRuntimeOperation` 离开 async executor。通用诊断/恢复调用仍可显式使用完整历史
`list_events`/`list_subagent_runs`；Agent control 的 list/inspect/wait/exact-attempt 路径全部
使用底层 bounded query。长历史扫描的内存上界由 journal page、query limit 和 retained
attempt limit 决定，返回字段仍由同一事件 fold 无损投影（包括 revision、attempt、usage、
terminal result 与 latest sequence）。

## 验证

覆盖 target discriminator、ConversationStore-first phantom rejection、exact-once message、
cursor target binding、settled attempt inspect/wait、cancel/timeout wait、增长历史中跨越大量
无关事件的 exact target 查询、bounded attempt retention 与字段 round-trip，以及六工具
schema/注册；提交前按 `AGENTS.md` 执行 Rust workspace 门禁。

## 2026-11-11 后继：按 owner 绑定身份幂等注册

真实 GUI 观察到同一工作区轮询期间约每秒出现一次 `added=10` 的注册日志。原实现每次
`chat_runtime_for_workspace_locked` 都重建 `AgentControlService` 并对十个工具执行
remove/add；模型数量、任务执行和用户消息均未受影响，但普通读取被错误地当成一次重绑定。

本次把注册改为执行 owner 生命周期内的初始化，并保留原控制面语义：

- 当前实际注册十个工具（六个基础工具加 `agent_spawn`/`agent_resume`/`agent_handoff`/
  `agent_group`）；本 ADR 上文“六个工具”保留为当时切点，不再作为当前清单。
- `AgentControlBindingIdentity` 比较 workspace 身份与 opaque generation、实际
  `AgentHandle`、当前共享 `ToolManager` 对象、`TaskRuntimeStore`、`ConversationStore`、
  app ops 和正式 delivery wake。进程级 bool、仅工具名或仅 workspace_id 都不能代表绑定
  正确。
- `AgentControlBindingSlot` 挂在 `WorkspaceExecutionRuntime`（global 路径挂在
  `AppState`）。身份一致直接复用；不一致才构造 service 并原子 replace 十个工具。只有
  全部工具存在才发布成功身份，错误/取消不发布并允许下次重试。
- 并发首次读取共享同一次准入；bootstrap 若无正式 wake 不计为最终绑定，正式 wake 到达
  时恰好更新一次。必要更新不再有“先删除全部工具”的空窗。
- 注册日志只在首次或真实更新出现，区分 `registered`/`updated` 与实际 added/replaced
  数量；无变化读取不打印日志。没有调低日志级别、延长轮询或删除 generation 校验。

验证：`agent_control::tests` 覆盖复用、身份变更、失败重试、取消后重试与并发首次初始化；
`state::agent_control_binding_tests` 在隔离 `EKO_DATA_DIR` 下覆盖 L01–L07（100 次重复
读取、8 路并发首读、bootstrap→正式 wake、ToolManager 替换、A→B→A 与同 id 重建
generation、stale generation 拒绝）。真实 GUI 30 秒空闲窗口（L08）仍需在有窗口时另行
观察，不能用静态日志级别修改替代。

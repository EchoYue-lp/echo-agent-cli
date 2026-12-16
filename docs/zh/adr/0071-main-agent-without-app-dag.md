# ADR 0071：主 Agent 自主执行与 Echo 应用 DAG 退役

- 状态：用户已确认方向，功能开发中（2026-11-16）
- 取代：ADR 0070 中 Echo 保留正式图与 CurrentAgent 节点的产品目标；该 ADR、原源码和验证失败保留历史切点。
- 范围：Echo 应用；Framework 独立可选 DAG、合理公开存储与消费者继续保留。

## 背景与取舍

主模型已经能够理解目标、维护可选方案/Todo、自己调用工具或按需委派，再读取真实结果更新安排。Echo 同时维护通用任务图会增加节点、claim、自动重试和恢复分支；这些确定性图保证不是当前个人助理的产品目标。

用户明确选择退出应用通用 DAG。代价是 Echo 不再承诺任意依赖边强制启动顺序、逐节点 claim/改派/验收、节点自动重试或按原拓扑精确续跑。主模型可以等待调查结果再修改代码，但不能将自己的顺序安排描述成图引擎保证。保留隐藏高级图模式、给 Todo 增加依赖或改名 Workflow 均不采用；Framework 的独立图能力供其它确有需要的消费者使用。

## 决策与保留边界

Echo 退出 task_create/task_update/task_list/task_execute、图用途 create_complex_task、默认 Framework 内存图工具旁路，以及图专用 schema、提示词/搜索、IPC/HTTP/UI、PlanTask/依赖/图 claim/plan revision/正式 SubagentRun 与按图恢复。CurrentAgent 不再是产品节点执行者选项。

保留原 GUI/IM/cron 共享接纳、轻量 TaskRun、AgentTurnDriver、SQLite owner、Goal/要求/证据、continuation、普通 Todo、稳定 Agent/session、一次 invocation/execution、真实工具尝试和独立 delivery。输入、producer、schedule、delivery 的认领、实体修订 CAS 与资源配额仍成立；不能按 tasks/TaskRuntime/claim/revision 名称整包删除。

独立窗口投影、execution supervisor、lease、消息/HITL与取消修复按真实非图用途复用。主 Agent 直接工作沿原 ReAct，普通委派沿原 SubagentRegistry/Executor；不新增执行器、拓扑校验器、TypeScript 编排引擎或人工 Agent 组控制台。

## 身份、消息与人工介入

角色定义、Agent/稳定子会话和每次调用各有身份。一项 Todo 可以由主 Agent 或多个子调用完成，同子会话可继续工作；Todo 不绑定执行者、依赖或 claim。独立子上下文不自动创建数据库、工作区或 worktree。

接纳时捕获原 owner、物理数据库/产品代际、宿主 scope receipt、会话/窗口、工具、Trace、可信根、模型/HITL及生命周期。Framework 只消费调用级行为合同，不读 Echo 表或从保活 guard 取服务；缺 owner 在副作用前拒绝，不从投影注册、Pool弱引用或GUI焦点重找。

续接必须核原 durable session、角色、scope与代际；活跃或 UNKNOWN 不能当空闲。同一调用合法受控 retry 保完整原身份与 only-once，不倒写 Running→Accepted，不重复接纳 producer；新工作由主模型明确发起新 execution。

后台 accepted、消息 MailboxAccepted、Drained和TurnSettled分别保存原事实，不等于调用或目标成功。普通目标以原 session/execution发现、等待、消息和取消，不填假 TaskSubagent claim；控制前先保存幂等command，未知效果不盲重发。

HITL 属子调用自己的 conversation/turn/execution，请求/回复沿原SQL当前状态和真实sender配对。父界面只观察已提交子事实，不复制为父请求或借父前台responder；回复使用原child receipt。切焦点、取消、关闭、重开和迟到隔离保持，cron/无人值守不自动借GUI或批准。原监督者保活至物理EOF与真实结算，observer结束不代执行完成。

## 原上下文跨模型任务的选择

2026-11-17 用户明确选择复用已有宿主 scope 的 A 方案。原接纳与有限 Turn 装配捕获一次项目说明、Turn 契约和进度绑定，随原 `ExternalRunContext.delegation_scope` 及 invocation/snapshot 参数传入实际模型 producer，在该任务内用既有 `scope_execution` 安装，projector 在每次真实模型请求前读取。driver 与 producer 两个异步任务保留；原调用不会变成子调用或图节点。

应用的 `capture_for_turn` 绑定 Root/长 Run 的本次有限 Turn，Root 的 committed sink 显式携带同一 Arc；真正 child 使用自己的绑定，受控 retry 复用原调用对象。原公开 `capture` 不预绑定未来 Turn；无实际宿主 scope 的最小 embedding 沿原显式合同。登记表只保存本调用的投影值，guard 不变为可读服务容器。未选择新增公开 projector override，避免扩展调用快照 API 及重定义原项目、记忆等投影器组合。

这次传递只复用宿主执行行为，不新增 Root 的 child `admit`/`started`/`settled`。原前台 HITL fast path 和每 execution provider/cache、取消、EOF、UNKNOWN 与资源释放保持；快照预先捕获的 provider 仍须核真实权限/HITL 身份，不能因为 producer 已套 scope 就推断没有重复请求。真实模型请求、并发隔离、请求唯一性和原栈预算分别验收，原栈溢出失败不能被接线变更追记成功。

## 目标验收与恢复

原完成入口只核用户目标实际要求、目标修订、真实结果/产物来源、必要observed命令及已要求review，解除图节点/claim前置，不调度下一工作项。普通问答不默认要求产物、review或审批。

Todo completed、子调用outcome、父Turn结束、工具success、TaskRun settled、Goal完成与delivery送达分别表达事实。证据不足、错误来源、已知相关失败、验证器异常或未结算效果不得完成；无关辅助失败保留，但不要求全部历史调用一律成功。

工具物理准入复用 Framework 的 `ToolExecutionScope.before_effect`：原管线提供 Hook/HITL 后最终 canonical invocation，在 permit、权限与取消检查后、实际工具尝试前等待宿主核验。Echo 用原捕获数据库/owner/Goal 修订，在同库事务绑定原 ToolRepo 逻辑开始与唯一物理准入 `goal_tool_start`；异步 Start 观察不生产物理标记。既有真实逻辑行保留，companion 失败不抹观察也不启动效果。`read_cache` 只复用结果，不重签新物理效果或测试通过。命令要求原 typed 终态与实际退出码；最新同要求证据按 SQL 当前记录位置判断，不能由跨流序号或 opaque ID 选择旧 pass。

文件证据包括真实 FileEdit，以及 canonical `read_file` 的实际 FileRead 对既有文件的完整字节观测；分页正文不代分页/解码前的 full hash。路径、SHA、长度和项目位置绑定沿原 FileSystem 核对，晚变文件不重签。可用隔离产物及 producer 只能由真实 isolation finalizer 提供，模型自报不升级成已观测产物。

恢复从SQLite当前运行、窗口、未完成调用/控制和结果引用读取，由主模型继续安排；已完成效果不因Todo未勾完或进程重启重跑。requires_plan若仅要求方案正文，保原明确批准和修订；若合同确需可执行DAG，应用激活/调用前明确不支持，不静默忽略或转Todo。

## 存储、验收与交付

复用原 task_run/task_record/operation、内容池、来源、SHA/FK和CAS，退出图专用表/列/索引及reader/writer。新库组件shape/格式身份、typed当前模型、备份检查须同轮闭合；不在既有用户库ALTER/DROP，不迁移、回读或自动清理旧数据。当前目标DDL和旧格式8表数不代表新schema已经建成。

显式备份预检在同一只读事务复用原领域 typed codec 与引用检查；不创建运行者、不恢复 Running 或重放历史。合法 Stale/Unknown、deleted/tombstone、旧 Goal 和活动事实保持原样。数据库完整性、外部资源 availability 和当前 GoalReady 分别判断；缺原文件/权限/provider 只说明资源不可用，SHA/来源/路径/绑定错误仍须拒绝。

当前子产物 collector 候选复用原 FilePin，新增可选 `child_origin {result, artifact_index, artifact_path}` 小见证：绑定原不可变调用结果、实际产物下标和原绝对路径，pin.path 保原项目文件系统的 canonical 目标。正常 direct pin 的原 SHA/十进制字节数不变；可选外层 child_origin、observation_error 为 None 时省略，sha256/bytes 缺值为 null；原观测失败保存 observation_error/unavailable，不造0字节/空SHA，也不因文件后来出现把 Stale 升级为 pass。公开资源 inspection 的 path/project_binding/sha256/bytes 可为 None（真实捕获 pin 的绑定仍必需），合法历史缺捕获或原 provider 不可用返回 Unavailable/notReady，不因此声称 SQL 坏；来源/下标/摘要/绑定错仍 Invalid。ToolLog 单独回查原 child ToolRepo typed artifact manifest，不靠 kind 名称免验或转作项目文件。新 collector 的生产字段源码已有 source-stable 保全清单；当前源码在源路径不可用时的独立恢复、坏备份及统一功能回执仍须实际取得，不以字段说明或文档绑定通过代替。

原图源码、命令、程序和失败保全，图语义断言转Framework独立消费者；Echo替代载体使用真实普通委派/轻量运行，保原数据量、负载、来源/SHA/FK、opaque/raw-approved、HTTP/HITL、only-once与15/10/20秒预算。不得加skip/ignore、降低阈值、伪造current行或把旧失败改记成功。

仍按功能开发→固定源码统一功能验收（含新根/备份/源路径不可用的独立恢复/坏备份拒绝）→安静性能推进；原1k/10k/100k、5,292,436B和5000条混合压力保持。文档、类型、定向、完整功能、性能及人工GUI/Provider/手机/SDKHost/mainCI各自取证。

当前活动计划为原04/05/07/09/06且ready；08保原身份/Outcome并abandoned。本文不签应用退役实现完成、不扩依赖风险/SDK pin/旧用户数据/自动GUI/Git交付，未授权stage/commit/push/merge/发布。

# ADR 0070：正式任务的工作性质与执行者分离

> 历史开发决策：本 ADR 保留 2026-11-16 应用显式图执行者收敛的源码与失败切点。用户后继明确确认 Echo 退出应用 DAG，CurrentAgent 正式节点及 task_execute 不再是产品目标；本 ADR 不作为继续实现该入口的授权。当前方向见 [ADR 0071](0071-main-agent-without-app-dag.md)。已有窗口隔离、HITL、监督槽、取消与物理结束修复按真实非图用途复用，旧结果不续签。

## 背景

普通工作安排、Agent 调用与正式 TaskRuntime 编排已经分别确定职责。旧执行路径将 Verification 固定为 primary，其余工作固定委派 Subagent，导致工作性质直接决定执行者；共享 task_execute 还可能退回工具注册时捕获的 Agent。

## 候选方案与决策

不新增 DAG、调度器或第二套任务状态。正式节点继续复用 TaskSpec、TaskExecution、TaskClaim 和原 SQLite owner，新增输入 `executor: {"type":"current_agent"}` 或 `executor: {"type":"subagent","role":"explorer"}`。未声明 executor 时继续使用显式 agent_role 或原合法默认角色。

执行者规范化后仅保存原 agent_role 字段：primary 表示本次原协调 Agent，其余值表示原注册角色。该值不指 GUI 当前焦点或进程全局 primary。TaskExecutor 类型提供选择语义，避免另加与 agent_role 可能冲突的持久化当前值或新增 DDL；显式输入相互冲突时拒绝。

节点 kind 继续决定只读性质、写入/命令许可、并发资源、文件归属、领域工具范围和证据验收；执行者选择独立决定走原协调 Agent 还是注册 Subagent。CurrentAgent 使用原协调者的独立 TaskExecution 窗口，工作 kind 继续决定隔离。Implementation/Debugging 在默认 Worktree 模式复用原 EkoIsolationProvider、worktree 标签、文件锁、review 与 integration；只有原调用显式选择 InPlace 时才在原范围执行，Disabled 不允许无人值守写入。不能因选择 CurrentAgent 而静默改成 InPlace。只读 CurrentAgent 仍携带 Framework ToolAccess::ReadOnly；只读节点选择 Subagent 时，发布校验和实际 registration 准入都要求 ReadOnly 角色，由 Framework 原 registration 再施加相同工具访问上界。正式节点的 claim、attempt、revision、产物、observed 和 review 门槛保持。

宿主 ToolExecutionScope 先验证并捕获本次原协调 Agent 及委派深度；带 ToolContext 的 task_execute 缺少该 owner 时在状态迁移和副作用前拒绝。Framework 通过 DelegationScope 消费宿主合同，InvocationResourceGuard 继续仅承担保活和身份匹配。直接构造驱动器的嵌入入口仍使用其明确传入的 Agent，而不从 GUI 焦点查找。

## 原协调者投影与生命周期

原协调 Agent 的 ReAct 正在等待 task_execute，仍持有自己的 execution_mutex；不能直接重入同一可变窗口。执行路径调用原协调者异步 `fork_task_execution(execution_id)`，取得独立窗口、执行锁、steer、hydration/version、cursor 和快照历史，再由原 AgentTurnDriver 驱动。原模型、工具、SQLite owner、策略和配额保持，本次 checkpoint/transcript 使用真实 TaskExecution 身份，逻辑 run/conversation、角色和 claim 不变。

投影持有原父 close authority lease，父退出须等待物理 EOF/真实结算；未知效果保留原 owner 和债务。投影 close 只 drain 自己，不能 cleanup 父宿主共享服务。task_execute、普通 agent_tool 及等待/中断控制工具通过原 `is_execution_supervisor` 标志表达监督性质：等待时不占自己的 physical read/write 槽，真实子工具仍守原容量、权限、风险、计数、guard 和取消规则，不增加执行器或并发配额。

HITL 不通过继承父前台 responder 解决。DelegationScope.scope_execution 在原实际工作 future 创建前安装子调用/TaskExecution 自己的 provider、journal 与配对身份，复用已捕获 surface 的物理传输。GUI 回答核当前 SQL 等待、原 sender、scope/宿主代际及真实调用或 claim 的 sealed receipt；历史、导入和冷开无活 sender 不取得可回答资格。Framework 保持中立，不能读取 Echo 业务表或从 guard 取服务。

## 普通调用与消息控制

普通调用使用原 agent/session/execution 身份，不因后台或消息操作创建正式节点。`agent_session_resume` 明确续接来源，宿主核原 SQL session/业务代际，缺失或新建碰撞在副作用前拒绝；同一子会话可以跨父 Turn 继续，但不得换角色、owner 或并发重入。

原 agent_list/message/wait/interrupt 接口可定位普通 `agent_invocation` 目标，携 workspace、实际 parent_run、session、execution 和数据库 product generation。活执行地址只指向登记时的原 Framework SubagentExecutor；它用于执行控制，不是寻找业务 owner 的兜底。读取当前 call/结果和控制回执仍以同一原 SQLite owner 为权威，不能依 GUI 焦点或父最终文本猜终态。

消息和中断先保存原 `agent_invocation_command` 当前行，再进入原 Framework 控制面。单 command_id 的目标、operation 和消息 SHA 不可变；重复请求返回原 receipt，只有首次 Persisted 且非 replayed 的调用有副作用权。MailboxAccepted、Drained 与 TurnSettled 分别表示排队、原安全边界消费和所属轮结算；均不自动提交 Agent 调用、TaskRun 或 Goal 成功。UNKNOWN 不回退为可重发，不因 SQL 后继观察失败而重投已可能接受的消息。

## 完成表达

create_complex_task 前台等待成功返回 status=settled 和真实 run_status，失败或暂停保留 failed_task_id、error；后台返回 accepted。工具成功只表示取得了调用结果，不能证明正式节点、TaskRun 或 Goal 成功。普通 Todo 和辅助调用不会因该输入合同而自动建图。

## 影响与验证边界

生产接线涉及应用任务修订、执行分派、宿主 scope 和领域角色解析。领域默认角色的固定来源、dependency closure、角色注册、工具、requires_plan、委派深度及证据规则仍由原 owner 校验；同名插件角色不能伪装原协调 Agent。

相关生产接线与定向用例已落，包括普通控制、子 HITL、只读/目标与写隔离；定义测试不等于运行通过。Framework r98 窄源类型与 registration/投影/close 定向成功仅签其 Framework 切点。应用 r100 lib/tests all-features 类型检查实际自然 101，原 1835 输入、718 实际依赖、源/日志/出口和 reader 归零已保全；后继类型修复尚未重新取得结果，项目产物见证与集成保真仍在功能收尾。

所有计划继续 ready，当前仍功能开发。统一功能、备份与独立恢复、性能、人工 GUI 和真实 Provider 按当前 Goal 原流程分别取证；不能用父 Turn Completed 或局部 Framework 成功签应用图/普通调用完成。本 ADR 不改变 SDK pin、用户数据或 Git 交付授权。

## 执行者与隔离的收敛约束

CurrentAgent 不接受 execution_target：该字段会从目标池选择另一个 Agent，违背“原协调者”的身份。发布规范化、候选校验与运行解析均在副作用前拒绝该组合；合法 Subagent 跨目标路径保持。

写入模式在 dispatcher 接纳时捕获并穿过原 Framework spawn，不能在新任务局部中依赖默认值推断。隔离请求和实际观察分开，只有取得真实 worktree 后才发布 IsolationObserved；投影及隔离保活到原物理 EOF，UNKNOWN 不提前释放。Worktree 变化仍由原 review/integration 提交，不把模型完成、工具 success 或文件出现当作正式完成。

本轮增加 CurrentAgent 真实 InPlace 一次效果、Worktree 隔离与 review/integration、只读 kind 与写角色拒绝、CurrentAgent 跨目标拒绝的定向场景。源码已定义场景，统一类型与行为结果由主协调器取得，不在文档中预签通过。

## 项目产物与集成后的见证

Worktree项目文件由原isolation owner读取Git实际变化清单（包括新增文件）并在原目标FileSystem流式取得SHA和长度；调用方仅附本次真实execution身份，不采信模型声明的hash/available/producer。CurrentAgent InPlace只对原项目范围内明确要求的文件做同类实际读取，外部产物及完整工具日志继续归原效果owner。

review通过并实际成功集成后，TaskRuntime在原claim结算前依据真实worktree根和目标repo根映射相对路径，重新读取目标并核原SHA、长度和producer。只有该验证通过才更新项目产物位置，原路径保存在observed artifact_integration证据中；工具日志不参与映射，错误根、跨execution、缺文件或字节变化均不能产生Completed。该过程没有新增持久化状态权威，仍由原TaskExecution结果和结算事务保存真实事实。

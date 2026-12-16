# ADR 0068：Echo 业务表权威与内部 JSONL 持久化退出

- 状态：已接受，实施中（2026-11-14，当前 SQLite Goal）
- 相关：framework ADR 0111/0113；设计 `docs/supreme/specs/2026-11-12T1749-SQLite会话存储与输出去重/design.md`

## 背景

本次改造前，Echo 的会话、runtime、可见性与 Handoff 已使用共享 SQLite owner；TaskRuntime、
ChatEventLog、Agent/渠道投递、cron、记忆/技能演进、工具输出与 Trace 则仍以 JSONL 文件为权威，
且部分文件由框架默认构造器间接创建（`runs/*.jsonl`、`tasks.json.occurrences.jsonl`、
`chat-events/**/*.jsonl`、`background-review.jsonl`、`skill-change-log.jsonl`、
`<detail>.stream.jsonl`、`evidence-candidates.jsonl`）。这使“当前状态”依赖历史重放，并把
产品数据分散在不可事务化的文件族里。

## 决策

1. **当前业务状态直接存表、直接查询。** 任务、聊天控制、投递、调度、演进分别以设计章节
   `chapters/01-数据库表设计.md` 的 `echo_agent_task_*`、`chat_*`、`delivery*`、`schedule*`、
   `memory_kv/evidence_candidate/review_operation/mutation_operation/change_entry`、
   `tool_execution/tool_output_chunk`、`trace_run/trace_event` 为唯一权威；必要变化历史
   （`chat_change`、`task_record` 的 event/artifact/review 等历史族、`change_entry`）用于展示、追溯和订阅补读；`task_record` 的 command/attempt_snapshot 当前族仍是当前业务状态。
2. **当前控制与必要历史分开。** Subagent command、attempt 快照、聊天输入/HITL/接纳、Agent 目标与协作组均有当前记录；event/change 历史只作有限补读和追溯，不能在裁剪后使幂等回执或当前控制消失。
3. **启动恢复直接读当前表。** 不读 journal、不重放全历史、不从单个全域 JSON 快照恢复；固定活动状态后追加
   历史不影响恢复路径。领域校验（DAG、Goal、完成判定、重试、取消、claim/attempt）继续复用原
   规则，不新建第二套调度器。
4. **同库业务单元一个事务。** 业务行 + 内容引用 + operation 回执一次提交；UPDATE 带
   expected revision/attempt 条件。跨库、外部投递与技能源文件分别观察真实结果，不声称全局
   原子或 exactly-once。cron admission、claim 与 terminal settlement 的 delivery/attempt 和 occurrence 分别同事务更新；不能先完成一个域再独立提交另一个域。
5. **内部 JSONL 持久化退出。** 应用不再构造 `FileEventJournal`、
   `SegmentedFileEventJournal`、`FileCheckpointStore`、`JsonlChangeLog`、`JsonlRunStore`、
   `OccurrenceJournal` 或行式日志旁路（含“换扩展名”“遇错回读”“双写”）。普通配置、Skill/AGENTS/Hook
   源文件、凭据、普通文本诊断日志、附件/大产物、用户自有 `.jsonl` 输入和外部协议不受影响。
6. **表是产品策略。** 业务表 DDL 由应用 `state/business_schema.rs` 注册；框架只提供可注入契约
   与 SQLite 后端实现。Echo 使用 `SchemaScope::Core`，不创建通用 journal 表。

## 取舍

- 不做旧数据迁移/兼容：当前只面向新格式；旧 `.echo`/`.eko` 原样保留、不读取。
- 不把整个 Run 放进单一 snapshot blob：无界明细拆到子表/`task_record`，正文走内容引用。
- 不保留文件后端作为 Echo 的隐藏 fallback：初始化失败明确失败，不从旧文件恢复。
- 框架文件/内存实现保留给其它复用方，不因 Echo 选择 SQLite 而删除。

## 具体权威与恢复约束

- 演进通过 `MutationOperationStore` 和 `CuratorStateStore` 注入共享 SQL 后端。Review 的 expected revision/phase 读改写同事务验证，迟到 outcome 不能覆盖终态；只恢复未完成操作，不从 settled 历史重建当前 KV/Curator。
- 多个聊天 owner 的缓存对齐持久 head，写入保留原观察 revision；control/publication 的 UPDATE 必须带完整 workspace/conversation/id 作用域，不能由新 revision 放行旧 payload。
- 聊天代际以现有 control 当前行 `scope_generation/__chat_scope_generation` 的持久随机 UUID 为权威。append 同事务核对 `expected_generation`，删除原事务移除代际行、重建产生新 token，重启保持原 token；原 `JournalIdentity` wire DTO 只承载该值，不从常量/epoch hash 或历史重建。
- 连续渠道 Reader/Origin 的共享读点按物理数据库路径、database_id、stream 和 generation 隔离，缓存淘汰不提前释放在读前缀，drop 释放自身读点，旧代际不跨入新 scope。渠道当前 payload 保留首次 `ProjectionStarted`/`Prepared` 的 `original_fact`，后续 phase 不覆盖，不回读 change 历史获取原请求。
- Agent 地址与协作组使用 `echo_agent_agent_inbox_target`/`echo_agent_agent_group`，不以 target/组文件作冷开发现权威。
- 聚合删除使用 `echo_agent_conversation_delete_operation` 保存接纳栅栏与步骤债务；无 conversation 级联外键。它与 Framework 已完成 managed-delete receipt 分开，避免会话删除后丢失清理状态。
- 调度 definition 逐行存 `echo_agent_schedule`，`retired` 标记删除后仍需保留的外键目标；`idx_schedule_current` 选择当前定义。集合式接口不持久化为整个 Vec/KV，生产 `CronTaskStore::from_store` 不读旧文件。
- 同库事务以 `owns_transaction` 校验实际 Connection，备份保留的逻辑 id 不授源 owner 事务资格。
- 一致备份由同 owner 的 `backup_to` 包含已提交 WAL，既有目标不覆盖；`inspect` 验证新格式/身份/外键/内容。库外资源另列清单，单库快照不冒跨库/文件系统原子。

## 格式8与生产读取边界

- 内部格式8在读取payload前拒绝旧7/6，不ALTER升级、回填或迁旧data。Framework Full30/Core24/User Full10/User Core4是基础组件计数，Echo当前完整业务DDL为普通57+FTS虚表1/aux5（应用物理63，SQLite系统表另计），只是结构核对，不签运行。内容body单份、64KiB hash窗口仅元行；range返回≤64KiB、实际验证读取≤128KiB，权威SHA/长度错误保持失败。
- typed args按顺序单份content ref+hash，Parts manifest引用共享标量并绑定真实envelope metadata根；None/空/custom projection保持，显式search沿Text/ResourceLink原空分隔拼接，不读Image/File，不双存搜索正文。currentKV FTS损坏只从currentKV修复，不由历史重建或吞权威digest错误。
- `BusinessRuntimeAuthority`在Review/tool/chat恢复前取得物理业务producer lease，同进程handles共享epoch，持有至原owner drain。基础DB仍shared，普通只读/backup保留；它防止本机并发误恢复破坏，不是权限模式门控，不新增分布式锁。
- 工具head/display manifest有界，output/error/data/invocation/envelope按kind≤16KiB chunks；唯一execution_id同事务幂等。只读ctor不恢复Running，原owner准入后恢复indexed Running。普通展开按引用读参数/envelope/data/kind/输出，不自动完整canonical detail；Loaded/Deferred与JSON原字符串保真。
- Trace header/roster/event keyset与verifiedrefs保留显式full。普通diagnostics声明aggregation_scope=event_page、complete/diagnostics_complete、deferred与cursor，不把页指标当全程总量；full命令才完整聚合。
- native显示以小approved witness批准物理refs，Final另核原FinalAnswer/Settled/product completed；activity唯一body和typed source模板通过标准JSON Pointer恢复等值子值并验原hash。选定scope S、restore/delete/reselect ABA、消息version/snapshot/fieldpurpose及大整数wire逐值校验。UserParts/附件沿原display/owned策略按需，不归assistant批准。
- 微信Forget先存非秘密account/generation SQLreceipt再删凭据，冷重启显式retry只清原SQLgeneration；不回读退役JSON、不扩大账号或假成功。

## r15 Evidence、活动恢复与工具作用域

- Evidence Save/Merge/Undo使用Framework原owner的opaque纯prepare，App不可改before/after/audit/lineage。稳定action ID和memory batch ID关联；最终同owner事务先核receipt/digest与候选current/revision/fingerprint，再提交Memory/KV/FTS/audit/op与candidate/interaction/receipt，无await后补CAS或删除补偿。no-op仍复验当前Active/generation/源指纹，不降级或让Undo删除原事实；Undo严格原batch/tip/ABA。实际Hot文件效果不属于纯SQL原子方法。
- Task查询先按原logicalscope过滤，Run/current authority/PlanHead/FoldResidual/task/attempt的typed字段与所选行绑定；合法SHA/FK的异实体payload仍拒绝，不从历史恢复。向量位置与展示排序分开，合法replan/goal等待不被收窄。
- Chat活动scope/kind/status索引、512条keyset恢复，终态stableid点查；orphan并发结算核当前receipt，同事务generation拒旧恢复。渠道payload保original_position和原HITL/FIFO，最新fact position独立，UNKNOWN不重派。仅新增现表索引，没有新恢复状态机。
- Workspace固定ToolRepo、ScopedChatRuntime capturedowner贯穿GUI/IM/Task/Agent/recovery/delete/Subagent；global不随焦点迁移。ToolSummary.database_id持原库身份，Tool RPC必需workspace/gen/DB/conversation；Task事件页wrapper附tool_database_id。Trace list返回workspace/gen/DB receipt，后续get/full/event显式核DB和refscope。ImportedDeclaration缺原physicalDB proof仅Unavailable/raw/pending，不猜库或mint执行。
- FTS搜索核本scope的shape/key/ref，missing/partial局部重建；physicalindex坏才重建cache形状、仅decode当前scope，其它livehandles惰性补齐。健康查询有scope元信息成本，不声明O(1)，坏权威不修为成功。


## 格式8：当前记忆键权威与见证

`echo_agent_memory_kv_head` 是shared Core正式必需权威，按 `(scope_id,key)` 保存 checked u64/BLOB8 的 `semantic_revision`、physical presence/tombstone与可空 `tip_operation_id`；不保存正文、不引用Root操作历史外键。KV/head/FTS在同一原事务变化，失败全回滚。普通put（包括同值put）、语义CAS、实际delete、TTL/dedup删除和删除后重建都推进语义代际并清旧tip；delete保留absent tombstone。present表示KV物理行存在，不等同TTL过滤后的可见性。未触碰缺失的 `(0,false,None)` 与删除后缺失不同；已存零/溢出代际、缺head或presence矛盾明确失败，不能以相同Value放过ABA。

唯一遥测例外只沿真实recall CAS路径：前后均有效TypedMemoryValue，recall_count恰为原饱和+1，新last_recalled_at为Some(u64)、可随时钟回拨，其余原始Value（含unknown字段）完全相等。普通put/update_meta不能借此保留见证。快照在同一读取切点取值与见证；tip CAS核原revision/presence/tip，不改语义代际。实际hot文件效果后的见证推进只更新head，不声称文件与SQL原子。

head每个touched key保一行，只有整个数据库generation退役才能清除；不因操作历史裁剪删除或回填。tip仅文本，不pin Root历史；Undo点查原目标不存在应HistoryUnavailable，但不能因此重造head或阻止新Save。正常open只校验required schema、不枚举keys/100k历史；cold/liveowner重开和backup缺head均先拒、不读旧payload、不自动创建遗失权威。Full可选journal仅在required Core校验成功后显式opt-in。

格式8不读取、迁移或回填旧7/6。Framework Full30/Core24/UserFull10/UserCore4，应用workspace普通57=Core24+原投影/业务33；FTS虚表1/aux5不变，SQLite系统表另计。旧29/23/56或临时漏5投影的52统计保留原切点，不能当当前结构数量。

Root prepared、Save/Merge、Undo与mixed Hot步骤的收尾目标是受影响key的snapshot/witness、pending存在性和目标/receipt点查，不在启动或准备时扫全operation历史。跨await的current witness/同值ABA最终复核、稳定receipt与原batch/tip保留；Root具体新API和混合步骤结算待其writer稳定后补，不先写未稳方法名。Hot源文件仍由原外部effect owner和指纹/phase观察，不伪file+SQLatomic。

## 影响与当前实施状态

- 已接入并保留原局部证据：会话/消息/窗口、记忆 KV、工具执行头与输出片段、Trace、SQL 投递、scheduler runner、ChatEventStore 和 workspace TaskRuntime。
- 后继源码收尾覆盖全局 Task SQL 装配与producer lease、COMMIT 失败传播、command/attempt 当前族、聊天多 owner CAS、cron 同库跨表事务、演进/Curator/Rule 接线、Agent 目标/组与删除协调。当前格式7内容/工具Trace/native有界接缝仍须最终冻结验证，Chat/activity由其owner完成最后写入，不把方向声明或旧测试数字当作“零 JSONL”通过。
- 未取得：最终完整 workspace/前端/GUI 门禁、plan_06 全业务新根/故障/备份/性能、CLI 精确 source/lock final gate、人工 GUI≤1秒、真实 Provider/手机收发、精确 main CI 与发布。原失败与旧源码资格按其切点保留，不由本 ADR 续签。

Main 已保存 Framework `echo_state` 527通过/0失败（含3个备份测试）和 orchestration scheduler 76通过/0失败的原始切点；新增 definition 接线后仍要复跑，应用新根/性能/最终 Review 尚未验收。此记录不把这些局部结果续签为全应用资格。


2026-11-15 契约映射同步：上述聊天 generation/Reader/Origin/original_fact 的 r07 行为尚未在本次文档修改中取得实测资格；`appcore-full-r03` 的编译过程不等于验收通过。Main 原 `framework-lib-r01` 自然101：1102通过/3失败/2 ignored，两项 `NotFound` 与一项候选 lineage reconciliation 仍在诊断，原失败不改称最终通过。

2026-11-15 后继格式7/工具Trace/内容完整性/producer lease与native活动接缝仍待统一Cargo、新根及最终Review；原r11之前2298P/1376P不续签新来源。TS新scoped482P与类型/lint0属于该前端切点，不等于真实IPC或App/GUI验收。当前Chat/activity仍由原writer收尾，不写新增行为green。


## 2026-11-15 r15源契约与资格切点

Framework受测冻结输入r15无漂移：State格式7完整lib544通过/0失败，FTS live scopes原实际RED0P/3F→同命令GREEN3P/0F，Root sqlite,subagent完整lib1388通过/0失败/2原ignored，均按原receipt自然退出。Framework workspace libs no-default check-r02自然0但仍有一条dead_code警告（W1），不能签W0；fmt-r15自然0；这些只签各自原source/features，不是Framework全feature/应用新源最终门禁。原失败与旧数字保留原切点。

App Evidence同事务接线、Task current行绑定、Chat活动恢复和Tool/Trace作用域的后继源尚未取得新统一编译/完整域验收；TS r05真实r14 wire回放3通过只覆盖其已提供响应。r06新增scope与真实ref.field消费尚无最终新wire组合资格，不能继承r14或旧完整前端数字。新根/备份/性能、正式精确依赖采用/原gate、最终Review、真实GUI/Provider/手机/mainCI/发布继续独立，计划不标完成。

## 格式8本轮资格边界

State owner五源清单匹配，新增10条回归定义。Main本轮 `state-format8-tests-r01` 已自然0、554通过/0失败/0ignored；只签该State source/features切点。Root全历史/Store ABA反例已有实际tests-only RED：raw三项和history一项均自然101，原程序/源/raw保全，Root后继实现尚无GREEN。原格式7 State544/Root1388/no-default零警告等结果只保原受测切点，不续签格式8或新App。

r17 typecheck曾自然101/3错误，Main/Tool的源码修复尚未后继验证；r17 Task源审查PASS和其它修复只按原范围记录，不能合并成最终实现Review通过。新Tauri v2 exporter、TS真实新wire、App/GUI全量、新根/备份/性能、正式精确依赖与最终门禁/Review仍未取得。五计划保持ready，Outcome与ID不变；旧raw/失败/abandoned不追改，官网本轮不刷新。


## 三入口统一装配与轻量保存的后继决策（2026-11-15）

此方向已由当前设计和五份计划确认，沿现有Goal实施；本节不是待批准的新架构方案。

- **共享执行，保留原接纳。** GUI/IM的ConversationInput与cron的occurrence/admit/claim各守原稳定身份，关联同一TaskRun/RunTurn与原AgentTurnDriver；cron不复制GUI输入队列。已有前台/无人值守、取消、恢复和完成规则继续复用，固定global后台owner不是焦点路由错误。
- **上下文只捕获一次。** ScopedChatRuntime/WorkspaceResources承载同businessDB的conversation/runtime/task/chat/tool/Trace及artifact配置，producer、observer、恢复、删除和子调用沿原receipt传递。product_data_root与工具execution cwd是两个明确值；原文/上传根从产品root和artifact配置取得，不能把processcwd或项目cwd机械当全局数据根。global服务不随GUI焦点迁移。新new_scheduler_runner_for_runtime直接使用原runtime的business_database/仓库/日志/Trace/根，不重新按全局路径开另一个owner。
- **轻量普通，按需计划。** 普通回合及AllowDirect后台回答以原直接结果和Task终态完成，不为summary/通知合成SummaryPlan或虚构PlanTask。复杂Goal/DAG仍按原证据/完成规则。投递读取已提交直接结果或原计划结果，发送失败只重试delivery。
- **共享微批和关键barrier。** ChatJournalSession由三入口共用；当前实现候选上限64条、256KiB、首条16ms，均待实际验证。普通未complete assistant增量可批写，关键工具/HITL/暂停/terminal等待flush；全部原事件、5000条/大结果、顺序/source hash和原预算不删减。Task native_fact当前身份点查，仍保原Note历史。
- **明确两个事务。** 同一Session的Task batch observer先确认原Note/native_fact，再等待Chat batch与原投影；不能把两个原COMMIT称一个联合原子事务。只有匹配边界确认后才发布，失败不伪成功、不重做已知外部效果。结果与Task terminal同Task事务提交后发布任务完成，送达状态另receipt。
- **保有适度owner。** 请求I/O receipt保留到真实操作/flush结束；retaining共享原Chat cache/广播，不能让缓存永久吸入请求guard。stop/cancel贯穿执行，恢复是中断分支，reconnect仅渠道职责，不串成正常流程末尾步骤。

Main正实施以上共享基础和三入口接线；本节只记录当前代码方向，未签新的类型检查、A2、5000条/HTTP/HITL/once、真实wire、性能或全量通过。失败先分别核生产装配、无效夹具和能力回归；必须读取真实TurnReceipt.outcome，Ok(Failed)不能被省略后误报“投影丢失”。旧raw/通过及人工GUI/Provider/手机、精确依赖、SDK/mainCI/Git边界分别保留。


### command-cell、HITL和完成观察的短后继

command-cell默认装配直接取已注入conversation adapter的原SQL owner。工作区for_chat_events只换同scope Chat日志，复用原kernel/cancel/watch/shutdown；AppState.with_command_cell_runtime返回Result，以SqliteDatabase.same_owner物理Arc校验，失败走正式compose rollback，不按路径新建另一个owner。

ChannelHitlContext只保存原workspace id/generation、工具repo和base ChatLog，不含AppState、pool、primary Agent或永久I/O receipt。普通异步日志getter仍retaining原请求I/O receipt；common Agent缓存只装turn_owned弱代理，ChatResources和实际请求强持原HLP直到结果结算。GUI提前强安装已移除，原cleanup empty行为保留，idle Agent不永久持旧scope lease。

store-backed ChatCompleted从inner observer推迟至共同Task结果/终态成功提交并读回原Completed后发布。可选读取失败只不发hook，不把已提交Task结果改成失败；执行状态/渠道投递仍分开。新源码尚无后继类型/运行资格，不能用旧数量签这次修复通过。

### 本机库存读取与执行资源分离

渠道发现冷工作区或离线SSH工作区的当前输入时，只读取本机已登记产品根的已有SQLite库，不启动AgentPool、MCP、Review或SSH执行。Core仅接纳已有库，Chat严格核对已有当前表、约束和索引，即使复用同一live owner也重新验证；缺库与坏库分别表达，缺坏业务状态明确失败，不补建schema、不修为空状态。薄Chat日志保有原I/O与数据库物理lease，publication读锁只覆盖原scope捕获和实际blocking open，跨下一次执行上下文捕获前释放，避免嵌套读锁与排队writer互等。

普通provider去重按稳定input ID点查当前记录并核原绑定，不枚举已结算历史。显式Task run ID先以小header选出原scope与conversation的唯一候选，再捕获完整上下文并在动作前核当前任务；缺ID沿原捕获上下文，未绑定入口保持固定global默认。registry清单同时返回完整性，已知manifest缺失或损坏、任一scope读取失败均保留incomplete，不能当作“原输入不存在”而重新接纳；歧义或归属冲突直接失败。

### HITL当前权威与恢复资格的必要后继

原Approval/Input/Selection接纳在同一Chat事务保存typed current wait与原source真实FK，sealed receipt绑定原physicalDB、scope/generation、request/response pair和source proof。同pair同payload复用原source/admission，不重写大body或额外发布；冲突和坏source保持拒绝，不能靠重复接纳修好。当前等待的None release只清理transport，不结算或改成running；Some仅保第一次真实原决定，后续观察失败不撤回已选答。

启动恢复不能用本Store handle的is_run_active=false证明原owner死亡。原current-process探针核逻辑scope、physical intent及process epoch，同epoch尚未ACK的原intent保护另一个handle，即便已观测物理terminal仍保到原ACK；缺失/坏源/epoch明确错误。无原app-run的standalone transport仍守自身合同；真正失去owner的app-run等待记Unknown，不造已回答或自动重派。

GUI actionable是当前SQL pending与原sealed receipt、未关闭且未到期sender的交集，不来自历史replay。当前metadata按原scope live-first小页（最多50）后显式current pending/unknown keyset读取；详情显式读取原source payload_json并前后重核原revision/generation/sender。未知或无真实sender只读，旧页/terminal/cancel后的迟到detail不能重新授予应答资格。现有reply RPC仍做最后资格核对，不增新提交协议。

Task attempt snapshot直接FK引用原body并有独立revision witness，已存在实体缺任一或双缺失都拒绝；只有原physical PK真正首次Assigned/Released才能初始化，不从后续Note/历史重建。Task continuation progress使用有限current索引，历史裁剪不改变进度/完成判断。

当前资格按受测源码分开记录：State sqlite完整lib566项通过（含已有库12项）、0失败，原raw无warning；TS current九文件216项通过，类型检查和lint自然0，均不签真实RPC/wire或GUI。Core lib+tests类型检查曾自然0但有1 warning，后继production lib检查自然0且无warning，新NoRun仍在进行，尚无本轮运行票。原A2压力、cron/cell失败及旧编译失败保留，须在新源实际复验；新根、业务备份/独立进程恢复、代表性能、全门禁和正式依赖未取得，计划仍ready。

## 当前宿主装配与临时预览（2026-11-16）

应用Review manager在cached manager读取/返回之前验证原EvolutionStore；缺失即失败，不经Framework默认builder生成文件change log/operations。正常global/workspace bootstrap原已SQL注入，本次修复封闭的是缺owner组合边界；已有Source与production type检查；r76显式opt1候选中SQL owner正控1项、缺owner/旧文件负控2项实际通过，不据此泛签默认opt0或新源动态零JSONL。GUI Task resume/retry的projector与sink使用原captured runtime的ChatLog、工具及任务owner，不再借global日志。

GUI显式开启typed临时preview，沿原driver、journal/观察wrapper和foreground取消包装透传独立callback；`chat://preview`只供非持久ephemeral视图。scope/generation/database/conversation和执行身份来自原捕获值，Tauri活surface持AppHandle，producer侧emitter只保Weak；观察关闭/取消不延长UI或SQL owner，不改变原物理EOF与结算。无效optional预览预算或发送失败只关闭预览，不能成为canonical admission失败。

可显示类别仅稳定typed text/output_text或明确legacy content，每request锁定一条来源；非空Guard、JSON、opaque/signed/redacted及隐藏/工具/未知内容不提前公开。观察代次、request/block与piece独立于canonical序号/hash/批准；retired latch拒同execution晚到/逆序重建，同源canonical按身份替换，真实取消wrapper关闭后仍拒latecase。预览不写SQLite/canonical/history/Trace正文/恢复/备份，不使HITL/HLPReady、发送就绪或TaskCompleted成立。

Framework10/echo_core3、TS r71六focused237/lint0与r72受影响42/tsc0各保原切点，不相加为全前端。r76显式AppCore opt1候选非pressure31项通过：Review SQL正1/缺owner及旧file负2、Hub9、event1、foreground2、terminal SQL15、默认2MiB managed1；候选20s压力父仍101，Cargo/profile未采用，不泛签默认opt0。r77默认Root GUI lib+tests自然type0/无warning且包含Fresh真实Tauri测试依赖，只typed；r78 Chat计时两文件Source后继未typed/run、无性能收益，不续r77 type0。Review两方及TS Source PASS0不代链路，App/GUI实际9wire/全文npm、34项门禁/默认压力/精确风险仍待；r68 type0、r70/r73失败保留。r65新根、备份和100k五重复性能只签旧f43aeb91…源，不续新preview；人工GUI/Provider/SDK/mainCI等资格独立，五计划ready。

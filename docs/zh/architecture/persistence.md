# Echo SQLite 业务存储与恢复

## 当前读写与恢复

新的应用数据库使用 [SQLite 格式 12](sqlite-tables.md)。应用启动、已有库发现与快照检查会验证数据库身份及表结构。新旧格式不能在同一库中并存，格式 11 不自动迁移。操作原数据请使用与其匹配的版本和数据根。

应用的 `echo_product_*` 表保存当前 Run、目标、会话、调度、通知、审核以及展示。执行层的 `echo_exec_*` 表保存执行租约、工具调用、命令和原始分块。基础元数据、内容池、记忆、变更与诊断沿用框架表。所有写入都在捕获的原始 SQLite 写者上执行。完整职责见 [ADR 0083](../adr/0083-thin-host-execution-kernel.md)。

- Run 和当前目标一起提交。操作使用原修订与请求摘要核对，重复请求读取同一结果。
- 模型、子调用和命令等待真实终态。命令已收尾但页面缺失时，使用原命令快照修复。运行中失主的外部效果保留未知，禁止自动重放。
- 聊天历史按同一读快照的代次和窗口回放。旧生产者不能写入重建后的同名流。
- 复制原生历史时，先按存储规则统一资源链接和模型响应中的 JSON 对象键序，再以完整消息的类型序列化结果生成摘要。数组顺序、工具参数原文、签名和显式空值仍参与校验。旧凭据可按原消息字节核验，导入不会改变原有的回复批准状态。
- 备份按数据库身份、内容与外键核对原始回执及托管文件。内容盘点只读，不触发清理或业务恢复。

## 早期实现与保留的领域约束

下列早期阶段说明中的旧表、路径和临时实现按各自日期理解。当前结构以格式 12 的实建清单为准。

2026-11-18 当前执行合同：Echo 采用已确认的个人桌面轻量设计。主 Agent 根据真实结果判断完成，取消通用 Goal/Review/产物证明门禁；原执行路径保存 Run/ToolCall/子调用结果，UI、Trace、异步通知不拥有终态。Todo 按 conversation 共享跨 Run，同一会话新 Run 可继续更新；失去 owner 的旧活动运行标 Interrupted，新 Run 接续，不重发未知写入。保权限、角色/深度、HITL、实际 EOF、原 scope/数据库/产品代际、raw/approved、opaque/native 与必要入口去重。默认备份只含 SQLite 和应用托管文件，外部项目/用户库/远端为依赖。包在恢复安装时完整校验；安装后普通可写根不对照旧快照 SHA、不新增全量启动扫描，历史文件按清单在读取时校验。Framework 独立可选 DAG/存储合同保留。源码与验收仍进行中，旧段落中的通用证明/精确续跑要求及旧通过数字仅保历史切点。详见[ADR 0072](../adr/0072-personal-desktop-lightweight-execution.md)。

Echo 的当前格式以 SQLite 业务当前表为状态权威，必要变化历史单独保存并有界读取。Framework 提供各领域的可注入存储契约；Echo 选择 SQLite 实现，使用共享 `SqliteDatabase` owner 接入真实运行装配。通用 Journal 是 Framework 的可选能力，不是应用所有存储的共同父契约。

本文说明当前架构与收尾边界。2026-11-15 的当前格式8最终实现和验收仍在进行；目标表存在、局部测试通过或静态无引用，都不能单独证明“全应用无内部 JSONL”。实际资格见文末，不采用旧文件回读掩盖初始化或恢复失败。

2026-11-16 最新目标为无图应用运行：保轻量 Run/Goal、Todo、session/invocation和真实控制/工具效果，退役应用 PlanTask/依赖/正式SubagentRun及其列/索引/恢复。新组件shape/格式拒绝与备份校验仍在实现，旧格式8表数和局部结果不签去图完成。Framework基础与可选DAG不误删，详见[ADR0071](../adr/0071-main-agent-without-app-dag.md)。

## 本轮统一入口的当前实现窗口

当前Build正在把GUI/IM/cron收敛到一次捕获的ScopedChatRuntime。已共享的TaskRuntime、AgentTurnDriver和原接纳/claim规则继续复用；工作区Chat日志、Trace、可信原文/附件/产物根和工具repository统一接线。下列源码映射说明当前机制及正在完成的调用关系，不是当前新源验收通过。

GUI/IM继续沿ConversationInput→前台owner→chat_driver→AgentTurnDriver；cron沿occurrence接纳/claim→受监督TaskRun→无人值守owner→同AgentTurnDriver，不强塞GUI队列。普通回答和长任务统一无图，主模型可自行工作或按需委派 Subagent，不因复杂度自动建图。后台默认global归属固定，与UI焦点独立。

product_data_root保存本机产品资料，工具cwd选择项目/SSH执行位置，二者不能互换。新的runtime同时给出business DB、conversation/runtime/task store、ChatEventLog、ToolRepo、Trace和artifact配置；GUI发送/steer/队列、IM与cron调用传递原runtime和I/O receipt，不各自拼路径或在后台重新读取当前焦点。cron的生产构造直接复用original.business_database()，不重开全局路径。

ChatJournalSession当前源按64事件/256KiB/首条16ms聚合，只有普通未complete assistant增量可批写；工具/HITL/暂停/terminal等barrier必须flush。此组值是待测实现上限，不是延迟/吞吐承诺。一次flush先确认Task observer的Note/native_fact batch，再提交Chat业务batch和投影，分别是两个原事务；不能因同DB/同Session就宣称联合原子。保全全部原事件/顺序/来源hash，失败传播到真实outcome，已提交效果不重跑。结果引用与Task终态原同事务提交后，才发布完成；渠道送达另结算。

I/O receipt必须保有到真实flush/结算；retaining只共享原cache/广播并让DB保请求receipt，不让cache永久保留请求guard。Task native观察按原event identity当前点查幂等，仍保历史Note；direct_result消除简单cron为通知合成SummaryPlan的依赖。这些接线仍在实施，当前无新编译/真实A2/完整链路或性能资格，文末旧结果均只签其原source切点。

### 调用绑定跨模型任务（2026-11-17 开发切点）

Root 的 `drive_chat_inner` 与长 Run 的有限 Turn 在原装配处一次捕获 `TurnPromptContextRegistry`，通过 `AppDelegationScope.capture_for_turn` 绑定原调用；Root 的 committed sink 显式携带同一 Arc。Framework 保留原 driver/producer 两个 Rust 任务，在真正 `run_core_loop` 的 producer 内从原 invocation 参数恢复既有 `scope_execution`；每次模型前 projector 读取本调用的项目说明、Turn 契约与进度状态。登记表是投影值载体，不提供可变服务，不改变 SQLite owner 或正文权威。

真实 child 的接纳派生自己的绑定，原同调用 retry 复用它；Root 不额外登记 child，也不调用子调用启动/结算。原公开提前捕获保留默认合同，最小 embedding 没有实际 host scope 时仍用原显式绑定，不填假数据库。应用 scope 的原前台 HITL fast path、provider/cache 与原 owner 的取消、工具结束、EOF/UNKNOWN、资源释放继续保留。权限阶段会恢复快照原先捕获的 provider，因此还须从实际 HITL 请求证明身份和唯一性，不由 task-local 登记存在代签。

工作区/恢复集成夹具同样复用正式 `AgentRuntime::bootstrap → ApplicationServices::compose`，从同一 owner 装配 command、product-data、Pool、插件和各业务域；不以分别替换内存/SQL 组件或塞假 command owner 修绿。24 个原场景以当前程序独立子进程和各自新 `EKO_DATA_DIR` 运行，不并发修改父进程环境；目录留存至原 lifecycle 真正结算。冷重开先核关闭前后原 handoff 中间事实，再观察正式启动自动恢复，最后由原显式恢复接口核幂等；原 epoch、来源、only-once 和预算保持。

本切点已有 Framework 同源定向 237 通过、0 失败、1 原有 ignored，包含新 6 项宿主合同/真实模型请求回归；只签该程序/feature 的开发范围。应用 r124 全功能类型检查为 0，当前测试程序尚在编译，应用实际模型、HITL、原栈预算和 24 场景未取得运行资格。D2 新测试将物理会话行存在误作逻辑可见性的问题仍待用户确认修法；保留 tombstone 的生产删除逻辑不因此改动。r119 原 SIGABRT、其它真实失败及旧程序保留，完整备份/恢复、实际 wire、固定源码统一功能、性能和最终 Review 均不能由本节代签。

### 冷工作区的本机当前库存

冷开与离线SSH工作区的渠道输入库存只依赖本机登记产品根和已有SQLite能力，不打开AgentPool、MCP、Review或SSH执行。已有库接纳不创建目录/数据库、不补建或修复schema；Chat另核既有当前表、约束和索引，坏状态报错，不返回伪空。薄日志将原I/O与物理数据库lease保到实际读取结束，publication读锁只覆盖scope捕获和blocking open，不跨后续上下文捕获反复嵌套持有。

普通provider以稳定input ID点查原current输入，校验原渠道绑定和队列revision，不靠历史扫描去重。显式Task run ID只先读小header，要求原scope/conversation唯一，再捕获完整运行上下文并核current状态后执行；未给ID沿原捕获上下文，未绑定时固定global。registry的可用列表与完整性同时保留：已知manifest缺坏、某scope不可读或归属不明均为incomplete，不能证明输入不存在，更不能据此生成替代输入。正常库存读取不授予claim或执行权。

### HITL当前等待与可操作资格

Approval/Input/Selection的canonical admission同事务写current wait和原source FK。sealed receipt只携原DB/scope/generation与request/response/source定位，不持transport/答案或执行lease。同pair同payload返回原source/admission，不创建重复大body/活动；坏来源不能通过重复admit替换修复。None release只是transport清理，不代表回答/拒绝/任务running；Some只观察原owner第一次真实选答，观察写或展示失败不撤回原回答。

`get_current_gui_hitl_requests`先列真实live responder与SQL current交集，单页1..50；之后显式current pending/unknown keyset页只提供状态。`get_current_gui_hitl_request`按identity和expected revision显式读取原payload_json/source proof，读取前后重核scope/generation和sender/expiry。可操作资格是current pending∩原sealed receipt∩live sender，replay只显示历史/触发刷新，不能恢复按钮权限；Unknown或缺sender保持只读。元数据页不提前整载大prompt/args，数字/参数复制保原JSON文本。live RAM候选选择仍有collect/sort成本，不将其表述为完全有界SQL查询。

boot使用当前physical intent/process epoch探针保护同进程另一Store持有的执行；本handle没有active token不证明原owner已结束。坏run/namespace/intent/epoch不猜empty，原未ACK效果保持fence。真正丢owner的app-run待答记Unknown，不重派或伪回答。无app-run的独立transport仍走自己的恢复合同。

### command-cell与HITL持有方式

默认command-cell从已注入conversation SQL adapter取得原owner，W池for_chat_events只将投影绑定到原W Chat日志，物理kernel/cancel/watch/shutdown不复制。AppState.with_command_cell_runtime现在返回Result，核SqliteDatabase.same_owner物理Arc后才接入；失败由正式compose rollback，不吞错或按global路径重开库。

ChannelHitlContext只缓存id/generation、tools和base log，不缓存State/pool/primary/I/O receipt。普通async log getter仍retaining原I/Oreceipt；Agent/ToolManager使用turn_owned HLP弱代理，当前ChatResources和实际请求强持。idle Agent不能占旧scopelease，原provider不存在时真实失败；GUI先前提前强安装退出，cleanup empty保持原义。

store-backed Webhook ChatCompleted仅在共同Task结果/terminal已提交、读取原Completed确认后发送，inner阶段延迟该观察；可选读取失败不发送、不改已提交执行结果、不重跑。以上为刚落源码的短后继，类型/运行资格待实际取得。

## 数据作用域与真实装配

工作区内部状态位于 `WorkspaceLayout::state_dir(root)` 下的当前格式 `state.sqlite`；用户级根由 `EKO_DATA_DIR` 或默认 `~/.echo` 解析。全局业务与工作区业务分别由各自的数据库 owner 管理，不能以执行 cwd 改变已接纳操作的归属。

`state/business_schema.rs` 注册 Echo 格式 12 的应用表。`infra/factory.rs`、`state/composition.rs` 和 `workspace/runtime.rs` 将该作用域的同一 SQLite owner 注入会话、模型窗口、任务、聊天、投递、调度、演进、工具和 Trace。新数据根使用格式 12，原格式 11 和 10 数据库和备份由对应版本读取。应用建库采用独立 schema，Framework 继续提供独立的 Core、Full 与可选 Journal。全局产品库使用固定的 `global` 工作区身份。 [实建表结构](sqlite-tables.md)

业务恢复前由`BusinessRuntimeAuthority`持有原本地producer lease，复用RootTransactionAuthority的同进程和OS sidecar机制，Review、工具Running、聊天恢复不得早于该准入。guard跟随AppState/Runtime/Workspace原drain，不能用逻辑namespace另取producer key。普通基础DB仍shared，reader/在线backup可共存；这是防止同机双进程误恢复的数据保护，不是full-auto/用户权限门控。

同 owner 的一次业务更新在短事务中保存当前行、内容引用、必要历史和原操作回执。具体 SQL adapter 使用 `owns_transaction` 核对物理 Connection；备份保留的逻辑数据库身份不允许代替源 live owner，也不允许混用另一连接事务。调用方只在真实 COMMIT 成功后得到成功结果；回执丢失按原 operation 身份查询，不能重复运行工具或重发结果未知的外部效果。跨库、外部发送与技能源文件操作保留原回执边界，不承诺全局原子提交或 exactly-once。

内部状态库、Agent 自建任务测试库、用户明确指定的 SQLite/MySQL/PostgreSQL 目标使用独立连接和生命周期。数据库工具不会默认连接内部状态库，也不会自动向用户目标创建本应用的表。

## 实体、替换机制与真实消费者映射

表名省略列中的共同前缀均为echo_agent_。旧writer是本Goal替代/退出清单；Framework公开File/Memory选项和cfg(test)隔离样本保留，不按仓库字符串删除能力。映射不等于下列全部新接线已在当前源通过。

| 实体/职责 | 旧writer/物理机制 | 当前权威表或机制 | 真实producer与consumer |
| --- | --- | --- | --- |
| 可见会话/消息 | 应用 FileConversationStore 与格式 12 紧凑消息表 | `conversation` 与 `message` 保存顺序、可见性、接纳关系及内容引用 | 全局与工作区装配传入原 owner，历史 IPC、Fork／Side 和投影协调器沿 `ConversationStore` 读取 |
| ReAct 当前窗口 | FileRuntimeStateStore 与格式 12 checkpoint 关系表 | `runtime_scope`、`runtime_checkpoint`、`runtime_checkpoint_message` | 原 driver 通过 `RuntimeStateStore` 及事务参与者同时提交相关消息与窗口，续聊时按原 epoch 恢复 typed 消息 |
| 轻量Run/Goal/Todo/调用 | FileTaskShadow、events.jsonl、图plan/节点/claim及history segment | 当前 task_run、task_goal、task_record 和 task_operation_receipt，退出plan_task/dependency/正式subagent_run及图列；schema仍在实现 | 原TaskRuntimeStore与共享driver、目标完成入口、普通session/call及控制/恢复 |
| native原生观察 | 每观察从0扫描Note历史查eventid | task_record的native_fact点身份+原Note历史 | 共享Session Task batch observer；原事件去重、查询与来源追溯 |
| 轻量直接回答 | cron AllowDirect合成SummaryPlan/summary任务 | task_record direct_result及原Task结果/terminal业务事务，接线中 | 共用AgentTurnDriver/direct结算；GUI/IM展示、cron/渠道通知不要求假PlanTask |
| 回合/输入/HITL/接纳/usage | SegmentedFileEventJournal与全历史恢复 | chat_turn/control/publication/usage；chat_change仅补读/历史 | ScopedChatRuntime的ConversationInput与JournaledChatSink/Session；GUI/IM、cron原结果观察、HITL与恢复 |
| Agent地址/组/投递 | target/groups文件、文件inbox ledger | agent_inbox_target/agent_group、delivery/attempt | AgentRouter SQL authority、agent_*工具与delivery supervisor；稳定claim/attempt与删除retirement |
| 渠道发送/尝试 | 私有channel/Weixin文件journal与回读 | 原chat control/request行、delivery/attempt，输入/执行/送达分开 | channel_runtime原接纳、发送/观察、重连/恢复；未知外部效果不重发 |
| 调度definition/occurrence | tasks.json及occurrences.jsonl | schedule逐definition/retired、echo_product_occurrence 与原通知义务 | 原scheduler owner与new_scheduler_runner_for_runtime；到期/claim/settle/历史页 |
| 记忆值/代际 | FileStore store.json、从操作历史推代际 | memory_kv+required memory_kv_head，FTS仅缓存 | 原Store/MemoryLayerManager/同owner committer；recall、候选接受、Undo与scope恢复 |
| Skill/Curator/Evidence/Review | JSONL change/evidence/background-review/operation、curator-state/规则receipt文件 | mutation_operation/change_entry、evidence_candidate/review_operation与Curator实体当前行 | EvolutionStore/原纯prepare与原事务结算；Review Inbox、规则/技能owner；源文件另守指纹 |
| 工具详情/流 | detail.json、stream.jsonl及完整大结果head | echo_product_tool_execution 展示头和按流保存的 echo_exec_output_chunk、内容/artifact引用 | 原执行路径与captured ToolRepo直接保存；projector只通知/查询，GUI有界display/metadata/output及显式canonical full |
| Trace | 默认JsonlRunStore runs/*.jsonl | trace_run小header/summary、trace_event/descriptor refs | Framework RunStore记录，runtime固定Trace；diagnostics页和显式full，不能代ToolRepo |
| 删除协调 | conversation-deletions文件墓碑 | conversation_delete_operation与独立managed_delete完成receipt | 原聚合删除/managed retirement；启动接纳栅栏与未完成清理，不级联丢债务 |
| 归档/内部投递/Handoff | 已有SQL作用域，继续复用 | visibility/internal_turn_receipt/message/handoff | 原archive/transfer owner、历史分类、跨库回执，不新建事务协议 |

同一workspace当前状态使用原physical owner，global与不同workspace仍隔离；shared context是传递载体，不是第二执行owner。普通查询、Trace和最终文本均不替代Task或delivery终态。原JSONL样本、用户输入、协议和普通日志排除规则见“内部JSONL退出”。

## TaskRuntime 与聊天控制

`TaskRuntimeStore` 保留原轻量 TaskRun、Goal/要求/证据、完成判定、continuation、普通 session/invocation及其控制回执；应用不再拥有 PlanTask、依赖、图 claim、正式 SubagentRun和按图恢复。SQL adapter复用原状态/CAS/来源规则，不另建调度器。新建库解除图表、图列及专用索引，当前消费者与schema shape同轮验证；不在既有用户库执行 ALTER/DROP/迁移。

普通 Todo、稳定session、每次call、结果pin、session准入指针和控制command逐记录保存。持久scope_generation取原DB.product_data_generation，当前宿主receipt仍beforeeffects核。列表先按原logicalscope过滤并有界读取，payload与索引身份/修订/状态/SHA/FK一致；历史裁剪不能丢活动调用、控制回执或已保存真实结果，坏权威不回读历史修补。消息/中断幂等identity不变，UNKNOWN不盲重发，命令TurnSettled不代call/Goal成功。

`ChatEventLog` 名称和订阅接口保留，其持久化使用 `ChatEventStore`。输入队列、HITL、command watch、来源接纳和使用量是当前业务记录；append 在同事务写当前行与必要 change，再在成功提交后通知内存订阅者。`chat_change` 只提供有限补读，不负责启动时重建全部当前控制。

多个 `ChatEventLog` 共享 owner 时，缓存须跟随持久 head 刷新，写入仍用原读取 revision 做 CAS，不能把事务内最新 revision 当作陈旧 payload 的许可。control/publication 的命名空间包含 workspace、conversation 和业务 id；单会话的固定键不能覆盖其它会话。冲突须重读或明确失败，不能静默丢失输入。

聊天 scope 的 generation 是 `chat_control` 当前记录中的持久随机 UUID（kind=`scope_generation`、id=`__chat_scope_generation`），重启读回同一 token。append 在本事务核对原 `expected_generation`；会话删除在原事务移除代际记录，重建产生新 token，旧缓存或 Origin 不能继续向新 scope 写入。原 wire DTO 的 `JournalIdentity` 只承载当前 token，不从常量/epoch hash 推导恢复身份。

连续渠道读者与 Origin 的共享读点按物理数据库路径、database_id、stream 和 generation 隔离。在读对象保有原 owner，即使缓存淘汰也不允许裁剪其需要的前缀；drop 只释放自身读点。渠道当前 payload 保留首次 `ProjectionStarted`/`Prepared` 的 `original_fact`，后续 phase 更新保留原请求，恢复直接读当前 control，不依赖 change 历史仍存在。本次映射不增加表或列，也不恢复通用 journal 权威。

冷开/跨handle只按活动kind/status的512条keyset恢复，用active_scope索引发现作用域。终态当前行仍保留，stable-id入口点查所需终态/收据；orphan并发结算核同scope/root/cell当前事实，不靠有限历史窗口。恢复枚举捕获原generation，append事务再拒删除重建后的旧写。原渠道original_position/HITL保第一次FIFO入队位置，最新control.position只表事实序号，Started不挪队，UNKNOWN不重发。

Task current读取先验证原logicalscope与小header，再解正文；typed Run/authority/Goal/session/invocation必须属于所选行。SHA/FK合法不等于实体归属合法，异实体引用明确失败，不查history修好；实体位置、展示顺序、目标修订和主模型工作安排分别守原规则。

原 shell/后台 cell 的调用身份、Started/Finished、blocked/unknown 与资源归属继续由原 owner 结算。已确认物理完成但保存失败时只重试保存与确认，不重新运行 Agent 或工具。关机先等待通过接纳检查的 producer 完成登记，再封口 tracker 并等待观察结算。参见 [ADR 0064](../adr/0064-background-cell-receipt-ownership.md)。

### 逻辑调用与原执行结果

`ChatToolExecutionScope` 从原运行资源捕获 Root/child 身份。Framework 在实际工具效果前调用 `before_effect`，核原数据库、scope/generation、会话/Run、执行仍有效、取消及权限/HITL；不要求 Goal 修订、`goal_tool_start/source` 或产物 pin 成为普通工具准入前提。

策略、HITL、重试、Guard 与截断后的规范结果由原 `terminal_result` 路径保存，再通知 UI/Trace；有 Guard 时未经处理的原始分块不保存或提前展示。无 Guard 的分块可直接写原 ToolRepo；分块保存失败不改写真实工具终态，详情用 `stream_capture_complete=false` 明确不完整。核心结果保存失败提示可能已生效但未保存，不自动重跑。`model_content` 维持 live-only，不扩为 SQLite/备份字段。

### 应用备份与恢复预检

默认包包含引擎一致 SQLite 快照、应用托管附件/工具输出和简单 manifest。不可变包以只读检查核原数据库身份/格式、完整性、FK、精确内容及包文件长度/SHA；坏包拒绝且原件不变，不把验收打开当作允许改写包。原外部项目、用户数据库与远端环境仅列依赖，缺失不等于包内文件损坏，也不阻止读取已完整恢复的应用数据。

备份清单 v2 为当前工作区的 `MEMORY.md` 和 `learned-rules.md` 记录存在状态、长度与 SHA-256。应用在原工作区的记忆与规则写入保护内采集这两份文件和 SQLite 快照。变更尚未结算或采集期间检测到文件被外部编辑时，当前备份可重试。恢复将文件写入新根的实际读取位置。再次备份采集新根当前内容，已删除的文件保持缺失。v1 包仍可恢复同一受支持的 SQLite 格式，记忆文件状态显示为未采集。

冷启动从同一 SQLite 快照读取普通聊天和长 Run 的已结算后台命令输出引用，保留仍可读取的产物。创建和恢复备份时按原路径及 SHA 核对这些引用，引用仍在且包内缺失输出时拒绝该备份。

在 Unix 上，应用备份和恢复目录从创建时起限制为所有者访问，发布时沿用该权限。macOS 在创建暂存目录时阻止继承父目录的 ACL。

恢复不执行模型、工具或投递，不复核历史 Goal/Review/pin。安装后数据根正常可写，历史托管引用按已验证清单定位并在读取时核字节/SHA；新托管文件使用当前原数据根。再次备份继承旧包内文件与原引用，合并新增托管文件，数据库取当前快照；同名不同引用分配独立包位置，同引用内容冲突拒绝。源根、首包和中间恢复根不可用时，二次独立恢复仍须读回旧新原字节。当前实现与本次程序的完整运行资格由真实回执说明，不由本段文字代签。

## Agent、渠道与定时触发

Agent 投递目标和协作组是当前结构化状态，分别存 `echo_product_agent_inbox_target` 与 `echo_product_agent_group`，不再依赖 `target.json` 或组文件做冷开发现。目标 key 保留稳定、无歧义的地址编码；组逐实体保存成员和 Side 元数据。

投递 envelope、当前 phase、claim 和每个 attempt 由 `DeliveryStore` 保存。领取与迟到结算核对原身份和当前 attempt；重开读取未完成记录。已开始但结果未知的外部效果保留 unknown，由原 owner 观察，不自动重发。

每个定时任务的原始定义存入 `echo_product_schedule`。读取时按作用域和 `retired=0` 使用 `idx_schedule_current`。删除会停用定义、清除下次到期时间并设置 `retired=1`，历史触发记录仍然引用该行。应用以 `open_business_schedule_store` 绑定当前库，再通过框架 `SchedulerRunner::new_with_sqlite_definitions` 在原定义修订上提交变更。启动不导入旧文件。

结算通知时，恢复程序只查询当前工作区中具有冻结目标和待处理投递义务的 Run。查询失败会报告未恢复的原因。不能按 Run 终态扫描并补发全部历史结果。

配置和 occurrence 分表保存；原 schedule id、generation 与 scheduled_at 保证同次触发唯一。同库 admission 同事务创建 delivery、occurrence 和内容引用，claim 同事务推进 attempt 与 occurrence，terminal settlement 同事务保存两域结果。不能先结算 delivery 再独立更新 occurrence，也不以全历史 orphan 扫描补偿可避免的提交窗口。

可领取与 in-flight 查询先按当前状态筛选再 LIMIT；前面大量已开始或阻挡项不能隐藏后面的有效触发。改介质不改变 missed-run、重试、后台归属或未知效果规则。

## 记忆、技能与 Review

长期记忆通过 `SqliteMemoryKv` 实现原 `Store` 接口。演进审计注入 `SqliteChangeLog`；变更操作注入后端无关的 `MutationOperationStore`，Curator 注入 `CuratorStateStore` 的 SQL 实现。仅替换 ChangeLog 不足以消除默认操作文件，因此 builder 必须同时注入这些接缝。

桌面「演进」面板按当前工作区分页管理长期记忆。聊天中的 `remember` 保存草稿，用户在面板确认后条目进入现有的激活与召回流程。修订沿用条目 ID，并核对用户看到的版本。忘记已晋升条目时，面板提示关联规则会一并移除。

Curator 技能、候选 authority、last-run 等当前实体分行保存；候选、Evidence Inbox、Review 和变更操作保持原身份、revision 与指纹。启动恢复只查询未完成操作，不把已结算历史重放回当前 KV 或 Curator。显式审计、幂等身份和回滚 lineage 仍按各自保留合同读取，不能因不再重放而任意清除。

Review 终态读改写在同事务中验证 expected revision/phase；迟到 outcome 不得把 settled 覆盖回 prepared。规则晋升继续区分 prepared、effects_applied 与 committed，只有内存标记、规则源文件、审计和投影真实结算后才推进相位。

Evidence接受/合并/撤销先由Framework原owner生成无持久效果的opaque准备对象，App不可改内存before/after或审计/回滚规则。candidate/revision/fingerprint/action派生稳定actionID；最终同一SQL事务查原receipt、复验候选和memory current/generation，提交KV/FTS/audit/operation与candidate/interaction/receipt，失败全回滚，不在await后补写或删除补偿。提交回应丢失按原receipt返回；同值Active no-op仍复验但不降级/制造修改，Undo只回保存的原batch/tip且拒ABA，无效果Undo不删既有事实。Hot源文件的实际效果沿原外部owner，不伪称库/文件原子。

`MEMORY.md`、`learned-rules.md`、用户 Skill、项目 `.echo/skills/` 及 AGENTS/Hook 源文件保持其可编辑源文件职责。外部文件变更使用最小 SQL 意图/结果和 before/after 指纹核对，不声称文件系统与数据库原子。用户级 `enabled-skills.json` 仍是安装技能的 `{enabled}` 选择配置，应用不生成内置 Skill baseline。


## 格式8：当前记忆键权威与见证

`echo_agent_memory_kv_head` 是shared Core正式必需权威，按 `(scope_id,key)` 保存 checked u64/BLOB8 的 `semantic_revision`、physical presence/tombstone与可空 `tip_operation_id`；不保存正文、不引用Root操作历史外键。KV/head/FTS在同一原事务变化，失败全回滚。普通put（包括同值put）、语义CAS、实际delete、TTL/dedup删除和删除后重建都推进语义代际并清旧tip；delete保留absent tombstone。present表示KV物理行存在，不等同TTL过滤后的可见性。未触碰缺失的 `(0,false,None)` 与删除后缺失不同；已存零/溢出代际、缺head或presence矛盾明确失败，不能以相同Value放过ABA。

唯一遥测例外只沿真实recall CAS路径：前后均有效TypedMemoryValue，recall_count恰为原饱和+1，新last_recalled_at为Some(u64)、可随时钟回拨，其余原始Value（含unknown字段）完全相等。普通put/update_meta不能借此保留见证。快照在同一读取切点取值与见证；tip CAS核原revision/presence/tip，不改语义代际。实际hot文件效果后的见证推进只更新head，不声称文件与SQL原子。

head每个touched key保一行，只有整个数据库generation退役才能清除；不因操作历史裁剪删除或回填。tip仅文本，不pin Root历史；Undo点查原目标不存在应HistoryUnavailable，但不能因此重造head或阻止新Save。正常open只校验required schema、不枚举keys/100k历史；cold/liveowner重开和backup缺head均先拒、不读旧payload、不自动创建遗失权威。Full可选journal仅在required Core校验成功后显式opt-in。

格式 12 使用整体摘要校验短正文，正文以 64 KiB 原始字节为内联阈值，长正文通过增量 BLOB 读取校验窗口。 [SQLite 表结构与用途](sqlite-tables.md)

Root prepared、Save/Merge、Undo与mixed Hot步骤的收尾目标是受影响key的snapshot/witness、pending存在性和目标/receipt点查，不在启动或准备时扫全operation历史。跨await的current witness/同值ABA最终复核、稳定receipt与原batch/tip保留；Root具体新API和混合步骤结算待其writer稳定后补，不先写未稳方法名。Hot源文件仍由原外部effect owner和指纹/phase观察，不伪file+SQLatomic。

## ReAct 保存、历史页与恢复就绪

`SqliteRuntimeStateStore` 和 `SqliteConversationStore` 由同一作用域的同一 owner 构造。正常保存可在一个事务中提交消息版本/窗口 CAS、transcript 和 ACK proof；初始化失败明确返回错误，不退回旧文件。类型化 `AgentCheckpoint` 不再嵌套完整 `messages_json`，也不保存 Task DAG。

原 Message 的 raw/approved、`Some(empty)`、reasoning 签名、opaque payload、多模态 Parts 与大整数通过规范字段和内容引用保持。内容去重不合并来源事实，正文、接纳与 runtime 完成是不同资格。

桌面侧栏使用会话摘要，列表和搜索省略逐会话消息计数。普通历史首屏与向上翻页读取 SQLite 消息序号上的有限候选，只展示用户输入、已确认回复和可核验的执行状态。原有纯文本回复沿其保存正文显示。当前格式的分页边界是消息序号，已确认回复通过原发布来源校验。

快照绑定数据库、作用域、会话代次、正文投影代次和冻结上界。追加保留冻结前缀，替换、删除重建和代际变化会使旧引用失效。如果最终 IPC 响应超过 512 KiB，读取沿同一快照和游标减少本页条数，下一页从本页最早的存储位置继续。

展开「执行过程」后查询活动和工具摘要，再按条目读取大正文、原参数和输出。顶部子智能体菜单单独读取已保存的子智能体活动。普通历史浏览直接显示已保存正文，继续发送时通过原恢复接口取得上下文。已有待发送队列会在原恢复接口返回就绪后继续派发原输入。当前 HITL 请求由原查询入口独立读取。

Fork/Side 的目标运行身份、epoch、ordinal 和接纳记录独立。同库可引用不可变内容，跨库须复制目标独立恢复所需内容并核对原回执；源关闭后目标仍须可恢复。可见性分类与 Handoff 沿原 scoped owner 和阶段，不反向污染 canonical transcript。

## 有界内容、工具详情与诊断

大body只保存一份，64KiB hash window只保存长度/SHA元信息。完整读取核整体摘要；每次range最多返回64KiB，只验证覆盖的最多两个窗口（≤128KiB读取），不会为小页读取整个10MB正文。typed toolcall参数按原顺序content ref+SHA保存，完整数组不另存；Parts manifest共享原Text/ResourceLink/Image/File标量与附件/native引用。元数据根绑定原envelope，None/显式空/custom projection不得回退。显式搜索保持原Text/ResourceLink空分隔拼接，不读取Image/File正文。

工具执行head只带小summary和display manifest，实际数据按种类分成≤16KiB chunks。invocation、result envelope/data、Table/Diff kind及输出分别给inline/Loaded/Deferred引用；JSON传原字符串保精确大整数。普通GUI展开不自动请求完整canonical detail，显式完整读取才重建全结果并核摘要。execution_id有唯一约束，原identity重试核scope/invocation，损坏不能变为空结果。`from_database`只读打开；Running恢复由原producer lease准入后调用，不能把仍活writer中断。

工具repo由原WorkspaceResources固定持有并由ScopedChatRuntime捕获，不随UI焦点改投。ToolSummary.database_id是持久原DB身份，不持久hostgeneration；五个工具RPC显式workspace/gen/DB/conversation，Task事件页wrapper附tool_database_id。Trace list显式workspace/gen并返回DBreceipt，后续get/full/event再核DB/refscope；A引用在BScope、旧generation或DB重建后均拒绝。History从原S.control/runtime/snapshot选择同repo；导入声明缺原physicalDB proof只Unavailable/raw/pending，不扫库或铸造执行归属。

Trace当前header、roster和event通过索引keyset读取，小immutable summary/descriptor见证原scope/run/position/type/bodyref/bytes/SHA；event_count与history_epoch冻结前缀。事件页最多256条/64KiB inline，大event显式引用按需续读，普通诊断wrapper明确event_page聚合范围、diagnostics_complete/deferred/cursor。单页到尾不等于全程总量；`get_run_diagnostics_full`是显式完整动作。页接口不支持的后端明确Unsupported，保留其显式full能力，不偷偷整载后分页。

小approved witnesses与原内容ref是native批准边界，source hint或候选头不授批准。Final还须原FinalAnswer/SHA与实际Settled/product completed；scope S、数据库/消息version/snapshot/字段purpose每页重核，恢复/删除/切换A→B→A不得接纳旧响应。activity正文为唯一完整canonical NativePresentationRecord；source小typed模板用标准JSON Pointer引用逐值相等子值，恢复后验原hash/identity，不自制JSON字节解析器。activity header与Deferred body明确分离，正文分片完整字节/SHA闭合后才严格解码。UserParts/附件按原display_content、ownedInput/ToolResource策略和text_joiner读取，name/mime/size/source/URL未加载保持Deferred，大附件不因小段文字而整载。

KV FTS只缓存当前键/namespace/content ref，正常open不解码全部值；缺失/孤儿/旧ref从current KV修复，每次search也核本scope key/ref，missing/partial局部重建，physicalindex坏才重建形状并仅decode当前scope，其他livehandle自身惰性补齐。健康search并非O(1)，明确缓存损坏才一次只读重试，权威摘要错误继续失败。微信冷态Forget回执只留非秘密account/generation，删凭据后的跨进程显式重试仍只清原SQLgeneration，不回读退役JSON。

## 删除、保留与备份

聚合删除的接纳栅栏、完成步骤与 managed-delete request 存 `echo_product_conversation_delete_operation`。它不外键依赖 conversation，避免会话已删时级联丢失未完成清理。Framework 的 `echo_agent_managed_conversation_delete_receipt` 只确认原 epoch 的 authority 删除完成，不能混入 prepared 协调状态。

clear/delete/retirement 的迟到写、apply 和 ACK 仍由原 epoch/revision 拒绝。内容回收须核对当前窗口、Fork/Side、活动快照、未结算投递/变更和其它保留者，不以“GUI 已不显示”作为可删除依据。权威行损坏明确失败；可重建索引只从当前权威与保留内容恢复，不把任意事件串当作第二权威。

`SqliteDatabase::backup_to` 在同 owner 内用引擎一致快照能力包含已提交 WAL。目标父目录须存在；实现先在同父目录的独占私有临时目录生成并验证快照，再以 hard link 原子发布到尚不存在的目标，既有文件不覆盖，不支持 hard link 的文件系统明确失败；`SqliteBackupReceipt::inspect` 只读核对当前格式、数据库身份、完整性、外键及内容摘要。坏快照明确失败，保留源库和原目标字节。库外附件、技能源文件和大型产物不包含在单库快照内，须由原资源 owner 另列身份/摘要清单；单库快照不冒作跨库/文件系统原子备份。

本次只处理隔离新根和新格式，现有 `.echo`/`.eko`、旧 schema 与旧字节格式不读取、不迁移、不清空。恢复资格只适用于已验证的新格式备份。

## 内部 JSONL 退出与保留的文件职责

Echo 生产装配的目标是不创建、追加或恢复内部 JSONL，不构造 `FileEventJournal`、`SegmentedFileEventJournal`、`JsonlChangeLog`、`JsonlRunStore`、旧 Task 文件 shadow 或 occurrences 文件后端；也不通过默认构造、改扩展名、双写或遇错回读保留旁路。

```text
<workspace>/.echo/
  state.sqlite         当前业务行、消息/窗口、内容引用与必要历史
  state.sqlite-wal     SQLite 自身的已提交日志页（存在时）
  state.sqlite-shm     SQLite 自身共享内存文件（存在时）
  MEMORY.md            记忆源文本（启用相应能力时）
  learned-rules.md     已晋升规则源文本（存在时）
  skills/              项目技能源文件
  artifacts/           大型工具产物与原资源归属
```

普通配置、凭据、AGENTS/Skill/Hook 源文件、文本诊断日志、附件/大型产物、用户自有 `.jsonl` 输入和外部网络/stdio 协议保留。Framework 的合理文件/内存公开选项继续供其它宿主使用；显式隔离测试可以保留旧机制样本，不能使它们重新进入应用正常装配。

## 实施与资格

原收尾阶段接入SQL的会话/窗口、TaskRuntime/聊天、工具Trace、投递/调度和演进保留其原源码/局部证据。后继全局Task SQL、COMMIT错误/command当前族、多owner CAS、跨表事务、地址/组、删除协调和producer lease按当前源接线；格式7内容/typed引用、工具Trace分页与native活动显示属于新切点，仍须最终冻结验收，不能由早先数字续签。

Main 已取得的局部切点为 Framework `echo_state` 527通过/0失败（含3个备份用例）与 orchestration scheduler 76通过/0失败；它们不覆盖后继 definition 接线，也不替应用新根或最终 Review。

当前尚不能据此签署：全应用零内部 JSONL、最终完整 Rust/前端/GUI 门禁、完整新根能力与故障恢复、一致备份恢复、代表性性能矩阵、CLI 精确 source/lock 风险 gate、人工 GUI≤1秒、真实 Provider/手机收发、精确 main CI 或发布。最后一次相关源码改动后的原始日志、自然退出码和冻结指纹才是对应结论的依据；历史失败、unknown 和未执行场景保留。

正式决策见 [ADR 0068](../adr/0068-sqlite-business-table-authority.md)，Framework 契约与可选 journal 的边界见其 ADR 0113。顶层跨仓计划只管理阶段交付，不替代本仓产品说明。


2026-11-15 的聊天 r07 generation/读者保留/渠道原请求行为仍待实际验收。原 Framework 库测试切点 `framework-lib-r01` 为1102通过/3失败/2 ignored、自然101，不能签最终 Framework 或应用资格；正在运行的 `appcore-full-r03` 编译也不能作通过声明。


2026-11-15 当前格式7、Parts/窗口完整性、工具/Trace有界页、producer lease与native活动接缝尚无本轮新增Cargo资格；原2298P/1376P仅属r11之前切点，TS scoped482P/类型lint0不代真实IPC。实际新根/备份/性能、精确依赖、最终Review及GUI/Provider/手机/mainCI/发布仍分开记录；Chat/activity writer仍在完成最后源码收尾。


## 2026-11-15 r15源契约与资格切点

Framework受测冻结输入r15无漂移：State格式7完整lib544通过/0失败，FTS live scopes原实际RED0P/3F→同命令GREEN3P/0F，Root sqlite,subagent完整lib1388通过/0失败/2原ignored，均按原receipt自然退出。Framework workspace libs no-default check-r02自然0但仍有一条dead_code警告（W1），不能签W0；fmt-r15自然0；这些只签各自原source/features，不是Framework全feature/应用新源最终门禁。原失败与旧数字保留原切点。

App Evidence同事务接线、Task current行绑定、Chat活动恢复和Tool/Trace作用域的后继源尚未取得新统一编译/完整域验收；TS r05真实r14 wire回放3通过只覆盖其已提供响应。r06新增scope与真实ref.field消费尚无最终新wire组合资格，不能继承r14或旧完整前端数字。新根/备份/性能、正式精确依赖采用/原gate、最终Review、真实GUI/Provider/手机/mainCI/发布继续独立，计划不标完成。

## 格式8本轮资格边界

State owner五源清单匹配，新增10条回归定义。Main本轮 `state-format8-tests-r01` 已自然0、554通过/0失败/0ignored；只签该State source/features切点。Root全历史/Store ABA反例已有实际tests-only RED：raw三项和history一项均自然101，原程序/源/raw保全，Root后继实现尚无GREEN。原格式7 State544/Root1388/no-default零警告等结果只保原受测切点，不续签格式8或新App。

r17 typecheck曾自然101/3错误，Main/Tool的源码修复尚未后继验证；r17 Task源审查PASS和其它修复只按原范围记录，不能合并成最终实现Review通过。新Tauri v2 exporter、TS真实新wire、App/GUI全量、新根/备份/性能、正式精确依赖与最终门禁/Review仍未取得。五计划保持ready，Outcome与ID不变；旧raw/失败/abandoned不追改，官网本轮不刷新。


## 统一装配Build的资格说明

本轮Main正补ScopedChatRuntime/WorkspaceResources/StorageState的Chat日志、Trace、product_data_root/artifact配置、GUI/IM消费和runtime cron生产构造；共享微批及Task direct_result/native_fact当前身份接缝也在实施。前述“64/256KiB/16ms”、实体替换和调用链仅为当前源码/已确认合同说明；没有据此签类型检查、HTTP/HITL/once、5000条完整观察、真实wire、独立进程备份或性能通过。

对现有A2、工具投影、Subagent外键和owner失败，先核实际输入/TurnReceipt.outcome、上下文来源和真实SQL producer；分别记录生产装配缺陷、无效旧夹具和能力回归。保留原SHA、FK、来源、HTTP/HITL/once与时间预算，不因文档目标放宽。旧测试数量、原Format7/8切点与失败保留；五计划ready、最终gate/review/精确依赖/GUI/Provider/手机/mainCI/Git资格继续独立。

### 本轮待验证切点

State sqlite完整lib实际566项通过、0失败、0 ignored，包含已有库合同12项，原raw无warning；该票不覆盖应用冷开/离线SSH消费。TS current九文件216项通过、类型检查/lint自然0，只签对应前端切点，不签真实RPC/wire或GUI。Core lib+tests检查自然0/1 warning后，production lib后继自然0且无warning，新NoRun仍在进行；原A2 5000条/15秒压力、cron/cell等失败仍待新源码实际复验。Root窄Memory/audit/Trace/feature票各保原界限，当前新根/一致备份独立进程/代表性能/全门禁/正式依赖资格仍未取得；五计划ready。

## 临时预览与原存储权威（2026-11-16 当前源码）

typed opt-in preview是调用级观察，不经过canonical AgentEvent、ChatJournalSession或SQLite，也不分配canonical sequence/hash/approved。GUI经原foreground取消wrapper和journal观察getter取得callback，scope/数据库/代际与执行身份一次捕获；原resume/retry也使用该runtime的ChatLog。callback只保预览值与本次观察，Tauri emitter弱持AppHandle；optional显示预算失效、背压、关闭或发送失败只停临时视图，不阻canonical接纳/保存/执行。

每request锁native或legacy单一稳定文本来源；非空Guard/structured JSON/opaque、signed/redacted、工具或未知类别不公开。观察代次与retired request/block使取消、Reset、critic拒绝和同源canonical替换后的迟到片段无法复活；新attempt另起观察代次。预览不进入历史、Trace正文、恢复/备份，不改变HITL/HLPReady、发送就绪或TaskCompleted。Review manager缺EvolutionStore在cache前失败，不落Framework文件默认；正常两处bootstrap保持原SQL，公开File/InMemory菜单保留。上述Source实现与type已有证据；App Review SQL owner正1/缺owner与旧file负2已在r76显式opt1候选实际通过，默认opt0及GUI实际链路/actualwire未因此验收。

## r65备份与代表性能的受测边界

r65新根父命令及独立进程restore/损坏控制已有原件，代表性能父命令自然0。它们只签source snapshot `f43aeb91ac713d2ddedd95088117aed6a0e1712942af23361b7487e4dec38e53`，发生在新preview之前；是受控headless公共driver与生产store API，不代表真实Provider、GUI paint或IM网络/cron适配器完整链。原5,292,436B样本、message50/task20、五重复保持；重复项P95采用nearest rank、n=5，并发写等待仅n=1，不宣称统计稳定。

| 历史规模 | 首屏P95 ms（n=5） | 深页P95 ms（n=5） | fixture准备秒 | 当次DB字节 | 当次WAL字节 |
|---|---:|---:|---:|---:|---:|
| 1,000 | 9.866 | 9.231 | 1.208 | 21,762,048 | 13,146,952 |
| 10,000 | 9.594 | 9.577 | 17.874 | 121,626,624 | 102,517,992 |
| 100,000 | 10.188 | 12.125 | 1434.141 | 1,124,057,088 | 1,022,069,032 |

100k准备耗时1434.141s另列，不能藏入“查询快”；当次SHM为1,998,848B、外部文件14,785B，索引包含在DB实测空间中，不能忽略约1.02GB WAL。100k的冷进程open/业务恢复、window typed hydrate/save P95分别273.430/180.307/267.409ms；它们不表示物理OS冷缓存，原文件基线和100k Subagent执行未测。本轮完整1480.73s父测试包含准备成本，不以旧helper或局部阶段替代性能。

Framework10/echo_core3、TS r71六focused237/lint0和r72受影响42/tsc0各保原切点。r76显式AppCore opt1候选非pressure31项实际通过（Review正1/负2、Hub9、event1、foreground2、terminal SQL15、默认2MiB managed1），候选压力原20s父仍101，Cargo/profile未采用，不签默认opt0。r77默认Root GUI lib+tests只取得type0/无warning，实际依赖含新真实Tauri测试；r78 Chat计时两文件仅Source应用，尚未typed/run、无性能收益，不继承r77票。Review两方/TS Source PASS0不代实际链路。App/GUI/9wire、全文npm、34项最终门禁/默认压力/精确风险与最终Review仍待；r68 type0与r70/r73失败保留。f43a备份/性能不续签到新preview，也不签人工GUI≤1秒、Provider/手机/SDK/mainCI/Git或官网发布，五计划ready。

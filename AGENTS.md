# echo-agent-cli(Echo)AGENTS.md

## 2026-11-17 当前 SQLite Goal：个人桌面轻量设计

用户已在当前主会话明确采用磁盘中 2026-11-17“个人桌面轻量设计”。本条取代下方旧通用 Goal/Review/产物证明链、消费者就绪证明、普遍 exactly-once、精确复活旧调用及完整外部环境恢复要求；旧源码、程序、失败、授权和验证原件保留原切点，不重签旧资格。执行入口仍为主根 `docs/supreme/specs/2026-11-12T1749-SQLite会话存储与输出去重/continuation-prompt.md`，以最新 Design、Goal、三个章节、delivery-map 和原 plan_04/05/07/09/06 为依据，五份活动计划保持 `ready`。

- 主 Agent 理解目标、维护普通 Todo、自行执行或委派，并依据真实结果判断完成。取消 Echo 通用 Goal/Review/产物证明门禁；工具 success、Turn 结束、Todo 勾选和投递仍各自表达事实，不伪造成功。
- Run、ToolCall 与子调用结果由原执行路径直接保存。UI、Trace 和异步投影只作观察/展示，不以消费者就绪或消费回执作为执行结束前置。保留原 owner、数据库、scope/generation、会话/窗口、权限、角色、委派深度、HITL、取消和物理 EOF 监督；Framework 通过中立宿主合同消费绑定，guard 不变可读容器。
- 保留普通短事务、必要 FK/唯一约束、内容去重和必要入口去重；不建设全效果 exactly-once、通用操作 digest 重放或跨效果事务。独立 Framework/记忆/文件等确有用途的原 CAS、hash 和 claim 不因名称批量删除。
- 崩溃后原活跃记录标为中断，读取已存会话和窗口，以新 Run 接续；不精确复活旧 future/调用，不盲目重发结果未知的写入。普通前后台、消息、等待、暂停/取消及独立子会话保留。
- 默认备份一致 SQLite 快照、应用托管附件/工具输出与简单 manifest。外部项目、用户数据库和远程环境列为依赖；包内应用数据在原路径不可用时可恢复，坏包拒绝，恢复不执行模型/工具/投递或复核历史 Goal 证明。
- Echo 无应用 DAG；Framework 独立可选 DAG 和合理 File/InMemory/SQLite 能力保留。GUI/IM/cron 继续复用原共享运行时，不新增调度器或人工 Agent 组控制台。
- 先完成功能和必要定向正确性，再固定明确源码/feature/profile统一功能验收，最后安静运行原规模性能。旧严格测试退出须逐项记录需求变更；仍成立的权限、数据保真、必要去重、HITL及原性能断言/预算不得削弱，不增加 skip/ignore 冒作通过。

严格唯一主目录、单文件单 writer、依赖冻结；在途命令自然结束并保全 source/program/log/真实出口，reader 归零后才写。文档更新不代表实现完成。新的代码、逻辑或设计冲突给出证据和建议及时找用户确认，已确认轻量方向不重复询问。不采用旧用户数据、不自动 GUI、不改 SDK pin、不 stage/commit/push/merge/发布；依赖风险、人工 GUI/Provider/手机/SDK Host/main CI 与 Git 资格分别验收。

## 2026-11-16 当前 SQLite Goal：Echo 应用退出 DAG

用户已在主会话明确裁决“采用磁盘新方向：退出 Echo 应用 DAG”。本条取代下方旧“应用保留显式图/CurrentAgent 节点”的目标；旧授权、源码、程序、失败与验证原件保留原切点，不因改方向重签资格。唯一执行入口仍为主根 `docs/supreme/specs/2026-11-12T1749-SQLite会话存储与输出去重/continuation-prompt.md`，最新方向见同目录 Design、Goal 与第三章。

- **主 Agent 安排与执行**：主模型理解目标，维护可选方案/Todo，自行调用工具或按需委派，读取真实结果后更新安排。Todo 不要求依赖、执行者、claim 或 SubagentRun，一项可由多个调用完成，同一子会话可继续工作。不把普通顺序安排编译成轻量图或另一个 Workflow 引擎。
- **Echo 应用退役范围**：移除 task_create/task_update/task_list/task_execute、图用途 create_complex_task、图专用 schema/提示词/IPC/HTTP/UI/默认内存工具旁路，以及 PlanTask/依赖/图 claim/节点自动重试和按图恢复。CurrentAgent 不再是应用正式节点选项，不保高级模式或隐藏 DAG。不按 TaskRuntime/tasks/claim/revision 名称整包删除共享运行能力。
- **Framework 独立能力**：TaskSpec/TaskExecution/TaskClaim、唯一 DAG 内核、合理公开图工具/存储/示例和测试继续作为独立可选能力维护；解除 Echo 消费，不扩大为框架能力删除。原图语义回归转入独立 Framework 消费者，不能以应用退役弱化其合同。
- **保留可靠运行**：GUI/IM/cron 共用原接纳、轻量 TaskRun、AgentTurnDriver 和 SQLite owner。保留 Goal/要求/证据、Todo、稳定 Agent/session、一次 invocation/execution、真实工具尝试、输入/producer/schedule/delivery 认领、CAS、消息/HITL、前后台/取消/暂停/恢复、配额与物理 EOF/UNKNOWN 监督。投影、监督槽和 lease 按真实非图用途复用，不盲回滚有效修复。
- **原归属与身份**：一次捕获原 owner、scope/宿主与产品代际、数据库、会话/窗口、工具、Trace、可信根、模型/HITL和生命周期。普通 child 派生自己的 scope/provider，缺必需 owner 在副作用前拒绝，不从全局投影注册、Pool 弱引用或 GUI 焦点重找。持久 scope_generation 使用 DB.product_data_generation；live host receipt 单独核对。Framework 只消费宿主行为，InvocationResourceGuard 仍只保活/匹配身份。
- **真实结果与目标验收**：accepted、调用 outcome、Turn 结束、TaskRun settled、Goal 验收、Todo 进度和 delivery 分开。保原目标修订、真实产物/来源、observed 和确有要求的 review；解除 PlanTask/claim 前置，不以清单勾完、父 Turn Completed 或工具 success 代签目标。证据不足、相关失败、验证器异常和 UNKNOWN 不得完成；辅助失败保真但不虚构所有历史调用必须成功。
- **领域与恢复**：角色/工具/委派深度和证据规则保持。requires_plan 若只要求方案正文沿原规则；确需可执行 DAG 的插件在激活/调用前明确不支持，不静默转 Todo。恢复读取原 SQLite 当前事实和窗口，由主模型继续安排，已完成效果不重跑，活跃/未知 session 不当空闲，消息入队不等于已读或立即中断工具。
- **当前计划与验收**：活动计划为原 plan_04/05/07/09/06；plan_08 保原身份/Outcome并 abandoned，不能改回 ready 或冒作完成。仍按功能开发→固定源统一功能（含备份/源路径不可用的独立恢复/坏备份拒绝）→安静性能推进。原图载体保全后逐项映射，Echo 无图替代场景保原1k/10k/100k、5,292,436B、5000 HTTP、15/10/20秒、SHA/FK/opaque/raw-approved/HITL/only-once断言，不加skip/ignore、不改低阈值；不声称旧原命令通过。

当前为功能开发，规则/文档更新不代表应用图已退役、目标新schema已建成或最终功能/性能通过。仍限唯一主目录、单文件单 writer、实际依赖冻结、在途命令自然退出/证据保全/reader归零后写。精确依赖风险、旧用户数据、SDK pin、自动GUI与Git交付边界不变；不 stage/commit/push/merge/发布。

## 2026-11-16 原三层关系历史切点（已由应用 DAG 退役裁决取代）

本轮用户已明确要求按原 Goal、唯一 Design 与原 plan_04/05/06/07/08 实施；执行入口为主根 `docs/supreme/specs/2026-11-12T1749-SQLite会话存储与输出去重/continuation-prompt.md`。以下是已确认目标及当前规则，不代表实现或验收已经完成，不创建替代 Goal，也不续签旧源码资格。

- **工作安排**：主模型理解目标、形成可选方案、维护普通 Todo、选择自行执行或委派并读取结果。普通 Todo 不要求执行者、依赖、claim 或 SubagentRun；一项可由主 Agent 或多个调用完成，不能由勾选推断 Agent、正式任务、Goal 或投递成功。
- **实际执行**：GUI、IM、cron 复用原共享运行时、接纳、轻量 TaskRun、AgentTurnDriver 与 SQLite owner。角色定义、Agent/子会话及一次调用各有身份；普通委派不以 `create_complex_task`/`task_create` 为前置，不因批准方案、更新 Todo、工作复杂或调用 Agent 自动建 DAG。同子会话可继续工作，独立上下文不自动创建新数据库、工作区或 worktree。
- **显式编排**：明确选择强依赖、逐节点验收、受控重试或可恢复编排时，复用唯一 TaskRuntime DAG 与 TaskSpec/TaskExecution/TaskClaim。`TaskRun → PlanTask → SubagentRun` 仅描述正式编排，不是所有普通工作的强制关系。节点 kind 与执行者选择分开；`CurrentAgent` 是原协调 Agent，不能按 GUI 焦点或固定 global primary 重选。领域 `requires_plan`、角色、工具、深度、claim、产物/observed/review 与完成规则保持。
- **调用归属**：接纳/领取时一次捕获原 owner、scope/generation、数据库、会话/窗口、TaskRuntime、ToolRepo、Trace、可信根、模型/HITL 和生命周期。仅正式节点携带原 task/revision/claim；无节点不填假 FK。必需 owner 缺失须在副作用前拒绝，不在 Subagent 深层通过全局投影注册表、Pool 弱引用或 GUI 焦点兜底。Framework 只消费宿主行为合同，不依赖 Echo 表，不把 InvocationResourceGuard 改为可读服务容器。
- **真实状态**：普通调用、Turn、TaskRun、Goal、Todo 与 delivery 分别表达当前事实。前台等待真实结果，后台先返回 `accepted`；`settled` 配原 `run_status`/调用 outcome，不用 `status=completed` 包住失败终态。消息入队不等于已读、完成或立即中断工具；父 Turn Completed 或工具 success 不能代正式验收，UNKNOWN 不盲重发。
- **收尾顺序**：先功能开发与必要定向正确性，再固定源码/feature/profile统一功能验收，最后独立安静窗口性能验收。备份、外部资源、源路径不可用的独立恢复及坏备份拒绝属于功能验收。保留既有成果/WIP、失败、原预算、SHA/FK/来源/opaque/raw-approved/HTTP/HITL/only-once 断言；不增加 skip/ignore 或弱化耐久。当前在途验证自然结束、证据保全且依赖 reader 归零后才写，严格单文件单 writer。

本条不扩大依赖风险、旧用户数据采用、SDK pin、自动 GUI 或 Git 交付授权；不 stage/commit/push/merge/发布。正式中文说明、ADR、示例及计划状态随真实实现同步；五份活动计划在完成 Review 与最终验证前保持 `ready`，旧资格仅保原切点。

## 2026-11-14 SQLite 最终收尾的写权统一与并行授权

用户在当前主会话直接回答“统一移交并允许并行 Subagent（推荐）”，将 TaskRuntime、ChatEventLog、分页 IPC 和性能验收写权统一移交本主会话，并允许按互不重叠范围派发 Subagent。原问答保存在主根 `.echo-semantic/local/sqlite-goal-20261113-r01/finalization-r01/authorization.json`，SHA256 `895e800e161d862a3a66ce40768f32978d620efc485ab367807a05d95584bc65`。此条取代下方这些范围的旧独占保留；原交付、失败、证据与冻结快照保留，仍严格单文件单 writer、独立 target 与依赖源码冻结。不扩大依赖风险、SDK pin、用户数据、自动 GUI 或 Git 交付授权。


## 2026-11-14 当前 SQLite Goal 的 journal／前端写权移交

用户对当前主会话列明两个范围、已有审查问题和接管理由的问题直接回答：“移交给主 AI 收尾（推荐）”。原问答保存于主根 `.echo-semantic/local/sqlite-goal-20261113-r01/main-takeover-r01/authorization.json`，SHA256 `5c2193cca71fe0f82b44fdafa95663850c82aee1523a01e434698cc53819ccbe`。

本次将 `echo-agent/echo-state/src/journal/` 与 `echo-agent-cli/web-frontend/` 的当前 SQLite Goal 写权移交主 AI，覆盖已列明缺陷修复、必要接口和最终验收，取代后文对这两处的旧独占保留。原未提交交付、失败与验证证据须保留；当前应用验证的源码冻结释放后才能写入其依赖。IPC、ChatEventLog、TaskRuntime 和性能会话的其它写权不变，不因此允许并发 writer 或全仓格式化。

本次不扩大 Goal、依赖风险接受、SDK pin、GUI 操作或现有用户数据权限；不授权 stage、commit、push、merge 或发布。唯一主目录、独立 target、源码冻结、真实失败与自然退出的规则继续保持。

## 2026-11-11 历史恢复修复与 rustix 补丁的 CLI ac2a2c6d 精确绑定

用户对列明本次源码、新锁和原五项完整风险身份的问题直接回答：“同意，仅本次 CLI 候选（推荐）”。原问题与回答保存在主根 `.echo-semantic/local/eclip-history-process-repair-20261111-r01/rustix-fix-candidate-r01/authorization.json`，SHA256 `1363fd5d16716dade859189213edf37c122e7bce1af07516eec60111b5570a3f`。

本次仅采用 CLI consumer `ac2a2c6da75e315ab6a46eb4a917fdfbf88d754667099d8dcba8a8b28b187ad1`（275个 Rust／构建输入）及新锁 `863741e7fdcc7253982d8aa0a99a3f0c683ba57367811acc9157449f8fea1c85`（769包）。依赖身份只将 rustix 1.1.4 更新为 1.1.6／checksum `e5e76742e5294153d4dde1207dbec5bdd81eef6fabdc0d2118babadabfd858aa`，修复新增 `RUSTSEC-2026-0486`；其余768包块、全部依赖边和来源保持。policy只更新 lock＋consumer，SHA256 `326670a101b62a4156c087236f8298ef4f6c90a57ef23d1f48e678f26193a7cf`。原五项完整 name/version/source/checksum/advisory/kind、collector、checker、八控制与扫描设置保持，不增加 ignore、不关闭 fetch/yanked、不扩大过滤或接受未来风险。

原 glib 0.18.5 unsound，以及 proc-macro-error 1.0.4、zvariant 5.13.1、zbus_names 4.3.4、zvariant_derive 5.14.0 unmaintained 仍未修复，本次不是零 warning 审计。候选全目标编译、原八控制和 actual-lock／canonical-origin 两项默认 fresh 严格比较已通过；原 scanner 各1、0漏洞、恰原5 warning，原网络失败及空JSON保留。采用后仍实际执行原八控制及两项默认 fresh 正式门禁，scanner 与 gate 分别记录，正式结果另行补记。

本次不采用 Framework／SDK 的新锁或基线，也不继承给其它仓。Framework 独立完整门禁仍被 SQLite `RUSTSEC-2026-0459` 阻断；GUI 验收由用户人工完成，尚无完整 GUI ≤1秒通过声明。提交、合并、发布与精确 main CI 仍按原流程独立处理。下方 f8 与更早授权、失败和验证保留原切点意义。

正式采用后原8项控制实际自然0；actual-lock与canonical-origin两项默认fresh正式gate／caller均自然0，原官方scanner各自然1、0漏洞、恰原5项完整warning、769包，ignore=[]、noFetch=false。DB为 `fd6f39814c4d3c359fdbe223d0280dec4933f78f`／1458条。两份独立原JSON分别为formal-actual-r01：10795B／SHA256 `c50e6b28b2f7649397030eb21995d07f59b785f1a4941612416689efbaca97e1`；formal-canonical-r01：10795B／SHA256 `c50e6b28b2f7649397030eb21995d07f59b785f1a4941612416689efbaca97e1`。正式执行为主根 `.echo-semantic/local/eclip-history-process-repair-20261111-r01/rustix-fix-candidate-r01/formal/execution.json`，SHA256 `439a4633444d319d13000de7d86e299cef0f57f8505b19d88758c7f0013f9b56`。执行后consumer、正式锁与policy无漂移；旧告警、新增rustix拒绝、网络／空JSON及候选原件均保留。原五风险仍未修复；GUI仍由用户人工验收，Framework／SDK、提交／合并／main CI继续独立处理。

## 2026-11-11 活动流修复的 CLI consumer f8c17e15 精确绑定

用户对列明本次源码、原锁与五项完整风险身份的问题直接回答：“同意，仅此次 f8c17e15 精确绑定（推荐）”。原问答保存在主根 `.echo-semantic/local/eclip-review-repair-20261111-r01/authorization.json`，SHA256 `56f9701be4865ba81c34f3b17abf9e528f81beb84c1a2cfb8f177fb0f0e81b00`。提问中的283为沿用旧记录的数量标注；原collector实际统计275输入，批准的consumer哈希与当前字节始终相同，原问答保留并另记更正，不增加输入或授权范围。

本次仅绑定 consumer `f8c17e156b10a998ce9d2cde50d99a3ad6b1baa9e66caa22230b5457793fc5d4`（275个Rust/构建输入）与原锁 `48eece730daaa9eff539e416861454441c23c54abf02bacaa2c3bdb375bd6329`（769包）。policy仅更新consumer，SHA256 `996ec5d13ad1711e662e371f84c4680e2afb4be199154278f40946a5ddf74dfc`；原五项完整name/version/source/checksum/advisory/kind、collector、checker、八控制、URL、TLS、fetch、yanked与ignore设置均保持。不接受后续新源码/锁/版本/来源或新风险，不向Framework/SDK继承。

原glib0.18.5 unsound，以及proc-macro-error1.0.4、zvariant5.13.1、zbus_names4.3.4、zvariant_derive5.14.0 unmaintained仍未修复，本次不是零warning审计。候选八控制已通过；两项默认fresh候选扫描在GitHub数据库下载阶段失败、原JSON为空，原件保留。两个缓存诊断各为scanner1、零漏洞与原五warning，但noFetch=true，明确不能替代fresh或正式门禁。采用后仍执行原八控制及actual-lock/canonical-origin两项默认fresh正式gate，scanner与gate出口分别记录。完整Rust矩阵、本地前端及受控浏览器资格与真实App/GUI、Provider、main CI分别验收。

正式采用后原8项控制自然0；actual-lock与canonical-origin两项默认fresh正式gate/caller均自然0，两个原官方scanner各自然1、0漏洞、恰原5项完整warning、769包、noFetch=false、ignore=[]。DB为`28d73fc95e5972af3403225a217def57dcaba3c4`／1446条；两份独立完整原JSON各10795B／SHA256 `7d89c8eee75ac2ac45c680577bb5dde6f9a6b7c55a96c2903d10bf0d393334ef`。完整记录为主根`.echo-semantic/local/eclip-review-repair-20261111-r01/formal-risk-execution.json`，SHA256 `f1903c972c190a0ab2bb0d65c48666ae9943ab8802fe58ee02e9338a2c517a0b`。原正式旧consumer拒绝、网络失败/空JSON、候选及缓存诊断全部保留，不追改为fresh成功；275输入与正式policy在执行后复核无漂移。用户明确的14px正文/11px代码及读取/编辑/搜索分类已实施；真实GUI空闲窗口、App/Provider和精确main CI资格仍单独验收，原五风险未修复。

## 2026-11-10 提示词与夹具后继 bb038 的 CLI 精确绑定

用户对本次列明最终源码、原锁和五项风险的问题直接回答：“同意，仅此次 bb038fb1 最终绑定（推荐）”。原问题与回答保存在主根 `.echo-semantic/local/eclip-system-prompt-merge-20261110-r01/fixture-repair-r03/authorization.json`，SHA256 `d44624f59b007839790ea11275018bf273b1163042993f0ec5c114ce11d6f2b3`。此前8c批准保留原切点，未冒作本后继授权或正式采用。

本次只将CLI原五项完整风险身份绑定到consumer `bb038fb1c8e6f864f837b201e40e4f03c5fb19aead5028b9a47258ca1cd7e4c7`（283输入），原锁仍为 `48eece730daaa9eff539e416861454441c23c54abf02bacaa2c3bdb375bd6329`（769包）。相对95b，生产增量仅为提示词与共享正文去重；另有既有装配测试和两个cfg(test)夹具的原子就绪发布修复。集成测试同步当前提示词断言，不改变consumer输入。无新依赖、features、平台调用或原五风险显式消费API。policy仅更新consumer，SHA256 `43a1d6c32c84b0036678141a3b3844f37612525eb678d818a96895dd7b85ccba`；原五项完整name/version/source/checksum/advisory/kind、collector、checker、原8控制和扫描设置保持。

批准前actual-lock/canonical-origin两项fresh官方扫描各自然1、0漏洞、仅原五项完整warning，候选严格比较均0；原8控制在明确候选policy上实际通过。直连fetch失败与空JSON原件保留；后继仅为该进程使用透明CONNECT，官方URL、TLS验证、fetch、yanked和协商不变，未增加ignore/过滤或修改全局网络配置，临时连接已退出。候选结果不代替批准后的原8控制及两项default fresh正式gate，scanner与gate出口分别记录。

首轮全量测试遗漏独立EKO_DATA_DIR并使用macOS临时路径别名，真实101保留；隔离后两个就绪文件竞态的自然101、后继集成旧文字断言的101也保留。两个夹具只改完整内容发布时点，不改生产实现、断言、超时或轮询预算。原15项显式ignored保留，未用单项通过替代完整命令。运行证据位于主根 `.echo-semantic/local/eclip-system-prompt-merge-20261110-r01/`，最终完整门禁和精确main CI仍须实际取得。

原glib0.18.5 unsound及proc-macro-error1.0.4、zvariant5.13.1、zbus_names4.3.4、zvariant_derive5.14.0 unmaintained仍未修复。本次不是零warning审计，不接受未来源码、锁、版本、来源或新风险，不向Framework/SDK继承；App、GUI/手机、真实模型和精确main CI分别验收。下方95b与历史授权、失败保留原切点语义。

正式采用后原8项控制自然0；actual-lock与canonical-origin两项default fresh正式gate/caller均自然0，两个原官方scanner各自然1、0漏洞、恰原5项完整warning、769包，ignore=[]、noFetch=false。数据库为 `d9cb059f3217db87aeccd190b81eaffe8cc29cb9`／1430条；两份独立完整原JSON均10795B／SHA256 `90cdcbd7417299c7989caa0a1529fd90421eae000fbaf12f1753ed63d3a67596`。完整正式记录为主根 `.echo-semantic/local/eclip-system-prompt-merge-20261110-r01/fixture-repair-r03/formal-audit.json`，SHA256 `5ff399c3e2738240b92939e1500ca880d56d5f379e30819588a2ee5cea03c747`。原网络/环境/夹具/旧文字断言失败均保留；临时CONNECT已关闭、scanner及连接读取者归零。最终完整Rust命令及最小feature自然0，core2371通过/0失败/15原有ignored；其它target和doctest分别保留各自原结果，不能把本地门禁当作App、真实模型或精确main CI。

## 2026-11-09 CLI consumer95b 的最终精确绑定

用户对本次具体问题直接回答：“同意，仅本次精确绑定（推荐）”。原问题与回答保存在主根 `.echo-semantic/local/dependency-exact-binding-20261109-r02/authorization.json`，SHA256 `3e394dd4404cb529b1ae8a4f461eda57696fac65b720b985d2007d94a66f18f3`。

本次仅将 CLI 原五项完整风险身份绑定到 consumer `95b7d02ad130a5bbb886183e9c365d780b36ad35a7f9256163375d42cc744a97`（283输入）及原锁 `48eece730daaa9eff539e416861454441c23c54abf02bacaa2c3bdb375bd6329`（769包）。相对554仅六Rust文件变化：生产增量仅SSH POSIX包装保存、传递并关闭独立stdin fd；其余为真实Git/cwd夹具、精确cfg及None后代资源负控。所有依赖/features、五项完整name/version/source/checksum/advisory/kind、原checker/collector/八控制和扫描设置均保持。policy仅机械更新consumer，SHA256 `d65ffe6697a3f799cb7ff4f0d762239d639a27ac3906b7ed3ba965d79b264f11`。

当前源码原完整Rust/GUI八项自然0、两版Node前端验证通过；两次最新default fresh官方scanner各自然1、零漏洞、仅原五项warning，候选严格比较各0。旧两次fetch失败原件与UNKNOWN保留；网络恢复使用当前官方DNS默认直连，未增加ignore、no-fetch、过滤、强制协议或全局网络配置。正式采用后仍须原八控制与actual-lock/canonical-origin两项fresh正式精确门禁实际通过；候选比较不冒作正式gate。

原glib0.18.5 unsound及proc-macro-error1.0.4、zvariant5.13.1、zbus_names4.3.4、zvariant_derive5.14.0 unmaintained未修复。本次不是零warning审计，不接受未来源码、锁、版本、来源或新风险，不向Framework/SDK继承；App、GUI/手机、真实provider与精确main CI独立验收。下方554和旧授权/失败保留其原历史事实。

正式采用后原8项控制实际自然0；恢复后的actual-lock和canonical-origin两项default fresh正式gate/caller各自然0，两个原官方scanner各自然1、0漏洞、精确原5完整warning、769包、ignore=[]、noFetch=false。DB为 `7a40350e1b8ba5b656d909f88222a8059a83d88d`／1422条，两份独立原JSON均10795B／SHA256 `c89fea7b249432cbb925ea45458a3a12ad16c31a9634c22439b1b5e00dd301d9`。原8控制沿首次采用后同切点实际0原件保留，未重复；首次正式POST fetch失败未被追改，成功后继单独记录。完整实际执行为主根 `.echo-semantic/local/dependency-exact-binding-20261109-r02/formal-cli-r02/execution.json`，SHA256 `4fb2e3c90fc8b80accb467fd03190dd5a113c28344c4fef0eabdd5605dd3132f`；handoff SHA256 `e218bde7eba2559cf3dfa0615ba4d414be3f1f556c87c022ed91cf86ed3b6dc2`。283源码、正式d65 policy及工具无漂移，临时透明连接与scanners/readers均已退出；原风险未修复，本事实不替代App/手机和精确main CI。

## 2026-11-09 CLI consumer554 的本次精确绑定

用户对本次具体问题直接回答：“同意，仅本次精确绑定（推荐）”。原问题与回答保存在主根 `.echo-semantic/local/dependency-exact-binding-20261109-r01/authorization.json`，SHA256 `b940901e6c755ea39725be1ad184c6713aa6c9c388f9c29e8d1b4d2ffd305733`。

本次仅将 CLI 原五项完整风险身份绑定到 consumer `55413633c252b53cc79116b374a03d36fcdcfc3ec00dd093d159c91809e6eac4`（283 输入）和原锁 `48eece730daaa9eff539e416861454441c23c54abf02bacaa2c3bdb375bd6329`（769 包）。consumer 仅因微信诊断源码变化，原五项 name/version/source/checksum/advisory/kind、collector、checker、原8控制及扫描策略均不变；不增加 ignore 或过滤。policy 仅更新 consumer 字段，采用后原8控制和 actual-lock／canonical-origin 默认 fresh 正式门禁仍须实际通过，分别记录 scanner 与 gate 出口。

原 glib0.18.5 unsound，以及 proc-macro-error1.0.4、zvariant5.13.1、zbus_names4.3.4、zvariant_derive5.14.0 unmaintained 风险仍未修复；本次不是零warning审计，不接受未来任何新源码、锁、版本、来源或风险，不向其它仓继承。GUI／手机、App和精确 main CI继续单独验收；整体提交合并仍按本次已授权整合目标与原门禁执行。下方旧43ed绑定和失败保留历史原义。

批准后的原8项控制已实际自然0；两个原正式默认 fresh gate/caller均自然0，scanner各自然1、0漏洞、恰原5项完整warning、769包、ignore=[]、noFetch=false。数据库为 `7a40350e1b8ba5b656d909f88222a8059a83d88d`／1422条；两份独立原JSON均10795B／SHA256 `c89fea7b249432cbb925ea45458a3a12ad16c31a9634c22439b1b5e00dd301d9`。完整执行位于主根 `.echo-semantic/local/dependency-exact-binding-20261109-r01/formal-cli-r01/execution.json`，SHA256 `4490c6d7fd133485f256a24cc26c745681f8ebb23005343c92825cce12f68f4e`。283输入、policy和工具无漂移，临时转发与scanner均已停止；原五风险未修复，不以风险gate通过代替App、手机或精确main CI。

## 2026-11-09 本次整合交付范围

用户要求全部既有开发成果合入本仓 `main`，交付时仅保留主分支；旧迭代保留 baseline 分支的限定由本次范围更新，固定历史 tag 和必要恢复证据保留。仍按框架 main 先行、任务分支适用本地门禁、PR squash、精确 main CI 的原流程交付；核对旧分支功能覆盖与最新远端 tip 后再清理。

本次不扩张任何精确依赖风险接受，不覆盖原数据或用户正在运行的 App，不授权自动 GUI 操作；GUI、真实 Provider 和手机收发结果与源码、构建、main CI 分别记录。

## 当前 GUI 产品名称：Echo

用户于 2026-11-15 明确要求 GUI 产品由旧名称统一改为 **Echo**。对外界面、弹窗、安装包产品名、产品说明、默认助手身份和应用 HTTP User-Agent 均使用 Echo；正文读音为 **/ˈɛk.oʊ/**（EK-oh）。默认用户数据根为 `~/.echo`，工作区及项目状态根为 `<root>/.echo`；绝对 `EKO_DATA_DIR` 仍可覆盖用户根。改名前的用户数据原样保留，不自动读取、搬迁、合并或删除。历史授权、日志、验证原件及其路径保持原义，不通过改名重新签署资格。`echo-agent-cli`、`EkoConfig`、`EKO_*`、`eko.yaml` 和既有 bundle identifier 保留技术标识。通用 `echo-agent` 框架不硬编码产品品牌，产品身份由应用注入。

本文件是 AI agent 在本仓库工作时的**最高优先级约束**(优先级高于 agent 默认行为和任何技能),请严格遵守。本仓库可独立检出使用,本文件即完整约束,不依赖外部 superproject。

## 2026-11-08 CLI 源码的本次精确绑定

用户直接回答本次具体问题：“同意，仅本次精确绑定（推荐）”。原问题、原回答及范围保存在主根 `.echo-semantic/local/dependency-exact-binding-20261108-r01/authorization.json`，SHA256 `ad2267dc75aaec224777c4133a00c1c54277906fc6f0152f1a31b9486c24bae1`。

本次仅将CLI原五项完整风险身份绑定到已验证源码提交 `efbf200c0d2ff9c4ff20ba567e2660fa0200e248` 的consumer `43ed071e6471d4ab627520a74843fdd8c3524a023b30c85205270176257c3143`（283个输入），锁仍为 `48eece730daaa9eff539e416861454441c23c54abf02bacaa2c3bdb375bd6329`（769包）。policy只变consumer字段，collector、checker、原五项name/version/source/checksum/advisory/kind和原8项控制保持；采用后仍须原actual-lock及canonical-origin默认fresh正式门禁实际通过，并分别保留scanner与gate出口。

上述原8项控制及两项默认fresh正式门禁已实际通过：每个scanner自然1、精确gate／caller自然0，0漏洞、原5项warning、769包，noFetch=false、无过滤。完整回执为主根 `.echo-semantic/local/dependency-exact-binding-20261108-r01/fresh-formal-r08/execution.json`（SHA256 `d37d2107d27c33064242880ffebdfb63b2c36054ff0969b0b829f1611d42820b`）。早先网络失败与受控中断仍保留，不追改为自然成功；临时进程连接转发已停止，未关闭TLS、fetch或yanked检查，未修改系统网络配置。

本节仅更新下方11月5日consumer42a的当前时态，不改历史授权或失败，也不向Framework/SDK继承。原五项风险仍未修复，不是零warning审计；不预授未来任何新源码、锁、版本、来源或风险。GUI/手机、完整工程与main CI继续单独验收，推送、合并及发布不由此次风险答复授权。对应顶层AGENTS同步维护。

## 2026-11-05 新锁的用户精确裁决（历史切点）

用户在当前协调会话直接回答：“同意本次 Framework 8fb62e 与 CLI 48eece 新锁的精确绑定，不自动接受后续新风险。”原文回执为主根 `.echo-semantic/local/dependency-exact-binding-20261105-r01/authorization.json`，SHA256 `a2e324628e7ad1c11dc737405a48cb46a36e8333f109e15f66b4836810815a62`。

本仓仅接受锁 `48eece730daaa9eff539e416861454441c23c54abf02bacaa2c3bdb375bd6329`（769包），consumer仍为 `42a1dd0dd843ee8629ff12dc20d238dc9356c7b35d29e4bd3b353c0b72d53f42`。`.cargo/accepted-dependency-risks.json`只更新lock字段；原五项完整风险身份、collector和checker不变，原8控制只机械更新包数量及对应负控。仍须默认fresh actual-lock和canonical-origin两gate实际通过，完整保存官方输出；scanner真实出口与独立精确gate分别记录。

本节更新下方历史绑定的当前时态，不改旧授权和失败事实。原五风险未修复，scanner1不是零warning审计；不新增ignore/allow/过滤，不关闭fetch/yanked，不预授未来锁、版本、来源、consumer或新风险，不向Framework/SDK继承。完整工程、App及main CI继续分别验收；不授权GUI、提交、推送、合并或发布。

## 本次 EKO 迭代的开发目录

用户指定唯一开发根 `/Users/ls/MyWork/code/ylp_agent_learn/lp-agent`。本仓在该根的 `echo-agent-cli/` 内开发；源码、工程文档、构建产物、回执与恢复材料均写在主根内，不创建外部 worktree。已有外部工作树只作冻结迁移来源，备份、哈希回读和依赖核对完成后按授权回收。同一主根多会话按文件划分单一写权；验证期间冻结对应源码及依赖。后文 worktree 规则仅用于维护既有工作树，不取消本轮目录限制。

## 文档语言

后续新增或修改的设计、计划、说明、验收清单和交付报告统一使用中文，不再为形式新增英文副本。代码、命令、API/协议标识及原始日志保留原文；历史证据不因翻译而改写。

## 仓库定位

EKO 应用层:Rust workspace(`echo-agent-app-core` 应用核心 + Tauri 壳 `src-tauri`)+ React/TS 前端 `web-frontend/`(Tailwind v4 + Zustand)。通过 path 依赖使用兄弟目录的 `../echo-agent` 框架。

## 产品定位与安全边界(做安全决策前必读)

**EKO 是本地个人超级智能助理,运行在用户自己的机器上,不部署到线上,不存在多用户/公网攻击场景。** 这是所有安全设计的出发点:

- 威胁模型是本地的:用户能打开这个应用,就说明信任这台机器。不要套用线上 Web 服务的威胁模型("防 XSS→RCE""防 SSRF""多用户权限隔离")。
- 终端、文件选择器等**用户主动操作**的开发者工具,不该被 agent 自动执行权限(`full-auto` 等 permission_mode)卡住——那类闸只管 agent 自动决策路径。
- 用户自扩展(MCP server、技能、hook)由用户自己负责;框架只保留对明显错误输入(拼错命令名、明文 http URL)的轻量校验,不做权限级拦截。
- 仅在(1)防数据丢失(覆盖未提交改动)、(2)防框架自身 bug、(3)本地也成立的通用安全(密钥不进日志)时才加防护;默认不加门控。

> 教训:曾给 `create_terminal`/`connect_mcp_server` 加 `require_full_auto` 门控,导致默认权限下终端打不开、MCP 连不上。

**数据持久化方向已由2026-11-13 Goal更新。** 按当前SQLite设计实施结构化会话、恢复、ChatEventLog、TaskRuntime和历史分页，允许所需sqlite/database feature。内部状态库、Agent任务测试库、用户连接分别归属；自建业务表统一`echo_agent_`前缀。Framework合理File/InMemory选项保留，旧.echo/.eko数据不自动读取、迁移、合并、删除或回读；当前Goal不实现旧数据采用。开发阶段无旧schema兼容负担，精确风险、用户数据、GUI和Git交付边界独立。

**产品目标：EKO 只保留 GUI 主入口，继续保留 IM 收发和 cron 后台触发。** 独立 TUI、REPL、CLI/JSONL 产品入口进入退役范围，不再要求扩张这些入口或维持它们与 GUI 的长期能力对等。GUI 内置终端、Agent shell、桌面启动参数、构建命令与独立 SDK Host stdio 不属于这次 CLI 产品入口退役。MCP、Task/Subagent、HITL、共享会话/任务恢复和文件持久化继续保留。

**当前事实与目标必须区分。** `pre-retirement-2026-10-24` 基线仍包含 TUI/REPL/CLI/JSONL 与 LSP；本次规则与 ADR 只固化已批准方向，不表示实现已删除。先让 GUI/app-core 接管 IM 连接、cron、共享启动与退出 owner，再实际删除独立终端入口；不得按 `src/cli` 目录名整包删除共享能力。隐藏窗口保留进程内后台服务；真正退出停止准入并等待既有生命周期结算，不承诺退出后继续运行。

`Side Conversation` 继续是 GUI/Tauri 的侧栏与并行面板能力，提供创建、树形导航和支线管理。保留 IM 的普通 conversation、Subagent 和已有 fork 行为，不新增 Side Conversation 专用 channel wire contract。当前终端入口的普通 conversation、Subagent 和 `/fork` 实现随入口退役核对，不再作为长期保留终端入口的理由；底层共享能力不得连带删除。

**A2A/LSP 是明确批准的跨仓能力退役，不能泛化为“EKO 没调用就删框架 API”。** `echo-agent` 仍是独立通用框架，合理公开 API 和其它存储实现由其自身复用语义决定。仅退役两类能力的生产实现、注册、feature 请求、配置、插件组件、工具调用和消费者合同，保留其它合法 Plugin/Skill/Hook/MCP/Subagent 能力。处置清单与验收见 [ADR 0050](docs/zh/adr/0050-gui-product-convergence.md) 和 [运行时清单](docs/zh/architecture/runtime.md#产品收敛处置清单)。

## 统一术语:只有 Subagent,没有 Worker(强制)

Agent 协作由 AI 使用既有工具和运行时自动组织,包括跨会话通信、主/子 Subagent 消息和组编排。GUI 不提供手动选地址、发送协作消息、维护 Agent 组或管理投递收据的页面/控制台。用户参与并行探索使用 Sidechat 或 Forkchat;既有对话、任务/Subagent 结果呈现及 HITL 保持其核心能力。

产品/领域/运行时模型和代码术语中只有 `Subagent`。Echo 使用主 Agent、Todo、独立 Agent/子会话与一次调用，不再消费 PlanTask/依赖/图 claim；不固定工作与 Agent 一一对应。旧正式编排关系只保历史及 Framework 独立消费者。禁止新增 worker 命名(类型、字段、函数、事件、注释、文档、UI 文案);触及遗留 worker 命名必须随手迁移为 subagent。仅第三方固定 wire name 可在最小适配边界保留。

## Rust 编码硬性约束(最高优先级)

### 1. 字符串处理:UTF-8 安全,禁止字节级截断

`str::len()` 是字节数;字节索引切片在中文/emoji 上会 panic。处理任意文本必须用字符迭代器:

```rust
// 正确(本项目既有 pattern)
let preview: String = s.chars().take(N).collect::<String>();
if s.chars().count() > N { ... }
// 禁止:&s[..100] / &s[100..] / s.len() > 100
```

### 2. 禁止任何会导致系统 panic 的 API

| 禁止 | 安全替代 |
|---|---|
| `.unwrap()` | `.ok_or(...)?` / `unwrap_or(default)` / `unwrap_or_else(...) \| ... \|` |
| `.expect("msg")` | 同上,带明确错误处理 |
| `arr[i]`(可能越界) | `arr.get(i)` + Option 处理 |
| `&s[..n]` 字节切片 | `.chars().take(n).collect()` |
| `"123".parse()` 不处理错误 | `.parse().map_err(...)?` |
| 整数运算可能溢出 | `checked_add` / `saturating_*` / `wrapping_*` |
| `panic!` / `unreachable!` / `todo!` | 返回 `Result` 或处理该分支 |

CI 对 lib/bins 强制 `-D clippy::unwrap_used -D clippy::expect_used -D clippy::panic -D clippy::unreachable`。

## 框架 vs 应用分层(强制)

本仓库是应用层,依赖 `echo-agent` 框架。动手写任何"能放框架、也能放应用"的功能前必须先回答分层:

- 通用机制(依赖 DAG、重试、取消、revision safe point)归框架;EKO 产品策略(DomainProfile、reviewer 策略、worktree、文件权威、GUI/IM/cron 投影及待退役入口适配)留应用。
- **动手前先搜完整仓库再新增**:按类型名、trait、字段、调用路径同时搜索本仓库与 `../echo-agent`,区分"已定义""已注册""主路径真实可达";禁止平行实现框架已有的语义。
- 应用 adapter 保持薄且转换无损:只做类型转换、metadata 注入、产品 policy/hook;语义不同的字段不得压平。adapter 若开始出现 ready frontier、DAG 主循环、通用重试取消,说明分层失败,停下来重新设计。
- Echo 应用无图：主 Agent 维护普通 Todo、自己工作或按需委派，运行时保存轻量 Run/Goal、session/invocation及真实控制/工具效果。移除 task_create/task_update/task_list/task_execute、图用途 create_complex_task 与所有默认内存图旁路/图恢复，不保隐藏高级模式。Framework 独立 DAG 保留；不得用 Todo 依赖、节点 claim、TypeScript Workflow 或另一调度器改名补回应用图。普通进度、调用与目标验收各有当前事实，不因退役而削弱原来源/CAS/权限/EOF/UNKNOWN。
- 关键架构决策(状态机、API 形状、编排模式)动手前先调研业界:Claude Code、Codex、Cursor/Devin 的做法;方案里写明参考依据。

## 分支规范:任务在非 main 分支开发,按任务合并(强制)

- **新任务必须在非 main 分支开发**,分支命名 `<type>/<user>/<任务名>`。`<type>` 是任务事件类型,与 conventional commits 前缀对齐:`feature`(新功能)、`fix`(bug 修复)、`doc`(文档)、`debug`(排查/诊断类调查)、`refactor`(重构)、`test`(补测试)、`chore`(构建/工具/依赖)。如 `feature/Echoyue/unified-turn`。worktree 场景见后文。main 保持随时可发布。
- 开发阶段可以细粒度拆分提交,每个 commit 只需通过 focused 快检(见"验证节奏"),**不要求每个 commit 跑全量门禁**。
- **合并粒度 = 任务**:任务完成后,先 `git merge main` 进任务分支(注意先确认依赖的框架改动已合入 echo-agent main),在任务分支上跑下节适用的全量本地门禁;本地门禁全部通过后,开 PR 审查并 **squash merge 成一个 commit 进 main**,commit message 用与分支一致的类型前缀(如 `fix: ...` / `feat: ...` / `docs: ...`)。CI 仅由推送 `main` 触发,任务分支和 PR 不触发 CI。合并后必须核对精确 main 提交的远端 CI 全绿才能完成交付;任何失败仍须修复,不得以已合并为由跳过或绕过。交付完成后 `git branch -D` 删除任务分支。

## 全量提交门禁(合并到 main 前强制)

在任务分支(已 merge 最新 main)根目录依次执行,**全部通过(零失败、零警告、零 fmt diff)才能合并**;任何失败都必须修复,不允许跳过或绕过:

```bash
cargo fmt --all
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo clippy --workspace --lib --bins --all-features --locked -- \
  -D clippy::unwrap_used \
  -D clippy::expect_used \
  -D clippy::panic \
  -D clippy::unreachable
cargo test --workspace --all-features --locked
cargo check -p echo-agent-app-core --no-default-features --locked
```

历史 01137 / cd05 交付的 CLI 依赖审计按当时用户明确接受的精确合同执行：Cargo.lock SHA256 `cd05fc1c3ffa425b972d48a687486446ea70f24dea30282d096b4f2856fac335` 与既有 consumer 指纹绑定的 glib 0.18.5、proc-macro-error 1.0.4、bincode 1.3.3、zbus_names 4.3.4、zvariant 5.13.1、zvariant_derive 5.14.0 六项风险，以 `.cargo/accepted-dependency-risks.json` 和 `docs/supreme/specs/cancellation-observation-consumer/dependency-risk-decision.md` 为唯一机器身份与人类裁决依据；执行既有六项工具测试及 actual-lock/canonical-origin 两次 `scripts/check_cli_dependency_risks.py` 检查，保留完整官方输出与 scanner 自然出口 1，由独立精确风险 gate 0 表示已接受，不能称零 warning 审计。原三稳定版本继续冻结，不升级、不增 ignore、不将风险改称 resolved；仅本次精确 lock/consumer/source/version/checksum/advisory/kind 合同适用，变化须复评，不自动续期，不接受其它 warning、漏洞、yanked 或扫描错误。SDK/framework 的独立例外不继承到 CLI，编译、Clippy、fmt、测试与精确 main 门禁仍须全部通过。

当前中央 Project855 的有限同六项复评单独绑定 Cargo.lock SHA256 `2f1f128b2ba6e1cac7e254d9a499d96926e860bbdce353ee71c94a0ba2289a57`（855 包）、原 `consumer_digest` 两次稳定读取的 consumer `e50f45c974d30461edebdd4715defa2083f244d3c7692c9ff2c9fef6e0d5b875`（316 个 Rust／构建输入）及 policy SHA256 `0caf363da624552728f49febd3408464cc31d0a96bf0f46b9e11befacece13ff`。它只维护上述同六项完整身份，不继承 Domain eb2b 或 SDK/framework 的风险例外；原 cd05/3b76、cca/d2 和其它交付记录仅属于各自历史输入。按原六个 Python 方法及 actual-lock／canonical-origin 原门禁进行真实复验；官方 scanner 自然出口 1 与独立精确 gate 0 分开记录，scanner 原始六项 warning 不代表已修复。任何新 warning、漏洞、yanked、身份、锁或 consumer 漂移仍阻断，不增 ignore、不自动续期。此风险维护不代表本轮两项 GUI 文件回归、完整 Rust／native／main／CI 或发布已完成。

### 条件矩阵(仅触及对应风险面时)

修改 `src-tauri/`、`src/tauri/`、GUI feature 或相关依赖:

```bash
cargo check --no-default-features --features gui --bin echo-agent-tauri
cargo test --no-default-features --features gui
```

修改 `web-frontend/`:

```bash
cd web-frontend
npx prettier --check "src/**/*.{ts,tsx}"
npm test
npm run build
```

### 验证节奏

开发阶段(非 main 分支)每个 commit 跑 focused test / `cargo check -p <crate>` 快检即可;全量门禁只在任务合并到 main 前跑。延后全量 ≠ 延后修复已知问题。

### 构建并发与批次后清理(强制)

- 同机最多五条 focused Rust 构建/测试并发，完整 all-feature/GUI/语言矩阵同一时间只运行一套；每条 Rust 构建 `jobs <= 5`，dev/test debuginfo 关闭。
- 每个 worktree 使用自有独立 target，禁止与其它聊天或 primary 共用 `CARGO_TARGET_DIR`。重构建前后记录 `df`/`du`；可用空间低于 5 GiB 时停止新的重构建。
- **每个编译/测试批次结束后及时 `cargo clean` 自有准确 target**：先把必要日志、真实退出状态以及需保留的 Host/制品保存到 target 外（原始日志放本仓 ignored `.echo-semantic/local/<task-id>/`）；再确认该 target 无活动 cargo/rustc/Host 或其它制品读取者，最后只清本任务准确 target。不能先删再声称证据或制品可恢复，不能误清其它聊天或 primary 缓存。
- 纯文档/只读任务没有产生 Cargo 产物时明确报告不适用，不为形式清理无关目录。工作树、分支、未提交/未跟踪源码、stash、保留 tag 和原件的维护清理按独立授权及协调归属执行，不借 `cargo clean` 扩大范围。

## 文档同步(强制)

- 任何代码修改同步检查对应文档与示例,确保实现与对外说明一致;不适用时在提交说明写明原因。
- 架构变更必须记录 ADR(背景、候选方案、决策、取舍、影响),遵循 `docs/adr/` 既有约定。
- 注释写设计意图与关键约束,不写复述代码表面的无效注释。

## 跨仓库依赖与提交顺序

- 本仓库 path 依赖 `../echo-agent`:框架新增 API 被 EKO 消费时,**必须先把框架改动合并进 echo-agent 的 main,再把本仓库的任务分支合并进 main**,最后更新上层 superproject 的 submodule 指针。
- **撤销 API 顺序相反**：先在旧框架仍保留 API 时让 EKO 与 SDK 主线解除 A2A/LSP 依赖，再删除 framework 实现。EKO CI 跟踪 framework main，每个中间主线必须可构建；SDK Host 使用自身精确 framework pin，不由顶层 gitlink 替代，也不强迫为退役升级 pin。
- CI 编译的 echo-agent 跟踪其 `main` 分支。**不要改回钉死 hash**:pin 会在框架每次演进后立刻过期,导致 CI 编译旧框架而本地门禁编译新框架,两边验证的不是同一份代码(2026-08-25 至 09-03 曾因此连续红盘)。
- worktree 开发期间临时改过 `Cargo.toml` 绝对路径的,合并前必须改回相对路径:`echo-agent-cli/Cargo.toml` 用 `../echo-agent`,`echo-agent-app-core/Cargo.toml` 用 `../../echo-agent`。

## Worktree 并行开发

- worktree 放 `.worktrees/`(`.gitignore` 必须含 `.worktrees/`)。
- 合并前先 `git merge main`(merge commit 用 `--no-gpg-sign --no-edit`),验证 main 新改动未丢失,再 squash merge;分支用 `-D` 删除,worktree `remove --force` + `prune` 清理。

## 提交方式

- `git -c commit.gpgsign=false commit -m "..."`,推送正常 `git push`。
- 注释和 commit message 可用中文;代码风格与周围一致。

## CI 形态与环境差异

完整 Rust、GUI 与前端适用门禁由任务分支在合并前执行一次。CI 仅在推送 `main` 后运行,
不响应其它分支推送或 PR;必须验证精确合并提交,不能借用相邻提交的结果。CI 只补本地 macOS 无法等价
覆盖的信号:Linux all-target/all-feature lint、app-core 默认 feature 测试和 Node LTS 前端
门禁(包含已提交 TypeScript 契约的编译);不重复完整 workspace、GUI test 或 JSONL 产品验收。
app-core 测试必须把 `ts-rs` 导出隔离到 runner 临时目录,避免覆盖需要人工补齐跨 crate
import 的正式契约。同一 ref 的旧 run 由 concurrency gate 自动取消。

已知 Linux-only 环境差异:依赖 `bwrap` 沙箱 netns 的测试在 GitHub runner 容器内会因
`RTM_NEWADDR: Operation not permitted` 失败——这是运行环境限制,不是回归;测试侧应探测
能力降级或跳过。不得仅因共享 runner 负载而反复放宽产品测试等待时间或加入 `gdb` 等
常驻诊断依赖;需要调查时使用临时诊断分支。

## 2026-10-27 本轮六项依赖风险的用户复评

用户在当前新协调会话明确批准“继续保留原六个依赖，完成本次修复和验证”。本轮实际锁为`3fb8955b56e86eb4bef2454d3328b6ef8eb7f36d7663806387f3b990244e7ed6`（856包），本次运行隔离/Goal边界GREEN冻结consumer为`d38f9a06ca1df7f042295d579bf8144ab3a741a92b6b5bd99fb104941c58ecd9`（321输入），以`.cargo/accepted-dependency-risks.json`及原风险决策文档的本日中文后继为机器身份/真实用户来源。原b0完整源码未复原已明确告知，不据旧小增量假设自动续期；本轮直接对当前完整来源复评，六项name/version/source/checksum/advisory/kind保持。

这覆盖上文各历史锁/consumer的CLI当前时态，不改变Framework/SDK独立合同，不扩大风险集合或以后迭代许可；scanner自然1与精确gate0必须分开保留，原六测试和actual/canonical两gate实际通过后才有本切片风险资格。后继本轮源增量须重新核暴露面、冻结并执行原精确gate；锁/身份/范围变化必须重新裁决。编译/测试/fmt、mainCI与原生验收门禁不变。

## 2026-10-29 F15当前CLI五项严格子集的候选绑定

本节只覆盖CLI旧3fb/d38f和较早7659候选的当前绑定时态，原人类“继续保留原六个依赖，完成本次修复和验证”的原话及失败保留，不称用户新批准五项。bincode1.3.3因具名终端入口/syntect闭包退役离开当前锁；剩余五项完整name/version/source/checksum/advisory/kind是原接受六项的严格子集，不接受新风险或以后自动续期。Framework/SDK独立合同不继承此项。

本候选只绑定CLI锁SHA256`399509eeb951c87d407ffd949c60ac4c5b7dcc460a189e078a25f8287f4e2a4f`（768包）、Root指定GUI3后consumer`d027ea4999a8bcbdc8d6262d4cfdd64f4669565135547e2b0e540e0baa01af9e`（273输入），原freeze SHA为`20dc7b2019f78f2bfd5a3b8fbfcfbbedabab8d34b29e6afb13a8e5a3194fcb96`（292构建来源＋14元数据），机器身份仍看CLI `.cargo/accepted-dependency-risks.json`。原human来源、完整321→273复查、此前两次test-only增量以及本次GUI3生产差异均见原风险决策本日后继和ADR0062。6a17→d027实际删除两处no-native成功早退，统一原publication校验与错误传播；源码复查没有新增依赖/native桥或原五风险完整身份，但它是production语义收紧，不能沿旧6a票直接续期。当前实际重算两读并精确绑定d027；后继非Rust文档索引不改变collector的判断也须用两读事实，不给再后来源码签票。正式采用和fresh actual/canonical门禁仍待Root＋唯一writer正常处理，GUI行为/source票不是风险gate。

checker要求当前固定五项完整warning集合，4/6/少项/重复/字段/settings/漏洞/yanked/扫描错误都阻断；原六方法保留并有缺warning和settings反控，scanner命令/URL/fetch/yanked/ignore不改。候选控制和source复评不代表正式actual/canonical门禁通过；原官方scanner自然1与最终精确gate结果继续分列。正式采用仅由唯一owner在reader安全点正常预检，必要Rust验证结束且source稳定后Root另排两原gate。任何source/lock/consumer漂移须具体复核，任何新风险/身份/范围扩大交Root，不自行续期。其它编译、fmt、文档、native、mainCI和发布门禁不变。


### 2026-10-29 当前绑定的真实门禁结果

上述d027/399509五项严格子集已由唯一CLI writer正式采用。原actual-lock和canonical-origin两次调用均保持默认fresh fetch、完整官方输出与自然scanner退出1；独立精确风险gate实际各退出0。两报告均为0漏洞、4项unmaintained及1项unsound，五完整身份与原接受集严格相等，数据库报告commit为`40f5be6fb12ed93fc591bf4ab23b7d793b3f2239`、1381条；Root已对原raw、原caller出口和当前输入逐项复核。原DB六份未跟踪RUSTSEC-0000草稿的存在已如实保留记录，未修改或忽略它们，未将scanner自然1改称零warning审计。

本段只将上节“候选/待正式采用和fresh gate”的本切点时态更新为已采用、已验证；不新增人类风险接受，不把风险标resolved，不续期未来source/lock/consumer变化。原human原话、全身份与暴露复评、真实失败、原six来源及各仓独立合同继续有效；Rust/文档/原生/全矩阵/SDK来源/mainCI和整体Goal仍分别验收。

### 2026-10-31 CLI 当前 f173 精确绑定的真实门禁结果

本节仅更新 CLI 当前绑定时态，保留原人类“继续保留原六个依赖，完成本次修复和验证（推荐）”、退役后五项严格子集及原失败；不新增风险接受，也不授未来来源自动续期。当前锁 SHA256 `399509eeb951c87d407ffd949c60ac4c5b7dcc460a189e078a25f8287f4e2a4f`（768 包）、原 collector `f17364a7e07685e35b90a40af4b70b5893ec60a300c3796aa058efb418e54aa1`（274 输入）及正式 policy `3144106beb2acb946ba313e0c12df4e378fcee6763c18ac59596a56047817294` 精确绑定，五项完整风险身份不变。原八项控制全部通过；默认 fresh actual-lock/canonical-origin 两次官方 scanner 均自然 1、零漏洞和恰五项已接受 warning，独立精确 gate／caller 各自然 0，DB 报告 `2295466c4e9df26647fd67d8fa1c705ac2fc7f81`／1395 条，原六份未跟踪草稿保持。具体原件与中文决定后继见 CLI 原 decision 及其本日 f173 执行回执。新 source/lock/身份/advisory/漏洞/warning/settings 漂移仍阻断，不增加 ignore、不关闭 fetch，不向 Framework／SDK 继承。本段不代替新决定字节的正常 Source／final、原生、性能、main CI 或完整 Goal 验收。

### 2026-10-31 CLI HookTest 单 cfg(test) 的 525f 精确绑定

本节仅记录 Root 已具体审定的唯一测试源码增量：相对已保存 f173／bc08，原274输入仅既有 extension_control/tests.rs 一项修改、新增删除零，生产三文件及其它输入不变。当前 consumer `525f19abeb161c7b118cee03c2e3bbdcd5344cf9f1bf0911509fb969b215f55a`、锁 `399509eeb951c87d407ffd949c60ac4c5b7dcc460a189e078a25f8287f4e2a4f`／768包、policy `e99f7641ec5fb8fe0eb7b792b73470cfa6eb3a827b207daf79bc79b6590c2ff2` 精确绑定。原八工具控制全部通过，默认 fresh actual-lock／canonical-origin 两次官方 scanner 自然1、零漏洞、恰五项原已接受 warning，独立精确 gate／caller 各自然0；DB `2295466c4e9df26647fd67d8fa1c705ac2fc7f81`／1395条与原六draft保护均有真实回执。原人类六项来源、五身份严格子集及全部旧失败保留，不新增风险、ignore、过滤或未来输入自动续期，不向 Framework／SDK 继承。新 Source／final、原生、性能、main CI 和整体 Goal 仍独立；完整原件及中文决定后继在CLI本次 hook-test-fixture-formal-integration-20261031-r01 风险执行目录。


### 2026-11-01 IM/cron 历史与前台续接呈现的当前精确风险绑定

本后继只记录 Root 已具体审定的源码修复和原合同下的实际绑定，不新增人类风险接受，不改旧 525f 及更早阶段的事实。CLI 原 collector 的 274 输入当前两读 `7441191402e2350ea32fdf72052c0a5f68c3ce0431f326608b37a3988b54bf74`，锁 `399509eeb951c87d407ffd949c60ac4c5b7dcc460a189e078a25f8287f4e2a4f`／768，policy `c1993eb7f64c36e81f18eec7768d08fb0045f16d0e74d11fcbcec5a10a5c0b9c`；机器 policy 仅 consumer 字段改变，原五完整风险身份和人类六项原话／退役后五项严格子集保持。八个既有 Rust 输入的具名增量及两审结论见当前风险决定；新增依赖／feature／GTK／glib 宏或通知 D-Bus 调用面为零。原八项控制实际自然 0，默认 fresh actual-lock 与 canonical-origin 官方 scanner 均自然 1、零漏洞、恰原五项 warning，独立精确 gate／caller 均自然 0，原 raw／FP／来源与失败保留。源码、锁、身份、warning 或 settings 再变仍需具体复核，不新增 ignore 或 no-fetch，不向 Framework／SDK 继承，也不替代 Rust／原生／main CI／完整 Goal 验收。


## 2026-11-03 async-executor 去 yank 的精确新锁授权

人类对 Root 原问题 `call_6ffdc346972249549e7c242af391e0b2`／question0 直接回答“允许采用最小修复（推荐）”，明确同意 async-executor 1.14.0 → 1.14.1 单包修复和原五项风险合同的新锁绑定。Root 精票 SHA256 为 `3e3d76e70001c9bf9d6d5552559cebac2718ee2b5a387bc8c3cbd4c8861ea44f`；本条只覆盖这一具体来源，不更改旧授权/失败事实，不预授未来锁或 consumer。

当前 CLI Cargo.lock SHA256 为 `d542c37ea3d32ca9a8064f0ef473fa3e2fd7175c0576c8e97d4564db09ed39e1`（768包）；仅 async-executor 的 version/checksum 改变，其余767个完整package表不变。原 collector 当前 consumer 实际两读仍为 `d5a9668f203ab76633df87eddb1fa4f111b78c30fb85a3599ec1d2477d71660c`（274输入）。`.cargo/accepted-dependency-risks.json` 仅改 lock_sha256，完整 SHA256 为 `f6a42b3ccf90ada2dc639b9999fc2bc70551c2e4f83cce00c2e87347bdde5950`；原五项完整风险身份、decision路径及其余policy字节不变，不接受第六项/yanked，不增ignore、过滤或no-fetch，不向Framework/SDK继承。

人类批准和正式采用不等于工程门禁通过。本正式切点原controls8/8自然0；fresh actual首轮/一次有界网络复试、fresh canonical均在原RustSec fetch阶段自然1、未输出有效审计JSON，当前fresh双gate0仍缺。候选两scanner的零漏洞/原五warning/零yanked结果、旧exact-policy两gate1、r04新yanked及历史网络失败全部保留，不改称正式新gate0。恢复后仍须原actual/canonical默认fresh扫描与精确gate，scanner自然1和独立gate0分列；任何新风险、身份、来源、settings或输入漂移仍阻断。完整事实与人类来源见原风险决定文档的本日后继。Rust、native、main CI、GUI和发布资格继续独立；本条不授NoRun或绕过资源窗口。


## 2026-11-03 正式 d542/f6/d5 的 fresh 双 gate 已取得

本条为前段fetch失败的时间后继，不改写旧失败或e804原件。Root在当前正式CLI锁 `d542c37ea3d32ca9a8064f0ef473fa3e2fd7175c0576c8e97d4564db09ed39e1`（768包）、policy `f6a42b3ccf90ada2dc639b9999fc2bc70551c2e4f83cce00c2e87347bdde5950`、原collector consumer `d5a9668f203ab76633df87eddb1fa4f111b78c30fb85a3599ec1d2477d71660c`（274输入）上取得新fresh actual/canonical exact gate和caller各自然0。两个原官方scanner自然1，DB263a4d951a0867d4bddc29dddd6d59427c78f9a7/1402，零漏洞、恰原五完整风险warning、零yanked、noFetch=false、ignore=[]；原URL/设置/预算/代理/工具未改。本线只复用Root同raw/receipt并核验完整身份，未重跑scans或8controls。

Root acceptance SHA256为 `0970aa37689ed74530cd4daef28130c5a7199fd1308f6ea1629d736d0364c22b`，完整原件及执行时间见原风险决定的本日后继。人类3e3d精确新锁授权保持充分，本双0只签当前锁/consumer/五身份；旧fetch1/空audit、r04新yanked、候选旧policy两gate1和静态PENDING包全保，不追成旧时通过。原五风险并未修复，scanner1不是零warning审计，不扩第六风险、ignore/过滤或未来输入自动续期，不向Framework/SDK继承。

正常Source/Final仅按两doc新bytes复核，globalClosure不宣称已查。当前仍无CLI Rust/NoRun/GUI/提交GO，SDK独占重型窗；后续publication RED→原684→实际后继consumer/fresh gate→GREEN仍须Root明确资源派窗，不改原tests087、预算或执行ID，也不改ADR0057 76d和原生产patch。


## 2026-11-03 publication 真实验证后的19ec精确来源

本条追加原publication流水线及test-only Clippy修复后的当前时态，不改写早先d5/77d资格、真实RED、Clippy101或任何fetch/yanked/旧policy失败。Root55c391先以真实publication RED为前提采用原684三生产文件，原collector实际两读77d/274、仅3输入变化后才机械绑定policy550675并取得新77d双fresh gate0；同原tests087行为GREEN、executor79/79和6原exact回归随后通过。原tests087 Clippy101因replace_box，按首个未知失败要求停报。

Root74650另行具名批准独审C0/I0/M0的原负控Box就地替换，构造器/identity/sequence/parent/payload/Result/断言/预算/场景不变，不加allow或skip；tests当前精SHA为 `4f495651c40e9b0e77ff56b9be28c9c98af74c60bedbc504625cdc13c31a4766`。原collector采用后实际两读恰 `19ecac5f16256d4141540f528ae1e9e3c604a77b7be7d42676d77dd1ffc31cc4`／274，仅tests一输入变化、无增删，policy仅consumer字段后继为 `b94bbfefeffa523df850299db7a32e5a4e9efa13594c214d52694ab58ce53e05`。锁保持人类3e3d精许的 `d542c37ea3d32ca9a8064f0ef473fa3e2fd7175c0576c8e97d4564db09ed39e1`／768包，原五完整风险及其它policy字节保持；这两个consumer后继来自Root具体Source复评，不是锁许可自动续未来来源。

19ec新cut原controls8/8自然0，fresh actual/canonical两gate和caller自然0；两个原scanner自然1、DB263a4d/1402、零漏洞、恰原五完整warning、零yanked、noFetch=false、ignore=[]。新NoRun自然0/W0/E0，features=[]、test opt0/debug0、j2/inc0与原frozen1.99/private RUSTUP保持，新实际程序2f99d595…取得两目标各exact1P和整个executor79P/0F/0I。六额外回归仅明确复用77d的各exact1P原件，不冒充19ec新程序执行。targeted lib/tests/no-default Clippy -Dwarnings及fmt write/check均自然0，格式化源码差量零；当前Source/Final按最终bytes另有回执，globalClosure不宣称已查。

当前仅具备受控合成Model经过原unattended/RunTurn/Driver/sink/shared log/strict FileStore history的Rust消费者资格；GUI/App/native/外部provider/R03/NodeFull/三语/mainCI/发布未重跑。原五风险未修复，scanner1不是零warning审计；不新增风险、ignore/过滤/no-fetch或跨仓继承，不预授其它源码/锁。程序/完整FP/u64/.d/raw先T外保全，reader0后仍等Root准确clean票；本writer不自行清target或stage/commit/push。

## 2026-11-13 Agent 数据库工具的实现范围

用户说明Agent通常连接测试库或不敏感库，允许复杂的事务原子性、未知提交和取消资源处理采用简单实现。数据库工具使用原生驱动事务与普通错误回执，不建设跨引擎原子性证明、五态提交状态机、操作日志/恰好一次协议或专用取消清算协议；失败写入不自动重放。只读工具与任务自有文件清理归属仍保持，Echo内部持久化/CAS/journal的合同不受此简化影响。本次方向不扩张任何精确依赖风险接受。


## 2026-11-13 当前 SQLite Goal 的新格式与写权

用户最新明确无需后向兼容、不迁移现有用户数据。当前实现仅考虑新格式下的完整功能、事务、幂等、重启恢复和备份；不建设旧数据采用、旧字段/旧摘要/旧序列化字节兼容、旧二进制兼容或长期双写。允许直接整理类型化checkpoint与当前公开契约，并同步当前消费者和示例；合理File/Memory后端的功能继续保留。JSON容器按规范化逻辑值计摘要，opaque/signature字符串或二进制原值保持，不转浮点损坏大整数。既有数据不被自动覆盖、重置或删除；本规则不扩大任何依赖风险、GUI、SDK pin或Git交付授权。

本Goal并行写权：第二位AI独占echo-agent/echo-state/src/journal/（含mod.rs、SQLite后端、必要接口与测试），第三位AI独占echo-agent-cli/web-frontend/中本任务相关文件；后端分页IPC AI独占echo-agent-cli/src/tauri/commands/conversations.rs、tool_executions.rs本任务逻辑及同目录分页/正文辅助模块与专属测试。TaskRuntime接入会话01a1d4da-ad83-7861-8acb-46e1d8423a73独占echo-agent-cli/echo-agent-app-core/src/tasks/task_runtime/本任务持久化、读模型和测试；主AI不写或格式化该目录。ChatEventLog/presentation会话01a1d507-52fb-75d1-a26c-a3ba4542047c独占echo-agent-cli/echo-agent-app-core/src/chat_event_log/及相关测试，Main保留其中原有WIP且不并写或格式化；主AI负责其它存储、联合保存、类型化恢复、数据库创建与默认装配、共享schema/owner、Cargo和锁、命令注册、设计计划及最终集成验收。主AI不并写上述保留范围，也不在并行期执行会改写它们的全仓格式化；验证使用独立target与约定的依赖源码冻结窗口。两位AI的任务仅在交付后统一验收，不以协调代替主线实现。

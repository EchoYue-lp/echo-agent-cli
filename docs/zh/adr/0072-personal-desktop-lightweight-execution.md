# ADR 0072：个人桌面轻量执行与应用数据备份

- 状态：用户已确认；实现与当前源码验收进行中（2026-11-17）。
- 范围：当前 Echo SQLite Goal；保留原 Goal 和五份活动计划，不创建替代任务。
- 取代：ADR 0071 及更早记录中的通用 Goal/Review/产物证明门禁、消费者就绪证明、全效果 exactly-once、精确复活旧调用和完整外部环境恢复要求。历史记录、失败与验证原件保留原切点。

## 决策

主 Agent 依据目标、已保存的真实工具与子调用结果判断工作是否完成。Todo 是工作安排，检查和 Review 是普通工具或子调用；不再要求通用 requirement/source pin、Review 输入/结果/head 封存或产物来源证明链。模型可能误判，用户可以回看结果并继续交流。未运行、失败、已中断、投递未知必须照实展示。

原执行路径直接保存 Run、ToolCall 和子调用的结果。界面、Trace 和异步事件投影负责观察与展示，其可用性或消费速度不决定原执行能否结束。保留原数据库、scope/generation、会话/窗口和生命周期绑定；缺必需 owner 在副作用前拒绝。Framework 通过中立宿主行为合同接入，不读取产品表，不从保活 guard 取服务。

直存覆盖规范化的策略结果，以及 steer/cancel 后明确未启动波次的合成结果；每次逻辑调用沿原出口保存一次，再交付结果。共用的中断事实 helper 不重复承担保存。已准入调用若缺少原结果，不从模型原参数猜测重写后的参数或物理终态，`ExecutionNotSettled` 仍不终结。

无输出 Guard 的调用直接保存 stdout/stderr/log 分块；配置 Guard 的调用不持久化或提前展示未经处理原始分块，只保存批准后的终态。分块持久化失败不取消或重试物理工具，仍保存真实终态，metadata 的 `stream_capture_complete=false` 明确详情不完整。它不改变工具 outcome 或分页页尾语义。

ToolCall 持久结果沿用可序列化的 canonical `ToolResult`；其中 `model_content` 是仅供当前模型对话使用的 rich projection，不进入 SQLite 或备份。例如 `view_image` 的 data URL 不作为历史 ToolCall 结果恢复，源图片按外部项目依赖处理。这不改变消息的 raw/approved 或 opaque/native 持久化合同。

SQLite 使用普通短事务，保留必要外键/唯一约束、内容去重与入口去重。不同外部效果不组成跨效果事务，不承诺所有效果 exactly-once，也不以通用操作 digest 重放作为默认执行前置。仍有独立用途的消息窗口 CAS、Framework DAG claim、记忆/文件版本和资源监督合同分别保留。

进程重启后已保存的消息、Todo 和结果可以读取；失去实际执行 owner 的旧运行标为已中断，以新 Run 接续。恢复不复活旧 future，也不自动重发效果未知的写入。活跃进程内取消仍等待工具/子进程实际退出，不能以 UI 关闭或结果入队代替物理 EOF。

默认备份一致 SQLite 快照、应用托管附件/工具输出和简单 manifest。外部项目、用户数据库与远程环境列为依赖，不承诺随默认包完整恢复。包内应用数据应在源路径不可用时恢复；坏数据库、格式错误和已声明包含却缺失/损坏的托管文件必须拒绝。恢复过程不执行模型、工具或投递，不重新签署历史 Goal/Review 证明。

恢复安装时完整检查不可变包，再以平台原子 no-replace 发布到新目标。安装后沿普通可写数据根打开，不比较旧快照 SHA/长度，不新增全量启动扫描；清单只解决历史引用的旧绝对路径，在读取历史托管文件时按需校验。普通 Todo 按同一数据库内的 conversation 共享跨 Run，当前 Run 仍核 scope/权限；稳定子会话 owner 与后来调用的 parent Run 分别保持真实来源。

已安装根再次备份时，保留原数据库/scope 清单中的包内文件及旧引用别名，并合并本根新增的托管文件。数据库生成当前一致快照，不复用旧数据库字节限制；旧文件缺失、损坏或映射冲突时拒绝发布。功能验收覆盖再次独立恢复后读取旧、新三类文件，且原源根、首个包和中间恢复根均不可用。

GUI、cron 和后台 Root 以 `conversation_id` 表达主会话，`agent_session_id` 填 `None`；该字段保留给真正子会话，继续工作时沿用稳定 session 并创建新 execution。失效且无消费者的 `get_progress_ledger` IPC 退出，普通 Run/Todo/调用查询继续提供进度，不恢复文件账本。

运行方式与调用关系分别表达：`conversation_turn / long_running` 不决定 Root/child。Root 按原捕获的 DB/scope、Run、会话、有限 Turn、消息和独立 execution 复用原 Root/HITL；child 核真实 admission/session/parent/lineage。不完整或不一致身份明确拒绝，不能从 Root 判断失败继续落入 child。原连续三轮无进展监督保留，接纳与 producer 绑定不算业务进展；剪裁历史前后当前指纹/计数一致，真实业务进展清零。

长 Run 在没有绑定 project environment、但持有原宿主资源时，仍沿既有严格项目准备合同生成本轮不可变上下文，使用原 Agent 文件/执行能力、捕获的 scope 根和产品说明根，注册到原 Turn registry。执行重建消息后由现有投影器重发，不能只依靠初始化消息残留。绑定 environment 的原路径和无宿主 embedding 保持，准备失败在首个模型请求前明确传播；不按进程 cwd 或当前 GUI 重选项目/数据库。

Echo 无应用 DAG，主模型直接组织普通工作。Framework 独立可选 DAG 及合理 File/InMemory/SQLite 能力保留。GUI、IM、cron 共用原运行装配；权限、角色、委派深度、HITL、消息、前后台、取消、历史预览、发送就绪、Fork/Side、删除及数据库工具保持各自合同。

## 验证与需求变更

旧严格协议测试按被取消的具体要求逐项记录退出或替代场景，不能通过增加 skip/ignore 或修改旧失败回执宣称通过。仍成立的权限、原生数据保真、必要去重、HITL、物理退出与性能断言继续验收。

测试场景对主执行、真实受控 Critic 与继承 child 完整装配。保原 named-owner guard、Critic 阈值/cache/校验并观测实际候选，原子保持 inherited client/model/已有 config.model 一致；固定模型角色、自定义 Critic 和生产严格匹配不放宽。测试传输接线遗漏不应通过关闭 Critic 或取消模型匹配校验处理。

先完成功能，再固定源码、feature/profile 和程序进行统一功能验收，最后在安静窗口运行原规模性能。保留 1k/10k/100k、5,292,436 字节与 5000 条真实 HTTP 混合载体及原预算。文档和局部静态检查不代表功能、性能、人工 GUI/Provider/手机/SDK Host/main CI 或 Git 交付通过。

## 执行依据

主工程 `docs/supreme/specs/2026-11-12T1749-SQLite会话存储与输出去重/` 下最新 `continuation-prompt.md`、`design.md`、`goal.md`、三个章节、`plans/delivery-map.md` 和原 plan_04/05/07/09/06 是当前执行依据。五份活动计划仍为 `ready`，历史计划身份与失败保留。

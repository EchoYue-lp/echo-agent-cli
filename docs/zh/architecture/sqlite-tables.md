# Echo SQLite 表结构与用途

Echo 从独立新数据根创建格式 11。全局库和工作区库使用同一应用 schema，各有 39 张普通表、1 张 FTS5 虚表和 5 张 FTS5 影子表。SQLite 另管理系统表和主键或唯一约束的自动索引。格式 10 由原版本读取，Framework 独立后端继续使用其公开存储合同。

## 当前查询与记录边界

2026-12-19 专项沿用下列格式 11 DDL，没有新增应用表或列。Run 列表、调度定位和恢复候选优先读取小摘要，原详情按需解码。运行残余状态、子调用身份和终态通知义务继续保存在 `echo_agent_task_record`，其中 `result_notice_v1` 与 Run 终态在同一事务写入。动态记录的身份和状态组合由应用入口校验，表级约束只覆盖通用主键、外键和字段形状。

调度定义通过 ID、定义代次和控制修订比较更新。通知绑定仍在应用配置中，尚无同库绑定表或持久 `binding_revision`，不能据此声明定义与通知配置原子提交。只读内容盘点覆盖已登记业务根及嵌套引用，遇到未知或损坏时阻断候选资格，当前没有生产清理入口。设计取舍、恢复和版本边界见 [ADR 0082](../adr/0082-architecture-boundaries.md)。

## 格式 11 的表结构

| 范围 | 当前表与合同 |
| --- | --- |
| 会话与消息 | `echo_agent_conversation` 持有会话 epoch、历史代次和消息 head，由更新时间和会话 ID 索引列表。`echo_agent_message` 持有会话内顺序、可见性、已接纳最终回复与来源。普通正文内联，大正文或工具参数使用内容池。raw 与 approved 在紧凑消息中共享相同块的内容，分别维护成员与位置。 |
| 模型窗口 | `echo_agent_runtime_scope`、`echo_agent_runtime_checkpoint`、`echo_agent_runtime_checkpoint_message` 保存作用域、带修订的 checkpoint 和有序消息成员。成员可以引用同一会话和 epoch 的消息。 |
| 公开 IM 内容 | `echo_agent_im_output` 按工作区、会话 epoch、根轮次、日志代次与正文身份保存渠道阶段内容。两个触发器随会话删除或 epoch 变更清理旧记录。投递状态继续由原投递表保存。 |
| 聊天与运行 | `chat_change`、`chat_control`、`chat_publication`、`chat_turn`、`chat_usage` 仍注册。发布见证继续服务完整历史及 Fork。任务、工具、记忆、调度、Trace 和领域审计表见应用 schema 注册。 |

创建、打开和备份使用同一格式定义。合成生产夹具的两代包和两代独立恢复包含相同 DDL，外键检查和完整性检查均通过。常驻表数量和流式写入收敛仍在实施。 [应用 schema 注册](../../../echo-agent-app-core/src/state/business_schema.rs) · [会话、消息和 IM 的 DDL](../../../echo-agent-app-core/src/state/transcript/mod.rs) · [窗口 DDL](../../../echo-agent-app-core/src/state/runtime/mod.rs)

以下逐表 DDL 保留格式 10 的历史切点。该版本的全局库和工作区库各有 52 张普通表、1 张 FTS5 虚表和 5 张 FTS5 辅助表。

## 一、所有表汇总

### 数据库范围

| 数据库 | 路径或入口 | 表范围 |
| --- | --- | --- |
| 全局状态库 | `<用户数据根>/state.sqlite`，默认用户数据根为 `~/.echo` | 具有 `global` 工作区身份的完整应用表集。 |
| 工作区状态库 | `WorkspaceLayout::state_dir(root)/state.sqlite` | 同一应用表集，每个库拥有自己的工作区身份、数据代次和内容引用。 |
| 独立 ChatEventLog 库 | 单独构造日志时使用 `<传入根>/state.sqlite` | User Core 四张基础表，加五张 `chat_*` 表。 |
| 独立投递库 | 单独构造本地投递后端时使用 `<传入根>/delivery.sqlite3` | User Core 四张基础表，加 `delivery` 与 `delivery_attempt`。 |

User Core 的四张基础表为 `database_metadata`、`memory_kv_head`、`content_blob`、`content_hash_window`。Framework Full 可选的通用 Journal 有六张独立组件表。Echo 完整应用表集使用 Core 加应用注册表。Agent 工具自建库及用户连接的 SQLite、MySQL、PostgreSQL 由各自业务定义表结构。[独立日志构造](../../../echo-agent-app-core/src/chat_event_log/journal.rs) · [独立投递构造](../../../echo-agent-app-core/src/agent_router/delivery_authority.rs)

### 数据库身份、内容与附件

| 表名 | 功能 |
| --- | --- |
| [echo_agent_database_metadata](#echo_agent_database_metadata) | 单行保存数据库 ID、作用域类型、格式号、产品数据代次与工作区 ID，供开库和恢复校验。 |
| [echo_agent_content_blob](#echo_agent_content_blob) | 原始字节、编码、字节数和 SHA-256。按编码、摘要、大小查找候选，核同字节后复用同库内容。 |
| [echo_agent_content_hash_window](#echo_agent_content_hash_window) | 对大于 64 KiB 的正文，以 `content_id + window_index` 保存窗口长度与摘要。 |
| [echo_agent_external_asset](#echo_agent_external_asset) | 数据库之外的附件或产物身份、定位信息及完整性描述。 |
| [echo_agent_message_asset_ref](#echo_agent_message_asset_ref) | 消息版本和外部资源的关联，供附件读取和引用保留。 |

### 会话、消息与展示来源

| 表名 | 功能 |
| --- | --- |
| [echo_agent_conversation](#echo_agent_conversation) | 会话 ID、标题、摘要、时间、历史代次与压缩边界。列表按更新时间查询。 |
| [echo_agent_message](#echo_agent_message) | 会话里的持久化消息行。按 `conversation_id + canonical_ordinal` 唯一排序，关联正文、附件、工具结果和原生版本。 |
| [echo_agent_message_version](#echo_agent_message_version) | 不可变消息版本，保存角色、消息摘要、模型响应、推理、执行状态的内容引用及 raw/approved 的存在标记。 |
| [echo_agent_message_tool_call](#echo_agent_message_tool_call) | 按消息版本和位置保存结构化工具调用、小头部及参数引用。 |
| [echo_agent_message_block_ref](#echo_agent_message_block_ref) | 按消息版本、`raw/approved` 和位置关联输出块，保留两个视图的原顺序。 |
| [echo_agent_model_output_source](#echo_agent_model_output_source) | 原模型请求、块、供应商及坐标，用来关联输出来源。 |
| [echo_agent_output_delta](#echo_agent_output_delta) | 按来源和序号保存原生输出块、正文或推理引用。 |
| [echo_agent_metadata_node](#echo_agent_metadata_node) | 按路径保存扩展元数据结构与值引用，支持点查和有界子节点读取。 |
| [echo_agent_conversation_projection](#echo_agent_conversation_projection) | 会话正文当前 epoch、revision、生命周期与保留下界，供保存、删除及历史快照校验。 |
| [echo_agent_transcript_projection_ordinal](#echo_agent_transcript_projection_ordinal) | 保存会话代次、投影代次、序号和原消息行的映射与摘要，支撑追加校验及冲突检测。 |
| [echo_agent_transcript_projection_receipt](#echo_agent_transcript_projection_receipt) | 保存已应用正文批次的操作 ID、摘要与原回执，供原保存路径核对重试。 |
| [echo_agent_managed_import_locator](#echo_agent_managed_import_locator) | Fork、Side 等导入的原定位和代次事实，供目标会话恢复校验。 |
| [echo_agent_managed_conversation_delete_receipt](#echo_agent_managed_conversation_delete_receipt) | Framework 已结算的会话删除或退休回执。 |
| [echo_agent_conversation_delete_operation](#echo_agent_conversation_delete_operation) | Echo 聚合删除的原操作和已执行步骤，供继续处理删除未结算部分。 |
| [echo_agent_conversation_handoff](#echo_agent_conversation_handoff) | 跨工作区交接的源、目标、代次与阶段，供交接续接。 |
| [echo_agent_conversation_visibility](#echo_agent_conversation_visibility) | 归档标记、可见性代次及交接引用。 |
| [echo_agent_internal_turn_receipt](#echo_agent_internal_turn_receipt) | 内部 Agent 输入的投递标记、初始位置、摘要与结算。 |
| [echo_agent_internal_turn_message](#echo_agent_internal_turn_message) | 内部输入关联的消息行，供历史页判定消息可见性。 |
| [echo_agent_chat_turn](#echo_agent_chat_turn) | 每轮的工作区、会话、根轮次、状态和负载引用。 |
| [echo_agent_chat_control](#echo_agent_chat_control) | 同一会话中的输入、HITL、命令及展示定位记录。按类别、状态和位置读取其中的活动。 |
| [echo_agent_chat_publication](#echo_agent_chat_publication) | 原始事件来源、展示或接纳选择及修订，按工作区、会话和 publication key 读取。 |
| [echo_agent_chat_change](#echo_agent_chat_change) | 会话内按位置排序的变化事件和负载引用，供订阅补读、历史活动和覆盖检查。 |
| [echo_agent_chat_usage](#echo_agent_chat_usage) | 每个原轮次的模型调用和用量事实，按 `turn_id + usage_id` 读取。 |

### 运行恢复、任务与工具

| 表名 | 功能 |
| --- | --- |
| [echo_agent_runtime_state_authorities](#echo_agent_runtime_state_authorities) | scopes 的运行归属及退休记录，供运行窗口定位与代次校验。 |
| [echo_agent_runtime_state_versions](#echo_agent_runtime_state_versions) | 每个 runtime state 的当前版本、回合代次、CAS 和正文保存确认。 |
| [echo_agent_agent_checkpoints](#echo_agent_agent_checkpoints) | 当前检查点头部，含修订号、技能、工作目录、正文游标与待处理保存引用。 |
| [echo_agent_checkpoint_message_ref](#echo_agent_checkpoint_message_ref) | 按 `runtime_state_id + position` 保存模型窗口的消息版本引用。 |
| [echo_agent_task_run](#echo_agent_task_run) | 应用的轻量 Run、工作区、会话、状态和目标内容引用。 |
| [echo_agent_task_record](#echo_agent_task_record) | 按 Run、记录种类和 ID 保存要求、产物、子调用、结果等明细。 |
| [echo_agent_work_todo](#echo_agent_work_todo) | 会话范围内的普通 Todo，后续 Run 可读取并继续更新。 |
| [echo_agent_task_operation_receipt](#echo_agent_task_operation_receipt) | 当前 TaskRuntime 使用的操作结果回执，供原入口查询和必要去重。 |
| [echo_agent_tool_execution](#echo_agent_tool_execution) | 工具的执行身份、会话、Run、状态与详情引用。按执行 ID 查摘要，按 `detail_ref` 查详情。 |
| [echo_agent_tool_output_chunk](#echo_agent_tool_output_chunk) | 按工具详情、输出种类和位置保存分块引用，支持 stdout、错误、结构化结果和调用详情续读。 |
| [echo_agent_trace_run](#echo_agent_trace_run) | 原执行轨迹的运行头部、父 Run、状态、时间与摘要。 |
| [echo_agent_trace_event](#echo_agent_trace_event) | 按轨迹 Run 和位置保存模型、工具等观察事件及原负载。 |

### 协作、投递与调度

| 表名 | 功能 |
| --- | --- |
| [echo_agent_agent_inbox_target](#echo_agent_agent_inbox_target) | 当前可寻址的 Agent 输入目标，用于路由及冷开发现。 |
| [echo_agent_agent_group](#echo_agent_agent_group) | Agent 组身份、名称和成员载荷，供协作与 Side Conversation 关联。 |
| [echo_agent_delivery](#echo_agent_delivery) | 原投递身份、输入或输出载荷引用和当前交付状态。 |
| [echo_agent_delivery_attempt](#echo_agent_delivery_attempt) | 每次独立投递尝试、阶段及结果，关联原投递。 |
| [echo_agent_schedule](#echo_agent_schedule) | 定时任务定义、启用及退休状态、下次触发时间。 |
| [echo_agent_schedule_occurrence](#echo_agent_schedule_occurrence) | 一次调度触发的身份、状态与原投递关联。 |

### 记忆与演进

| 表名 | 功能 |
| --- | --- |
| [echo_agent_memory_kv_head](#echo_agent_memory_kv_head) | 每个记忆键的语义代次、当前 presence 和变更 tip，包含退休键。 |
| [echo_agent_memory_kv](#echo_agent_memory_kv) | 按命名空间和键保存当前记忆值的内容引用及查询所需元数据。 |
| [echo_agent_evidence_candidate](#echo_agent_evidence_candidate) | 自我演进或审查的候选及当前处置，关联原证据。 |
| [echo_agent_review_operation](#echo_agent_review_operation) | 审查操作的当前状态、结果及内容引用。 |
| [echo_agent_mutation_operation](#echo_agent_mutation_operation) | 记忆或技能等演进变更的准备状态与实际结果。 |
| [echo_agent_change_entry](#echo_agent_change_entry) | 演进操作产生的分条变更历史，供查看和原回退路径引用。 |
| [echo_agent_memory_kv_fts](#echo_agent_memory_kv_fts) | 从当前记忆建立的 FTS5 关键词查询索引。 |
| [echo_agent_memory_kv_fts_config](#echo_agent_memory_kv_fts_config) | FTS5 生成的配置和格式状态。 |
| [echo_agent_memory_kv_fts_content](#echo_agent_memory_kv_fts_content) | FTS5 生成的索引输入行内容。 |
| [echo_agent_memory_kv_fts_data](#echo_agent_memory_kv_fts_data) | FTS5 生成的倒排分段及内部索引数据。 |
| [echo_agent_memory_kv_fts_docsize](#echo_agent_memory_kv_fts_docsize) | FTS5 生成的行级各列词元数量。 |
| [echo_agent_memory_kv_fts_idx](#echo_agent_memory_kv_fts_idx) | FTS5 生成的倒排分段定位索引。 |

## 二、表结构详情

建表 SQL 列出 SQLite 保存的定义及显式索引、触发器。字段表的「NOT NULL」列对应 SQLite 声明标志，「PK」表示主键列及其在复合主键中的顺序。实际默认值、外键、唯一约束和 CHECK 约束见 SQL。FTS5 辅助表的结构由 SQLite 生成。

### 数据库身份、内容与附件的表

#### `echo_agent_database_metadata`

单行保存数据库 ID、作用域类型、格式号、产品数据代次与工作区 ID，供开库和恢复校验。

建表源码位于 Framework 的 `echo-agent/echo-state/src/sqlite/schema.rs`。

```sql
CREATE TABLE echo_agent_database_metadata (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    database_id TEXT NOT NULL UNIQUE,
    database_kind TEXT NOT NULL CHECK (database_kind IN ('workspace', 'user')),
    format_version INTEGER NOT NULL CHECK (format_version > 0),
    product_data_generation TEXT NOT NULL,
    workspace_id TEXT,
    created_at TEXT NOT NULL,
    CHECK ((database_kind = 'workspace' AND workspace_id IS NOT NULL)
        OR (database_kind = 'user' AND workspace_id IS NULL))
);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `singleton` | `INTEGER` | — | 1 | — | 固定为 1 的数据库元数据行主键 |
| `database_id` | `TEXT` | 是 | — | — | 物理 SQLite 库的唯一身份 |
| `database_kind` | `TEXT` | 是 | — | — | scope 类型，取 workspace 或 user |
| `format_version` | `INTEGER` | 是 | — | — | 数据库格式版本 |
| `product_data_generation` | `TEXT` | 是 | — | — | 产品数据代次 |
| `workspace_id` | `TEXT` | — | — | — | 工作区身份，user 类型为空 |
| `created_at` | `TEXT` | 是 | — | — | 数据库初始化时间 |

[返回汇总](#一所有表汇总)

#### `echo_agent_content_blob`

原始字节、编码、字节数和 SHA-256。按编码、摘要、大小查找候选，核同字节后复用同库内容。

建表源码位于 Framework 的 `echo-agent/echo-state/src/sqlite/schema.rs`。

```sql
CREATE TABLE echo_agent_content_blob (
    content_id TEXT PRIMARY KEY,
    codec TEXT NOT NULL,
    payload BLOB NOT NULL,
    byte_length INTEGER NOT NULL CHECK (byte_length >= 0),
    sha256 BLOB NOT NULL CHECK (length(sha256) = 32),
    CHECK (byte_length = length(payload))
);

CREATE INDEX idx_content_dedup ON echo_agent_content_blob(codec, sha256, byte_length);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `content_id` | `TEXT` | — | 1 | — | 不可变内容引用 ID |
| `codec` | `TEXT` | 是 | — | — | 内容编码类型 |
| `payload` | `BLOB` | 是 | — | — | 原始内容字节 |
| `byte_length` | `INTEGER` | 是 | — | — | 原始字节数 |
| `sha256` | `BLOB` | 是 | — | — | 全量内容的 32 字节 SHA-256 |

[返回汇总](#一所有表汇总)

#### `echo_agent_content_hash_window`

对大于 64 KiB 的正文，以 `content_id + window_index` 保存窗口长度与摘要。

建表源码位于 Framework 的 `echo-agent/echo-state/src/sqlite/schema.rs`。

```sql
CREATE TABLE echo_agent_content_hash_window (
    content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id) ON DELETE CASCADE,
    window_index INTEGER NOT NULL CHECK (window_index >= 0),
    byte_length INTEGER NOT NULL CHECK (byte_length BETWEEN 1 AND 65536),
    sha256 BLOB NOT NULL CHECK (length(sha256) = 32),
    PRIMARY KEY (content_id, window_index)
);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `content_id` | `TEXT` | 是 | 1 | — | 原内容的引用 |
| `window_index` | `INTEGER` | 是 | 2 | — | 内容窗口从零起的序号 |
| `byte_length` | `INTEGER` | 是 | — | — | 该窗口的字节数 |
| `sha256` | `BLOB` | 是 | — | — | 该窗口的 32 字节 SHA-256 |

[返回汇总](#一所有表汇总)

#### `echo_agent_external_asset`

数据库之外的附件或产物身份、定位信息及完整性描述。

建表源码位于 Framework 的 `echo-agent/echo-state/src/sqlite/schema.rs`。

```sql
CREATE TABLE echo_agent_external_asset (
    asset_id TEXT PRIMARY KEY,
    relative_path TEXT NOT NULL,
    sha256 BLOB NOT NULL CHECK (length(sha256) = 32),
    byte_length INTEGER NOT NULL CHECK (byte_length >= 0),
    mime_type TEXT,
    ownership_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    created_at TEXT NOT NULL
);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `asset_id` | `TEXT` | — | 1 | — | 外部文件或附件的资产身份 |
| `relative_path` | `TEXT` | 是 | — | — | 资产相对原归属根的路径 |
| `sha256` | `BLOB` | 是 | — | — | 资产原文件摘要 |
| `byte_length` | `INTEGER` | 是 | — | — | 文件字节数 |
| `mime_type` | `TEXT` | — | — | — | 已知媒体类型 |
| `ownership_content_id` | `TEXT` | 是 | — | — | 资产归属描述的内容引用 |
| `created_at` | `TEXT` | 是 | — | — | 资产登记时间 |

[返回汇总](#一所有表汇总)

#### `echo_agent_message_asset_ref`

消息版本和外部资源的关联，供附件读取和引用保留。

建表源码位于 Framework 的 `echo-agent/echo-state/src/sqlite/schema.rs`。

```sql
CREATE TABLE echo_agent_message_asset_ref (
    version_id TEXT NOT NULL REFERENCES echo_agent_message_version(version_id),
    position INTEGER NOT NULL CHECK (position >= 0),
    asset_id TEXT NOT NULL REFERENCES echo_agent_external_asset(asset_id),
    PRIMARY KEY (version_id, position)
);

CREATE INDEX idx_message_asset ON echo_agent_message_asset_ref(asset_id);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `version_id` | `TEXT` | 是 | 1 | — | 关联的消息版本 |
| `position` | `INTEGER` | 是 | 2 | — | 资源在该消息版本中的顺序 |
| `asset_id` | `TEXT` | 是 | — | — | 关联的外部资产 |

[返回汇总](#一所有表汇总)

#### `echo_agent_conversation`

会话 ID、标题、摘要、时间、历史代次与压缩边界。列表按更新时间查询。

建表源码位于 Framework 的 `echo-agent/echo-state/src/sqlite/schema.rs`。

```sql
CREATE TABLE echo_agent_conversation (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    conversation_id TEXT NOT NULL UNIQUE,
    user_id TEXT NOT NULL DEFAULT 'default',
    agent_type TEXT,
    title TEXT,
    summary TEXT,
    history_generation TEXT NOT NULL DEFAULT (lower(hex(randomblob(16)))),
    compressed_before_id INTEGER,
    created_at TEXT NOT NULL DEFAULT (datetime('now','localtime')),
    updated_at TEXT NOT NULL DEFAULT (datetime('now','localtime'))
);

CREATE INDEX idx_conv_updated ON echo_agent_conversation(updated_at DESC, conversation_id DESC);

CREATE INDEX idx_conv_user ON echo_agent_conversation(user_id);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `id` | `INTEGER` | — | 1 | — | 数据库内部会话行号 |
| `conversation_id` | `TEXT` | 是 | — | — | 应用使用的稳定会话身份 |
| `user_id` | `TEXT` | 是 | — | `'default'` | 会话所属用户 |
| `agent_type` | `TEXT` | — | — | — | 可选 Agent 类别 |
| `title` | `TEXT` | — | — | — | 会话标题 |
| `summary` | `TEXT` | — | — | — | 会话摘要 |
| `history_generation` | `TEXT` | 是 | — | `lower(hex(randomblob(16)))` | 用于判定历史快照是否失效的代次 |
| `compressed_before_id` | `INTEGER` | — | — | — | 已压缩历史的边界消息 ID |
| `created_at` | `TEXT` | 是 | — | `datetime('now','localtime')` | 创建时间 |
| `updated_at` | `TEXT` | 是 | — | `datetime('now','localtime')` | 最近更新时间 |

[返回汇总](#一所有表汇总)

#### `echo_agent_message`

会话里的持久化消息行。按 `conversation_id + canonical_ordinal` 唯一排序，关联正文、附件、工具结果和原生版本。

建表源码位于 Framework 的 `echo-agent/echo-state/src/sqlite/schema.rs`。

```sql
CREATE TABLE echo_agent_message (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    conversation_id TEXT NOT NULL REFERENCES echo_agent_conversation(conversation_id) ON DELETE CASCADE,
    canonical_ordinal INTEGER NOT NULL CHECK (typeof(canonical_ordinal)='integer' AND canonical_ordinal>=0),
    role TEXT NOT NULL,
    content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    attachments_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    tool_calls_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    tool_result_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    native_version_id TEXT REFERENCES echo_agent_message_version(version_id),
    native_envelope_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    display_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    internal_display INTEGER NOT NULL DEFAULT 0 CHECK (internal_display IN (0, 1)),
    created_at TEXT NOT NULL,
    UNIQUE (id, conversation_id)
);

CREATE UNIQUE INDEX idx_message_canonical ON echo_agent_message(conversation_id,canonical_ordinal);

CREATE INDEX idx_msg_conv ON echo_agent_message(conversation_id, id);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `id` | `INTEGER` | — | 1 | — | 数据库内部消息行号 |
| `conversation_id` | `TEXT` | 是 | — | — | 所属会话 |
| `canonical_ordinal` | `INTEGER` | 是 | — | — | 消息在该会话内的规范顺序 |
| `role` | `TEXT` | 是 | — | — | 消息角色 |
| `content_id` | `TEXT` | — | — | — | 消息正文内容引用 |
| `attachments_content_id` | `TEXT` | — | — | — | 附件和附带元数据的内容引用 |
| `tool_calls_content_id` | `TEXT` | — | — | — | 兼容工具调用字段的内容引用 |
| `tool_result_content_id` | `TEXT` | — | — | — | 工具结果字段的内容引用 |
| `native_version_id` | `TEXT` | — | — | — | 原生消息版本引用 |
| `native_envelope_content_id` | `TEXT` | — | — | — | 原生版本之外的持久化封装内容引用 |
| `display_content_id` | `TEXT` | — | — | — | 兼容消息的显示正文引用，可与原正文共享同一内容 |
| `internal_display` | `INTEGER` | 是 | — | 0 | 兼容消息的内部可见性标记 |
| `created_at` | `TEXT` | 是 | — | — | 消息写入时间 |

[返回汇总](#一所有表汇总)

#### `echo_agent_message_version`

不可变消息版本，保存角色、消息摘要、模型响应、推理、执行状态的内容引用及 raw/approved 的存在标记。

建表源码位于 Framework 的 `echo-agent/echo-state/src/sqlite/schema.rs`。

```sql
CREATE TABLE echo_agent_message_version (
    version_id TEXT PRIMARY KEY,
    message_digest BLOB NOT NULL CHECK (length(message_digest) = 32),
    role TEXT NOT NULL,
    content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    tool_calls_count INTEGER CHECK (tool_calls_count >= 0),
    participant_name TEXT,
    tool_call_id TEXT,
    tool_result_is_error INTEGER CHECK (tool_result_is_error IN (0, 1)),
    provider_response_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    provider_response_coordinates_id TEXT REFERENCES echo_agent_content_blob(content_id),
    reasoning_text_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    reasoning_blocks_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    execution_status_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    execution_coordinates_id TEXT REFERENCES echo_agent_content_blob(content_id),
    raw_blocks_present INTEGER NOT NULL CHECK (raw_blocks_present IN (0, 1)),
    approved_blocks_present INTEGER NOT NULL CHECK (approved_blocks_present IN (0, 1)),
    origin_version_id TEXT REFERENCES echo_agent_message_version(version_id),
    created_at TEXT NOT NULL,
    CHECK ((execution_status_content_id IS NULL) = (execution_coordinates_id IS NULL)),
    CHECK ((provider_response_content_id IS NULL) = (provider_response_coordinates_id IS NULL))
);

CREATE INDEX idx_message_version_digest ON echo_agent_message_version(message_digest);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `version_id` | `TEXT` | — | 1 | — | 不可变消息版本 ID |
| `message_digest` | `BLOB` | 是 | — | — | 规范化消息摘要 |
| `role` | `TEXT` | 是 | — | — | 原消息角色 |
| `content_id` | `TEXT` | — | — | — | 原消息正文引用 |
| `tool_calls_count` | `INTEGER` | — | — | — | 工具调用个数，NULL 表示原字段缺省，0 表示显式空数组 |
| `participant_name` | `TEXT` | — | — | — | 原消息可选参与者名称 |
| `tool_call_id` | `TEXT` | — | — | — | 工具结果关联的原调用 ID |
| `tool_result_is_error` | `INTEGER` | — | — | — | 工具结果错误标记，NULL 表示原字段缺省 |
| `provider_response_content_id` | `TEXT` | — | — | — | 原供应商响应观察的内容引用 |
| `provider_response_coordinates_id` | `TEXT` | — | — | — | 供应商响应定位字段的内容引用 |
| `reasoning_text_content_id` | `TEXT` | — | — | — | 推理文本引用 |
| `reasoning_blocks_content_id` | `TEXT` | — | — | — | 结构化推理块引用 |
| `execution_status_content_id` | `TEXT` | — | — | — | 原运行状态观察的内容引用 |
| `execution_coordinates_id` | `TEXT` | — | — | — | 运行状态定位字段的内容引用 |
| `raw_blocks_present` | `INTEGER` | 是 | — | — | 是否存在原始块字段，含显式空集合 |
| `approved_blocks_present` | `INTEGER` | 是 | — | — | 是否存在已批准块字段，含显式空集合 |
| `origin_version_id` | `TEXT` | — | — | — | 可选来源消息版本 |
| `created_at` | `TEXT` | 是 | — | — | 版本写入时间 |

[返回汇总](#一所有表汇总)

#### `echo_agent_message_tool_call`

按消息版本和位置保存结构化工具调用、小头部及参数引用。

建表源码位于 Framework 的 `echo-agent/echo-state/src/sqlite/schema.rs`。

```sql
CREATE TABLE echo_agent_message_tool_call (
    version_id TEXT NOT NULL REFERENCES echo_agent_message_version(version_id) ON DELETE CASCADE,
    position INTEGER NOT NULL CHECK (position >= 0),
    call_id TEXT NOT NULL,
    call_type TEXT NOT NULL,
    function_name TEXT NOT NULL,
    arguments_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    arguments_canonical_sha256 BLOB CHECK (arguments_canonical_sha256 IS NULL OR length(arguments_canonical_sha256) = 32),
    provider_source_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    provider_source_coordinates_id TEXT REFERENCES echo_agent_content_blob(content_id),
    PRIMARY KEY (version_id, position),
    CHECK ((provider_source_content_id IS NULL) = (provider_source_coordinates_id IS NULL))
);

CREATE TRIGGER validate_tool_call_presence BEFORE INSERT ON echo_agent_message_tool_call
BEGIN
    SELECT CASE WHEN NOT EXISTS (
        SELECT 1 FROM echo_agent_message_version v WHERE v.version_id = NEW.version_id
        AND v.tool_calls_count IS NOT NULL AND NEW.position < v.tool_calls_count
    ) THEN RAISE(ABORT, 'tool call header conflicts with count/presence') END;
END;
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `version_id` | `TEXT` | 是 | 1 | — | 调用所属消息版本 |
| `position` | `INTEGER` | 是 | 2 | — | 工具调用在原数组中的位置 |
| `call_id` | `TEXT` | 是 | — | — | 供应商或运行时原调用 ID |
| `call_type` | `TEXT` | 是 | — | — | 原调用类型 |
| `function_name` | `TEXT` | 是 | — | — | 原函数名称 |
| `arguments_content_id` | `TEXT` | 是 | — | — | 原参数内容引用 |
| `arguments_canonical_sha256` | `BLOB` | — | — | — | 参数规范化后的摘要 |
| `provider_source_content_id` | `TEXT` | — | — | — | 原供应商坐标对象引用 |
| `provider_source_coordinates_id` | `TEXT` | — | — | — | 供应商调用定位字段的内容引用 |

[返回汇总](#一所有表汇总)

#### `echo_agent_message_block_ref`

按消息版本、`raw/approved` 和位置关联输出块，保留两个视图的原顺序。

建表源码位于 Framework 的 `echo-agent/echo-state/src/sqlite/schema.rs`。

```sql
CREATE TABLE echo_agent_message_block_ref (
    version_id TEXT NOT NULL REFERENCES echo_agent_message_version(version_id),
    view_kind TEXT NOT NULL CHECK (view_kind IN ('raw', 'approved')),
    position INTEGER NOT NULL CHECK (position >= 0),
    delta_id TEXT NOT NULL REFERENCES echo_agent_output_delta(delta_id),
    PRIMARY KEY (version_id, view_kind, position)
);

CREATE INDEX idx_block_ref_delta ON echo_agent_message_block_ref(delta_id);

CREATE TRIGGER validate_block_ref_presence BEFORE INSERT ON echo_agent_message_block_ref
BEGIN
    SELECT CASE WHEN NOT EXISTS (
        SELECT 1 FROM echo_agent_message_version v WHERE v.version_id = NEW.version_id
        AND ((NEW.view_kind = 'raw' AND v.raw_blocks_present = 1)
          OR (NEW.view_kind = 'approved' AND v.approved_blocks_present = 1))
    ) THEN RAISE(ABORT, 'block reference conflicts with presence') END;
END;
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `version_id` | `TEXT` | 是 | 1 | — | 所属消息版本 |
| `view_kind` | `TEXT` | 是 | 2 | — | 消息视图，取 raw 或 approved |
| `position` | `INTEGER` | 是 | 3 | — | 输出块在该视图内的位置 |
| `delta_id` | `TEXT` | 是 | — | — | 关联的原输出块 |

[返回汇总](#一所有表汇总)

#### `echo_agent_model_output_source`

原模型请求、块、供应商及坐标，用来关联输出来源。

建表源码位于 Framework 的 `echo-agent/echo-state/src/sqlite/schema.rs`。

```sql
CREATE TABLE echo_agent_model_output_source (
    source_id TEXT PRIMARY KEY,
    request_id TEXT NOT NULL,
    block_id TEXT NOT NULL,
    provider TEXT,
    native_source_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    native_source_coordinates_id TEXT REFERENCES echo_agent_content_blob(content_id),
    CHECK ((native_source_content_id IS NULL) = (native_source_coordinates_id IS NULL))
);

CREATE INDEX idx_output_source_request ON echo_agent_model_output_source(request_id, block_id);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `source_id` | `TEXT` | — | 1 | — | 原始来源摘要构成的 ID |
| `request_id` | `TEXT` | 是 | — | — | 原请求 ID |
| `block_id` | `TEXT` | 是 | — | — | 原输出块 ID |
| `provider` | `TEXT` | — | — | — | 已知供应商 |
| `native_source_content_id` | `TEXT` | — | — | — | 完整原生来源内容引用 |
| `native_source_coordinates_id` | `TEXT` | — | — | — | 来源定位字段的内容引用 |

[返回汇总](#一所有表汇总)

#### `echo_agent_output_delta`

按来源和序号保存原生输出块、正文或推理引用。

建表源码位于 Framework 的 `echo-agent/echo-state/src/sqlite/schema.rs`。

```sql
CREATE TABLE echo_agent_output_delta (
    delta_id TEXT PRIMARY KEY,
    source_id TEXT NOT NULL REFERENCES echo_agent_model_output_source(source_id),
    sequence BLOB NOT NULL CHECK (typeof(sequence) = 'blob' AND length(sequence) = 8),
    phase TEXT NOT NULL CHECK (phase IN
        ('reasoning', 'commentary', 'partial_answer', 'final_answer', 'unknown')),
    delta_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    complete INTEGER NOT NULL CHECK (complete IN (0, 1)),
    reasoning_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    record_digest BLOB NOT NULL CHECK (length(record_digest) = 32),
    canonical_publication_digest BLOB NOT NULL CHECK (length(canonical_publication_digest) = 32),
    transformed_from_delta_id TEXT REFERENCES echo_agent_output_delta(delta_id)
);

CREATE INDEX idx_delta_dedup ON echo_agent_output_delta(source_id, sequence, record_digest);

CREATE INDEX idx_delta_source_order ON echo_agent_output_delta(source_id, sequence);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `delta_id` | `TEXT` | — | 1 | — | 输出记录 ID |
| `source_id` | `TEXT` | 是 | — | — | 所属模型输出源 |
| `sequence` | `BLOB` | 是 | — | — | 原输出源内的序号 |
| `phase` | `TEXT` | 是 | — | — | 原输出阶段 |
| `delta_content_id` | `TEXT` | 是 | — | — | 输出正文内容引用 |
| `complete` | `INTEGER` | 是 | — | — | 该输出记录携带的块完成标记 |
| `reasoning_content_id` | `TEXT` | — | — | — | 推理原值引用 |
| `record_digest` | `BLOB` | 是 | — | — | 持久化输出记录的摘要 |
| `canonical_publication_digest` | `BLOB` | 是 | — | — | 原发布语义的规范摘要 |
| `transformed_from_delta_id` | `TEXT` | — | — | — | 变换前的输出记录 ID |

[返回汇总](#一所有表汇总)

#### `echo_agent_metadata_node`

按路径保存扩展元数据结构与值引用，支持点查和有界子节点读取。

建表源码位于 Framework 的 `echo-agent/echo-state/src/sqlite/schema.rs`。

```sql
CREATE TABLE echo_agent_metadata_node (
    root_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id) ON DELETE CASCADE,
    node_key BLOB NOT NULL CHECK (length(node_key) = 32),
    path TEXT NOT NULL,
    parent_key BLOB CHECK (length(parent_key) = 32),
    position INTEGER NOT NULL CHECK (position >= 0),
    item_name TEXT,
    node_kind TEXT NOT NULL CHECK (node_kind IN ('object','array','json','text','native','projection')),
    child_count INTEGER CHECK (child_count >= 0),
    value_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    logical_pointer TEXT,
    PRIMARY KEY (root_content_id, node_key),
    UNIQUE (root_content_id, path),
    UNIQUE (root_content_id, parent_key, position),
    FOREIGN KEY (root_content_id, parent_key) REFERENCES echo_agent_metadata_node(root_content_id, node_key),
    CHECK ((path = '') = (parent_key IS NULL)),
    CHECK ((node_kind IN ('object','array')) = (child_count IS NOT NULL)),
    CHECK ((node_kind IN ('json','text')) = (value_content_id IS NOT NULL)),
    CHECK ((node_kind IN ('native','projection')) = (logical_pointer IS NOT NULL))
);

CREATE INDEX idx_metadata_value_locator
    ON echo_agent_metadata_node(path, value_content_id, root_content_id);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `root_content_id` | `TEXT` | 是 | 1 | — | 扩展元数据对应的根内容引用 |
| `node_key` | `BLOB` | 是 | 2 | — | 根内节点的查找键 |
| `path` | `TEXT` | 是 | — | — | 节点的 JSON Pointer 路径 |
| `parent_key` | `BLOB` | — | — | — | 父节点键，根节点为空 |
| `position` | `INTEGER` | 是 | — | — | 节点在同级中的有序位置 |
| `item_name` | `TEXT` | — | — | — | 对象属性名等可选节点名称 |
| `node_kind` | `TEXT` | 是 | — | — | 对象、数组、标量或逻辑引用的类型 |
| `child_count` | `INTEGER` | — | — | — | 容器子节点数 |
| `value_content_id` | `TEXT` | — | — | — | 文本或 JSON 标量值引用 |
| `logical_pointer` | `TEXT` | — | — | — | 指向原生或投影字段的逻辑定位 |

[返回汇总](#一所有表汇总)

#### `echo_agent_conversation_projection`

会话正文当前 epoch、revision、生命周期与保留下界，供保存、删除及历史快照校验。

建表源码位于 Framework 的 `echo-agent/echo-state/src/sqlite/schema.rs`。

```sql
CREATE TABLE echo_agent_conversation_projection (
    conversation_id TEXT PRIMARY KEY REFERENCES echo_agent_conversation(conversation_id) ON DELETE CASCADE,
    epoch INTEGER NOT NULL CHECK (epoch > 0),
    revision INTEGER NOT NULL CHECK (revision > 0),
    lifecycle TEXT NOT NULL CHECK (lifecycle IN ('live', 'deleted')),
    retention_floor_epoch INTEGER NOT NULL CHECK (retention_floor_epoch >= 0),
    CHECK (retention_floor_epoch <= epoch)
);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `conversation_id` | `TEXT` | — | 1 | — | 所属会话 |
| `epoch` | `INTEGER` | 是 | — | — | 当前写入和恢复使用的会话代次 |
| `revision` | `INTEGER` | 是 | — | — | 当前正文投影修订号 |
| `lifecycle` | `TEXT` | 是 | — | — | live 或 deleted 生命周期状态 |
| `retention_floor_epoch` | `INTEGER` | 是 | — | — | 该会话保留边界的最低代次 |

[返回汇总](#一所有表汇总)

#### `echo_agent_transcript_projection_ordinal`

保存会话代次、投影代次、序号和原消息行的映射与摘要，支撑追加校验及冲突检测。

建表源码位于 Framework 的 `echo-agent/echo-state/src/sqlite/schema.rs`。

```sql
CREATE TABLE echo_agent_transcript_projection_ordinal (
    conversation_id TEXT NOT NULL REFERENCES echo_agent_conversation(conversation_id) ON DELETE CASCADE,
    generation_id TEXT NOT NULL,
    epoch INTEGER NOT NULL CHECK (epoch > 0),
    ordinal INTEGER NOT NULL CHECK (ordinal >= 0),
    digest TEXT NOT NULL,
    message_id INTEGER,
    PRIMARY KEY (conversation_id, generation_id, ordinal),
    FOREIGN KEY (message_id, conversation_id) REFERENCES echo_agent_message(id, conversation_id)
);

CREATE INDEX idx_projection_ordinal_message ON echo_agent_transcript_projection_ordinal(message_id);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `conversation_id` | `TEXT` | 是 | 1 | — | 所属会话 |
| `generation_id` | `TEXT` | 是 | 2 | — | 写入该位置的正文投影代次 |
| `epoch` | `INTEGER` | 是 | — | — | 位置记录的会话代次 |
| `ordinal` | `INTEGER` | 是 | 3 | — | 该代次内的规范消息位置 |
| `digest` | `TEXT` | 是 | — | — | 该位置写入内容的摘要 |
| `message_id` | `INTEGER` | — | — | — | 关联原消息行，退休时可解除关联 |

[返回汇总](#一所有表汇总)

#### `echo_agent_transcript_projection_receipt`

保存已应用正文批次的操作 ID、摘要与原回执，供原保存路径核对重试。

建表源码位于 Framework 的 `echo-agent/echo-state/src/sqlite/schema.rs`。

```sql
CREATE TABLE echo_agent_transcript_projection_receipt (
    operation_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL REFERENCES echo_agent_conversation(conversation_id) ON DELETE CASCADE,
    epoch INTEGER NOT NULL CHECK (epoch > 0),
    payload_digest TEXT NOT NULL,
    receipt_json TEXT NOT NULL,
    PRIMARY KEY (conversation_id, operation_id)
);

CREATE INDEX idx_projection_receipt_owner
    ON echo_agent_transcript_projection_receipt(conversation_id, epoch);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `operation_id` | `TEXT` | 是 | 2 | — | 正文投影操作 ID |
| `conversation_id` | `TEXT` | 是 | 1 | — | 操作所属会话 |
| `epoch` | `INTEGER` | 是 | — | — | 操作所属会话代次 |
| `payload_digest` | `TEXT` | 是 | — | — | 正文投影请求的摘要 |
| `receipt_json` | `TEXT` | 是 | — | — | 已执行操作的结构化回执 |

[返回汇总](#一所有表汇总)

#### `echo_agent_managed_import_locator`

Fork、Side 等导入的原定位和代次事实，供目标会话恢复校验。

建表源码位于 Framework 的 `echo-agent/echo-state/src/sqlite/schema.rs`。

```sql
CREATE TABLE echo_agent_managed_import_locator (
    conversation_id TEXT PRIMARY KEY REFERENCES echo_agent_conversation(conversation_id) ON DELETE CASCADE,
    locator_json TEXT NOT NULL
);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `conversation_id` | `TEXT` | — | 1 | — | 导入后的会话 |
| `locator_json` | `TEXT` | 是 | — | — | 当前托管导入的原定位和代次事实 |

[返回汇总](#一所有表汇总)

#### `echo_agent_managed_conversation_delete_receipt`

Framework 已结算的会话删除或退休回执。

建表源码位于 Framework 的 `echo-agent/echo-state/src/sqlite/schema.rs`。

```sql
CREATE TABLE echo_agent_managed_conversation_delete_receipt (
    operation_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL REFERENCES echo_agent_conversation(conversation_id) ON DELETE CASCADE,
    deleted_epoch INTEGER NOT NULL CHECK (deleted_epoch > 0),
    payload_digest TEXT NOT NULL,
    receipt_json TEXT NOT NULL,
    PRIMARY KEY (conversation_id, operation_id)
);

CREATE INDEX idx_managed_delete_epoch
    ON echo_agent_managed_conversation_delete_receipt(conversation_id, deleted_epoch);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `operation_id` | `TEXT` | 是 | 2 | — | 删除操作 ID |
| `conversation_id` | `TEXT` | 是 | 1 | — | 已删除会话的身份 |
| `deleted_epoch` | `INTEGER` | 是 | — | — | 已结算删除对应的会话代次 |
| `payload_digest` | `TEXT` | 是 | — | — | 删除请求摘要 |
| `receipt_json` | `TEXT` | 是 | — | — | 原删除结果回执 |

[返回汇总](#一所有表汇总)

#### `echo_agent_conversation_delete_operation`

Echo 聚合删除的原操作和已执行步骤，供继续处理删除未结算部分。

[建表源码](../../../echo-agent-app-core/src/conversation_deletion.rs)

```sql
CREATE TABLE echo_agent_conversation_delete_operation (
    scope_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    record_key TEXT NOT NULL,
    schema_version INTEGER NOT NULL,
    created_at BLOB NOT NULL CHECK (typeof(created_at) = 'blob' AND length(created_at) = 8),
    completed_steps_json TEXT NOT NULL,
    managed_delete_json TEXT,
    PRIMARY KEY (scope_id, conversation_id),
    UNIQUE (scope_id, record_key)
);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `scope_id` | `TEXT` | 是 | 1 | — | 原删除作用域 |
| `conversation_id` | `TEXT` | 是 | 2 | — | 删除请求目标会话 |
| `record_key` | `TEXT` | 是 | — | — | 该作用域内用于区分操作的稳定键 |
| `schema_version` | `INTEGER` | 是 | — | — | 删除协调记录的格式号 |
| `created_at` | `BLOB` | 是 | — | — | 删除操作接纳时间 |
| `completed_steps_json` | `TEXT` | 是 | — | — | 已完成的清理步骤 |
| `managed_delete_json` | `TEXT` | — | — | — | 原托管删除请求或协调数据 |

[返回汇总](#一所有表汇总)

#### `echo_agent_conversation_handoff`

跨工作区交接的源、目标、代次与阶段，供交接续接。

[建表源码](../../../echo-agent-app-core/src/state/sqlite.rs)

```sql
CREATE TABLE echo_agent_conversation_handoff (
    operation_id TEXT PRIMARY KEY,
    source_workspace_id TEXT NOT NULL,
    destination_workspace_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    source_database_id TEXT NOT NULL,
    destination_database_id TEXT NOT NULL,
    source_epoch BLOB NOT NULL CHECK (typeof(source_epoch) = 'blob' AND length(source_epoch) = 8),
    phase TEXT NOT NULL CHECK (phase IN ('prepared', 'target_imported', 'source_retired')),
    completed INTEGER NOT NULL CHECK (completed IN (0, 1)),
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    CHECK (completed = 0 OR phase = 'source_retired')
);

CREATE INDEX idx_handoff_destination ON echo_agent_conversation_handoff(destination_workspace_id, conversation_id, completed);

CREATE INDEX idx_handoff_pending ON echo_agent_conversation_handoff(completed, operation_id);

CREATE INDEX idx_handoff_source ON echo_agent_conversation_handoff(source_workspace_id, conversation_id, completed);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `operation_id` | `TEXT` | — | 1 | — | 交接操作身份 |
| `source_workspace_id` | `TEXT` | 是 | — | — | 来源工作区 |
| `destination_workspace_id` | `TEXT` | 是 | — | — | 目标工作区 |
| `conversation_id` | `TEXT` | 是 | — | — | 被交接的会话 |
| `source_database_id` | `TEXT` | 是 | — | — | 来源物理库 ID |
| `destination_database_id` | `TEXT` | 是 | — | — | 目标物理库 ID |
| `source_epoch` | `BLOB` | 是 | — | — | 来源会话代次 |
| `phase` | `TEXT` | 是 | — | — | 交接当前阶段 |
| `completed` | `INTEGER` | 是 | — | — | 交接是否结算 |
| `payload_content_id` | `TEXT` | 是 | — | — | 原交接负载引用 |

[返回汇总](#一所有表汇总)

#### `echo_agent_conversation_visibility`

归档标记、可见性代次及交接引用。

[建表源码](../../../echo-agent-app-core/src/state/sqlite.rs)

```sql
CREATE TABLE echo_agent_conversation_visibility (
    conversation_id TEXT PRIMARY KEY REFERENCES echo_agent_conversation(conversation_id) ON DELETE CASCADE,
    archived INTEGER NOT NULL CHECK (archived IN (0, 1)),
    epoch BLOB CHECK (epoch IS NULL OR (typeof(epoch) = 'blob' AND length(epoch) = 8)),
    transfer_content_id TEXT REFERENCES echo_agent_content_blob(content_id)
);

CREATE INDEX idx_visibility_archived ON echo_agent_conversation_visibility(archived, conversation_id);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `conversation_id` | `TEXT` | — | 1 | — | 所属会话 |
| `archived` | `INTEGER` | 是 | — | — | 是否归档 |
| `epoch` | `BLOB` | — | — | — | 可见性记录适用的会话代次 |
| `transfer_content_id` | `TEXT` | — | — | — | 原交接或可见性转移信息的内容引用 |

[返回汇总](#一所有表汇总)

#### `echo_agent_internal_turn_receipt`

内部 Agent 输入的投递标记、初始位置、摘要与结算。

[建表源码](../../../echo-agent-app-core/src/state/sqlite.rs)

```sql
CREATE TABLE echo_agent_internal_turn_receipt (
    conversation_id TEXT NOT NULL REFERENCES echo_agent_conversation_visibility(conversation_id) ON DELETE CASCADE,
    epoch BLOB NOT NULL CHECK (typeof(epoch) = 'blob' AND length(epoch) = 8),
    delivery_id TEXT NOT NULL,
    start_index BLOB CHECK (start_index IS NULL OR (typeof(start_index) = 'blob' AND length(start_index) = 8)),
    instruction_digest TEXT,
    settled INTEGER NOT NULL CHECK (settled IN (0, 1)),
    PRIMARY KEY (conversation_id, epoch, delivery_id),
    CHECK (settled = 1 OR (start_index IS NOT NULL AND instruction_digest IS NOT NULL))
);

CREATE INDEX idx_internal_turn_pending ON echo_agent_internal_turn_receipt(conversation_id, epoch, settled, delivery_id);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `conversation_id` | `TEXT` | 是 | 1 | — | 内部输入的目标会话 |
| `epoch` | `BLOB` | 是 | 2 | — | 接纳时的目标会话代次 |
| `delivery_id` | `TEXT` | 是 | 3 | — | 内部输入的原投递身份 |
| `start_index` | `BLOB` | — | — | — | 内部输入相关消息的起始位置 |
| `instruction_digest` | `TEXT` | — | — | — | 内部指令内容摘要 |
| `settled` | `INTEGER` | 是 | — | — | 该输入关联记录是否已结算 |

[返回汇总](#一所有表汇总)

#### `echo_agent_internal_turn_message`

内部输入关联的消息行，供历史页判定消息可见性。

[建表源码](../../../echo-agent-app-core/src/state/sqlite.rs)

```sql
CREATE TABLE echo_agent_internal_turn_message (
    conversation_id TEXT NOT NULL,
    epoch BLOB NOT NULL CHECK (typeof(epoch) = 'blob' AND length(epoch) = 8),
    delivery_id TEXT NOT NULL,
    message_id INTEGER NOT NULL CHECK (message_id > 0),
    PRIMARY KEY (conversation_id, epoch, delivery_id, message_id),
    FOREIGN KEY (conversation_id, epoch, delivery_id)
        REFERENCES echo_agent_internal_turn_receipt(conversation_id, epoch, delivery_id) ON DELETE CASCADE,
    FOREIGN KEY (message_id, conversation_id)
        REFERENCES echo_agent_message(id, conversation_id) ON DELETE CASCADE
);

CREATE INDEX idx_internal_turn_page ON echo_agent_internal_turn_message(conversation_id, epoch, message_id);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `conversation_id` | `TEXT` | 是 | 1 | — | 内部消息的目标会话 |
| `epoch` | `BLOB` | 是 | 2 | — | 内部输入所属代次 |
| `delivery_id` | `TEXT` | 是 | 3 | — | 对应的内部输入回执 |
| `message_id` | `INTEGER` | 是 | 4 | — | 关联的持久化消息行 |

[返回汇总](#一所有表汇总)

#### `echo_agent_chat_turn`

每轮的工作区、会话、根轮次、状态和负载引用。

[建表源码](../../../echo-agent-app-core/src/chat_event_log/chat_event_store.rs)

```sql
CREATE TABLE echo_agent_chat_turn (
    turn_id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    conversation_epoch BLOB NOT NULL CHECK (typeof(conversation_epoch) = 'blob' AND length(conversation_epoch) = 8),
    root_turn_id TEXT NOT NULL,
    status TEXT NOT NULL,
    revision BLOB NOT NULL CHECK (typeof(revision) = 'blob' AND length(revision) = 8),
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX idx_chat_turn_conversation ON echo_agent_chat_turn(workspace_id, conversation_id, created_at, turn_id);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `turn_id` | `TEXT` | — | 1 | — | 原聊天轮次身份 |
| `workspace_id` | `TEXT` | 是 | — | — | 轮次所属工作区 |
| `conversation_id` | `TEXT` | 是 | — | — | 轮次所属会话 |
| `conversation_epoch` | `BLOB` | 是 | — | — | 轮次接纳时的会话代次 |
| `root_turn_id` | `TEXT` | 是 | — | — | 该轮归属的根轮次 |
| `status` | `TEXT` | 是 | — | — | 轮次当前状态 |
| `revision` | `BLOB` | 是 | — | — | 轮次当前修订号 |
| `payload_content_id` | `TEXT` | 是 | — | — | 轮次负载引用 |
| `created_at` | `TEXT` | 是 | — | — | 创建时间 |
| `updated_at` | `TEXT` | 是 | — | — | 状态更新时间 |

[返回汇总](#一所有表汇总)

#### `echo_agent_chat_control`

同一会话中的输入、HITL、命令及展示定位记录。按类别、状态和位置读取其中的活动。

[建表源码](../../../echo-agent-app-core/src/chat_event_log/chat_event_store.rs)

```sql
CREATE TABLE echo_agent_chat_control (
    workspace_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    control_id TEXT NOT NULL,
    turn_id TEXT REFERENCES echo_agent_chat_turn(turn_id),
    control_kind TEXT NOT NULL,
    status TEXT NOT NULL,
    revision BLOB NOT NULL CHECK (typeof(revision) = 'blob' AND length(revision) = 8),
    position BLOB CHECK (position IS NULL OR (typeof(position) = 'blob' AND length(position) = 8)),
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    activity_body_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    PRIMARY KEY (workspace_id, conversation_id, control_id)
);

CREATE INDEX idx_chat_control_active_scope ON echo_agent_chat_control(control_kind, status, workspace_id, conversation_id, control_id);

CREATE INDEX idx_chat_control_pending ON echo_agent_chat_control(workspace_id, conversation_id, control_kind, status, position, control_id);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `workspace_id` | `TEXT` | 是 | 1 | — | 控制记录所属工作区 |
| `conversation_id` | `TEXT` | 是 | 2 | — | 控制记录所属会话 |
| `control_id` | `TEXT` | 是 | 3 | — | 会话内的控制或定位键 |
| `turn_id` | `TEXT` | — | — | — | 可选关联轮次 |
| `control_kind` | `TEXT` | 是 | — | — | 输入、HITL 或展示等控制类型 |
| `status` | `TEXT` | 是 | — | — | 类型对应的当前状态或查询分区值 |
| `revision` | `BLOB` | 是 | — | — | 控制记录修订号 |
| `position` | `BLOB` | — | — | — | 用于有序读取的可选位置 |
| `payload_content_id` | `TEXT` | 是 | — | — | 控制记录负载引用 |
| `activity_body_content_id` | `TEXT` | — | — | — | 普通工具调用活动正文的直接外键 |

[返回汇总](#一所有表汇总)

#### `echo_agent_chat_publication`

原始事件来源、展示或接纳选择及修订，按工作区、会话和 publication key 读取。

[建表源码](../../../echo-agent-app-core/src/chat_event_log/chat_event_store.rs)

```sql
CREATE TABLE echo_agent_chat_publication (
    workspace_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    publication_key TEXT NOT NULL,
    turn_id TEXT REFERENCES echo_agent_chat_turn(turn_id),
    source_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    selection_present INTEGER NOT NULL CHECK (selection_present IN (0, 1)),
    selection_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    revision BLOB NOT NULL CHECK (typeof(revision) = 'blob' AND length(revision) = 8),
    CHECK (selection_present = 1 OR selection_content_id IS NULL),
    PRIMARY KEY (workspace_id, conversation_id, publication_key)
);

```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `workspace_id` | `TEXT` | 是 | 1 | — | 发布所属工作区 |
| `conversation_id` | `TEXT` | 是 | 2 | — | 发布所属会话 |
| `publication_key` | `TEXT` | 是 | 3 | — | 会话内的发布来源定位键 |
| `turn_id` | `TEXT` | — | — | — | 可选关联轮次 |
| `source_content_id` | `TEXT` | 是 | — | — | 原始来源内容引用 |
| `selection_present` | `INTEGER` | 是 | — | — | 是否存在原选择记录 |
| `selection_content_id` | `TEXT` | — | — | — | 原选择的内容引用 |
| `revision` | `BLOB` | 是 | — | — | 发布记录修订号 |

[返回汇总](#一所有表汇总)

#### `echo_agent_chat_change`

会话内按位置排序的变化事件和负载引用，供订阅补读、历史活动和覆盖检查。

[建表源码](../../../echo-agent-app-core/src/chat_event_log/chat_event_store.rs)

```sql
CREATE TABLE echo_agent_chat_change (
    workspace_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    change_id TEXT NOT NULL,
    position BLOB NOT NULL CHECK (typeof(position) = 'blob' AND length(position) = 8),
    change_kind TEXT NOT NULL,
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    created_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, conversation_id, change_id),
    UNIQUE (workspace_id, conversation_id, position)
);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `workspace_id` | `TEXT` | 是 | 1 | — | 变化所属工作区 |
| `conversation_id` | `TEXT` | 是 | 2 | — | 变化所属会话 |
| `change_id` | `TEXT` | 是 | 3 | — | 会话内变化记录身份 |
| `position` | `BLOB` | 是 | — | — | 会话内唯一变化位置 |
| `change_kind` | `TEXT` | 是 | — | — | 变化事件类别 |
| `payload_content_id` | `TEXT` | 是 | — | — | 原变化负载引用 |
| `created_at` | `TEXT` | 是 | — | — | 事件记录时间 |

[返回汇总](#一所有表汇总)

#### `echo_agent_chat_usage`

每个原轮次的模型调用和用量事实，按 `turn_id + usage_id` 读取。

[建表源码](../../../echo-agent-app-core/src/chat_event_log/chat_event_store.rs)

```sql
CREATE TABLE echo_agent_chat_usage (
    turn_id TEXT NOT NULL REFERENCES echo_agent_chat_turn(turn_id),
    usage_id TEXT NOT NULL,
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    PRIMARY KEY (turn_id, usage_id)
);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `turn_id` | `TEXT` | 是 | 1 | — | 事实所属轮次 |
| `usage_id` | `TEXT` | 是 | 2 | — | 该轮内的用量事实身份 |
| `payload_content_id` | `TEXT` | 是 | — | — | 用量或模型调用观察负载引用 |

[返回汇总](#一所有表汇总)

### 运行恢复、任务与工具的表

#### `echo_agent_runtime_state_authorities`

scopes 的运行归属及退休记录，供运行窗口定位与代次校验。

建表源码位于 Framework 的 `echo-agent/echo-state/src/sqlite/schema.rs`。

```sql
CREATE TABLE echo_agent_runtime_state_authorities (
    scope_id TEXT PRIMARY KEY,
    authority_json TEXT NOT NULL,
    current_retirement_json TEXT,
    completed_retirements_json TEXT NOT NULL
);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `scope_id` | `TEXT` | — | 1 | — | 原运行作用域 ID |
| `authority_json` | `TEXT` | 是 | — | — | 作用域当前归属与版本事实 |
| `current_retirement_json` | `TEXT` | — | — | — | 当前代次的可选退休记录 |
| `completed_retirements_json` | `TEXT` | 是 | — | — | 已结算的退休记录 |

[返回汇总](#一所有表汇总)

#### `echo_agent_runtime_state_versions`

每个 runtime state 的当前版本、回合代次、CAS 和正文保存确认。

建表源码位于 Framework 的 `echo-agent/echo-state/src/sqlite/schema.rs`。

```sql
CREATE TABLE echo_agent_runtime_state_versions (
    runtime_state_id TEXT PRIMARY KEY,
    scope_id TEXT NOT NULL REFERENCES echo_agent_runtime_state_authorities(scope_id),
    state_version_json TEXT NOT NULL,
    state_revision BLOB NOT NULL
        CHECK (typeof(state_revision) = 'blob' AND length(state_revision) = 8),
    conversation_epoch INTEGER CHECK (conversation_epoch > 0),
    scope_revision TEXT NOT NULL,
    scope_lifecycle_json TEXT NOT NULL,
    cas_expected_state_version_json TEXT,
    cas_expected_scope_revision TEXT,
    transcript_ack_proof_json TEXT
);

CREATE INDEX idx_runtime_state_versions_scope ON echo_agent_runtime_state_versions(scope_id, runtime_state_id);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `runtime_state_id` | `TEXT` | — | 1 | — | 运行状态实例 ID |
| `scope_id` | `TEXT` | 是 | — | — | 该实例的原作用域 |
| `state_version_json` | `TEXT` | 是 | — | — | 运行状态版本信息 |
| `state_revision` | `BLOB` | 是 | — | — | 运行状态修订号 |
| `conversation_epoch` | `INTEGER` | — | — | — | 关联会话的代次 |
| `scope_revision` | `TEXT` | 是 | — | — | 原作用域修订标记 |
| `scope_lifecycle_json` | `TEXT` | 是 | — | — | 作用域生命周期信息 |
| `cas_expected_state_version_json` | `TEXT` | — | — | — | 条件写入期望的运行状态版本 |
| `cas_expected_scope_revision` | `TEXT` | — | — | — | 条件写入期望的作用域修订 |
| `transcript_ack_proof_json` | `TEXT` | — | — | — | 原会话正文保存确认信息 |

[返回汇总](#一所有表汇总)

#### `echo_agent_agent_checkpoints`

当前检查点头部，含修订号、技能、工作目录、正文游标与待处理保存引用。

建表源码位于 Framework 的 `echo-agent/echo-state/src/sqlite/schema.rs`。

```sql
CREATE TABLE echo_agent_agent_checkpoints (
    conversation_id TEXT PRIMARY KEY REFERENCES echo_agent_runtime_state_versions(runtime_state_id) ON DELETE CASCADE,
    checkpoint_revision BLOB NOT NULL
        CHECK (typeof(checkpoint_revision) = 'blob' AND length(checkpoint_revision) = 8),
    payload_schema_version INTEGER NOT NULL CHECK (payload_schema_version > 0),
    active_skills_json TEXT NOT NULL,
    blocked_reason TEXT,
    working_dir TEXT,
    transcript_cursor_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    pending_projection_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    timestamp TEXT NOT NULL
);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `conversation_id` | `TEXT` | — | 1 | — | 检查点使用的运行状态 ID，外键指向 runtime_state_id |
| `checkpoint_revision` | `BLOB` | 是 | — | — | 检查点修订号 |
| `payload_schema_version` | `INTEGER` | 是 | — | — | 检查点负载格式版本 |
| `active_skills_json` | `TEXT` | 是 | — | — | 窗口的有效技能 |
| `blocked_reason` | `TEXT` | — | — | — | 可选阻塞原因 |
| `working_dir` | `TEXT` | — | — | — | 捕获的工作目录 |
| `transcript_cursor_content_id` | `TEXT` | — | — | — | 原正文游标内容引用 |
| `pending_projection_content_id` | `TEXT` | — | — | — | 待处理正文写入引用 |
| `timestamp` | `TEXT` | 是 | — | — | 检查点保存时间 |

[返回汇总](#一所有表汇总)

#### `echo_agent_checkpoint_message_ref`

按 `runtime_state_id + position` 保存模型窗口的消息版本引用。

建表源码位于 Framework 的 `echo-agent/echo-state/src/sqlite/schema.rs`。

```sql
CREATE TABLE echo_agent_checkpoint_message_ref (
    runtime_state_id TEXT NOT NULL REFERENCES echo_agent_agent_checkpoints(conversation_id) ON DELETE CASCADE,
    position INTEGER NOT NULL CHECK (position >= 0),
    version_id TEXT NOT NULL REFERENCES echo_agent_message_version(version_id),
    PRIMARY KEY (runtime_state_id, position)
);

CREATE INDEX idx_checkpoint_ref_version ON echo_agent_checkpoint_message_ref(version_id);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `runtime_state_id` | `TEXT` | 是 | 1 | — | 模型窗口所属检查点 |
| `position` | `INTEGER` | 是 | 2 | — | 消息版本在检查点窗口中的位置 |
| `version_id` | `TEXT` | 是 | — | — | 引用的不可变消息版本 |

[返回汇总](#一所有表汇总)

#### `echo_agent_task_run`

应用的轻量 Run、工作区、会话、状态和目标内容引用。

[建表源码](../../../echo-agent-app-core/src/tasks/task_runtime/business_tables/mod.rs)

```sql
CREATE TABLE echo_agent_task_run (
    run_id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    status TEXT NOT NULL,
    visible_in_task_ui INTEGER NOT NULL CHECK (visible_in_task_ui IN (0, 1)),
    revision BLOB NOT NULL CHECK (typeof(revision) = 'blob' AND length(revision) = 8),
    goal_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    goal_revision BLOB NOT NULL CHECK (typeof(goal_revision) = 'blob' AND length(goal_revision) = 8),
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX idx_task_run_conversation ON echo_agent_task_run(conversation_id, created_at DESC, run_id DESC);

CREATE INDEX idx_task_run_list ON echo_agent_task_run(visible_in_task_ui, created_at DESC, run_id DESC);

CREATE INDEX idx_task_run_status ON echo_agent_task_run(visible_in_task_ui, status, created_at DESC, run_id DESC);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `run_id` | `TEXT` | — | 1 | — | 应用运行身份 |
| `workspace_id` | `TEXT` | 是 | — | — | 所属工作区 |
| `conversation_id` | `TEXT` | 是 | — | — | 所属会话 |
| `status` | `TEXT` | 是 | — | — | 当前运行状态 |
| `visible_in_task_ui` | `INTEGER` | 是 | — | — | 任务历史是否展示该运行 |
| `revision` | `BLOB` | 是 | — | — | 运行修订号 |
| `goal_content_id` | `TEXT` | 是 | — | — | 目标内容引用 |
| `goal_revision` | `BLOB` | 是 | — | — | 目标修订号 |
| `payload_content_id` | `TEXT` | 是 | — | — | 运行其余状态的内容引用 |
| `created_at` | `TEXT` | 是 | — | — | 创建时间 |
| `updated_at` | `TEXT` | 是 | — | — | 最近更新时间 |

[返回汇总](#一所有表汇总)

#### `echo_agent_task_record`

按 Run、记录种类和 ID 保存要求、产物、子调用、结果等明细。

[建表源码](../../../echo-agent-app-core/src/tasks/task_runtime/business_tables/mod.rs)

```sql
CREATE TABLE echo_agent_task_record (
    run_id TEXT NOT NULL REFERENCES echo_agent_task_run(run_id) ON DELETE CASCADE,
    record_kind TEXT NOT NULL,
    record_id TEXT NOT NULL,
    status TEXT,
    position BLOB NOT NULL CHECK (typeof(position) = 'blob' AND length(position) = 8),
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    PRIMARY KEY (run_id, record_kind, record_id)
);

CREATE INDEX idx_task_record_identity ON echo_agent_task_record(record_kind, record_id, run_id);

CREATE INDEX idx_task_record_page ON echo_agent_task_record(run_id, record_kind, position, record_id);

CREATE INDEX idx_task_record_pending ON echo_agent_task_record(record_kind, status, run_id, record_id);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `run_id` | `TEXT` | 是 | 1 | — | 明细所属运行 |
| `record_kind` | `TEXT` | 是 | 2 | — | 明细类型 |
| `record_id` | `TEXT` | 是 | 3 | — | 该运行同类型下的明细身份 |
| `status` | `TEXT` | — | — | — | 该明细的可选状态 |
| `position` | `BLOB` | 是 | — | — | 同类明细定位和排序使用的位置 |
| `payload_content_id` | `TEXT` | 是 | — | — | 明细数据引用 |

[返回汇总](#一所有表汇总)

#### `echo_agent_work_todo`

会话范围内的普通 Todo，后续 Run 可读取并继续更新。

[建表源码](../../../echo-agent-app-core/src/tasks/task_runtime/business_tables/mod.rs)

```sql
CREATE TABLE echo_agent_work_todo (
    conversation_id TEXT NOT NULL,
    todo_id TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('pending','in_progress','completed')),
    revision BLOB NOT NULL CHECK (typeof(revision) = 'blob' AND length(revision) = 8),
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    updated_at TEXT NOT NULL,
    PRIMARY KEY (conversation_id, todo_id)
);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `conversation_id` | `TEXT` | 是 | 1 | — | 待办归属会话 |
| `todo_id` | `TEXT` | 是 | 2 | — | 会话内待办身份 |
| `status` | `TEXT` | 是 | — | — | 当前待办状态 |
| `revision` | `BLOB` | 是 | — | — | 待办修订号 |
| `payload_content_id` | `TEXT` | 是 | — | — | 待办描述等详情引用 |
| `updated_at` | `TEXT` | 是 | — | — | 状态更新时间 |

[返回汇总](#一所有表汇总)

#### `echo_agent_task_operation_receipt`

当前 TaskRuntime 使用的操作结果回执，供原入口查询和必要去重。

[建表源码](../../../echo-agent-app-core/src/tasks/task_runtime/business_tables/mod.rs)

```sql
CREATE TABLE echo_agent_task_operation_receipt (
    run_id TEXT NOT NULL REFERENCES echo_agent_task_run(run_id) ON DELETE CASCADE,
    operation_id TEXT NOT NULL,
    request_digest BLOB NOT NULL CHECK (length(request_digest) = 32),
    resulting_revision BLOB NOT NULL CHECK (typeof(resulting_revision) = 'blob' AND length(resulting_revision) = 8),
    result_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    PRIMARY KEY (run_id, operation_id)
);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `run_id` | `TEXT` | 是 | 1 | — | 操作所属运行 |
| `operation_id` | `TEXT` | 是 | 2 | — | 该运行内操作身份 |
| `request_digest` | `BLOB` | 是 | — | — | 原请求摘要 |
| `resulting_revision` | `BLOB` | 是 | — | — | 操作落地后的运行修订号 |
| `result_content_id` | `TEXT` | 是 | — | — | 已保存结果引用 |

[返回汇总](#一所有表汇总)

#### `echo_agent_tool_execution`

工具的执行身份、会话、Run、状态与详情引用。按执行 ID 查摘要，按 `detail_ref` 查详情。

[建表源码](../../../echo-agent-app-core/src/tool_execution.rs)

```sql
CREATE TABLE echo_agent_tool_execution (
    detail_ref TEXT PRIMARY KEY,
    execution_id TEXT NOT NULL,
    conversation_id TEXT,
    run_id TEXT,
    status TEXT NOT NULL,
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    updated_at TEXT NOT NULL
);

CREATE INDEX idx_tool_execution_conversation ON echo_agent_tool_execution(conversation_id, updated_at, detail_ref);

CREATE UNIQUE INDEX idx_tool_execution_identity ON echo_agent_tool_execution(execution_id);

CREATE INDEX idx_tool_execution_running ON echo_agent_tool_execution(status, detail_ref);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `detail_ref` | `TEXT` | — | 1 | — | 工具记录的详情定位键 |
| `execution_id` | `TEXT` | 是 | — | — | 工具执行唯一身份 |
| `conversation_id` | `TEXT` | — | — | — | 关联会话 |
| `run_id` | `TEXT` | — | — | — | 关联运行 |
| `status` | `TEXT` | 是 | — | — | 当前执行状态 |
| `payload_content_id` | `TEXT` | 是 | — | — | 工具调用详情与已保存结果的引用 |
| `updated_at` | `TEXT` | 是 | — | — | 执行记录更新时间 |

[返回汇总](#一所有表汇总)

#### `echo_agent_tool_output_chunk`

按工具详情、输出种类和位置保存分块引用，支持 stdout、错误、结构化结果和调用详情续读。

[建表源码](../../../echo-agent-app-core/src/tool_execution.rs)

```sql
CREATE TABLE echo_agent_tool_output_chunk (
    detail_ref TEXT NOT NULL REFERENCES echo_agent_tool_execution(detail_ref) ON DELETE CASCADE,
    stream_kind TEXT NOT NULL DEFAULT 'stream' CHECK (stream_kind IN ('stream','output','error','data','invocation','envelope')),
    text_bytes INTEGER NOT NULL CHECK (text_bytes >= 0 AND text_bytes <= 16384),
    position BLOB NOT NULL CHECK (typeof(position) = 'blob' AND length(position) = 8),
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    PRIMARY KEY (detail_ref, stream_kind, position)
);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `detail_ref` | `TEXT` | 是 | 1 | — | 分块所属工具记录 |
| `stream_kind` | `TEXT` | 是 | 2 | `'stream'` | 分块类别，如流、结果、错误或调用参数 |
| `text_bytes` | `INTEGER` | 是 | — | — | 分块的记录字节数 |
| `position` | `BLOB` | 是 | 3 | — | 该类别下的块位置 |
| `payload_content_id` | `TEXT` | 是 | — | — | 分块内容引用 |

[返回汇总](#一所有表汇总)

#### `echo_agent_trace_run`

原执行轨迹的运行头部、父 Run、状态、时间与摘要。

建表源码位于 Framework 的 `echo-agent/src/trace/sqlite_store.rs`。

```sql
CREATE TABLE echo_agent_trace_run (
    scope_id TEXT NOT NULL,
    trace_run_id TEXT NOT NULL,
    status TEXT NOT NULL,
    session_id TEXT NOT NULL,
    parent_run_id TEXT,
    summary_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    created_at TEXT NOT NULL,
    event_count BLOB NOT NULL CHECK (typeof(event_count)='blob' AND length(event_count)=8),
    history_epoch TEXT NOT NULL,
    PRIMARY KEY (scope_id, trace_run_id)
);

CREATE INDEX idx_trace_run_page ON echo_agent_trace_run(scope_id, created_at, trace_run_id);

CREATE INDEX idx_trace_run_parent ON echo_agent_trace_run(scope_id, parent_run_id, created_at, trace_run_id);

CREATE INDEX idx_trace_run_session ON echo_agent_trace_run(scope_id, session_id, created_at, trace_run_id);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `scope_id` | `TEXT` | 是 | 1 | — | 轨迹原作用域 |
| `trace_run_id` | `TEXT` | 是 | 2 | — | 轨迹运行身份 |
| `status` | `TEXT` | 是 | — | — | 轨迹记录的运行状态 |
| `session_id` | `TEXT` | 是 | — | — | 原会话或会话窗口身份 |
| `parent_run_id` | `TEXT` | — | — | — | 可选父轨迹运行 |
| `summary_content_id` | `TEXT` | 是 | — | — | 轨迹摘要引用 |
| `payload_content_id` | `TEXT` | 是 | — | — | 轨迹运行负载引用 |
| `created_at` | `TEXT` | 是 | — | — | 轨迹开始或登记时间 |
| `event_count` | `BLOB` | 是 | — | — | 已记录的轨迹事件数 |
| `history_epoch` | `TEXT` | 是 | — | — | 轨迹历史代次 |

[返回汇总](#一所有表汇总)

#### `echo_agent_trace_event`

按轨迹 Run 和位置保存模型、工具等观察事件及原负载。

建表源码位于 Framework 的 `echo-agent/src/trace/sqlite_store.rs`。

```sql
CREATE TABLE echo_agent_trace_event (
    scope_id TEXT NOT NULL,
    trace_run_id TEXT NOT NULL,
    event_type TEXT NOT NULL,
    descriptor_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    position BLOB NOT NULL CHECK (typeof(position) = 'blob' AND length(position) = 8),
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    PRIMARY KEY (scope_id, trace_run_id, position),
    FOREIGN KEY (scope_id, trace_run_id) REFERENCES echo_agent_trace_run(scope_id, trace_run_id) ON DELETE CASCADE
);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `scope_id` | `TEXT` | 是 | 1 | — | 轨迹原作用域 |
| `trace_run_id` | `TEXT` | 是 | 2 | — | 事件所属轨迹运行 |
| `event_type` | `TEXT` | 是 | — | — | 观察事件种类 |
| `descriptor_content_id` | `TEXT` | 是 | — | — | 原事件描述内容引用 |
| `position` | `BLOB` | 是 | 3 | — | 事件在该轨迹内的位置 |
| `payload_content_id` | `TEXT` | 是 | — | — | 事件负载引用 |

[返回汇总](#一所有表汇总)

### 协作、投递与调度的表

#### `echo_agent_agent_inbox_target`

当前可寻址的 Agent 输入目标，用于路由及冷开发现。

[建表源码](../../../echo-agent-app-core/src/agent_router/routing_state.rs)

```sql
CREATE TABLE echo_agent_agent_inbox_target (
    scope_id TEXT NOT NULL,
    workspace_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    target_key TEXT NOT NULL,
    PRIMARY KEY (scope_id, workspace_id, conversation_id),
    UNIQUE (scope_id, target_key)
);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `scope_id` | `TEXT` | 是 | 1 | — | 路由作用域 |
| `workspace_id` | `TEXT` | 是 | 2 | — | 目标工作区 |
| `conversation_id` | `TEXT` | 是 | 3 | — | 目标会话 |
| `target_key` | `TEXT` | 是 | — | — | 投递仓库使用的目标键 |

[返回汇总](#一所有表汇总)

#### `echo_agent_agent_group`

Agent 组身份、名称和成员载荷，供协作与 Side Conversation 关联。

[建表源码](../../../echo-agent-app-core/src/agent_router/routing_state.rs)

```sql
CREATE TABLE echo_agent_agent_group (
    scope_id TEXT NOT NULL,
    group_id TEXT NOT NULL,
    name TEXT NOT NULL,
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    PRIMARY KEY (scope_id, group_id)
);

CREATE INDEX idx_agent_group_name ON echo_agent_agent_group(scope_id, name, group_id);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `scope_id` | `TEXT` | 是 | 1 | — | 协作组作用域 |
| `group_id` | `TEXT` | 是 | 2 | — | 组身份 |
| `name` | `TEXT` | 是 | — | — | 组名称 |
| `payload_content_id` | `TEXT` | 是 | — | — | 成员与关系的结构化内容引用 |

[返回汇总](#一所有表汇总)

#### `echo_agent_delivery`

原投递身份、输入或输出载荷引用和当前交付状态。

建表源码位于 Framework 的 `echo-agent/echo-state/src/delivery.rs`。

```sql
CREATE TABLE echo_agent_delivery (
    scope_id TEXT NOT NULL,
    delivery_id TEXT NOT NULL,
    target_key TEXT NOT NULL,
    status TEXT NOT NULL,
    revision BLOB NOT NULL CHECK (typeof(revision) = 'blob' AND length(revision) = 8),
    current_attempt_id TEXT,
    next_attempt_at TEXT,
    envelope_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    updated_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, delivery_id)
);

CREATE INDEX idx_delivery_pending ON echo_agent_delivery(scope_id, status, next_attempt_at, delivery_id);

CREATE INDEX idx_delivery_target ON echo_agent_delivery(scope_id, target_key, status, delivery_id);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `scope_id` | `TEXT` | 是 | 1 | — | 投递原作用域 |
| `delivery_id` | `TEXT` | 是 | 2 | — | 作用域内投递身份 |
| `target_key` | `TEXT` | 是 | — | — | 实际投递目标键 |
| `status` | `TEXT` | 是 | — | — | 当前投递状态 |
| `revision` | `BLOB` | 是 | — | — | 投递修订号 |
| `current_attempt_id` | `TEXT` | — | — | — | 可选当前尝试身份 |
| `next_attempt_at` | `TEXT` | — | — | — | 可选下次尝试时间 |
| `envelope_content_id` | `TEXT` | 是 | — | — | 原投递信封引用 |
| `updated_at` | `TEXT` | 是 | — | — | 状态更新时间 |

[返回汇总](#一所有表汇总)

#### `echo_agent_delivery_attempt`

每次独立投递尝试、阶段及结果，关联原投递。

建表源码位于 Framework 的 `echo-agent/echo-state/src/delivery.rs`。

```sql
CREATE TABLE echo_agent_delivery_attempt (
    scope_id TEXT NOT NULL,
    delivery_id TEXT NOT NULL,
    attempt_id TEXT NOT NULL,
    attempt INTEGER NOT NULL CHECK (attempt > 0),
    status TEXT NOT NULL,
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    PRIMARY KEY (scope_id, delivery_id, attempt_id),
    UNIQUE (scope_id, delivery_id, attempt),
    FOREIGN KEY (scope_id, delivery_id) REFERENCES echo_agent_delivery(scope_id, delivery_id) ON DELETE CASCADE
);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `scope_id` | `TEXT` | 是 | 1 | — | 原投递作用域 |
| `delivery_id` | `TEXT` | 是 | 2 | — | 所属投递 |
| `attempt_id` | `TEXT` | 是 | 3 | — | 本次尝试身份 |
| `attempt` | `INTEGER` | 是 | — | — | 第几次尝试 |
| `status` | `TEXT` | 是 | — | — | 该尝试状态 |
| `payload_content_id` | `TEXT` | 是 | — | — | 尝试负载或结果引用 |

[返回汇总](#一所有表汇总)

#### `echo_agent_schedule`

定时任务定义、启用及退休状态、下次触发时间。

[建表源码](../../../echo-agent-app-core/src/scheduler/schedule_sqlite.rs)

```sql
CREATE TABLE echo_agent_schedule (
    scope_id TEXT NOT NULL,
    schedule_id TEXT NOT NULL,
    generation TEXT NOT NULL,
    revision BLOB NOT NULL CHECK (typeof(revision) = 'blob' AND length(revision) = 8),
    enabled INTEGER NOT NULL CHECK (enabled IN (0, 1)),
    retired INTEGER NOT NULL DEFAULT 0 CHECK (retired IN (0, 1)),
    next_due_at TEXT,
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    PRIMARY KEY (scope_id, schedule_id)
);

CREATE INDEX idx_schedule_current ON echo_agent_schedule(scope_id, retired, schedule_id);

CREATE INDEX idx_schedule_due ON echo_agent_schedule(scope_id, enabled, next_due_at, schedule_id);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `scope_id` | `TEXT` | 是 | 1 | — | 定义所属调度作用域 |
| `schedule_id` | `TEXT` | 是 | 2 | — | 作用域内定义身份 |
| `generation` | `TEXT` | 是 | — | — | 定义代次 |
| `revision` | `BLOB` | 是 | — | — | 定义修订号 |
| `enabled` | `INTEGER` | 是 | — | — | 当前是否启用 |
| `retired` | `INTEGER` | 是 | — | `0` | 定义是否已退休 |
| `next_due_at` | `TEXT` | — | — | — | 可选下次触发时间 |
| `payload_content_id` | `TEXT` | 是 | — | — | 触发规则与任务参数引用 |

[返回汇总](#一所有表汇总)

#### `echo_agent_schedule_occurrence`

一次调度触发的身份、状态与原投递关联。

[建表源码](../../../echo-agent-app-core/src/scheduler/schedule_sqlite.rs)

```sql
CREATE TABLE echo_agent_schedule_occurrence (
    scope_id TEXT NOT NULL,
    occurrence_id TEXT NOT NULL,
    schedule_id TEXT NOT NULL,
    schedule_generation TEXT NOT NULL,
    scheduled_at TEXT NOT NULL,
    status TEXT NOT NULL,
    delivery_id TEXT,
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    PRIMARY KEY (scope_id, occurrence_id),
    UNIQUE (scope_id, schedule_id, schedule_generation, scheduled_at),
    FOREIGN KEY (scope_id, schedule_id) REFERENCES echo_agent_schedule(scope_id, schedule_id),
    FOREIGN KEY (scope_id, delivery_id) REFERENCES echo_agent_delivery(scope_id, delivery_id)
);

CREATE INDEX idx_occurrence_pending ON echo_agent_schedule_occurrence(scope_id, status, scheduled_at, occurrence_id);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `scope_id` | `TEXT` | 是 | 1 | — | 实际触发的作用域 |
| `occurrence_id` | `TEXT` | 是 | 2 | — | 本次触发身份 |
| `schedule_id` | `TEXT` | 是 | — | — | 所属调度定义 |
| `schedule_generation` | `TEXT` | 是 | — | — | 触发时的定义代次 |
| `scheduled_at` | `TEXT` | 是 | — | — | 计划触发时间，也是必要去重坐标 |
| `status` | `TEXT` | 是 | — | — | 当前触发状态 |
| `delivery_id` | `TEXT` | — | — | — | 实际关联的投递 ID |
| `payload_content_id` | `TEXT` | 是 | — | — | 触发详情与状态数据引用 |

[返回汇总](#一所有表汇总)

### 记忆与演进的表

#### `echo_agent_memory_kv_head`

每个记忆键的语义代次、当前 presence 和变更 tip，包含退休键。

建表源码位于 Framework 的 `echo-agent/echo-state/src/sqlite/schema.rs`。

```sql
CREATE TABLE echo_agent_memory_kv_head (
    scope_id TEXT NOT NULL,
    key TEXT NOT NULL,
    semantic_revision BLOB NOT NULL CHECK (typeof(semantic_revision) = 'blob' AND length(semantic_revision) = 8),
    present INTEGER NOT NULL CHECK (present IN (0, 1)),
    tip_operation_id TEXT CHECK (tip_operation_id IS NULL OR length(tip_operation_id) > 0),
    PRIMARY KEY (scope_id, key)
);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `scope_id` | `TEXT` | 是 | 1 | — | 记忆作用域 |
| `key` | `TEXT` | 是 | 2 | — | 该作用域内的稳定记忆键 |
| `semantic_revision` | `BLOB` | 是 | — | — | 当前语义修订号 |
| `present` | `INTEGER` | 是 | — | — | 当前是否有值，删除后保留键头信息 |
| `tip_operation_id` | `TEXT` | — | — | — | 可选的当前变化操作 ID |

[返回汇总](#一所有表汇总)

#### `echo_agent_memory_kv`

按命名空间和键保存当前记忆值的内容引用及查询所需元数据。

建表源码位于 Framework 的 `echo-agent/echo-state/src/memory/sqlite_store.rs`。

```sql
CREATE TABLE echo_agent_memory_kv (
    scope_id TEXT NOT NULL,
    key TEXT NOT NULL,
    revision BLOB NOT NULL CHECK (typeof(revision) = 'blob' AND length(revision) = 8),
    value_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    updated_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, key),
    FOREIGN KEY (scope_id, key) REFERENCES echo_agent_memory_kv_head(scope_id, key)
);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `scope_id` | `TEXT` | 是 | 1 | — | 记忆作用域 |
| `key` | `TEXT` | 是 | 2 | — | 该作用域内的记忆键 |
| `revision` | `BLOB` | 是 | — | — | 当前值修订号 |
| `value_content_id` | `TEXT` | 是 | — | — | 当前记忆值内容引用 |
| `updated_at` | `TEXT` | 是 | — | — | 最近更新时间 |

[返回汇总](#一所有表汇总)

#### `echo_agent_evidence_candidate`

自我演进或审查的候选及当前处置，关联原证据。

[建表源码](../../../echo-agent-app-core/src/evolution/sqlite_ops.rs)

```sql
CREATE TABLE echo_agent_evidence_candidate (
    scope_id TEXT NOT NULL,
    candidate_id TEXT NOT NULL,
    status TEXT NOT NULL,
    revision BLOB NOT NULL CHECK (typeof(revision) = 'blob' AND length(revision) = 8),
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    updated_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, candidate_id)
);

CREATE INDEX idx_evidence_inbox ON echo_agent_evidence_candidate(scope_id, status, updated_at, candidate_id);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `scope_id` | `TEXT` | 是 | 1 | — | 候选作用域 |
| `candidate_id` | `TEXT` | 是 | 2 | — | 候选证据身份 |
| `status` | `TEXT` | 是 | — | — | 候选当前处置状态 |
| `revision` | `BLOB` | 是 | — | — | 候选修订号 |
| `payload_content_id` | `TEXT` | 是 | — | — | 候选详情和证据引用 |
| `updated_at` | `TEXT` | 是 | — | — | 状态更新时间 |

[返回汇总](#一所有表汇总)

#### `echo_agent_review_operation`

审查操作的当前状态、结果及内容引用。

[建表源码](../../../echo-agent-app-core/src/evolution/sqlite_ops.rs)

```sql
CREATE TABLE echo_agent_review_operation (
    scope_id TEXT NOT NULL,
    review_id TEXT NOT NULL,
    status TEXT NOT NULL,
    revision BLOB NOT NULL CHECK (typeof(revision) = 'blob' AND length(revision) = 8),
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    updated_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, review_id)
);

CREATE INDEX idx_review_pending ON echo_agent_review_operation(scope_id, status, updated_at, review_id);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `scope_id` | `TEXT` | 是 | 1 | — | 审查作用域 |
| `review_id` | `TEXT` | 是 | 2 | — | 本次审查身份 |
| `status` | `TEXT` | 是 | — | — | 审查当前状态 |
| `revision` | `BLOB` | 是 | — | — | 审查修订号 |
| `payload_content_id` | `TEXT` | 是 | — | — | 审查输入及原结果的内容引用 |
| `updated_at` | `TEXT` | 是 | — | — | 记录更新时间 |

[返回汇总](#一所有表汇总)

#### `echo_agent_mutation_operation`

记忆或技能等演进变更的准备状态与实际结果。

建表源码位于 Framework 的 `echo-agent/src/evolution/sqlite_audit.rs`。

```sql
CREATE TABLE echo_agent_mutation_operation (
    scope_id TEXT NOT NULL,
    operation_id TEXT NOT NULL,
    mutation_kind TEXT NOT NULL,
    target_key TEXT NOT NULL,
    phase TEXT NOT NULL,
    request_digest BLOB NOT NULL CHECK (length(request_digest) = 32),
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    updated_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, operation_id)
);

CREATE INDEX idx_mutation_kind_target ON echo_agent_mutation_operation(scope_id, mutation_kind, target_key);

CREATE INDEX idx_mutation_pending ON echo_agent_mutation_operation(scope_id, phase, updated_at, operation_id);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `scope_id` | `TEXT` | 是 | 1 | — | 变更作用域 |
| `operation_id` | `TEXT` | 是 | 2 | — | 变更操作身份 |
| `mutation_kind` | `TEXT` | 是 | — | — | 变更业务种类 |
| `target_key` | `TEXT` | 是 | — | — | 变更的目标键 |
| `phase` | `TEXT` | 是 | — | — | 当前变更阶段 |
| `request_digest` | `BLOB` | 是 | — | — | 原变更请求摘要 |
| `payload_content_id` | `TEXT` | 是 | — | — | 准备及结果负载引用 |
| `updated_at` | `TEXT` | 是 | — | — | 阶段更新时间 |

[返回汇总](#一所有表汇总)

#### `echo_agent_change_entry`

演进操作产生的分条变更历史，供查看和原回退路径引用。

建表源码位于 Framework 的 `echo-agent/src/evolution/sqlite_audit.rs`。

```sql
CREATE TABLE echo_agent_change_entry (
    scope_id TEXT NOT NULL,
    change_id TEXT NOT NULL,
    operation_id TEXT,
    target_key TEXT NOT NULL,
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    created_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, change_id),
    FOREIGN KEY (scope_id, operation_id) REFERENCES echo_agent_mutation_operation(scope_id, operation_id)
);

CREATE INDEX idx_change_target ON echo_agent_change_entry(scope_id, target_key, created_at, change_id);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `scope_id` | `TEXT` | 是 | 1 | — | 变更历史作用域 |
| `change_id` | `TEXT` | 是 | 2 | — | 历史条目身份 |
| `operation_id` | `TEXT` | — | — | — | 产生此条目的原变更操作 |
| `target_key` | `TEXT` | 是 | — | — | 发生变化的目标键 |
| `payload_content_id` | `TEXT` | 是 | — | — | 该条变更的原内容引用 |
| `created_at` | `TEXT` | 是 | — | — | 变化记录时间 |

[返回汇总](#一所有表汇总)

#### `echo_agent_memory_kv_fts`

从当前记忆建立的 FTS5 关键词查询索引。

建表源码位于 Framework 的 `echo-agent/echo-state/src/memory/sqlite_store.rs`。

```sql
CREATE VIRTUAL TABLE echo_agent_memory_kv_fts USING fts5(
    scope_id UNINDEXED,
    namespace UNINDEXED,
    storage_key UNINDEXED,
    value_content_id UNINDEXED,
    content,
    tokenize='unicode61'
);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `scope_id` | 未声明 | — | — | — | 所属记忆作用域，UNINDEXED |
| `namespace` | 未声明 | — | — | — | 记忆命名空间，UNINDEXED |
| `storage_key` | 未声明 | — | — | — | 相关记忆键，UNINDEXED |
| `value_content_id` | 未声明 | — | — | — | 原值引用，UNINDEXED |
| `content` | 未声明 | — | — | — | 由 unicode61 分词的可搜索文本 |
| `echo_agent_memory_kv_fts` | FTS5 隐藏列 | — | — | — | FTS5 同名隐藏列，支持 MATCH 等查询语法 |
| `rank` | FTS5 隐藏列 | — | — | — | FTS5 隐藏列，读取相关性评分 |

[返回汇总](#一所有表汇总)

#### `echo_agent_memory_kv_fts_config`

FTS5 生成的配置和格式状态。

该表由 SQLite FTS5 建立。

```sql
CREATE TABLE 'echo_agent_memory_kv_fts_config'(k PRIMARY KEY, v) WITHOUT ROWID;
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `k` | 未声明 | 是 | 1 | — | 内部配置项名称 |
| `v` | 未声明 | — | — | — | 内部配置项的值 |

[返回汇总](#一所有表汇总)

#### `echo_agent_memory_kv_fts_content`

FTS5 生成的索引输入行内容。

该表由 SQLite FTS5 建立。

```sql
CREATE TABLE 'echo_agent_memory_kv_fts_content'(id INTEGER PRIMARY KEY, c0, c1, c2, c3, c4);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `id` | `INTEGER` | — | 1 | — | FTS5 内部行身份 |
| `c0` | 未声明 | — | — | — | 对应 scope_id |
| `c1` | 未声明 | — | — | — | 对应 namespace |
| `c2` | 未声明 | — | — | — | 对应 storage_key |
| `c3` | 未声明 | — | — | — | 对应 value_content_id |
| `c4` | 未声明 | — | — | — | 对应索引文本 content |

[返回汇总](#一所有表汇总)

#### `echo_agent_memory_kv_fts_data`

FTS5 生成的倒排分段及内部索引数据。

该表由 SQLite FTS5 建立。

```sql
CREATE TABLE 'echo_agent_memory_kv_fts_data'(id INTEGER PRIMARY KEY, block BLOB);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `id` | `INTEGER` | — | 1 | — | FTS5 内部数据块身份 |
| `block` | `BLOB` | — | — | — | 编码后的内部索引数据块 |

[返回汇总](#一所有表汇总)

#### `echo_agent_memory_kv_fts_docsize`

FTS5 生成的行级各列词元数量。

该表由 SQLite FTS5 建立。

```sql
CREATE TABLE 'echo_agent_memory_kv_fts_docsize'(id INTEGER PRIMARY KEY, sz BLOB);
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `id` | `INTEGER` | — | 1 | — | FTS5 内部行身份 |
| `sz` | `BLOB` | — | — | — | 该行各列词元计数的压缩值 |

[返回汇总](#一所有表汇总)

#### `echo_agent_memory_kv_fts_idx`

FTS5 生成的倒排分段定位索引。

该表由 SQLite FTS5 建立。

```sql
CREATE TABLE 'echo_agent_memory_kv_fts_idx'(segid, term, pgno, PRIMARY KEY(segid, term)) WITHOUT ROWID;
```

| 字段 | 声明类型 | NOT NULL | PK | 默认值 | 用途 |
| --- | --- | --- | --- | --- | --- |
| `segid` | 未声明 | 是 | 1 | — | 倒排索引分段 ID |
| `term` | 未声明 | 是 | 2 | — | 该分段内的定位词键 |
| `pgno` | 未声明 | — | — | — | FTS5 内部数据页定位值 |

[返回汇总](#一所有表汇总)

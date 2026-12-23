# Echo SQLite 表结构与用途

应用格式 12 只从独立空根创建。全局库和工作区库采用相同结构，各自拥有独立的数据库身份和产品代次。旧应用格式 11 和旧备份需使用对应版本，新版本不会自动读取业务内容、转换或覆盖它们。框架独立 SQLite 格式保持 10。

## 当前结构

实建的每个应用库包含 **44 张普通表**，其中产品表 30 张、执行表 5 张、共享基础表 9 张。另有 1 张 FTS5 虚表与 SQLite 管理的 5 张影子表。共有 45 个显式索引和 2 个触发器，主键及唯一约束的自动索引另计。内容盘点核对 33 个业务外键引用位置，完整性窗口独立校验。

产品数据库使用单一写入者。执行租约、命令收尾和工具正文由框架保存。产品层只通过执行身份和回执关联业务事实。调度与投递使用同一框架事务实现，由应用注入表名。通知配置仍单独保存到 YAML。详细恢复规则见 [ADR 0083](../adr/0083-thin-host-execution-kernel.md) 和 [存储与恢复](persistence.md)。

## 查询与恢复

- 任务列表按创建时间和 Run 身份倒序读取。续页绑定工作区、产品代次、状态过滤、页大小、首屏上界和上一页最后一条。删除墓碑保留，恢复无需重新执行事件。
- 工具头以 `invocation_key` 去重，`detail_ref` 关联 `echo_exec_tool_call.execution_id`。分块每条至多 16 KiB，文本分页按 UTF-8 字符边界推进，单页最多 64 KiB 和 512 行。原始二进制独立校验。
- 同一命令只由原管理器处理进程与输出排空。命令快照缺失或外部效果未知时不得推断成功。收到取消请求不等于已释放资源。
- 回放序号存为八字节大端值。代次变化会重置已绑定游标，保留起点与实际返回起点分别给出。原覆盖记录缺失时不会从历史尾部推算当前状态。
- 备份同时校验 schema、外键、内容摘要、执行租约、原始工具结果和制品引用。还原只安装经过校验的快照和托管文件，不启动历史操作。

## 表与索引

下列定义来自生产构造器建立的隔离数据库。按 owner 分组供核对。初始化必须使用应用构造器，以保证数据库身份和形状校验处在正确的事务内。

### 执行内核

#### `echo_exec_execution`

全局执行键、作用域、父执行、种类、进程代次、修订和终态原因。

```sql
CREATE TABLE echo_exec_execution (
    execution_id TEXT PRIMARY KEY NOT NULL CHECK (length(execution_id)>0),
    scope_id TEXT NOT NULL CHECK (length(scope_id)>0),
    parent_execution_id TEXT,
    producer_epoch TEXT NOT NULL CHECK (length(producer_epoch)>0),
    kind TEXT NOT NULL CHECK (kind IN ('model','tool','command_cell','subagent')),
    status TEXT NOT NULL CHECK (status IN ('admitted','running','settled','cancelled','unknown')),
    terminal_reason TEXT,
    revision INTEGER NOT NULL CHECK (revision>0),
    started_at TEXT,
    ended_at TEXT,
    payload_ref TEXT,
    CHECK (parent_execution_id IS NULL OR parent_execution_id<>execution_id),
    CHECK ((status IN ('admitted','running') AND terminal_reason IS NULL AND ended_at IS NULL)
        OR (status IN ('settled','cancelled','unknown') AND terminal_reason IS NOT NULL AND ended_at IS NOT NULL))
);

CREATE INDEX idx_exec_recovery ON echo_exec_execution(scope_id,status,producer_epoch,execution_id)
    WHERE status IN ('admitted','running');

CREATE INDEX idx_exec_parent ON echo_exec_execution(scope_id,parent_execution_id) WHERE parent_execution_id IS NOT NULL;
```

#### `echo_exec_lease`

原租约、取消请求、释放或保留未知的状态。取消请求不证明物理结束。

```sql
CREATE TABLE echo_exec_lease (
    lease_id TEXT PRIMARY KEY NOT NULL,
    execution_id TEXT UNIQUE NOT NULL REFERENCES echo_exec_execution(execution_id) ON DELETE CASCADE,
    owner_kind TEXT NOT NULL CHECK (owner_kind IN ('process','agent','subagent','command_cell')),
    owner_epoch TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('active','released','retained_unknown')),
    cancel_requested INTEGER NOT NULL DEFAULT 0 CHECK (cancel_requested IN (0,1)),
    created_at TEXT NOT NULL,
    released_at TEXT,
    CHECK ((state='released')=(released_at IS NOT NULL))
);
```

#### `echo_exec_tool_call`

调用号、工具、参数流、原结果摘要和效果状态。缓存与拒绝无物理启动时间。

```sql
CREATE TABLE echo_exec_tool_call (
    execution_id TEXT PRIMARY KEY NOT NULL REFERENCES echo_exec_execution(execution_id) ON DELETE CASCADE,
    invocation_id TEXT NOT NULL,
    tool_name TEXT NOT NULL,
    arguments_ref TEXT NOT NULL,
    result_ref TEXT,
    effect_state TEXT NOT NULL CHECK (effect_state IN ('pending','confirmed','not_applied','unknown')),
    status TEXT NOT NULL,
    started_at TEXT,
    ended_at TEXT,
    CHECK (status IN ('admitted','running','succeeded','failed','cancelled','timed_out','interrupted','unknown')),
    CHECK ((status IN ('admitted','running'))=(ended_at IS NULL)),
    CHECK ((effect_state='pending')=(ended_at IS NULL))
);
```

#### `echo_exec_output_chunk`

有序分块。执行、流、位置、字节偏移和终点共同限定读取范围。

```sql
CREATE TABLE echo_exec_output_chunk (
    execution_id TEXT NOT NULL REFERENCES echo_exec_execution(execution_id) ON DELETE CASCADE,
    stream_id TEXT NOT NULL CHECK (length(stream_id)>0),
    position BLOB NOT NULL CHECK (typeof(position)='blob' AND length(position)=8),
    byte_offset INTEGER NOT NULL CHECK (byte_offset>=0),
    content_ref TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    byte_length INTEGER NOT NULL CHECK (byte_length>=0 AND byte_length<=16384),
    is_terminal INTEGER NOT NULL CHECK (is_terminal IN (0,1)),
    PRIMARY KEY (execution_id,stream_id,position)
);
```

#### `echo_exec_command_cell`

命令阶段、退出码、信号、总字节数和原始终态快照。

```sql
CREATE TABLE echo_exec_command_cell (
    execution_id TEXT PRIMARY KEY NOT NULL REFERENCES echo_exec_execution(execution_id) ON DELETE CASCADE,
    cell_id TEXT UNIQUE NOT NULL,
    command_kind TEXT NOT NULL,
    phase TEXT NOT NULL,
    exit_code INTEGER,
    signal INTEGER,
    total_output_bytes INTEGER NOT NULL DEFAULT 0 CHECK(total_output_bytes>=0),
    terminal_cause TEXT,
    snapshot_ref TEXT REFERENCES echo_agent_content_blob(content_id),
    CHECK ((terminal_cause IS NULL OR terminal_cause='owner_lost')=(snapshot_ref IS NULL))
);
```

### 产品事实与投影

#### `echo_product_conversation`

会话 epoch、消息上界、历史代次和删除状态。

```sql
CREATE TABLE echo_product_conversation (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    conversation_id TEXT NOT NULL UNIQUE,
    user_id TEXT NOT NULL DEFAULT 'default',
    agent_type TEXT,
    title TEXT,
    summary TEXT,
    compressed_before_id INTEGER,
    created_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime')),
    updated_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime')),
    epoch INTEGER NOT NULL CHECK (epoch > 0),
    projection_revision INTEGER NOT NULL DEFAULT 0 CHECK (projection_revision >= 0),
    current_operation TEXT,
    import_locator TEXT,
    last_deleted_epoch INTEGER CHECK (last_deleted_epoch > 0 AND last_deleted_epoch <= epoch),
    head INTEGER NOT NULL DEFAULT -1 CHECK (head >= -1),
    history_generation TEXT NOT NULL DEFAULT (lower(hex(randomblob(16)))),
    deleted INTEGER NOT NULL DEFAULT 0 CHECK (deleted IN (0, 1)),
    UNIQUE (conversation_id, epoch)
);

CREATE INDEX idx_compact_conversation_updated
    ON echo_product_conversation(updated_at DESC, conversation_id DESC) WHERE deleted = 0;

CREATE TRIGGER echo_product_im_output_retire AFTER UPDATE OF epoch, deleted ON echo_product_conversation
WHEN NEW.epoch <> OLD.epoch OR NEW.deleted <> OLD.deleted
BEGIN
    DELETE FROM echo_product_im_output WHERE conversation_id = OLD.conversation_id AND epoch = OLD.epoch;
END;

CREATE TRIGGER echo_product_im_output_remove AFTER DELETE ON echo_product_conversation
BEGIN
    DELETE FROM echo_product_im_output WHERE conversation_id = OLD.conversation_id;
END;
```

#### `echo_product_message`

消息顺序、可见性、批准与原始内容的引用，保留工具参数和原生来源。

```sql
CREATE TABLE echo_product_message (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    conversation_id TEXT NOT NULL,
    epoch INTEGER NOT NULL,
    message_key TEXT NOT NULL,
    role TEXT NOT NULL,
    canonical_ordinal INTEGER NOT NULL CHECK (canonical_ordinal >= 0),
    inline_text TEXT CHECK (length(CAST(inline_text AS BLOB)) <= 65536),
    text_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    inline_payload BLOB CHECK (length(inline_payload) <= 65536),
    content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    created_at TEXT NOT NULL DEFAULT (datetime('now', 'localtime')),
    generation_id TEXT,
    generation_ordinal INTEGER CHECK (generation_ordinal >= 0),
    projection_digest TEXT,
    stored_envelope INTEGER NOT NULL DEFAULT 0 CHECK (stored_envelope IN (0, 1)),
    dialogue_visible INTEGER NOT NULL CHECK (dialogue_visible IN (0, 1)),
    internal_display INTEGER NOT NULL CHECK (internal_display IN (0, 1)),
    body_requires_confirmation INTEGER NOT NULL CHECK (body_requires_confirmation IN (0, 1)),
    final_body_confirmed INTEGER NOT NULL DEFAULT 0 CHECK (final_body_confirmed IN (0, 1)),
    text_sha256 TEXT CHECK (length(text_sha256) = 64),
    candidate_execution_id TEXT,
    candidate_status_sha256 TEXT CHECK (length(candidate_status_sha256) = 64),
    published_turn_id TEXT,
    published_root_turn_id TEXT,
    published_stream_id TEXT,
    published_sequence BLOB CHECK (length(published_sequence) = 8),
    native_settled INTEGER NOT NULL DEFAULT 0 CHECK (native_settled IN (0, 1)),
    settled_request_id TEXT,
    settled_sequence BLOB CHECK (length(settled_sequence) = 8),
    confirmed_turn_id TEXT,
    native_payload_sha256 TEXT CHECK (length(native_payload_sha256) = 64),
    native_message_sha256 TEXT CHECK (length(native_message_sha256) = 64),
    native_raw_count INTEGER CHECK (native_raw_count >= 0),
    native_approved_count INTEGER CHECK (native_approved_count >= 0),
    native_tool_call_count INTEGER CHECK (native_tool_call_count >= 0),
    large_tool_arguments INTEGER NOT NULL DEFAULT 0 CHECK (large_tool_arguments IN (0, 1)),
    native_metadata_count INTEGER CHECK (native_metadata_count >= 0),
    native_history_header TEXT,
    activity_bundle_digest TEXT CHECK (length(activity_bundle_digest) = 64),
    CHECK ((native_payload_sha256 IS NULL) = (native_metadata_count IS NULL)),
    CHECK ((native_payload_sha256 IS NULL) = (native_message_sha256 IS NULL)),
    CHECK ((native_payload_sha256 IS NULL) = (native_history_header IS NULL)),
    CHECK (native_payload_sha256 IS NOT NULL OR
        (native_raw_count IS NULL AND native_approved_count IS NULL AND native_tool_call_count IS NULL)),
    CHECK ((candidate_execution_id IS NULL) = (candidate_status_sha256 IS NULL)),
    CHECK ((published_turn_id IS NULL) = (published_stream_id IS NULL)),
    CHECK ((published_turn_id IS NULL) = (published_root_turn_id IS NULL)),
    CHECK ((published_turn_id IS NULL) = (published_sequence IS NULL)),
    CHECK (native_settled = 0 OR published_turn_id IS NOT NULL),
    CHECK ((settled_sequence IS NOT NULL) = native_settled),
    CHECK ((text_sha256 IS NOT NULL) = (inline_text IS NOT NULL OR text_content_id IS NOT NULL)),
    CHECK ((confirmed_turn_id IS NOT NULL) = final_body_confirmed),
    CHECK (final_body_confirmed = 0 OR
        (role = 'assistant' AND body_requires_confirmation = 1
         AND native_settled = 1 AND confirmed_turn_id = published_turn_id
         AND candidate_execution_id IS NOT NULL AND text_sha256 IS NOT NULL)),
    CHECK ((generation_id IS NULL) = (generation_ordinal IS NULL)),
    CHECK ((generation_id IS NULL) = (projection_digest IS NULL)),
    CHECK (inline_text IS NULL OR text_content_id IS NULL),
    CHECK ((inline_payload IS NULL) <> (content_id IS NULL)),
    UNIQUE (conversation_id, epoch, message_key),
    UNIQUE (conversation_id, epoch, canonical_ordinal),
    UNIQUE (id, conversation_id),
    FOREIGN KEY (conversation_id, epoch)
        REFERENCES echo_product_conversation(conversation_id, epoch) ON DELETE CASCADE
);

CREATE UNIQUE INDEX idx_compact_transcript_generation
    ON echo_product_message(conversation_id, epoch, generation_id, generation_ordinal)
    WHERE generation_id IS NOT NULL;

CREATE INDEX idx_compact_dialogue
    ON echo_product_message(conversation_id, epoch, canonical_ordinal DESC)
    WHERE dialogue_visible = 1;

CREATE INDEX idx_compact_candidate
    ON echo_product_message(conversation_id, epoch, candidate_execution_id)
    WHERE candidate_execution_id IS NOT NULL;

CREATE INDEX idx_compact_published_turn
    ON echo_product_message(conversation_id, epoch, published_turn_id)
    WHERE published_turn_id IS NOT NULL;

CREATE INDEX idx_compact_activity_bundle
    ON echo_product_message(conversation_id, epoch, activity_bundle_digest, canonical_ordinal)
    WHERE activity_bundle_digest IS NOT NULL;
```

#### `echo_product_im_output`

渠道分阶段输出，绑定原工作区、会话代次和根轮次。

```sql
CREATE TABLE echo_product_im_output (
    workspace_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    epoch INTEGER NOT NULL CHECK (epoch > 0),
    root_turn_id TEXT NOT NULL,
    generation TEXT NOT NULL,
    body_key TEXT NOT NULL,
    qualification BLOB CHECK (length(qualification) = 8),
    sealed_position BLOB CHECK (length(sealed_position) = 8),
    seal_order BLOB CHECK (length(seal_order) = 8),
    confirmed INTEGER NOT NULL CHECK (confirmed IN (0, 1)),
    pending TEXT,
    body TEXT CHECK (length(CAST(body AS BLOB)) <= 524288),
    PRIMARY KEY (workspace_id, conversation_id, epoch, root_turn_id, generation, body_key),
    CHECK ((sealed_position IS NULL AND seal_order IS NULL AND pending IS NOT NULL AND body IS NULL AND confirmed = 0)
        OR (sealed_position IS NOT NULL AND seal_order IS NOT NULL AND pending IS NULL AND body IS NOT NULL))
);

CREATE UNIQUE INDEX idx_compact_im_output_ready
    ON echo_product_im_output(workspace_id, conversation_id, epoch, root_turn_id,
        generation, sealed_position, seal_order) WHERE sealed_position IS NOT NULL;

CREATE INDEX idx_compact_im_output_pending
    ON echo_product_im_output(workspace_id, conversation_id, epoch, root_turn_id,
        generation, qualification, body_key) WHERE sealed_position IS NULL;
```

#### `echo_product_runtime_scope`

模型窗口对应的原始作用域。

```sql
CREATE TABLE echo_product_runtime_scope (
    conversation_id TEXT PRIMARY KEY,
    state BLOB NOT NULL
);
```

#### `echo_product_runtime_checkpoint`

模型窗口及其修订、原始信封和恢复状态。

```sql
CREATE TABLE echo_product_runtime_checkpoint (
    runtime_state_id TEXT PRIMARY KEY,
    conversation_id TEXT NOT NULL,
    epoch INTEGER NOT NULL CHECK (epoch >= 0),
    revision INTEGER NOT NULL CHECK (revision > 0),
    operation_id TEXT NOT NULL,
    append_digest BLOB CHECK (length(append_digest) = 32),
    envelope BLOB,
    message_count INTEGER NOT NULL CHECK (message_count >= 0),
    retired_by TEXT,
    unmanaged_digest TEXT,
    CHECK (envelope IS NOT NULL OR message_count = 0),
    CHECK (retired_by IS NULL OR (envelope IS NULL AND unmanaged_digest IS NULL)),
    UNIQUE (runtime_state_id, conversation_id, epoch)
);

CREATE INDEX idx_echo_runtime_checkpoint_conversation
    ON echo_product_runtime_checkpoint(conversation_id, epoch);
```

#### `echo_product_runtime_checkpoint_message`

窗口内有序消息成员，引用原消息或内联内容。

```sql
CREATE TABLE echo_product_runtime_checkpoint_message (
    runtime_state_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    epoch INTEGER NOT NULL,
    position INTEGER NOT NULL CHECK (position >= 0),
    message_key TEXT,
    digest BLOB NOT NULL CHECK (length(digest) = 32),
    inline_message BLOB,
    CHECK ((message_key IS NULL) <> (inline_message IS NULL)),
    PRIMARY KEY (runtime_state_id, position),
    FOREIGN KEY (runtime_state_id, conversation_id, epoch)
        REFERENCES echo_product_runtime_checkpoint(runtime_state_id, conversation_id, epoch)
        ON DELETE CASCADE,
    FOREIGN KEY (conversation_id, epoch, message_key)
        REFERENCES echo_product_message(conversation_id, epoch, message_key)
);

CREATE INDEX idx_echo_checkpoint_message_target
    ON echo_product_runtime_checkpoint_message(conversation_id, epoch, message_key)
    WHERE message_key IS NOT NULL;
```

#### `echo_product_conversation_visibility`

归档可见性、epoch 和交接引用。

```sql
CREATE TABLE echo_product_conversation_visibility (
    conversation_id TEXT PRIMARY KEY REFERENCES echo_product_conversation(conversation_id) ON DELETE CASCADE,
    archived INTEGER NOT NULL CHECK (archived IN (0, 1)),
    epoch BLOB CHECK (epoch IS NULL OR (typeof(epoch) = 'blob' AND length(epoch) = 8)),
    transfer_content_id TEXT REFERENCES echo_agent_content_blob(content_id)
);

CREATE INDEX idx_visibility_archived ON echo_product_conversation_visibility(archived, conversation_id);
```

#### `echo_product_internal_turn_receipt`

内部交互的接纳、起点和结算回执。

```sql
CREATE TABLE echo_product_internal_turn_receipt (
    conversation_id TEXT NOT NULL REFERENCES echo_product_conversation_visibility(conversation_id) ON DELETE CASCADE,
    epoch BLOB NOT NULL CHECK (typeof(epoch) = 'blob' AND length(epoch) = 8),
    delivery_id TEXT NOT NULL,
    start_index BLOB CHECK (start_index IS NULL OR (typeof(start_index) = 'blob' AND length(start_index) = 8)),
    instruction_digest TEXT,
    settled INTEGER NOT NULL CHECK (settled IN (0, 1)),
    PRIMARY KEY (conversation_id, epoch, delivery_id),
    CHECK (settled = 1 OR (start_index IS NOT NULL AND instruction_digest IS NOT NULL))
);

CREATE INDEX idx_internal_turn_pending ON echo_product_internal_turn_receipt(conversation_id, epoch, settled, delivery_id);
```

#### `echo_product_internal_turn_message`

内部轮次和原消息的成员关系。

```sql
CREATE TABLE echo_product_internal_turn_message (
    conversation_id TEXT NOT NULL,
    epoch BLOB NOT NULL CHECK (typeof(epoch) = 'blob' AND length(epoch) = 8),
    delivery_id TEXT NOT NULL,
    message_id INTEGER NOT NULL CHECK (message_id > 0),
    PRIMARY KEY (conversation_id, epoch, delivery_id, message_id),
    FOREIGN KEY (conversation_id, epoch, delivery_id)
        REFERENCES echo_product_internal_turn_receipt(conversation_id, epoch, delivery_id) ON DELETE CASCADE,
    FOREIGN KEY (message_id, conversation_id)
        REFERENCES echo_product_message(id, conversation_id) ON DELETE CASCADE
);

CREATE INDEX idx_internal_turn_page ON echo_product_internal_turn_message(conversation_id, epoch, message_id);
```

#### `echo_product_conversation_handoff`

跨工作区转交的原始身份、阶段和完成条件。

```sql
CREATE TABLE echo_product_conversation_handoff (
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

CREATE INDEX idx_handoff_pending ON echo_product_conversation_handoff(completed, operation_id);

CREATE INDEX idx_handoff_source ON echo_product_conversation_handoff(source_workspace_id, conversation_id, completed);

CREATE INDEX idx_handoff_destination ON echo_product_conversation_handoff(destination_workspace_id, conversation_id, completed);
```

#### `echo_product_conversation_delete_operation`

删除进度、已完成步骤及未决清理，避免主会话删除时丢失恢复依据。

```sql
CREATE TABLE echo_product_conversation_delete_operation (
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

#### `echo_product_task_run`

当前 Run 的工作区、会话、状态、可见性、修订和内容。

```sql
CREATE TABLE echo_product_task_run (
    run_id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    status TEXT NOT NULL,
    visible_in_task_ui INTEGER NOT NULL CHECK (visible_in_task_ui IN (0, 1)),
    revision BLOB NOT NULL CHECK (typeof(revision) = 'blob' AND length(revision) = 8),
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX idx_task_run_list ON echo_product_task_run(visible_in_task_ui, created_at DESC, run_id DESC);

CREATE INDEX idx_task_run_status ON echo_product_task_run(visible_in_task_ui, status, created_at DESC, run_id DESC);

CREATE INDEX idx_task_run_conversation ON echo_product_task_run(conversation_id, created_at DESC, run_id DESC);
```

#### `echo_product_task_goal`

同一 Run 唯一的当前目标正文引用与修订，和 Run 头同事务提交。

```sql
CREATE TABLE echo_product_task_goal (
    run_id TEXT PRIMARY KEY NOT NULL REFERENCES echo_product_task_run(run_id) ON DELETE CASCADE,
    goal_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    goal_revision BLOB NOT NULL CHECK (typeof(goal_revision)='blob' AND length(goal_revision)=8)
);
```

#### `echo_product_task_record`

按种类和身份定位当前事实、真实输入、子调用、通知资格、删除墓碑和有界事件。

```sql
CREATE TABLE echo_product_task_record (
    run_id TEXT NOT NULL REFERENCES echo_product_task_run(run_id) ON DELETE CASCADE,
    record_kind TEXT NOT NULL,
    record_id TEXT NOT NULL,
    status TEXT,
    position BLOB NOT NULL CHECK (typeof(position) = 'blob' AND length(position) = 8),
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    PRIMARY KEY (run_id, record_kind, record_id)
);

CREATE INDEX idx_task_record_page ON echo_product_task_record(run_id, record_kind, position, record_id);

CREATE INDEX idx_task_record_identity ON echo_product_task_record(record_kind, record_id, run_id);

CREATE INDEX idx_task_record_pending ON echo_product_task_record(record_kind, status, run_id, record_id);
```

#### `echo_product_task_todo`

按会话共享的 Todo 项与修订。

```sql
CREATE TABLE echo_product_task_todo (
    conversation_id TEXT NOT NULL,
    todo_id TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('pending','in_progress','completed')),
    revision BLOB NOT NULL CHECK (typeof(revision) = 'blob' AND length(revision) = 8),
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    updated_at TEXT NOT NULL,
    PRIMARY KEY (conversation_id, todo_id)
);
```

#### `echo_product_task_operation_receipt`

原操作、请求摘要、结果版本与结果内容引用，支持确认重复请求。

```sql
CREATE TABLE echo_product_task_operation_receipt (
    run_id TEXT NOT NULL REFERENCES echo_product_task_run(run_id) ON DELETE CASCADE,
    operation_id TEXT NOT NULL,
    request_digest BLOB NOT NULL CHECK (length(request_digest) = 32),
    resulting_revision BLOB NOT NULL CHECK (typeof(resulting_revision) = 'blob' AND length(resulting_revision) = 8),
    result_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    PRIMARY KEY (run_id, operation_id)
);
```

#### `echo_product_tool_execution`

产品调用去重键、工作区内的 Run 和会话展示。detail_ref 绑定内核工具执行。

```sql
CREATE TABLE echo_product_tool_execution (
    detail_ref TEXT PRIMARY KEY NOT NULL REFERENCES echo_exec_tool_call(execution_id),
    invocation_key TEXT NOT NULL,
    conversation_id TEXT,
    run_id TEXT,
    status TEXT NOT NULL,
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    updated_at TEXT NOT NULL
);

CREATE UNIQUE INDEX idx_tool_execution_identity ON echo_product_tool_execution(invocation_key);

CREATE INDEX idx_tool_execution_running ON echo_product_tool_execution(status, detail_ref);

CREATE INDEX idx_tool_execution_conversation ON echo_product_tool_execution(conversation_id, updated_at, detail_ref);
```

#### `echo_product_agent_inbox_target`

原始收件目标的作用域登记。

```sql
CREATE TABLE echo_product_agent_inbox_target (
    scope_id TEXT NOT NULL,
    workspace_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    target_key TEXT NOT NULL,
    PRIMARY KEY (scope_id, workspace_id, conversation_id),
    UNIQUE (scope_id, target_key)
);
```

#### `echo_product_agent_group`

Agent 组和成员关系。

```sql
CREATE TABLE echo_product_agent_group (
    scope_id TEXT NOT NULL,
    group_id TEXT NOT NULL,
    name TEXT NOT NULL,
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    PRIMARY KEY (scope_id, group_id)
);

CREATE INDEX idx_agent_group_name ON echo_product_agent_group(scope_id, name, group_id);
```

#### `echo_product_chat_turn`

原根轮次的状态、代次和版本。

```sql
CREATE TABLE echo_product_chat_turn (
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

CREATE INDEX idx_chat_turn_conversation ON echo_product_chat_turn(workspace_id, conversation_id, created_at, turn_id);
```

#### `echo_product_chat_control`

HITL、输入、命令、日志代次及控制事实。

```sql
CREATE TABLE echo_product_chat_control (
    workspace_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    control_id TEXT NOT NULL,
    turn_id TEXT REFERENCES echo_product_chat_turn(turn_id),
    control_kind TEXT NOT NULL,
    status TEXT NOT NULL,
    revision BLOB NOT NULL CHECK (typeof(revision) = 'blob' AND length(revision) = 8),
    position BLOB CHECK (position IS NULL OR (typeof(position) = 'blob' AND length(position) = 8)),
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    activity_body_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    PRIMARY KEY (workspace_id, conversation_id, control_id)
);

CREATE INDEX idx_chat_control_pending ON echo_product_chat_control(workspace_id, conversation_id, control_kind, status, position, control_id);

CREATE INDEX idx_chat_control_active_scope ON echo_product_chat_control(control_kind, status, workspace_id, conversation_id, control_id);
```

#### `echo_product_chat_projection`

当前发布位置、原生来源及选择结果，提供已提交上界。

```sql
CREATE TABLE echo_product_chat_projection (
    workspace_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    publication_key TEXT NOT NULL,
    turn_id TEXT REFERENCES echo_product_chat_turn(turn_id),
    source_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    selection_present INTEGER NOT NULL CHECK (selection_present IN (0, 1)),
    selection_content_id TEXT REFERENCES echo_agent_content_blob(content_id),
    revision BLOB NOT NULL CHECK (typeof(revision) = 'blob' AND length(revision) = 8),
    CHECK (selection_present = 1 OR selection_content_id IS NULL),
    PRIMARY KEY (workspace_id, conversation_id, publication_key)
);
```

#### `echo_product_chat_usage`

原轮次的模型用量证据。

```sql
CREATE TABLE echo_product_chat_usage (
    turn_id TEXT NOT NULL REFERENCES echo_product_chat_turn(turn_id),
    usage_id TEXT NOT NULL,
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    PRIMARY KEY (turn_id, usage_id)
);
```

#### `echo_product_chat_change`

按地址和序号保留的有界聊天日志。回放只读这一份历史。

```sql
CREATE TABLE echo_product_chat_change (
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

#### `echo_product_schedule`

调度定义、代次、控制修订、启停和下一次触发时间。

```sql
CREATE TABLE echo_product_schedule (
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

CREATE INDEX idx_schedule_due ON echo_product_schedule(scope_id, enabled, next_due_at, schedule_id);

CREATE INDEX idx_schedule_current ON echo_product_schedule(scope_id, retired, schedule_id);
```

#### `echo_product_occurrence`

原调度槽、接纳时的证明、状态及对应投递身份。

```sql
CREATE TABLE echo_product_occurrence (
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
    FOREIGN KEY (scope_id, schedule_id) REFERENCES echo_product_schedule(scope_id, schedule_id),
    FOREIGN KEY (scope_id, delivery_id) REFERENCES echo_product_notification_obligation(scope_id, delivery_id)
);

CREATE INDEX idx_occurrence_pending ON echo_product_occurrence(scope_id, status, scheduled_at, occurrence_id);
```

#### `echo_product_notification_obligation`

已接纳投递、原接收人键、载荷、当前尝试和下一次可接纳时间。

```sql
CREATE TABLE echo_product_notification_obligation (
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

CREATE INDEX idx_delivery_pending ON echo_product_notification_obligation(scope_id, status, next_attempt_at, delivery_id);

CREATE INDEX idx_delivery_target ON echo_product_notification_obligation(scope_id, target_key, status, delivery_id);
```

#### `echo_product_notification_attempt`

每一次原始投递尝试的身份、序号、状态和证据。

```sql
CREATE TABLE echo_product_notification_attempt (
    scope_id TEXT NOT NULL,
    delivery_id TEXT NOT NULL,
    attempt_id TEXT NOT NULL,
    attempt INTEGER NOT NULL CHECK (attempt > 0),
    status TEXT NOT NULL,
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    PRIMARY KEY (scope_id, delivery_id, attempt_id),
    UNIQUE (scope_id, delivery_id, attempt),
    FOREIGN KEY (scope_id, delivery_id) REFERENCES echo_product_notification_obligation(scope_id, delivery_id) ON DELETE CASCADE
);
```

#### `echo_product_review_candidate`

工作区的审核候选及当前处理状态。

```sql
CREATE TABLE echo_product_review_candidate (
    scope_id TEXT NOT NULL,
    candidate_id TEXT NOT NULL,
    status TEXT NOT NULL,
    revision BLOB NOT NULL CHECK (typeof(revision) = 'blob' AND length(revision) = 8),
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    updated_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, candidate_id)
);

CREATE INDEX idx_evidence_inbox ON echo_product_review_candidate(scope_id, status, updated_at, candidate_id);
```

#### `echo_product_review_operation`

审核操作、目标和持久回执。

```sql
CREATE TABLE echo_product_review_operation (
    scope_id TEXT NOT NULL,
    review_id TEXT NOT NULL,
    status TEXT NOT NULL,
    revision BLOB NOT NULL CHECK (typeof(revision) = 'blob' AND length(revision) = 8),
    payload_content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    updated_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, review_id)
);

CREATE INDEX idx_review_pending ON echo_product_review_operation(scope_id, status, updated_at, review_id);
```

### 基础设施和共享服务

#### `echo_agent_database_metadata`

数据库身份、宿主代次、工作区和格式。检查格式先于业务读取。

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

#### `echo_agent_content_blob`

按 codec、摘要和长度校验的原文。二进制保留原始字节。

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

#### `echo_agent_content_hash_window`

大内容分段校验窗口，支持有界读取。

```sql
CREATE TABLE echo_agent_content_hash_window (
    content_id TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id) ON DELETE CASCADE,
    window_index INTEGER NOT NULL CHECK (window_index >= 0),
    byte_length INTEGER NOT NULL CHECK (byte_length BETWEEN 1 AND 65536),
    sha256 BLOB NOT NULL CHECK (length(sha256) = 32),
    PRIMARY KEY (content_id, window_index)
);
```

#### `echo_agent_memory_kv_head`

记忆键的当前修订和最近操作见证。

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

#### `echo_agent_memory_kv`

记忆的当前值与内容引用。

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

#### `echo_agent_memory_kv_fts`

派生全文检索索引。SQLite 管理其五张影子表。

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

#### `echo_agent_mutation_operation`

记忆和演进操作的准备、提交、未决或撤销事实。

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

CREATE INDEX idx_mutation_pending ON echo_agent_mutation_operation(scope_id, phase, updated_at, operation_id);

CREATE INDEX idx_mutation_kind_target ON echo_agent_mutation_operation(scope_id, mutation_kind, target_key);
```

#### `echo_agent_change_entry`

每次变更的原始内容引用和变更来源。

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

#### `echo_agent_trace_run`

诊断运行摘要与原执行的关联。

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

CREATE INDEX idx_trace_run_session ON echo_agent_trace_run(scope_id, session_id, created_at, trace_run_id);

CREATE INDEX idx_trace_run_parent ON echo_agent_trace_run(scope_id, parent_run_id, created_at, trace_run_id);
```

#### `echo_agent_trace_event`

有序诊断事件及载荷引用，不授权业务结算。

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

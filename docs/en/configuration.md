# EKO Configuration Guide

## Task modes

Open **Settings → Capabilities and extensions → Modes** to see the five built-in
modes and the workspace default. Choose **New mode**, enter a name, and add a
prompt or select skills, MCP servers, plugins, Hooks or tools. A tool list
narrows the permitted tools. Existing permission and approval rules still apply.
Keep credentials out of prompts.

Custom modes are saved locally for the current workspace. Use **Edit** to change
or delete one. Saving a new mode here leaves the task selection unchanged.
Editing a selected mode affects future sends. Deleting it restores the default.
Submitted messages keep their original settings.

## Maximum Subagent depth

Use the GUI configuration panel or the EKO-owned top-level YAML value below. Only integers 1, 2 and 3 are accepted; the default is 1. Primary is layer 0. Changes apply to new runs/turns; existing runs, new tasks within them, retries and recovery keep their original binding. Invalid configuration files fail explicitly instead of silently loading defaults.

```yaml
max_subagent_depth: 1
```

This does not change concurrency or Framework defaults and does not require a TaskRun for a lightweight agent_tool call. Historical runs without a trustworthy binding cannot obtain new delegation permission from this setting. See [ADR 0052](adr/0052-gui-subagent-depth-policy.md).

EKO owns `EkoConfig` and the `~/.echo` data root in app-core. Runtime bootstrap
selects the provider-neutral fields used by the framework's `FrameworkConfig`,
typed `PermissionMode`, and explicit paths; the framework does not discover EKO
configuration files.

## Location and Priority

The main configuration is resolved in this order:

1. `--config <path>`
2. `EKO_CONFIG`
3. `./eko.yaml`
4. `~/.echo/config.yaml`

`EKO_DATA_DIR` overrides the complete product data root. GUI, TUI, CLI/JSONL,
and channels read the same `EkoConfig`; secret-bearing files use restrictive
local permissions.

## Model Configuration

Provider entries hold shared connection and authentication settings. Configured
models select their own protocol and input modalities:

```yaml
model:
  default_model_id: "gateway:main"

model_providers:
  gateway:
    name: "Team Gateway"
    base_url: "https://gateway.example/v1"
    api_key_env: "TEAM_LLM_KEY"
    requires_api_key: true
    default_api_protocol: "responses"

configured_models:
  - id: "gateway:main"
    display_name: "Main Model"
    provider: "gateway"
    model: "main-model"
    api_protocol: "responses"
    input_modalities: ["text", "image"]
    enabled: true
    max_tokens: 8192
    context_window: 396000
```

Supported protocols are `chat_completions`, `responses`, and `anthropic`.
Supported modalities are `text`, `image`, `audio`, and `video`; `text` remains
enabled for every model. Runtime selection uses the model's `api_protocol`, not
the provider default. See [Provider architecture](./architecture/providers.md).
The top-level `model` section owns only `default_model_id`; connection,
credentials, protocol, sampling, and context fields are never mirrored there;
unknown fields in this section are rejected.

The `agent` section deserializes directly into framework `AgentSettings`. EKO
supplies product defaults but does not maintain a parallel Agent settings DTO.
Tools, workspace memory, and human-loop support are fixed EKO capabilities;
the EKO YAML schema therefore does not accept the framework's generic
`enable_tools`, `enable_memory`, or `enable_human_in_loop` switches.

## Agent and Compression

`/compress [focus]` and `/compact [focus]` use the installed policy. TUI accepts
the same focus text; the GUI provides an optional field. The ineffective
`keep_messages` option is removed. One request can expand the soft recent
allowance; exceeding the hard input budget fails explicitly. The GUI 75% hint
is advisory. Pre-model admission accounts for tool/format overhead and protected
context. TaskRuntime projections preserve the goal, recovery state and recent
user steers; ConversationStore retains full history.
See [ADR 0048](./adr/0048-context-compression-product-policy.md).

| Field | Meaning |
| --- | --- |
| `tool_timeout_ms` | Timeout for one tool call |
| `max_tool_output_tokens` | Context budget for one tool result; full output can be persisted as an artifact |
| `token_limit` | Explicit compression threshold; `0` uses model/application policy |
| `compress_strategy` | `summary`, `hybrid`, `sliding`, or `adaptive` |
| `compress_window` | Default `0`: recent turns use 25% of the window, capped at 20K tokens. A positive value explicitly selects the legacy message cap |
| `subagent_timeout_secs` | Default Subagent timeout; `0` means no timeout |

EKO layered workspace memory is file-backed. The application does not enable
SQLite stores.

## MCP, Hooks, and Webhooks

MCP configuration priority is `--mcp-config`, YAML `mcp.config_path`,
`MCP_CONFIG_PATH`, then `~/.echo/mcp.json`. User-configured MCP entries take
precedence over Plugin entries with the same name. Configuration mutations use
`ExtensionControlService` and `McpConfigRuntime` durable settlement.

Hooks merge from `eko.yaml`, `~/.echo/hooks.yaml`, and the project `.echo` file.
Webhook secrets are used for HMAC-SHA256 signatures and are excluded from
ordinary event logs.

## Project Instructions

EKO reads the current project's repository-standard root-to-working-directory chain of
`AGENTS.md` and `AGENTS.override.md`, then combines its own files:

- `~/.echo/user.md` for user-level preferences;
- `<project>/.echo/learned-rules.md` for RulePromoter output without a separate
  linked workspace; linked workspaces use `<workspace>/.echo/learned-rules.md`;
- `<cwd>/.echo/local.md` for machine/directory-specific instructions.

`AGENTS.md` files from the project root through the working directory enter one
instruction projection. A linked workspace takes its project root from
`Workspace.project_root`. `.echo/AGENTS.md` is not a product instruction source
and is never renamed into `learned-rules.md`. See [ADR 0028](./adr/0028-current-product-schema-authority.md).

## Plugins and Skills

Plugins live in user or project plugin roots. User Skills live in
`~/.echo/skills/`; project Skills live in `<project>/.echo/skills/`; desired enablement is stored in
`~/.echo/enabled-skills.json`. Install, enable, disable, and upstream sync use
an atomic version 3 flat policy whose entries contain only `{enabled}`, plus
immediate typed runtime reconciliation. Obsolete category, baseline,
generation, identity, and repair-debt fields are ignored while external Skill
enablement is preserved. Corrupt files fall back to an empty set; EKO has no
bundled or default-enabled Skills and injects no methodology baseline.
Repository `.agents/skills/` files are development guidance, not runtime
content. Project Skills are discovered by the current project runtime, are not
written to the user enablement file, and are not removed by user Skill
uninstall. See [Skill operations](./operations/skill-sync.md).

## Channels and Environment

QQ and Feishu use the `channels` section and corresponding environment
variables. Channels are a complete Agent surface and share the same chat
driver, TaskRuntime, HITL, and memory authority as GUI and TUI.

### Personal Weixin (source candidate; compilation and native checks pending)

Personal Weixin uses `channels.weixin` and the existing channel page's QR flow,
without a WeChat password, AppID or AppSecret form. QR encoding stays local.
Numeric verification is confined to its dedicated interaction. Refresh/cancel
retain original challenge identity; a late confirmation cannot replace newer
configuration. The backend publishes account/token/scanner identity and persisted
credential generation only after the original ConfigState owned-save/CAS commits.
Ordinary configuration, status and Debug omit tokens, context, QR content and
verification codes. Existing restrictive local file permissions remain in use;
credentials do not enter prompts or logs. The empty configuration is:

```yaml
channels:
  weixin:
    enabled: false
    account: null
    notifications: {}
```

The candidate distinguishes configured/authorized, authenticated-poll Ready,
and a send's Accepted. Saving or starting is not online evidence, and Accepted
does not establish phone receipt. `-14` requires reauthentication. Forget removes
local credentials/protocol state without claiming server revocation or deleting
history or unsettled notifications. One active account accepts only the scanning
user's direct text into the original Agent/TaskRun/HITL. Account replacement does
not reuse old context, session or human-request identity. Groups/media/mixed media
do not execute remaining text. No OpenClaw Gateway or desktop injection is used.

The scheduled-task page can enable a notification for the exact task definition,
addressed to the scanning user of the connected account. A prior phone direct
message is required to capture its original context reference. `notifications`
is EKO configuration, not a new product field on generic CronTask. Original
occurrence admission freezes account, credential generation, peer, context
reference, workspace, channel conversation and definition in the same TaskRuntime
journal commit. Later configuration/project/login changes cannot retarget it.
Actual completion results and artifact references use the original DeliveryLedger/
TaskRuntime journal. Notification failure/Unknown does not alter task outcome or
rerun its prompt; possibly sent Unknown effects are not automatically repeated.
Sending windows, quotas, no-context and restart behavior require real service
checks, without delivery guarantees.

Control completion comes from the original effect owner's typed result, not
rendered text or stream EOF. A confirmed no-admission result durably defers the
same provider ID/payload and withholds ACK for retry. An uncertain or partial
effect durably records Unknown before a recovery receipt and cannot auto-replay.
The native channel commands explicitly accept snake_case argument keys, matching
the existing endpoints and Tauri bridge.

After original configured-channel startup, recovery scans original completed runs
in global and registered workspace journals. Frozen occurrence/target identity
reconstructs only notification work that never started, without rerunning the
prompt or changing TaskRun Completed. Existing Accepted is not resent; a started
unknown effect stays Unknown. Missing identity or durability remains a diagnostic.

While queued, the original input pump's Weixin reply route retains only receiver,
exact-message context and fenced-message-template data, without a response task,
SessionStreamReceipt or delivery permit. After claim, the same single pump
concurrently drives its original foreground and reply consumer through the
original bounded sender; no Weixin inbox is added. Explicit absent context stays
bound to the original message rather than borrowing a later peer token.

**Pressure checks remain unrun:** the original pump's data route targets the
previous 32-response-slots → blocked strict cursor → unreachable later `/reply`
counterexample. Explicit Steer retains tracked live injection. Once durable input and the original
supervised observer own it, the response acknowledges persistence while awaiting
processing, without awaiting drain or adding a same-run output waiter. The original
owner records later drain/recovery; acceptance does not claim application. The greater-than-32 plus later
`/reply` regression, compilation and native checks have not run. Source wiring
is not verified closure or complete Weixin/HITL Outcome acceptance. This candidate has no compilation or native
acceptance; local fixtures, frontend checks, real GUI authentication/phone
messages and main CI require separate evidence. Only the user performs final
real authentication and sending in the GUI. The first-party protocol reference
is [openclaw-weixin 874637a0, 2.4.10, MIT](https://github.com/Tencent/openclaw-weixin/tree/874637a0dbc24050f72d1385add4fc6170a2d726).
See [ADR 0054](adr/0056-personal-weixin-channel.md).

| Variable | Purpose |
| --- | --- |
| `EKO_DATA_DIR` | Override the `~/.echo` data root |
| `EKO_CONFIG` | Main configuration file |
| `MODEL_NAME` | Default value for CLI `--model` |
| `MCP_CONFIG_PATH` | MCP configuration file |
| `EKO_UV_PATH` | `uv` path for analytics runtime |
| `RUST_LOG` | Rust log filter |
| `HTTP_PROXY` / `HTTPS_PROXY` | HTTP proxy |

Legacy `.lsp.yaml` is no longer parsed or hot-reloaded. Discovery only reports that LSP has retired; the original file is preserved.

## IM replies to human-loop requests

Each active EKO channel approval, input or selection prompt supplies a response target. Reply with `/reply <response-target> <answer>`; use `/reply <response-target> /cancel` to decline. Approval answers retain `y`, `a`, `n [reason]` and `m [feedback]`; selection accepts its original option number or name. Free-text input preserves its answer suffix, including Unicode and newlines. A pending request is not answered by bare text. Missing, old, non-front or foreign-session targets are rejected and do not become normal chat; ordinary text without a pending request remains chat.

Submission is distinct from the original provider/dispatcher's effective answer. GUI replies carry the original delivered scope and target across page changes; historical events without a target are not activated. See [ADR0053](adr/0053-im-cron-gui-control.md) for the contract and the pending Rust/native, live composition and IM/cron qualification boundaries. The identity source checkpoint does not claim that the complete channel management page or native platform delivery has been verified.

## Domain method declarations

An enabled plugin may add one package-root `domain.yaml`. It declares
`schema_version: 1`, nonempty `method`, optional `default_subagent_roles`, and
explicit `allowed_tools`, `required_artifacts`, `execution_checks`,
`acceptance_criteria`, `review_checklist` and `inputs` lists. Unknown fields or
invalid declarations reject the candidate through the original publication
error path. No declaration means an ordinary plugin, not an implicit domain.
Manifest name and optional version are not duplicated in this file.

The existing chat/task request accepts optional `domain_plugin` (GUI camelCase
`domainPlugin`). Omission keeps General. The original input queue stores that
selection with its payload identity; it cannot change an active run by steering.
New non-General `domain_profile` requests must select a plugin instead. Historical
profile names remain readable; they do not authorize new professional execution.

Inputs are normalized package-relative files. Selected/dependent package content,
monitors, output styles and the actually active global style provider contribute
to the binding; pure theme colors do not. A changed or missing source blocks new
execution instead of replacing the run's original rules. Known sensitive values
cannot be copied into a binding or journal. Manual terminal/MCP interaction is
unaffected. See [the example](../../examples/domain-plugin/README.md). Current
source work is uncompiled and adhoc background delegation remains incomplete.

Saved, never-started Weixin inputs are restored to their original workspace and message context after authenticated Ready; attempted or uncertain work remains recovery-required. Recovery uses the original verified committed-prefix guarantee; incomplete uncommitted tails are distinct from corruption or claimed work. This source candidate has no build or native acceptance.

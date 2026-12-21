# Echo 配置指南

## GUI 设置入口

打开设置默认进入“模型”，可以在这里管理供应商和默认模型。设置导航分为四组。

| 分组 | 菜单 |
| --- | --- |
| 基础 | 模型、基础配置、IM 渠道 |
| 能力与扩展 | 模式、工具与权限、MCP、技能、插件 |
| 智能与自动化 | 记忆与自进化、定时任务、Hooks |
| 高级（默认折叠） | 数据备份与恢复、运行诊断、沙箱、Worktree |

“基础配置”直接打开智能体层数、系统提示词等常用应用配置，无需先展开“高级”；基础配置沿原保存接口
持久化并读取后端保存结果，不改变运行中任务或既有恢复的配置绑定。旧入口不再拥有独立设置页：
`sessions`、`archives` 兼容映射到“数据备份与恢复”，`compress`、`audit`、`observability` 映射到
“运行诊断”，`evolution` 映射到“记忆与自进化”；直接打开旧 ID 或高级设置项时会自动展示高级分组，
不产生空白设置页。

**设置 → 能力与扩展 → 模式** 列出五种只读的内置模式，并标出工作空间的默认模式。
点击“新建模式”，填写名称，再填写提示词或选择至少一项能力。可以选择技能、MCP、插件、
Hooks 和工具调用。工具清单留空时沿用已有权限，指定后仅在原有权限范围内使用所选工具，
审批规则照常生效。请勿在提示词中填写密钥。

自定义模式保存在本机当前工作空间。点击自定义模式旁的“编辑”可修改或删除它。
从设置直接保存的新模式需要回到任务中选择。编辑当前选中的模式会更新后续发送的内容，
删除它会恢复工作空间默认模式。已提交的消息保留原模式。

“记忆与自进化”提供记忆管理和自进化两个入口。打开自进化先看学习建议，可展开全部依据、核对适用范围，再编辑、采纳或拒绝。可撤销的采纳项、过期建议、长期记忆、协作规则、技能和变更记录分别查看。读取失败可单独重试。

审核操作固定原工作区并核对候选版次或内容摘要，旧候选缺少校验信息时要求刷新。界面分别显示文件变更、审核结果和显示刷新状态。提示已写入但显示刷新失败时，只重试刷新。提交结果未知时先核对原回执，避免重复采纳或激活。技能激活遇到文件被外部修改会保留原件并报告冲突。完整实现边界见 [ADR 0082](adr/0082-architecture-boundaries.md)。

“运行诊断”以页内标签
组合原运行观测与审计日志，保留审批和工具风险记录；“数据备份与恢复”承载原会话页中的应用备份/恢复
表单，保留创建、恢复、外部依赖显示与错误处理。

会话检查点不再位于设置页：左侧会话列表的每条会话提供“会话检查点”入口，打开弹层后沿用原列表、
创建与恢复能力。左侧列表底部提供“已归档会话”入口，复用原归档面板恢复或永久删除会话。上下文压缩
位于聊天输入框的上下文用量区域，通过“上下文压缩”按钮打开原压缩面板；设置中不再保留“压缩”入口。

QQ、飞书、钉钉、个人微信和企业微信统一从“设置 → 基础 → IM 渠道”管理；主侧栏的“IM 渠道”快捷入口
也打开同一页面。渠道页保留设置分类导航；基础配置不再显示IM渠道区块、跳转按钮或QQ、飞书、钉钉
表单。该页保留启用、App ID、密钥和飞书连接模式等配置，
以及连接、断开、应用配置并重连。密钥留空保留已存值，只有明确选择清除才移除；保存
失败保留当前草稿。保存配置与真实连接状态分别确认，保存成功不代表渠道在线。

## 消息提交与排队

侧栏“最近任务”默认展开，点击标题可折叠或重新展开。

新会话首条消息直接提交并启动；等待启动回执时显示“正在提交”，不会把首条消息当作Steer
追加输入。正在执行的会话收到追加输入时才进入排队流程。历史中的执行失败按原记录显示，
显示错误不会重写会话内容或把失败当作最终回答。

## 最大子智能体层数

在 GUI“设置 → 基础 → 基础配置”或 Echo 独有的顶层 YAML 字段中设置。只接受整数 1、2、3，默认 1；主智能体为第 0 层。仅对新运行/turn 生效，已运行任务及同 Run 新任务、重试和恢复保持原绑定。非法配置文件明确失败，不静默加载默认配置。

```yaml
max_subagent_depth: 1
```

这不是并发数，不改变框架默认，也不要求轻量 agent_tool 创建 TaskRun。历史缺少可信绑定的运行不能从当前设置获得新委派许可。见 [ADR 0052](adr/0052-gui-subagent-depth-policy.md)。

## 配置位置与优先级

Echo 在 app-core 中拥有 `EkoConfig` 与 `~/.echo` 数据根。runtime bootstrap 只选择
framework `FrameworkConfig` 所需的 provider-neutral 字段、typed `PermissionMode` 和显式
路径；framework 不发现 Echo 配置文件。
绝对 `EKO_DATA_DIR` 可以覆盖整个产品数据根，适合测试或隔离实例。GUI 启动只接受绝对路径，显式相对路径报错。默认用户根为 `~/.echo`，工作区与项目状态目录为 `.echo/`；旧 `.eko` 数据原样保留，不自动搬迁、合并、删除或回读。

主配置查找顺序：

1. `--config <path>`
2. `EKO_CONFIG`
3. `./eko.yaml`
4. `~/.echo/config.yaml`

GUI、IM与cron读取同一份 `EkoConfig`；独立console产品不再是配置消费者。GUI 变更通过统一 AppState mutation
原子保存；包含密钥的配置在 Unix 上写成 `0600`。

Echo channel 通过 `AgentPool` 复用与其它 surface 相同的 provider/model 解析和显式
`LlmClient`，不调用 framework 的 `AgentChannelHandler` 便捷构造器。framework 独立复用方
使用 `AgentChannelHandler::from_config` 时必须显式传入 `LlmConfig`，或使用
`from_config_with_client` 传入已构造的共享 client；不存在默认 LLM 或环境变量回退。

## 推荐配置

GUI 用户优先在“设置 → 模型”中管理 Provider 和模型。手写 YAML 时可从
`config/eko.example.yaml` 开始，核心结构如下：

Echo 已取消 `temperature` 配置与界面参数；连接测试、doctor、主 Agent、只读及写入 Subagent、
IM/cron 的共用装配和模型热换均不发送该参数。推理深度（thinking/reasoning）、最大输出 tokens
和上下文窗口仍按各自已有合同处理，取消 temperature 不代表模型支持所有推理参数。
旧文件中的该字段不再进入模型配置或请求；本次程序修改不会重写用户的真实配置文件。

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

agent:
  name: "echo-assistant"
  tool_timeout_ms: 120000
  max_tool_output_tokens: 8000
  token_limit: 0
  compress_strategy: "summary"
  compress_window: 0
  subagent_timeout_secs: 600

mcp:
  config_path: null

channels:
  qq:
    enabled: false
    app_id: ""
    client_secret: ""
  feishu:
    enabled: false
    app_id: ""
    app_secret: ""
    mode: "long_poll"
  weixin:
    enabled: false
    account: null
    notifications: {}
  session:
    timeout_minutes: 60
    reset_keywords: ["重置对话", "新对话"]
    reset_commands: ["/reset", "/clear", "/new"]

webhooks:
  endpoints: []

hooks: {}

logging:
  level: "info"
```

## Provider 与模型

在 **设置 → 模型 → 添加 Provider** 选择 Kimi、GLM、DeepSeek 或自定义。预设会填入官方根地址。GLM 可选择标准 API 或 Coding Plan。填写对应的 API Key 或配置下表中的环境变量，保存后选择模型。每次切换预设都会清空未保存的密钥。自定义入口保留自选地址、模型 ID 和协议。

| 预设 | 密钥环境变量 | 思考选项 |
| --- | --- | --- |
| Kimi | `MOONSHOT_API_KEY` | K3 系列为低、高、最高，默认最高。K2.7 Code 始终开启，K2.6 可以开关 |
| GLM | `ZHIPU_API_KEY` | 5.4 和 5.3 系列为低、高、最高，默认最高。5.2 为关闭、高、最高。支持思考的 4.5 至 5.1 型号提供开关 |
| DeepSeek | `DEEPSEEK_API_KEY` | Flash 和 V4 Pro 为关闭、低、高、最高，默认高 |

“自动”使用服务端默认行为，切换默认模型后回到自动。使用中转时填写实际模型 ID，网关还需支持该协议的思考参数。若网关自行改名，Echo 可能无法判断可用档位。

Provider 保存共享连接与认证；模型保存调用协议、输入能力和模型参数。运行时不根据
品牌名猜协议。

聊天输入框、模型下拉列表和支线对话的模型选择均显示 `Provider / 模型名称`；Provider
优先使用用户配置的名称，名称查询不可用时回退唯一标识；模型名称优先使用自定义显示名。不同Provider下的同名模型因此可以
直接区分，选择仍按完整模型ID提交，不改变连接、协议或凭据。

支持的 `api_protocol`：

- `chat_completions`
- `responses`
- `anthropic`

支持的 `input_modalities`：`text`、`image`、`audio`、`video`。`text` 始终保留。

密钥解析顺序是 Provider `auth_token`，然后 Provider `api_key_env` 指向的环境变量。
GUI沿原配置保存接口管理Provider密钥；环境变量仍按`api_key_env`解析。不保留独立console Provider命令，也不把密钥写入日志。

`default_api_protocol` 只用于添加模型时的默认选择，运行时以模型自己的
`api_protocol` 为准。完整决策见 [Provider 架构](./architecture/providers.md)。
顶层 `model` 只保存 `default_model_id`；connection、credential、protocol、sampling 与
context 字段不会再镜像到这里；该 section 的未知字段会被拒绝。

`agent` section 直接反序列化为 framework `AgentSettings`。Echo 只提供产品默认值，不再
维护平行的 Agent settings DTO。

本地 OpenAI-compatible 服务示例：

```yaml
model_providers:
  local:
    name: "Local"
    base_url: "http://127.0.0.1:11434/v1"
    requires_api_key: false
    default_api_protocol: "chat_completions"

configured_models:
  - id: "local:llama"
    display_name: "Local Llama"
    provider: "local"
    model: "llama3.1"
    api_protocol: "chat_completions"
    input_modalities: ["text"]
    enabled: true
```

## Agent 与压缩

GUI压缩面板及保留应用入口沿当前策略处理可选重点文本；不再提供独立TUI压缩界面。旧 `keep_messages` 参数已移除，命令不覆盖已安装的预算。
最新请求超过软预算时原文可以扩展保留，超过硬输入预算则报错。GUI 的 75% 提示只是建议；
实际压缩在模型调用前扣除工具/格式定义与 protected 内容后判断。
Goal、recovery capsule 和最近用户 steer 由 TaskRuntime projection 保留，完整历史仍由
ConversationStore 保存。详见 [ADR 0048](./adr/0048-context-compression-product-policy.md)。

Echo 主 Agent 不设置固定的推理／工具迭代轮数上限，持续执行至完成或取消；基础配置不提供该参数。
旧配置文件中的 `agent.max_iterations` 会被忽略，保存时不再写出。
内置只读、可写 Subagent 及其 Fork 实例默认同样不设置固定迭代轮数上限；自定义角色可通过
`max_turns` 显式指定有限上限，未声明时不会回落到框架默认的 10 轮。

工具、workspace memory 与 human-loop 是 Echo 固定启用的完整 Agent 能力；Echo YAML 不接受
framework 通用的 `enable_tools`、`enable_memory`、`enable_human_in_loop` 开关。

| 字段                     | 含义                                                         |
| ------------------------ | ------------------------------------------------------------ |
| `tool_timeout_ms`        | 单次工具调用超时                                             |
| `max_tool_output_tokens` | 单个工具结果进入模型上下文的预算，完整输出仍可落盘恢复       |
| `token_limit`            | 显式上下文压缩阈值；`0` 使用模型窗口/应用策略                |
| `compress_strategy`      | `summary`、`hybrid`、`sliding` 或 `adaptive`                  |
| `compress_window`        | 默认 `0`：近期原文按窗口 25%、至多 20K token 选择完整 turn；正数显式使用旧消息条数上限 |
| `subagent_timeout_secs`  | Subagent 派发默认超时；`0` 表示无超时                        |

Echo 的 workspace memory 由文件化 layered memory 管理。不要在应用配置里启用 SQLite
store；framework 的其它复用方是否使用 SQLite 与 Echo 无关。

## MCP

MCP 配置源优先级：

1. `--mcp-config <path>`
2. YAML `mcp.config_path`
3. `MCP_CONFIG_PATH`
4. `~/.echo/mcp.json`

```json
{
  "mcpServers": {
    "example": {
      "command": "npx",
      "args": ["-y", "example-mcp-server"],
      "disabled": false,
      "env": {
        "EXAMPLE_TOKEN": "${EXAMPLE_TOKEN}"
      }
    }
  }
}
```

Echo 对用户配置的 MCP 不做权限级拦截。stdio 命令只做明显输入校验；HTTP endpoint
允许本地/内网明文地址，远程地址要求 HTTPS。Plugin 与用户 MCP 同名时，用户配置优先。
所有配置 mutation 进入 `ExtensionControlService` 并由 `McpConfigRuntime` durable commit +
真实 reconcile；health 按 captured workspace authority scope 保存，不读取 bootstrap Agent 的
全局 map。

浏览器自动化通过用户自行配置的 MCP 服务提供；应用不再内置或自动启动 Playwright MCP。

Echo 当前不提供内置联网搜索：应用装配时移除框架内置 `web_search`，它不会出现在工具目录或
首轮可见工具中。已知 URL 使用 `web_fetch`/`web_extract`；需要搜索时由用户配置的 MCP 搜索
工具提供，并按实际注册的暴露名出现在工具目录。Provider 原生搜索尚未接入，留待后续单独的
Provider 能力验证。

## Hooks 与 Webhooks

Hook 合并顺序从低到高：

1. `eko.yaml` 内嵌 `hooks`
2. `~/.echo/hooks.yaml`
3. `<project>/.echo/hooks.yaml`

config watcher 监听 create/modify/remove 和原子保存；Hooks 通过 `ExtensionControlService` 热发布。修改 model/MCP/runtime topology 仍应通过
对应统一 mutation 或重启，不依赖通用文件 watcher 猜测重建。Hook reload 使用 admission
时捕获的 workspace project root，process cwd 不参与 workspace identity。

Webhook endpoint 示例：

```yaml
webhooks:
  endpoints:
    - url: "https://example.test/eko"
      events: ["chat_completed", "tool_failed"]
      secret: "replace-me"
```

secret 用于 HMAC-SHA256 签名，不会写入普通事件日志。

## Plugin 与 Skill

- 用户 Plugin：`~/.echo/plugins/`
- Project Plugin：`<project>/.echo-agent/plugins/`
- Local Plugin：`<project>/.echo-agent/plugins.local/`
- 用户 Skill：`~/.echo/skills/`
- 项目 Skill：`<project>/.echo/skills/`
- Skill 启用状态：`~/.echo/enabled-skills.json`

Plugin 使用根 `plugin.json` 和固定组件位置。Skill 安装、启用和上游同步见
[Skill 同步](./operations/skill-sync.md)。

### Skill 启用状态与 settlement

`enabled-skills.json` 是外部 Skill 启停策略的唯一持久文件。version 3 schema 只包含
flat Skill map，每项为 `{enabled}`，通过同目录 staging 与 `atomic_write` 原子替换。
旧文件中的 `category`、`baseline`、generation、operation identity、content identity 与
repair debt 字段会被忽略，但已有外部 Skill 的 `enabled` 选择会保留。损坏或不可读配置
回退空集合并记录 warn；Echo 不再生成默认启用集。项目 Skill 由当前项目的运行时直接发现，
不写入用户启用文件，也不受用户 Skill 的卸载操作影响。

`ExtensionControlService` 在同一 mutation 锁内写文件，再向 global seed、已加载 workspace
和 AgentPool 发布。`SkillSyncReceipt` 只返回本次操作的 `Settled` 或 `Degraded` 即时结果及
逐 target 错误。文件已写但运行时同步失败时不回滚配置；下一次 Skill 操作、应用启动或
workspace load 会重新读取 flat policy 并收敛，不保留精确重放状态。Echo 不扫描源码树
`skills/`，也不向 Agent 注入方法论 baseline；仓库 `.agents/skills/` 仅用于开发协作。

## 项目指令

Echo 使用当前项目标准 `AGENTS.md` / `AGENTS.override.md` 的 root-to-cwd chain，并组合 Echo 自己的
用户/项目/本地记忆投影。应用不会把 `.echo-agent/AGENT.md` 或 `CLAUDE.md` 当成 Echo
项目指令来源。

常用 Echo 文件：

- `~/.echo/user.md`：用户级长期偏好
- `<project>/.echo/learned-rules.md`：无独立 workspace 时的已采纳项目规则；链接 workspace
  使用 `<workspace>/.echo/learned-rules.md`
- `<cwd>/.echo/local.md`：本机/目录级说明

项目根及其子目录中的 `AGENTS.md` 会进入同一个 instruction projection；链接 workspace 的
项目根由 `Workspace.project_root` 指定。`.echo/AGENTS.md`
不是产品指令源，也不会被重命名为 `learned-rules.md`。详见
[ADR 0028](./adr/0028-current-product-schema-authority.md)。

## Channel

QQ、飞书和钉钉在 GUI 的“IM 渠道”页编辑，底层配置仍位于 `channels`，复用原渠道配置版本
与保存接口；不需要在基础配置重复录入。环境变量覆盖：

```bash
QQ_APP_ID=...
QQ_CLIENT_SECRET=...
FEISHU_APP_ID=...
FEISHU_APP_SECRET=...
DINGTALK_CLIENT_ID=...
DINGTALK_CLIENT_SECRET=...
```

在 **IM 渠道** 选择卡片。个人微信扫码后在手机上确认。QQ 也支持扫码，绑定凭据保存在本机。需要手动输入 QQ 凭据时，先取消当前扫码，再选择更多连接方式。企微提供扫码、手动配置以及对话范围管理。点击 **保存并连接** 会启用该渠道并尝试启动。高级设置可独立保存。**断开** 仅停止当前实例，**停用渠道** 会保留本机凭据并关闭下次自动连接。

### URL 回调和空闲时间

QQ、飞书和钉钉默认采用长连接。回调模式需要平台能访问的 HTTPS 地址。建议将 HTTPS 入口转发到回环地址，透传原始正文、查询参数及平台签名头。监听成功后，请在平台验证回调，再发送一条测试消息确认回复。Echo 不会自动建立公网隧道。

| 渠道 | 本机默认入口 | 回调验证 |
| --- | --- | --- |
| QQ | `127.0.0.1:9001/webhook/qqbot` | App Secret，平台地址挑战和事件签名 |
| 飞书 | `127.0.0.1:9000/webhook/feishu` | Verification Token，加密时还需 Encrypt Key |
| 钉钉 | `127.0.0.1:9002/webhook/dingtalk` | 加密回调 Token、43 位 AES Key，接收方须与应用 Client ID 一致 |

QQ 和钉钉的回调设置在各自的 `webhook` 下，使用 `enabled`、`bind`、`path`，钉钉还需要 `token` 和 `aes_key`。飞书使用 `mode`、`webhook_bind`、`webhook_path`、`webhook_verification_token` 和可选的 `webhook_encrypt_key`。请勿分享二维码、密钥或配置文件。

`channels.session.auto_reset` 默认开启，`timeout_minutes` 默认 60。可在 IM 渠道底部按分钟或小时调整，关闭开关仍保留时长。新策略在各渠道下次连接时生效。下一次消息到达时按空闲状态判断是否开启新对话，活跃工作和正在投递的回复不会被超时清理中断。

飞书支持 `long_poll` 与 `webhook`。Channel 是完整 Agent surface，使用与GUI及原后台触发相同的chat driver、TaskRuntime、HITL 和 memory 权威。framework 与 Echo 都按
`channel_id + conversation_id + sender_id` 隔离会话；同一群聊的不同 sender 不共享 Agent
上下文、TaskRun、cache 或 foreground control。timeout/reset 会轮换 Agent runtime/checkpoint/cache
identity，但保留稳定产品 transcript 与 TaskRun；旧 incarnation 在 foreground/lease 与 pool
retirement barrier 后被精确回收。reset 不是产品历史擦除；删除产品 conversation 时才会清理该
scope 的全部 incarnation checkpoint/transcript 和稳定 transcript。

### 钉钉

钉钉使用 `channels.dingtalk` 的 `enabled`、`client_id` 和 `client_secret`；这三个字段对应企业内部应用机器人的 Stream 模式，可手写或在 IM 渠道页保存。配置只保存在本机。保存成功或启动任务成功不代表在线：页面仅在原传输观察为 `ready` 且证据为 `dingtalk_stream_connected` 时显示“钉钉 Stream 长连接已确认”。

入口只接受单聊和群内 @ 机器人的文字消息（含富文本文字与语音识别结果），以 `staff:<senderStaffId>`（缺失时 `sender:<senderId>`）隔离发送者、以 `conversationId` 区分会话。回复使用随入站消息下发的短期 `sessionWebhook`，只保留在当前实例的内存中；网络中断后同一实例会重新注册，已有回复地址仍按原时间过期。过期、重启或手动重建实例后，需要新消息刷新地址。定时任务和后台任务不会使用该地址。定时任务可另选钉钉主动通知，使用企业内部应用的 Client ID 作为 robotCode。平台接纳以 HTTP 成功且 `errcode == 0` 为准；明确拒绝不重发，无响应或无法确认的响应为 Unknown。互动卡片和媒体收发暂未支持。

### 个人微信（源码候选，待编译与原生验收）

个人微信使用 `channels.weixin`，通过现有渠道页的扫码交互连接，不填写微信密码、AppID 或 AppSecret。
二维码由本机编码，手机需要数字校验时只在专用交互提交。刷新/取消绑定原 challenge，迟到 confirmed 不得覆盖新配置。
`account` 中的 token、账号、扫码用户和 credential generation 由后端在原 ConfigState owned save/CAS 成功后发布；普通配置、状态与 Debug 不返回 token、context、二维码内容或数字码。
配置文件保留既有本机受限权限，不把凭据写入模型输入或日志。手写默认空态可使用：

```yaml
channels:
  weixin:
    enabled: false
    account: null
    notifications: {}
```

当前源码区分“已配置/已授权”、authenticated poll 的 Ready 和一次发送的 Accepted；保存成功或启动成功不代表在线，Accepted 不代表手机已收件。
渠道页仅在原传输状态为 `ready` 且证据为 `weixin_authenticated_poll` 时显示“微信鉴权轮询已确认”；只有授权、正在连接或缺少证据时不显示该确认。微信连接区同时保留原传输错误、已结算的清理失败记录和观察时间，清理历史不会覆盖当前连接事实。
`-14` 要求重新认证；清除只移除本机该登录/协议状态，不宣称服务端撤销，也不删除原会话历史或未结算通知。
首版一个 active 账号，只接受扫码本人对应的 direct 单聊文字进入原 Agent/TaskRun/HITL；换账号不借旧 context、会话或 HITL 身份。
群聊、媒体及混合媒体不执行残余文字。不安装 OpenClaw Gateway，也不接管桌面微信。

定时任务可以用标准 5 段 Cron、单次 `at` 或经 Cron 表达的 `every_minutes` 创建；星期语义为
`0/7=Sunday, 1=Monday..6=Saturday`，任务时区默认本机时区并支持 `UTC`/固定偏移。下次执行时间
由后端在任务时区计算并返回，任务卡片和 Agent 工具显示真实结果；创建、编辑与预览共用同一
校验。Agent 通过 `schedule_create`、`schedule_list`、`schedule_update`、`schedule_pause`、
`schedule_delete`、`schedule_run` 管理真实任务，工具创建的任务绑定当前会话工作区。

通知设置与任务执行状态分开。新通知以稳定 `task_id` 保存；旧 `definition_id` 键保留只读兼容
查找，下一次显式保存会迁移到 `task_id`。从「设置 → 定时任务」选择通知渠道和接收人，或先保存为暂停任务。

任务定义由 SQLite 保存，通知目标仍保存在应用配置中，二者分步提交。同一次修改不能同时编辑任务正文和接收人。发生版本冲突时刷新原任务后再操作，写入结果未知时读取原身份，不重复创建。已经接纳的运行使用原冻结目标，后续配置变更只影响后续接纳。
通过对话创建时，未指定渠道会触发选择。后台通知配置独立生效。个人微信目标为已连接账号
的扫码本人，需先从手机发过单聊以取得原 context reference；企业微信目标须经授权校验。没有
可用 IM 目的地时，Agent 创建的任务保持未启用，GUI 创建会返回明确提示。恢复已暂停任务或在
GUI 中启用用户任务同样要求已验证的通知绑定；插件监控等内部任务不经过该用户工具约束。

`timezone` 与 `metadata` 是框架 `CronTask` 的通用字段；Echo 只在 `metadata` 中写入业务
`workspace_id` 与 `schedule_kind`，并把通知策略保留在 Echo 配置中，不向框架写入产品字段。
原 occurrence 准入在同一 TaskRuntime journal 提交中冻结 account、credential generation、
peer、context reference、workspace、channel conversation 和 definition；之后改配置、切项目
或重新授权不重选已准入目标。任务属于哪个工作区由创建时 metadata 决定，GUI 焦点不会改道。

成功和失败执行都沿原 DeliveryLedger/TaskRuntime journal 投递。失败通知只有在该失败通知
已被接纳后才进入恢复扫描，不向升级前的历史失败任务回填。通知失败或 Unknown 不改任务结果、
不重跑 prompt，潜在已发送的 Unknown 不自动重发；应用退出、关机或休眠期间错过的触发不补执行。
窗口、额度、无 context 或重启后主动发送是否被服务接受均须实际验证，不能承诺必达。

控制完成依据原效果 owner 的类型化结果，不依据渲染文字或流 EOF。原 owner 确认未准入时，同一 provider ID/payload 持久 Deferred，暂不 ACK 以便重试；部分或不明效果先持久记录 Unknown，再发布恢复回执，不能自动重放。原生渠道命令显式使用 snake_case 参数，与既有 endpoints、Tauri bridge 一致。

原已配置渠道启动完成后，恢复入口扫描全局及已登记 workspace 的原 Completed run journal，以及已接纳过失败通知且交付记录仍未终态的 Failed run；使用冻结 occurrence/target 身份补回从未开始的通知义务，不重跑 prompt、不改变原 TaskRun 终态。升级前没有交付记录的 Failed run 不回填。既有 Accepted 不重发，已开始且效果不明仍保留 Unknown；缺失身份或持久化证明继续报告诊断。

原 input pump 的微信回复 route 在等待 claim 时只保留 receiver、精确消息 context 和 fenced 消息模板数据，不保留 response task、SessionStreamReceipt 或 delivery permit。原单一 pump claim 后才并行驱动同一 foreground 与回复 consumer，通过原 bounded sender 投递；不新建微信 inbox。context 的显式 None 也按原消息身份固定，不借之后的 peer token。

**压力验证待执行：**上述原 pump 数据 route 针对旧路径的“32 个普通响应槽等输出→严格 cursor frontier 卡住→后续 `/reply` 不可达”结构性反例。显式 Steer 保留原 tracked live 注入；原持久接收及 supervised observer 已拥有该输入后立即返回“已持久接收，等待原任务处理”，不等待 drain 或追加同轮输出 waiter。后续实际 drain/recovery 仍由原 owner 记录，不把接收 ACK 当已应用。超过 32 条及后续 `/reply` 的压力回归、编译和原生检查仍未运行，不能把源码接线当作已验证闭合或完整微信/HITL Outcome 已通过。
本候选尚无编译或原生验收；本地 fixtures、前端测试、真实 GUI 扫码/手机收发与 main CI 分别结算。真实登录与发消息只由用户在最终 GUI 操作。
协议参考腾讯第一方 [openclaw-weixin 874637a0，2.4.10，MIT](https://github.com/Tencent/openclaw-weixin/tree/874637a0dbc24050f72d1385add4fc6170a2d726)。详见 [ADR 0056](adr/0056-personal-weixin-channel.md)。

## 常用环境变量

| 变量                         | 用途                               |
| ---------------------------- | ---------------------------------- |
| `EKO_DATA_DIR`               | 覆盖 `~/.echo` 数据根               |
| `EKO_CONFIG`                 | 主配置文件                         |
| `MODEL_NAME`                 | 桌面`--model`选择覆盖               |
| `MCP_CONFIG_PATH`            | MCP 配置文件                       |
| `EKO_UV_PATH`                | analytics runtime 使用的 `uv` 路径 |
| `RUST_LOG`                   | Rust 日志过滤                      |
| `HTTP_PROXY` / `HTTPS_PROXY` | HTTP 代理                          |

Provider API Key 使用各 Provider 的 `api_key_env`，无需维护固定厂商变量白名单。

旧 `.lsp.yaml` 不再被解析或热重载；发现时只报告 LSP 已退役，保留文件原件。

## IM 人工请求的回复身份

Echo 渠道中的每个活动审批、输入或选择提示都会给出 response target。使用 `/reply <response-target> <answer>` 回复，使用 `/reply <response-target> /cancel` 拒绝。审批继续支持 `y`、`a`、`n [reason]`、`m [feedback]`；选择沿原选项数字或名称；自由输入保留 answer 后缀的中文、emoji 与换行。有 pending 时裸文本不回答请求。缺失、旧、非 front 或其它会话的 target 明确拒绝且不进入普通聊天；无 pending 的普通文本仍可聊天。

submitted 不等于原 provider/dispatcher 已选定的 effective answer。GUI 回复携带原投递 scope/target，不因切页重绑，缺 target 的历史事件不重新激活。合同与待完成的 Rust/native、实际双端组合及 IM/cron 验收边界见 [ADR0053](adr/0053-im-cron-gui-control.md)。身份源码 checkpoint 不表示完整渠道管理页或原生平台投递已验证。

## 领域方法声明

已启用插件可在包根增加一份 `domain.yaml`，声明 `schema_version: 1`、非空 `method`、
可选 `default_subagent_roles`，以及明确的 `allowed_tools`、`required_artifacts`、
`execution_checks`、`acceptance_criteria`、`review_checklist`、`inputs` 列表。未知字段
或非法声明沿原发布错误路径拒绝候选；无声明仍是普通插件。名称和可选版本只来自原
manifest，不在此重复。

原聊天/任务请求接受可选 `domain_plugin`（GUI 为 `domainPlugin`），省略保持 General。
原输入队列把选择与 payload identity 一同持久化，steer 不能换掉活动 Run 的领域。
新非 General `domain_profile` 请求须明确选择插件；历史枚举可读，但不再授权新专业执行。

inputs 为规范化包内相对文件。选定包/依赖内容、monitors、output style 及实际全局
style provider 进入绑定，纯 theme 颜色不进入。来源缺失或变化阻止新执行，不覆盖原规则；
已知敏感值不得复制进绑定/journal。手动终端/MCP 操作不受该 Agent 政策控制。
见 [示例](../../examples/domain-plugin/README.md)。当前源码未编译，adhoc 后台委派仍未闭合。

微信保存但从未开始的输入，在 authenticated Ready 后仍回到原工作空间和消息 context；已尝试或无法确认的工作保留待恢复。恢复沿用原已提交前缀保证，未提交 incomplete tail 与损坏或已 claim 的工作分开处理。当前源码候选尚无构建或原生验收。

## 退役入口与配置边界

旧 `tui.max_display_chars` 不再是当前配置字段，独立TUI／REPL／CLI/JSONL及standalone
`--channels`参数退出。桌面仅保留model/project/config/MCP override四字段及原优先级。
旧用户配置和数据文件不随源码删除清理；保存、迁移及错误仍走原配置owner。
GUI PTY／SSH终端、Agent shell、IM、cron、Task/Subagent、附件、HITL和共享恢复继续保留。
包仍名 `echo-agent-cli`，identifier 保持 `com.eko.desktop`；默认数据根为 `~/.echo`，workspace 状态目录为 `.echo/`。


### Echo 产品身份与 Provider 请求头

GUI 产品名统一为 **Echo**；窗口、启动/崩溃弹窗、默认助手身份和包描述均沿用此名称。历史 `EKO_*` 环境变量和 `com.eko.desktop` 应用标识继续保留。默认数据目录使用 `.echo`。旧 `.eko` 文件原样保留，不自动搬迁、合并、删除或回读；切换后如需使用原数据，可显式设置绝对 `EKO_DATA_DIR` 指向原用户根，其中工作区内部状态仍须采用 `.echo/` 布局。

Echo 在共享模型客户端组装路径统一设置 `User-Agent: Echo/<应用核心包版本>`，当前为 `Echo/1.0.0`。GUI 连接测试、真实对话、Subagent 与后台模型调用复用该路径，Chat Completions、Responses、Anthropic 的普通和流式请求均携带真实身份。无需改 Key、模型或添加 Provider 配置；对于本次 Ls-ds 的 `abuse_rule_rejected`，缺少该头是已通过真实请求对照确认的触发条件。

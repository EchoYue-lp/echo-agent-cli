---
schema_version: 4
slug: im-public-delivery/plan
outcome:
  summary: IM 仅投递公开正文和有效 HITL，慢发送不取消执行，发送与历史均可按原身份恢复
  acceptance:
    - 可控慢网络与超过64/2048/4096原事件下，原执行、工具结果和输入结算保持正确
    - HITL身份、有效期、优先发送与跨入口一次答复正确
    - 不同公开消息保边界，投递失败与未知不改写业务结果，重开不重复副作用
    - 真实历史冷恢复工具状态与详情，错误owner继续拒绝
out_of_scope:
  - 真实App/GUI操作及真实IM收发
  - 依赖风险接受、SDK、官网及无关factory改动
  - 提交、推送、合并及发布
design_ref: docs/supreme/specs/2026-11-12T1033-IM公开正文与可靠发送/design.md
design_sections:
  - ref: design.md § 目标行为
    digest: sha256:8b34e27468541acaeac92dad6070901a6ebcf47b3552993705c2eb88beda66e2
  - ref: design.md § 系统边界
    digest: sha256:e3b54556198586f71b7bc81d889eac6aaa647a9c172c2af87c464c62fc5aee6a
  - ref: design.md § 核心结构与数据流
    digest: sha256:5165b34562cf22c074edad5fd60d84b68e6654dce9ddbcaf1c1d0451b0954525
  - ref: design.md § 异常和边界场景
    digest: sha256:7cb2853d04cbe735bc25b5489108a0103c83b74c8571796f77cb969abf31d2ef
  - ref: design.md § 复用与实现约束
    digest: sha256:29556c7c44872f7671782f82534a5b3a8313691938cd7a4d8860fcf26bd31275
  - ref: design.md § 验收标准
    digest: sha256:9b0ca8fe35304bb1e0e94c70b3305733c1b1ec73271817e43d6c45ae7b671375
delivery_ref: null
todos:
  - id: durable-source
    summary: 原日志支持连续读取与按消息记录投递事实，保留原事实并可重开
    files:
      - echo-agent-app-core/src/chat_event_log/
      - echo-agent-app-core/src/chat_driver.rs
    acceptance:
      - 超过最近4096条仍连续读取，generation或真实gap不静默跳过
      - 发送开始及真实回执按固定消息身份持久化，未决恢复为Unknown
  - id: public-projection
    summary: IM只选择原公开正文和有效HITL，实时呈现拥塞不拒绝原事件
    files:
      - echo-agent-app-core/src/channel_runtime.rs
      - echo-agent-app-core/src/channel_runtime/
      - echo-agent-app-core/src/hitl/channel_provider.rs
      - echo-agent-app-core/src/foreground_turn.rs
    acceptance:
      - reasoning/tool/usage不进入IM发送，原日志和工具投影完整
      - 公开正文与HITL不受64槽及原始累计事件预算取消，期限及一次答复不变
  - id: owned-delivery
    summary: 发送与执行解耦且由原渠道服务持有，冻结身份并正确关闭恢复
    files:
      - echo-agent-app-core/src/channel_runtime.rs
      - echo-agent-app-core/src/channel_runtime/management.rs
      - echo-agent-app-core/src/channel_runtime/input_pump.rs
    acceptance:
      - 慢发送不阻塞原执行物理结算及后继输入，session仍保留待发工作
      - 已开始HTTP不由取消future伪造未发送，Unknown不自动重发
      - 旧scope及已失效HITL不借新上下文投递
  - id: history-and-regression
    summary: 真实生产历史恢复准确工具归属并以隔离生产路径验证全部闭环
    files:
      - src/tauri/commands/conversations.rs
      - web-frontend/src/stores/conversationStore.ts
      - web-frontend/src/types/api.ts
      - echo-agent-app-core/src/channel_runtime/
      - docs/zh/adr/0058-im-native-output-projection.md
    acceptance:
      - 真实canonical文件重开后成功/失败/取消工具状态恢复，重复call与错误owner拒绝
      - 受控网络、并发审批、重开、长消息与关闭场景验证原请求和工具至多执行一次
artifact_id: plan:7c3dda92-3fd2-4a7f-81e5-b45f92ef21a3
lifecycle: ready
---

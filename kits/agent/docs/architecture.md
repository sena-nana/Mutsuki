# AgentKit architecture

AgentKit 是 MutsukiCore 之上的三个一级领域，不是第二套 Core 或产品 Host。

```text
Product profile / Persona compiler / UI
                 |
       AgentRuntimeProfile
                 |
Runtime -------- Adapter -------- Plugin
 session          protocol         tool/context/hook
 turn             provider         policy/command/service
 approval         stream
 interaction
 budget
                 |
 Mutsuki Task / Runner / Resource / Capability / Plugin lifecycle
                 |
 HostRuntime / MutsukiLink / Database service / DistributedHost
```

## Runtime

`mutsuki-agent-services` 拥有 session coordinator、turn 状态、approval、interaction、
budget、checkpoint 语义和 `AgentRuntimeProfile` validation。`mutsuki-plugin-agent-loop`
按职责拆分为 `plugin`（主循环编排）、`approval`（权限规划与裁决）、`interaction`（交互与中断恢复）
和 `context_bridge`（Context/Session/Event 桥接）；approval/interaction/tool-recovery 请求
统一绑定单调事件版本（`effective_session_version(event_sequence, message_count)`），确保与
`ContextInjected` / `ToolCallStarted` 共同推进的 `SessionVersion` 一致。AgentLoop 将类型化
interaction tool call 持久为等待点，并以版本绑定的 resolution 继续原 session/turn；产品 Host
不得用新 user message 或隐藏直调模拟恢复。昂贵或可取消的步骤由 orchestration runner 通过
`TaskAwaitRunnerAdapter` 提交回 Core；Runtime 不拥有 scheduler、worker、ResultRouter 或
通用重试器。

宿主插件作用域装载由 `mutsuki_runtime_host::PluginScopeBuilder` 提供原子化构造入口
（`PluginScopeManager::scope_builder`）：依赖声明、服务提供/发布与 `ScopedEffect` 注册都在
同一个 `activate` / `activate_blocking` 事务中完成，任意阶段失败即自动 `rollback_activation`
并清理已注册 effect，避免半激活泄漏。

上下文压缩由 profile 的 `context.compaction_service` 显式启用。Host 在安装或刷新
`AgentRuntimeProfile` 时调用 `AgentLoop::configure_profile`；AgentLoop 把同一 turn 的 model/provider
选择传给 Context runner。ContextBuilder 先把被淘汰的旧 transcript 写成不可变 `ResourceRef`，
`ContextCompactionCoordinator` 产生带 budget/version 的两阶段请求，Context runner 再通过正常
`AgentModelGenerateProtocol` 路由生成语义摘要。Provider 不可用、返回工具调用、空摘要或内容过滤时，
只对本次模型输入回退到确定性 turn-window 摘要；durable session transcript 始终保留原消息，不能被
摘要原地覆盖。摘要调用的 usage/cost 计入 AgentRun budget；相同 session/turn/source hash 与路由配置
复用有界缓存。resume 在 interaction/approval 处理完成、确实要进入下一次主模型前才重建语义上下文，
等待或取消路径不预付一次无效摘要调用。

## Adapter

`mutsuki-agent-adapter-api` 定义统一请求、流事件、Provider instance descriptor 和错误
分类。具体协议映射由 Adapter package 实现为 Mutsuki `AsyncBatchHandler`。Provider 品牌、
端点和凭据是产品注入的实例数据，不进入 Agent 公共 contract。

## Plugin

`mutsuki-agent-ext-api` 定义 tool、context provider、hook、policy、command 和 service
贡献。装载、依赖、权限、generation、drain-and-swap 和 service registry 都由 Mutsuki
插件生命周期兑现。可移植的 Agent service 通过 `AgentServiceRunner` 进入普通 batch-first
Task/Runner surface；其 `Runner::dispose` 先 drain 再 dispose，不建立 Agent 专属 loader、
generation 或 cleanup registry。LSP 是共享 service + Plugin 的参考高级实现，Host 不认识
LSP 语义。

## 状态与基础设施

- 消息、快照、流和大型工具结果使用 `ResourceRef` / `ResourceCellRef`。
- AgentLoop 的 pending interaction、累计 budget/usage 和 resolution receipt 以 durable
  session transcript 为唯一事实源；通用 coordinator checkpoint 不复制第二份交互状态。
- durable checkpoint 经 `mutsuki-protocol-db` service，不内置数据库。
- remote task/sub-agent 映射到 DistributedHost placement，不复制选主与 scheduler。
- client wire 运行在 MutsukiLink control stream，不建立 Agent 专属网络 server。
- ServiceHost/TauriHost 只提供公开 runner、async handler、service 和 bridge 装配入口。
- Git 写入由 `mutsuki-agent-ext-git` 提供的 `GitWorktreeState` 做乐观并发门禁；令牌覆盖
  canonical worktree 的 HEAD、index 与未忽略 working files，并可跨 service 重启比较。同一 service
  内的同 worktree 写请求在“重读状态→校验 expected state→执行”期间串行化；产品 UI 应从 status 或
  approval plan 回传完整令牌，旧 `expected_head` 只保留兼容用途。

## 产品边界

产品拥有 workspace/file/selection/cursor、Persona、默认 Provider、Secret、diff preview、
approval UI、session 列表和业务 command。Persona 可编译为 system instructions、few-shot
`begin_dialogs`、tool/skill allowlist 和 `AgentSkillPolicy`。Local Agent 的默认人设卡在
产品配置里，技能包根目录是 `agent/local/skills`（user `SkillRoots`）。AgentKit 不定义
产品 Persona 类型，也不需要 `LiliaCodeCore`。

## 不变量

- 不绕过 TaskPool 直调模型或工具。
- 不复制 scheduler、Host lifecycle、Link transport、数据库引擎或分布式协调器。
- 不通过字符串前缀承担关键路由；使用 protocol/descriptor/typed DTO。
- production bundle 不注册 fake/mock Provider 或 fallback。
- feature flag 不改变同名 contract 的基础语义。

## Harness 不变量（会话日志 SSOT）

模型可见内容必须先进入 append-only session log，再投影为模型请求。

- Context extras 先记 `AgentEvent::ContextInjected`（带 `ContextProvenance`），再通过
  `AgentContext::model_messages` / `derive_model_messages` 投影；同一 turn 发给模型的
  messages 必须能从 session log 重建。
- ContextProvider collect 是 live path：`profile.context.provider_ids` 经
  `ContextProviderBatchPlan` 以 `runner_hint = provider_id` 调用
  `mutsuki.agent.context.provider/collect@1`。required 失败 fail loud；可选失败降级。
- 能力 seam 按 Protocol / Host 注入的 Provider / Plugin Consumer 组装。未注入
  process/browser/search 则 `agent.provider_unavailable`，禁止暗默 Fake。
- `mutsuki.agent.session/trajectory@1` 按 provenance 只读投影（含 `ReasoningDelta`、`ApprovalRequest`、
  `InteractionRequested` / `InteractionResolved`、`SubAgentStatus`、`Failed`、`Cancelled` 等完整事件，
  并聚合 `TrajectoryMetrics` 中的累计 usage / `cache_hit_ratio` / 首响延迟与总耗时）；产品 UI 以后消费。
- Prefix/Prompt Cache 优化策略通过 `AgentContextPolicy.cache_policy`（`ContextCachePolicy`）配置并由
  `mutsuki-plugin-agent-loop` 传递至 `AgentModelGenerateRequest.cache_policy`：Adapter 据此启用确定性
  工具排序、保留完整多系统提示消息、写入 Anthropic `cache_control: {"type":"ephemeral"}` 断点或 OpenAI
  `prompt_cache_key`，并将 Anthropic / OpenAI / DeepSeek 缓存指标统一投影到 `AgentUsage`
  （`cache_read_tokens`、`cache_creation_tokens`、`cache_hit_ratio()`）。

Bot 桥把 ICL / 人格放在 submit metadata（`context_injections`），不塞进 user text。
AstrBot 只作 IM 功能清单，落 Bot Flow / Profile 插件，不进 Harness 内核。不抄巨型
`platform_settings`、Cordis、Code Mode、Ralph loop。

# Mutsuki Runtime Contracts

根级 Rust contracts 是当前协议事实源。`kits/python-runner` 必须镜像同一 release revision
的这些 wire shape。

Runtime 的封闭跨进程操作由 `mutsuki-runtime-wire` 作为单一 wire registry：稳定
`Opcode`、request/response 类型关联、协议版本、codec、frame 上限和 checked-in IDL
artifact 统一从该 crate 导出。`mutsuki-runtime-contracts` 仍拥有 Task、Runner、Resource
等 DTO 语义；wire crate 不拥有调度或资源生命周期。

## 1. 协议总则

- 所有协议对象必须可 serde JSON roundtrip。
- 所有字段显式出现；缺字段反序列化失败。
- Core 只解释通用 runtime 字段，不解释业务 payload。
- 失败使用 `RuntimeError`。
- 禁止跨 runtime 边界传 callable、socket、SDK client、数据库连接、Python object、
  Rust pointer、Arc、Vec 本体或真实 handle。

Identity 字段是 branded 类型，不是 typestate，也不编码 generation / lease 生命周期：

- Rust / Python 使用 `TaskId`、`RefId`、`ProtocolId`、`RunnerId`、`PluginId`、
  `ExecutorId`、`BindingId`、`TaskLeaseId`、`ResourceLeaseId`、`ResourceCellId`、
  `TickId`、`BatchId`、`EntryId`、`BatchKey`、`SurfaceId`、`SpanId`、`TraceId`、
  `CapabilityRequestId`、`CapabilityPeerId`。
- JSON / wire 仍是普通 JSON string；`serde(transparent)`，roundtrip 形状不变。
- 这些类型不实现 `Deref`。取值用 `as_str()`，构造用 `From<&str>` / `From<String>`，
  打印用 `Display`，与字面量比较用 `PartialEq<str>`。
- 以这些 identity 为键的 map / set 使用 branded 类型，不再用 `String` 冒充。
- `TaskLease` / `ResourceLease` 仍是独立 descriptor；ID brand 不表示租约状态或
  generation fence。

## 2. 核心对象

| 对象 | 语义 |
|---|---|
| `Task` | 统一待处理控制消息，包含 protocol_id、priority、ready_at_step、payload、refs、target_binding_id、lease_id、expected_versions、registry_generation、dispatch_lane、ordering 和 resource_requirements |
| `TaskBatch` | SDK / host submit 面的 batch descriptor；只携带待入队 task 与可选 resource plan，不决定 runner dispatch payload layout；单 task submit 也必须包装为 one-entry batch |
| `TaskLease` | 一次 batch entry 执行租约，绑定 task、runner、executor、registry generation 和租约时间 |
| `PortableTask` / `TaskCheckpoint` | 可选的版本化 task 录制/重放与 plugin-owned checkpoint envelope；恢复后仍创建普通本地 Task |
| `ContentId` / `PortableResourceDescriptor` | 通用 digest/size/format 内容标识与待 materialize 资源描述，不携带部署位置 |
| `PortabilityCatalog` | 独立可选的执行移动性、重试安全、接收持久化和资源持久化声明；缺失时为 LocalOnly |
| `ExecutionPolicy` / `ExecutionOutcomeMetadata` | 显式 latency/deadline/质量/cache/partial/fallback 策略与实际执行结果元数据 |
| `CapabilitySet` / `RequirementSet` / `ExecutionVariantCatalog` | 本地架构、后端、精度、内存、版本能力匹配与同一 task type 的可选实现 |
| `ExecutionProfile` / fixed profile accumulators | Host 显式驱动的固定容量 latency/throughput/memory/failure 画像 |
| `BatchEntry` / `WorkBatch` / `CompletionBatch` | Tick 内部标准执行单元；单 task 是单 entry batch，不再有独立 runner step 主路径 |
| `BatchPayload` / `PayloadLayout` | `layout + payload` 形式的执行面 payload descriptor；builtin 可持有仅进程内有效的 `LocalTaskPayload`，序列化时仍严格输出既有 Row wire shape；Columnar / BinaryPacked / ResourceBacked 是 SIMD-friendly 能力面 |
| `ProtocolClass` | load plan 中每个 task protocol 的显式运行时语义分类：Domain / Effect / Core / Control；前缀不是运行时分类依据 |
| `WorkResourcePlan` | WorkSet 派发前生成的资源读写计划、version check、parallel/serial entry group、parallelism limit 和冲突 entry 描述 |
| `TaskHandle` | SDK-facing task descriptor，包含 task id、protocol、target binding、取消策略和 trace/correlation |
| `TaskAwait` | 当前 task 等待一个 child task 的 continuation registration |
| `TaskOutcome` | SDK 读取的 terminal task 结果映射；Completed 可携带小型 inline output 或 provider-owned output_ref |
| `CancelPolicy` | SDK await 取消策略，当前默认支持 Cascade，Detach / Shield 为协议预留 |
| `TaskStatus` | created、ready、running、waiting、blocked、completed、failed、cancelled、expired、dead_letter |
| `ProtocolDescriptor` | protocol_id、schema、codec、version、compatibility 等纯数据契约 |
| `HandlerBinding` | 插件对 protocol 的逻辑消费绑定，指向目标 protocol / runner hint / pool |
| `RunnerDescriptor` | runner_id、plugin_id、generation、accepted_protocol_ids、purity、execution_class、invocation_mode、concurrency、schema、batch/payload/resource/ordering/control capability、metadata |
| `ExecutionClass` | host 执行池分类：Control、Orchestration、Io、Cpu、Blocking、Script |
| `InvocationMode` | Host 调用边界：SyncExclusive、AsyncReentrant、AsyncExclusive、ExternalProcess |
| `RunnerConcurrency` | 逻辑 runner id 的并发声明：Exclusive、Reentrant（批次/entry 上限）、Sharded（固定实例数） |
| `AsyncInvocation` / `AsyncInvocationHandle` | Host 异步执行器使用的 invocation identity、task lease/attempt/generation fence、取消 token、deadline 与容量计数 |
| `RunnerPurity` | Pure、Committer、Effectful |
| `RunnerResult` | task_id、可选小型 output、deltas、events、tasks、effects、values、resources、status |
| `StateDelta` | target_ref、expected_version、patch、conflict_policy |
| `EffectRequest` | effect_id、kind、payload、preconditions、idempotency_key |
| `CapabilityRequestEnvelope` / `DeliveryReceipt` / `IdempotentReceiptStore` / `ReceiptRetentionPolicy` | 传输无关的 typed capability 请求信封、回执与幂等重放；内存 store 支持 `max_entries` / `max_bytes` / TTL，过期 ID 视为未见过（TreatAsNew）；Core 不解释具体业务 payload，也不负责进程启动或本机端点路径 |
| `ValueRef` | 小型结构化共享值 descriptor |
| `ResourceRef` | 大型资源 / mmap / blob / stream / provider-RPC descriptor |
| `ResourceId` | typed store 路由 descriptor，包含 kind_id、slot_id、generation、version |
| `ResourceSemantic` | 资源语义分类：FrozenValue、VersionedSnapshot、ReadOnlyFact、CowVersionedState、CapabilityResource、StreamResource、TransactionResource |
| `ResourceProviderReloadPolicy` / `ResourceProviderCompatibility` | Resource Provider 热替换策略和兼容性声明 |
| `ResourceTypeDescriptor` | 插件声明的资源类型、语义、schema、provider、operation 和 provider 热替换兼容规则 |
| `ResourceCellRef` | 长期资源状态单元 descriptor，例如连接池、stream、cookie jar、rate limiter |
| `ResourceLease` | task step 临时使用 ResourceCell 的租约 |
| `LeaseToken` | ref_id、owner、mode、expires_at_step、generation |
| `ReadPlan` / `WritePlan` / `StreamPlan` / `ExportPlan` / `CommandPlan` | 可序列化资源操作计划，构造阶段不执行真实读写 |
| `SnapshotDescriptor` / `PatchDescriptor` / `PlanReceipt` | 版本化 snapshot、patch 与 provider plan commit receipt；receipt 只能携带 descriptor 更新、兼容旧 provider 的 `descriptor_removals` 与小型结构化输出，不携带资源 bytes。新 provider 的生命周期删除事实使用 outcome invalidations。缺省 JSON 字段反序列化为空列表 |
| `TransactionPlan` / `CommandBatch` / `SagaPlan` | Experimental provider/workflow descriptor；CoreRuntime 不解释事务、批处理或 saga 执行语义 |
| `RuntimeProfile` | 本次运行启用哪些插件、发行 profile mode、runner 绑定、公共 surface provider 绑定、支持的 contribution namespace，以及是否允许热重载 |
| `PluginDeploymentKind` | RuntimeProfile / RuntimeLoadPlan 中声明插件本次部署形态：Builtin、Abi、Wasm、Process、Python |
| `RuntimeCapabilityGraph` | resolver 从 enabled plugins、deployment、provides/requires 生成的 active capability 与 active plugin contribution 视图，用于 host 声明与裁剪一致性 |
| `CapabilityProviderSelection` | resolver 为 active capability 选择的 provider 插件、版本和 surface descriptor |
| `PermissionAuditEntry` | resolver 对插件 effect/resource 权限 grant 的结构化审计结果 |
| `PluginExtensionDescriptor` | 插件发布的领域中立扩展信封；包含稳定 extension_id、正整数 version、Universal/Optional/Required projection 和 owner-defined JSON object payload，Core 与通用 Host 不解释 payload |
| `ConfigDocumentKey` / `ConfigDocumentSnapshot` | provider id 与 owner-defined qualified context 定位的通用配置文档；每个 key 独立 revision |
| `ConfigCompareAndSetRequest` | 配置仓库的 expected revision、redacted value 与 schema/value version；仓库不解释 owner payload |
| `ConfigRepository` / `PreparedConfigWrite` | Host-neutral durable pending、CAS commit、rollback 与 crash recovery 边界 |
| `ConfigProvider` / `PreparedConfigActivation` | owner validation、default 与可回滚运行态激活边界；不决定存储位置 |
| `PluginManifest` | 插件声明 owner-defined capability、Host service、typed surface requirement、versioned extension、runner、protocol、handler binding、resource schema/provider、effect、stream、subscription、timer、permission、lifecycle |
| `SurfaceRequirement` | public surface 依赖；service requirement 通过 requirement/binding 明确 Required/Optional 与 Static/Rebindable，旧清单默认 Required/Static |
| `HostExtensionDescriptor` | Host 内部 backend/service 扩展点 descriptor，例如 bridge、codec、trace sink、resource backend、scheduler policy |
| `PluginBackendDescriptor` | 某部署形态的 task/resource client 后端绑定 descriptor |
| `CodecDescriptor` / `BridgeDescriptor` | 连接级 codec 与 host-side shim/bridge descriptor |
| `SchedulerPolicyDescriptor` | host 级 scheduler policy descriptor；只描述 dispatch budget 决策策略 |
| `WorkflowDescriptor` | Experimental workflow 插件与外置实例状态资源的绑定 descriptor；CoreRuntime 不拥有 workflow 实例状态 |
| `RuntimeLoadPlan` | resolver 生成的确定性加载计划和 registry generation |
| `ContractSurface` | runner/task/schema/resource/effect/stream/subscription/timer/lifecycle/permission 等热重载比较单元 |
| `SurfaceOccupancyHandle` | stream/subscription/timer 等 lifecycle 占用 descriptor |
| `RuntimeEvent` | sequence、kind、name、subject_id、attributes、error |
| `TraceSpan` | 单调 sequence、trace_id、span_id、parent_span_id、name、interval、attributes、status |
| `ObservabilityProfile` | event/trace outlet 容量、drop-oldest/drop-new 策略、scheduler 明细和逐 dispatch span 开关，以及可选 `StateHistoryProfile` |
| `StateHistoryProfile` | 可选有界状态历史：`capacity_per_ref = 0` 关闭回退；`retain_steps` 是逻辑 step 保留周期，0 表示只受容量约束 |
| `StateRollback` | `core.state.rollback` 的 payload：把某个 state ref 回退到仍保留的历史 version |
| `ObservabilityPage<T>` | cursor 分页结果，包含 next/earliest/latest sequence、lost、truncated 和累计 dropped |

Builtin Rust Host 通过 `HostContext` 同时公开 plan-only gateway 与 host-owned
`ResourceRegistryGateway`。后者按显式 `provider_id` 创建 blob、COW state 或
capability resource，并按 `ref_id` 打开 registry 中的最新 descriptor。边界只传
descriptor 与 bytes；provider 实例和 native handle 始终由 Host 持有。未知 provider、
stale descriptor 和未授权 surface 必须结构化失败。v1 不因此声明 ABI 或 Python
部署形态具备等价能力。

## 3. Task 与 Runner 接口

ServiceHost 的 Web 控制台通过 owner revision 做快照失效，不复制运行时状态协议：
`ControlChangeEvent` 只携带单调 revision 与受影响的 Tasks、Runners、EventSources、Plugins
或 Logs 域，消费者随后调用既有受鉴权 control RPC 读取权威快照。Task change revision
覆盖 TaskPool 可见状态迁移；终态等待继续使用独立的 completion subscription，二者语义不得混用。

`Task.protocol_id` 是当前调度事实源。wire shape 不包含额外 task kind 兼容字段。

```text
Runner.run_batch(ctx, batch) -> CompletionBatch
Runner.cancel(invocation_id)
Runner.dispose()
```

Binary runner ABI 只暴露 batch 方法面：

```text
runner.run_batch({ runner_id, ctx, batch }) -> CompletionBatch
runner.cancel({ runner_id, invocation_id })
runner.dispose({ runner_id })
```

这些可读 method 仅是稳定 Opcode 的语义映射；Host、SDK 和
语言 Kit 调用层不得传入裸 method 或任意 params。每个连接必须先执行 typed
`InitializeRequest { hello, config? }`；owner-defined config 只存在于该开放控制面字段，
ABI guest 的 manifest/provider surface 只存在于 `ProtocolHelloAck.plugin`。初始化确认
protocol major、codec id、schema revision、feature、management 能力和协商上限。正式
binary codec 使用 4-byte big-endian length prefix、24-byte 显式 header 和 typed
MessagePack payload；header 字段不得依赖 Rust 内存布局。Runtime Wire 只有这一套
request 类型、semantic fixtures 和兼容策略。

binary frame、payload、pending request 与管理保留容量均有硬上限。大于 wire
inline limit 的资源 bytes 必须改用 `ResourceRef`、stream 或 shared descriptor，不能拆成
JSON/MessagePack 数组内联。

Host / SDK 的 task submit 面同样以 batch 为标准入口：

```text
task.submit_batch({ batch: TaskBatch }) -> TaskHandle[]
```

`submit_task` / `submit_one` 只允许作为 SDK / host facade，它们内部必须构造
`TaskBatch::one(...)`，不得重新引入 `task.submit` 或 runner single-step ABI。

`PluginTaskGateway::task_outcome` 保持 `Result<Option<TaskOutcome>>`：`Ok(Some(...))`
表示仍保留的 terminal outcome，`Ok(None)` 只表示已注册但尚未 terminal 的 task。
采用有界终态留存的 Host 在淘汰已知 outcome 后必须返回 `ERR_TASK_EXPIRED`；无法识别的
handle 必须返回 `ERR_TASK_NOT_FOUND`。expired 识别本身也可以有界，tombstone 再淘汰后
允许转为 not found，但不得把已淘汰或未知 handle 误报为 running。

`RunnerDescriptor.execution_class` 只描述 host 物理执行池选择，不是业务协议语义。
`Control` 仅用于 core kernel 控制任务；普通插件不得因为声明 Control 而在 core 控制面
执行。

`RunnerContext` 至少包含：

- `registry_generation`
- `current_step`
- `executor_id`
- `tick_id`
- `batch_id`
- `task_lease_ids`
- `entry_count`
- `invocation_id`
- `cancel_token`
- `deadline_tick`
- `cancel_requested`

`RunnerContext.cancel_requested` 是 dispatch 时可序列化的取消快照，不承担运行期共享状态。
本地 in-process backend 可额外提供不可序列化的 host-local cancellation probe，但不得把
指针、原子量或 callback 加入 `RunnerContext`，也不得改变 MessagePack、Python mirror
或 schema shape。

Core 记录 `runner.run_batch` trace span 时必须绑定本次 dispatch 的 batch / entry 事实：
优先使用首个 entry 对应 task descriptor 的 `trace_id`，缺失时使用 deterministic
`trace-task-<task_id>`；span attributes 必须包含 batch id、tick id、entry count、
task lease ids、executor id、payload layout，以及存在时的 correlation id。

Core 每个 tick 可按 scheduler budget 为同一 runner claim 多个 ready task，并构造为唯一
active 的 `WorkSet -> WorkResourcePlan -> WorkBatch` 后一次交给 Runner。当前每个逻辑
`runner_id` 同时最多一个 active batch；并行只发生在该 batch 的 entry 内，或不同 runner
之间。每个 runner completion
必须返回对应 `CompletionBatch`，其中每个 `EntryCompletion` 必须可唯一映射到本 batch
的 entry / task lease。缺失、重复或未知 entry 都必须在写入任何输出事实前结构化失败为
`task.claim_conflict`，并终止对应 leased task，不能依赖 lease expiry 伪装为可重试。

Event/Trace 消费以 `sequence` 表示“调用方已处理的最后一条记录”，查询只返回更大的
sequence，并受显式 `limit` 限制。`ObservabilityPage.next_sequence` 是下一次查询应提交的
cursor；`lost > 0` 表示该 cursor 与返回位置之间存在已淘汰或 drop-new 的记录，
`truncated = true` 表示仍有未扫描区间。空结果也可以推进 `next_sequence` 跨过已丢失
区间，避免消费者永久停留在不可恢复的 cursor。

SDK 层可以把 task 原语包装成语言 awaitable。当前仓库内 issue #5 的 Rust 侧落点是
Rust SDK；Python runner kit 位于 `kits/python-runner`。JS/TS SDK 只作为同一
`TaskHandle` / `TaskOutcome` wire shape 的后续外部 SDK 目标，不在当前 workspace
新增占位包。

```text
Rust SDK: ctx.call::<Protocol>(input).await -> TypedTaskOutcome<P>
Rust SDK raw: ctx.call_raw(protocol_id, payload).await -> TypedTaskOutcome
Python runner kit: await ctx.call_raw(protocol_id, payload) -> TaskOutcome
JS/TS SDK: future package 可包装同一 TaskHandle / TaskOutcome wire shape

`TypedTaskOutcome` 可用 `.into_outcome()` 或 `impl Into<TaskOutcome>` 读成
`TaskOutcome`；wire 形状不变。
```

任务持久化、重放、checkpoint 与内容寻址使用独立可选 contracts，不扩展 task execute ABI。
现有 `Task` / `TaskHandle` / `TaskLease` 的 portable 审计、流式编解码与恢复规则见
[portable-recovery-contracts.md](portable-recovery-contracts.md)。

Rust SDK 的 derive / attribute 宏只生成同一 `ProtocolDescriptor`、`ResourceTypeDescriptor`、
`RunnerDescriptor`、`PluginManifest` 和 `TaskAwaitRunnerAdapter` glue；它们不是新的 wire
protocol object，也不能引入 workflow、broadcast、本地直调或绕过 TaskPool 的执行语义。

Batch-first 迁移约束：

- 旧 `Runner.step(ctx, task) -> RunnerResult` 实现必须迁移为
  `Runner.run_batch(ctx, batch) -> CompletionBatch`。
- 标量 runner 可通过 SDK / host adapter 顺序遍历 `WorkBatch.entries`，逐 entry 产出
  `EntryCompletion`；这只是兼容执行形态，不是 single-task ABI。
- 当前 v1 Core dispatch 只生成 Row payload，因此可执行 runner 必须在
  `RunnerDescriptor.payload.layouts` 声明 Row；支持同构输入的 runner 可额外声明
  Columnar / BinaryPacked / ResourceBacked。非 Row encoder 是后续 host/core 优化点，
  不改变 TaskPool、TaskLease 或 runner ABI。
- `RunnerDescriptor.batch.mode` 必须声明 runner 是 `native_batch` 还是
  `scalar_adapter`；兼容旧 lock 的 `batch` 值只表示 legacy native batch 声明。未声明
  或使用默认 capability 时按 scalar adapter 处理，`max_entry_concurrency = 1`、
  `preserve_order = true`、`side_effect = unknown`、`entry_cancel = false`，
  adapter 内部串行执行 entry。
- `RunnerDescriptor.batch` 声明 preferred / max batch entries、max inflight batches、
  max entry concurrency、partial failure、preserve order、scalar thread safety /
  reentrancy 和 side-effect 能力；`RunnerConcurrency` 是批次间并发权威，二者的
  `max_inflight_batches` 必须一致。`Exclusive` 固定为 1；`Reentrant` 显式给出批次与
  entry 上限；`Sharded { instances }` 要求 registry 在 freeze 前物化恰好相同数量、
  descriptor 完全一致的实例。Host limits、scheduler budget 与资源冲突只能进一步收紧。
- `RunnerDescriptor.resources` 和 `RunnerDescriptor.ordering` 只声明 runner 能力边界；
  资源计划仍由 Core dispatch 前生成，排序事实仍来自 TaskPool 和 batch entry。

Core 不轮询 Rust `Future`，也不提供 Promise、Coroutine、join/select、TaskGroup、WaitSet
或通用 executor。`AsyncBatchHandler` 只把 Host 可驱动的 Future 封装为 registry target；
真正的 poll、timer、wake、panic/timeout/cancel 与容量控制全部归 Host async executor。
最小 Host 未注入 executor 时必须以 `host.async_executor.unavailable` 结构化失败。

`TaskAwaitRunnerAdapter` 只接受 Mutsuki child-task awaitable，并降级为
`RunnerStatus::Waiting + TaskAwait`；它不是外部 I/O executor。Python mirror 同样只接受
Mutsuki task awaitable；普通 `asyncio` Future 或其他语言 awaitable 必须以
`runner.awaitable_unsupported` 失败，不能用 `Continue` 或 Core tick 忙轮询。

资源 I/O 使用独立的 `AsyncResourcePlanGateway` / `AsyncResourceProviderGateway`。Provider
Future 由 Host async executor 驱动；`ResourceProviderOutcome` 的 invalidations 无论成功或失败
都必须先在 CoreActor 应用，再同步成功结果中的 descriptor/generation，最后唤醒调用方。同步 `ResourcePlanGateway` 不得阻塞等待
异步 Provider。

issue #5 的 SDK async/await 预期是语法层收敛，不是 Core 能力扩张：

- child task 必须继承 parent task 的 `trace_id` / `correlation_id`；`parent_task_id`
  由 `TaskAwait` 携带用于 trace/debug，不形成 Core `TaskGroup` 生命周期语义。
- `await` 只注册一个 child wait link，使当前 task Waiting / Suspended 并释放本 step
  的 `TaskLease`；同一 task continuation 不允许并发恢复。
- self-targeted await、非 Mutsuki awaitable 或 SDK 接管语言 event loop 都必须结构化失败，
  不得用 reentrant 执行、本地直调或伪装支持绕过 TaskPool。

`CancelPolicy::Cascade` 是当前实现语义；`Detach` / `Shield` 可以由 SDK 写入
`TaskHandle` / `TaskAwait` descriptor 以保持 wire shape 前向兼容，但 Core 暂不实现
完整生命周期语义。等待中的 parent task 若携带非 Cascade await 并被取消，Core 必须
结构化失败，而不是假装完成 Detach / Shield。

取消一个 task 只终止该 task 和它的 child：当前 wait link 指向的 child，以及经同一 parent 的
await 提交、策略为 Cascade 且尚未结束的全部 child（例如 `call_batch` 的其余调用，也包括 parent
已被唤醒、尚未再次运行时）。同一 running batch 的其他 entry 不受影响：

- batch 中仍有未取消的 running entry 时，不得立即中断整个 invocation。被取消的 entry 在 batch
  返回时进入 cancelled，其结果和派生输出一律丢弃，其余 entry 正常提交。
- 被取消的 entry 超过 `cancel_grace_period` 仍未退出时，Host 隔离该 invocation，未取消的 entry
  立即以 `host.runner.batch_interrupted` 失败，不得记为 cancelled，也不自动回到队列：Host 无法
  确定它们是否已有副作用，且隔离后的 in-process runner 不再回到 Core。management handle 可以用
  `has_let_go(task_id)` 表明该 entry 已结束或不会再开始，此时不隔离；默认视为仍在执行。
- 进程内 management handle（`cancels_in_process`）会立即收到该 task id；`NativeRunner` 不再开始
  该 entry，正在执行的 entry 可以从 cancellation probe 观察到取消。其他 Runner 在 batch 返回后、
  再次被调度前收到 `Runner.cancel(task_id)`，只释放该 task 的 continuation；此前无法停止已经
  交付的 entry，它可能仍会执行。
- batch 的 running entry 全部取消后，按整个 invocation 取消，参数为 `invocation_id`。deadline、
  worker health timeout 和 Abort 始终作用于整个 invocation；deadline 与 health timeout 取消的
  task，其 child 同样级联取消，并通知持有这些 child 的 Runner，包括其他 running batch 中的。
- 某个 child 因非 Cascade await 无法取消时，其余 child 照常取消并通知，命令返回该结构化失败。

被隔离的 in-process runner instance 不再接受工作。某个 Runner 的全部 instance 都被隔离后，只有它能
接受的 ready task 立即以 `host.runner.isolated` 失败并唤醒 parent；之后提交的 task，以及被唤醒的、
continuation 由它持有的 waiting task，同样立即失败，不会一直停留在 ready。其他仍在服务的 Runner
可以接受的 task 不受影响。重新装配该 Runner 的 reload 恢复服务，但须等隔离的调用返回：在此之前
drain 会超时。

被终止的 process runner 重建成功后继续服务，排队的 task 正常执行；重建失败时按上述隔离规则处理。

completion batch 中 Core 拒绝的某个 entry 结果（例如派生 task id 重复）不影响其余 entry，命令仍返回
第一个拒绝原因。该 entry 的 lease 没有过期时间时，task 以该原因失败；否则等 lease 过期后重试。

因此 `Runner.cancel` 的参数是 `invocation_id`（释放该次调用的全部 task）或 `task_id`（只释放
一个 task）；Runner 必须忽略不认识的 id。

默认 HostRuntime 的 running cancel 分两段：public command 只暴露 `CancelTask(TaskId)`；
host 内部先让 Core task 进入 cancelled，再记录 pending runner cancel。HostRuntime 可由
`RunnerLimits.deadline_ticks` 为本次 runner invocation 生成 `deadline_tick`，并在后续
actor tick 中把超期 running task 标记为 cancelled。Host 可在不改变 wire shape 的前提下
叠加 wall-clock deadline、取消宽限和 worker health timeout；这些字段只存在于 host
config / runner limits。超时的 native worker 会被隔离并进入 drain，原线程退出前不得补
replacement；达到隔离上限时 Host degraded / 拒绝新 dispatch。若隔离后的 native runner
迟到返回，host 只投递 `Runner.cancel` / `Runner.dispose`，不提交旧结果，也不把旧 runner
放回 Core。process runner 可通过 host-local termination handle 强制终止子进程并在阻塞调用
返回后重建；该 handle 与恢复方法不是 wire contract，不提供 Rust 线程级强制终止。

`next_required_step` 是 Rust Host 的非 wire 调度提示：它只汇总 TaskPool 增量索引中未来的
ready/wake/lease step，不改变 Task、Runner 或 binary ABI。event-driven Host 将该 step 与
running invocation 的 tick/wall-clock supervision deadline 合并为一次性 timer；mailbox 事件
立即重新调度。timer 到期可以直接把 `current_step` 推进到目标 step，但仍必须执行完整的
lease reclaim、wake、expectation、scheduler budget 和 dispatch 校验。

HostRuntime completion subscription 同样是非 wire 控制面提示。它只发布单调 terminal
revision，允许慢消费者合并通知；`TaskStatesBatch(Vec<TaskHandle>)` 才从 actor-owned
TaskPool 读取权威 status/outcome。subscription 关闭或 actor 退出必须解除阻塞，且该机制
不表示 Core broadcast completion、TaskGroup 或第二份结果存储。

Core 的公开 task facade 以 `TaskHandle` descriptor 为入口。字符串 task id 只允许作为
TaskPool、cascade cancel、host actor bookkeeping 等内部事实键使用，不再作为公开
status / result / outcome / events / cancel / wake 入口。`TaskHandle` 不代表语言级
future、真实执行句柄或长期持有的 runtime object。

## 4. TaskPool

TaskPool claim 必须满足：

- task 是 ready。
- `ready_at_step` 未设置或已到达。
- runner 接受 task protocol id。
- runner hint 若存在必须匹配。
- task `registry_generation` 与当前 registry generation 匹配。
- task `expected_versions` 与当前 StateStore version 匹配；不匹配的 ready task 在
  dispatch 前结构化失败为 `state.conflict`，不得进入 runner。
- Effectful runner 只能 claim `ProtocolClass::Effect` task。
- Committer runner 只能 claim `ProtocolClass::Core` 或 `ProtocolClass::Control` task。
- `ProtocolClass::Effect` 只能由 Effectful runner claim；`ProtocolClass::Core` / `Control`
  只能由相应 committer/control 边界处理。
- `ProtocolClass::Core` / `Control` 只能由 Committer runner claim；`core.*` 仅为规范命名与
  legacy import 的分类提示。

TaskPool 入池必须保持 `task_id` 唯一。重复 `task_id` 必须结构化失败为
`task.duplicate`，不得覆盖已有 Ready / Running / Waiting / terminal record。
ResultRouter 派生 task 时也必须遵守同一规则，失败前不得修改既有 task record。
ResultRouter 必须在记录 value/resource lineage 或入队任何输出 task 前，整体预检本次
runner result 将派生/返回的全部 task id；若与 TaskPool 已有 record 或本次输出内部重复，
必须以 `task.duplicate` 失败，且不得留下部分派生 task 或 lineage 事件。

默认 TaskPool 在 runtime 生命周期内保留全部 terminal TaskRecord，因此 TaskHandle outcome
持续可查且 task id 永久防重。Core/Host 可以通过非 wire 的 `TaskHistoryRetention` 显式选择
有界历史：超过 `max_terminal_records` 的最旧 terminal record 连同 payload byte cache 一起
淘汰；被等待的 child 及其同批 child 在 parent 结束前可查，且不计入该上限；淘汰 id 进入容量为
`max_evicted_task_ids` 的防重窗口。旧 handle 在 record 淘汰后返回 `task.not_found`，防重窗口
过期后同一字符串 task id 可重新入池。该策略不能伪装成持久归档或永久幂等存储；需要长期
outcome/idempotency 的 Host 必须使用外部持久层或保持默认无限保留。

TaskRecord 仍是唯一权威记录；TaskPool 同步维护可从主记录完整重建的增量调度索引：

- ready task 使用 `ready_at_step asc -> priority desc -> created_sequence asc -> task_id asc`
  的稳定有序 key，并以 protocol、runner hint 和 owner runner 的复合 selector 索引。
- Waiting / Blocked 的 `ready_at_step`、Running lease expiry 和带 `expected_versions` 的 Ready
  task 分别进入到期桶或专用集合；tick 只处理到期桶和声明 expectation 的 task。
- Running / Waiting task 按 runner 维护集合，runner load 的 inflight 计数不得扫描全部 TaskRecord。
- enqueue、claim、wait、wake、block、cancel、retry、terminal、reload rebind 和 Abort 必须在同一
  TaskPool 变更内同步主记录与索引；registry generation 批量迁移后显式从主记录重建索引。

Task enqueue 时缓存 payload 的 compact JSON 编码字节数。`DispatchBudget.max_bytes` 对所选
payload 编码字节数之和执行硬限制；payload 在 TaskPool 中不可变，因此缓存值与相同
`serde_json` payload 编码的允许偏差为 0。该预算不包含 WorkBatch / binary frame、
lease、entry 或 resource plan 开销；具体 ABI/transport 仍必须在最终发送边界执行自己的完整
frame/message 硬限制，不能把 payload estimate 当作完整 frame 大小。

Task claim 成功后必须生成 `TaskLease`，Running 状态必须能追溯 runner、executor 和
lease id。当前第一段 executor supervision 中，默认 TaskLease 有效期为一个 tick：
`expires_at_step = acquired_at_step + 1`，当 `current_step >= expires_at_step` 时视为过期。
完成、失败、取消、等待或阻塞当前 task 时，Core 必须用 active TaskLease fencing 后才
能提交状态，并释放该 task lease。

每个 task record 维护本地单调递增的 attempt generation，并将其编码进既有
`TaskLease.lease_id`。因此同一 step 内发生 cancel/retry 后也不能复用旧 attempt token。
completion 必须原子匹配 Running 状态、runner、executor、registry generation 和完整
active lease；retry、reload rebind、deadline/cancel、lease expiry 或 runtime Abort 后的
迟到 completion 统一以 `task.claim_conflict` 拒绝。详细停止与观察契约见
[local-task-lifecycle.md](local-task-lifecycle.md)。

过期 TaskLease 不表示 Task terminal expiry。Core 在新一轮 claim 前回收过期 Running
task：将其恢复为 Ready，清空 claimed runner / executor / lease id，让它可被重新
claim。旧 executor 随后返回的结果必须以结构化 `task.claim_conflict` 失败，且不得
修改 task 状态、StateStore、EventLog 或派生新 task。

### 4.1 投递语义与 Runner 幂等义务

**Core 对 Runner 的投递语义是 at-least-once，不是 exactly-once。** 上面的 lease 回收
规则直接决定了这一点：lease 过期后 task 会被重新 claim，而 Core 无法判断旧 executor
是已经死掉、还是仍在执行、还是刚刚完成但结果尚未回到 Core。因此同一个 `task_id` 的
同一份 payload 可能被投递给 Runner 多次。

Core 侧的 fencing 只保证**状态提交**恰好一次：迟到 completion 会以
`task.claim_conflict` 被拒绝，不会写入 StateStore / EventLog，也不会派生新 task。
它不保证、也无法保证 Runner **已经执行过的副作用**只发生一次。

由此产生的义务分配：

- Runner 作者必须让 `run_batch` 对同一 `task_id` 幂等。判重键用 `task_id`，不要用
  `lease_id` 或 `attempt_generation`——它们每次重试都会变，正是需要被折叠的维度。
- 有外部副作用的 Runner（发消息、写第三方系统、扣费）必须自带幂等键或去重窗口；
  Effectful runner 尤其如此，因为 polluted invocation 在 reload 时不会被 cancel。
- 需要严格一次的业务语义必须在 Runner 或其下游持久层实现，不能假设 Core 提供。
- 反过来，Runner 不必担心重复的 completion 会污染 Core 状态：重复提交是安全的
  no-op，Runner 不需要自己判断"这次结果还该不该交"。

Host 在 Core 之上加进程边界（sidecar、Python Runner、ABI 插件）时不改变该语义：
进程崩溃与超时同样表现为 lease 过期后的重投递。

`RunnerStatus::Continue` 只表示当前 step 未完成，不续租、不长期占用 executor。若
runner 未在本 tick 内提交 terminal / waiting / blocked 状态，lease 到期后由 Core
回收为 Ready 后重试。`Continue` 不得携带 deltas/events/tasks/effects/values/resources；
否则必须在写入任何输出前结构化失败，避免 lease 回收重试造成重复派生输出。

当 runner 返回 `RunnerStatus::Waiting` 且携带 `TaskAwait`：

- Core 保存当前 task `continuation_ref`。
- Core 注册 child task terminal 状态到 parent task wake 的 wait link。
- `TaskAwait.child` 必须指向已存在或本次 runner result 显式返回的 child task；它可以已经
  终止，此时 parent 立即被唤醒，child 的 record 移出历史并受保护到 parent 结束；
  child handle 的 protocol、target binding、trace/correlation 必须与 child task descriptor
  一致，且 child task 必须继承 parent task 的 trace/correlation。
- 当前 task 释放 `TaskLease`，runner 不因 await 被长期占用。
- 当前 task 保留 `owner_runner`，wake 后只能由原 runner reclaim continuation。
- Waiting task 计入 runner waiting / inflight 负载，调度器不能只看 running_count。
- child task completed / failed / cancelled / expired / dead_letter 后，parent task 被唤醒为 ready/runnable。
- `WakeCondition::Timer` / `RetryAfter` 写入 parent task `ready_at_step`；Core 在每轮
  dispatch 前将到期 Waiting / Blocked task 唤醒为 Ready，并移除该 parent 的 wait link，
  防止 child 后续 terminal 状态重复恢复同一 continuation。

排序：

```text
ready_at_step asc
priority desc
created_sequence asc
task_id asc
```

Scheduler v1 不是公开 wire contract，也不进入 `PluginManifest` / `RuntimeLoadPlan`。
当前只允许 host 级 `SchedulerPolicy` 返回每个 runner 本轮 dispatch budget：

- 输入来自 Core / host 只读 snapshot：runner descriptor、RunnerLoad、runner limits、
  HostCapacity、worker pool slots、hard capacity、current_step 和 registry_generation。
- 输出包含 scheduler id、reason、requested dispatch limit 和
  `DispatchBudget { max_entries, max_batches, max_bytes, lane_budget }`。
- host 必须将 requested limit 和 budget max_entries clamp 到 hard capacity。
- host 必须将 `DispatchBudget.max_batches` clamp 到 `RunnerConcurrency`、Host limits、
  已有 active batch 和 executor/pool 可用 slot 的共同上限。
- Core 继续执行 runner acceptance、TaskPool 排序、WorkBatch 构造、TaskLease 创建和状态提交。
- Core 在 claim 时必须按 `DispatchBudget` 筛选 ready task；lane budget 只限制本 batch
  各 `DispatchLane` 可进入的 entry 数，不能改变 TaskPool 的基础排序。
- `HostCapacity` 必须暴露 running / queued batch 与 entry 数、saturation、
  preferred batch size、max running batches、max entry concurrency 和 max inflight bytes，
  供 host scheduler 只读决策。Exclusive 已有 active batch 时 hard capacity 必须为 `0`；
  Waiting entry 已归还 lease 与 runner 实例，只计入 `max_inflight`，不算 active batch；
  Reentrant/Sharded 则按声明和剩余容量计算。
- scheduler 不能执行 task、不能创建子 task、不能完成 task、不能修改 TaskPool、
  不能访问真实资源本体。

后续 scheduler provider / plugin 化必须先扩展 plans / contracts，并保持上述权限边界。

## 5. ResultRouter

Pure runner 不直接提交状态或执行副作用：

- `status = completed / failed / cancelled / waiting / blocked` 只改变当前 task 的状态。
- `task_await` 只注册一个 child wait link，不表示 TaskGroup。
  `task_await` 只能与 `status = waiting` 同时出现；其他状态携带 `task_await` 必须
  在派生 child task 前结构化失败。
- `deltas` 生成 `core.commit` task。
- `events` 生成 `core.event.append` task。
- `effects` 生成 `effect.*` task。
  `EffectRequest.preconditions` 必须映射为派生 effect task 的 `expected_versions`，
  由 Core 在 dispatch 前统一校验。
- `values` / `resources` 记录 value/resource lineage。
- `tasks` 直接进入 TaskPool。复杂编排必须由插件 runner 显式返回这些 task；Core 不根据
  protocol 或 handler binding 自动 fan-out。

`deltas` 和 `effects` 是 Pure runner 的派生输出面；Effectful / Committer runner 返回
这些字段时必须结构化失败为 `runner.purity_violation`，不得静默丢弃，也不得先派生
`core.commit` 或二级 `effect.*` task。

`RunnerStatus::Continue` 只表示本 step 尚未产出可提交事实；携带任何输出字段必须
结构化失败为 `task.claim_conflict`，不得写入 TaskPool、EventLog 或 lineage。

Committer runner 是 StateStore/EventLog 的唯一提交入口。`Waiting` / `Blocked` 只描述
当前 task，不表示 TaskGroup、WaitSet、broadcast completion 或 workflow stage。

## 6. Resource / Value

Task payload 可包含：

- scalar immediate。
- 小型不可变 inline value。
- `ValueRef`。
- `ResourceRef`。
- `ResourceCellRef`。
- `ResourceLease`。
- `StateRef`。

`ResourceRef` 必须包含兼容 `ref_id` 和结构化 `ResourceId`：

```text
ResourceId {
  kind_id,
  slot_id,
  generation,
  version
}
```

`kind_id` 选择 typed store，`slot_id` 是 store 内部槽位，`generation` 防止槽位复用命中旧
handle，`version` 用于 snapshot、冲突检测和回放。`ResourceRef.generation/version` 与
`ResourceRef.resource_id.generation/version` 必须一致。

资源语义分类：

- `FrozenValue`：完全不可变值或 blob。
- `VersionedSnapshot`：可 stale 使用的不可变快照。
- `ReadOnlyFact`：普通插件只读、Host 可刷新事实。
- `CowVersionedState`：通过 patch/transaction 提交的可变版本化状态。
- `CapabilityResource`：能力资源，只能通过 command plan 调用。
- `StreamResource`：流式、背压、可取消资源。
- `TransactionResource`：事务或批量变更状态。

默认一致性规则：

- 共享资源 readonly/sealed。
- 修改生成新 ref。
- 状态修改走 `StateDelta + expected_version`。
- 原地写必须 ExclusiveWriteLease。
- runner 可以持有短期 ResourceLease，但不能拥有 ResourceCell。
- lease 过期、generation mismatch、provider 崩溃必须结构化失败。
- 短期可变 lease 不允许默认跨 SDK await；await 前存在当前 task 持有的
  exclusive write lease 或 exclusive ResourceLease 时必须结构化失败。

资源操作计划规则：

- `ReadPlan` 构造不访问资源；`eval` / `collect` / `snapshot` / `open_stream` 才执行读。
- `WritePlan` 构造不修改资源；`commit` 时检查 `base_version` / generation / lease 后写入。
- Provider 执行 `WritePlan` commit、`CommandPlan`、`CommandBatch` 或 `SagaPlan` 后，必须通过
  `PlanReceipt.descriptor_updates` 返回需要进入 ResourceManager registry 的新
  `ResourceRef` descriptor；包括原 ref 的新 generation/version、copy-on-write 产生的新 ref、
  command 创建的 capability/snapshot/transaction ref。删除或 retention 回收的 `ref_id` 必须
  通过 `ResourceProviderOutcome.invalidations` 回写，Core 在 actor 线程上从 hub 注销这些
  descriptor，使随后的 `open_resource` 返回 `resource.not_found`。旧 provider receipt 中的
  `descriptor_removals` 仍可反序列化，Host 在 actor 上按与 invalidation 相同的 provider/generation
  栅栏兼容处理（不得移除其他 provider 的 descriptor），但新 provider 不得把它作为生命周期
  事实源。Host 只把这些 descriptor 回写或移除 ResourceManager，bytes 数据面不得回流 Core。
- 创建路径没有 `PlanReceipt`：provider 在 create 时若回收旧行，必须在成功 outcome 中按新资源
  id 分键发布被回收 `ref_id` 的 invalidations，避免并发 offloaded create 串单。Host 先在
  actor 上注册新 descriptor，再应用同一批 invalidations。单个 disposable payload 超过
  `max_total_bytes` 必须结构化失败且不得插入；capability 资源不参与该尺寸上界。
- `ExportPlan` v1 的标准 memory provider 支持 `target = "inline_utf8"`：执行时读取
  provider 资源 bytes，经 UTF-8 解码后放入 `PlanReceipt.output`；未知 target、非 UTF-8
  bytes 或 stale descriptor 必须结构化失败。
- `CommandPlan` v1 的标准 memory provider 支持 `CapabilityResource` 上的
  `operation = "query"`，返回 deterministic command receipt；不执行真实外部副作用，
  不承诺 provider RPC、幂等去重或事务保证。
- `TransactionPlan` / `CommandBatch` / `SagaPlan` 是 experimental provider/workflow
  descriptor。CoreRuntime 不解释、调度或执行事务、批处理、补偿或 workflow 语义。
  Provider 或 workflow plugin 可以在自身边界实现这些计划，并通过 `PlanReceipt`
  回写 descriptor 更新，并用独立的 outcome invalidations 报告已提交删除。
- 若 provider 支持 experimental `CommandBatch` / `SagaPlan`，`CommandBatch.rollback_guarantee = true`
  在 v1 中应结构化失败；`SagaPlan` 可按顺序执行 steps，step 失败后按反序尝试
  compensations，并以 `resource.saga_failed` 返回原始 cause。
- 公共插件 API 不暴露 `Arc<T>`、`&T`、`&mut T`、`downcast`、`with_native_*` 或闭包式 lazy op。

Resource Provider 热替换规则：

- `ResourceTypeDescriptor.kind_id`、`semantic`、`schema`、`provider_id` 和 `operations` 是
  provider surface fingerprint 的一部分。
- `ResourceProviderCompatibility.required_operations` 是旧 live resource 在新 provider
  上继续可用的最小 operation 集；减少这些 operation 必须视为 breaking。
- `preserves_resource_type_id = true` 表示新 provider 继续识别旧 `ResourceId.kind_id`；
  否则存在 live resource 时不能热替换。
- `accepts_older_generations = true` 表示新 provider 能识别旧 generation 的 descriptor；
  否则必须 zero occupancy、迁移或重启。
- `lease_drain_required = true` 表示存在 active lease / stream / mutable transaction 时必须
  drain、cancel、freeze、migrate 或阻断，不能原地切换。
- `ResourceProviderReloadPolicy` 只描述 provider 边界；Resource Registry、ResourceId 分配、
  lease 基础规则和权限入口仍属于 Core / ResourceManager。

## 7. Plugin Loading

Core 只消费 `RuntimeLoadPlan`：

- 校验 runner descriptor 不超出 manifest/load-plan 授权。
- 构建 registry。
- freeze registry。
- 记录 registry generation。

`PluginManifest` 描述插件能力与 artifact；`RuntimeProfile.plugin_deployments` 描述本次
运行选择 builtin / ABI / WASM / process / Python 中哪一种部署形态。resolver 必须把每个
enabled plugin 的部署形态写入 `RuntimeLoadPlan.plugin_deployments`，并校验部署形态与
artifact 类型兼容。部署形态属于 host 执行面约束，不得进入插件业务代码分支。

`PluginProvides.capabilities` 可声明不隐含 Runner、Protocol、Resource 或 Host backend 的
owner-defined capability。resolver 将非空完整 capability 字符串作为 load-plan 的
provided/active capability 与 provider selection 事实，Core 不解释其领域语义。

`PluginProvides.services` 声明 Host 注册表中可被其他插件消费的稳定 service id。每个实际
注册的 `RuntimeBootstrapperService` 必须同时给出所属 capability，并且 service 与 capability
都必须出现在同一 manifest 的 provides 中；Host 在发布 registry 前完成校验。

`PluginProvides.extensions` 只承载版本化、owner-defined 的不透明扩展描述。通用 resolver
只校验 `extension_id` 非空且使用稳定限定字符、`version > 0`、`payload` 是 JSON object，
并拒绝同一插件内重复的 `(extension_id, version)`；它不得识别领域 extension id、读取
payload 字段或执行领域 schema 校验。领域 owner 在自己的 package 中按 extension id 和
version 解码 typed contract，并负责更细的 schema 与 binding 可用性校验。

扩展描述保留在 `PluginManifest::business_surface`，并以
`ContractSurfaceKind::PluginExtension` 进入 `RuntimeLoadPlan.contract_surfaces`。resolver 只对
JSON object key 做确定性排序后生成完整 payload fingerprint；扩展 identity、version 或
payload 的变化按普通 contract surface 进入热重载兼容性比较。Core 只携带和比较这些事实，
不据此创建 task、选择 runner、执行 fan-out 或改变调度语义。

`PluginArtifact.companion_artifacts` 可声明与主 artifact 同包分发的辅助文件。每项使用
包内相对 `path`、`sha256`、`executable` 和可选领域中立 `role` 描述；产品 Host 负责路径
越界、哈希、平台执行权限和 staging 校验，Core 不解释 role、不提取安装包。空列表为旧清单
的 serde 默认值。

`PluginManifest::business_surface` 是跨 deployment 的业务等价判断权威。它忽略 artifact、
lifecycle、Host extension、plugin backend、codec 和 bridge，只比较领域无关的业务契约。
ABI bridge v2 必须先执行 `plugin.initialize({ config })`，且 guest 返回的 manifest 必须与
安装清单一致；未初始化连接不得调用 Runner 或 Resource 方法。

`mutsuki-runtime-host::load_abi_plugin_v2` 是领域中立的已验证动态库连接入口：Host 注入
安装清单、初始化配置、`TaskSubmitter` 与 `ResourcePlanGateway`，连接必须校验 ABI v2
入口、Wire 握手、guest manifest 和 resource-provider surface，并将现有
`TransportRunner` / `TransportResourceProvider` 组装成 `LoadedPlugin`。目录发现、包解压、
哈希校验、运行缓存和 reload generation 仍由具体产品 Host 负责。

`RuntimeProfile.mode` 描述发行形态：

- `full_dev`：开发模式，resolver 保留 manifest 声明的系统扩展 surface，便于调试和覆盖测试。
- `extensible_runtime`：允许外部插件，resolver 保守保留外部 backend / bridge / codec 等 host 扩展。
- `builtin_only`：只允许 builtin 插件集合，resolver 可按当前 enabled plugins 与 deployment 裁剪未使用注册路径。
- `locked_builtin`：插件集合固定，resolver 必须生成静态 active capability graph，host 只声明当前 graph 中的 backend / bridge / codec / workflow / scheduler policy。

Host backend 裁剪是 Level 2 boot gate：不注册、不声明未激活的实现 surface；不改变
Core 抽象和 wire shape。`RuntimeLoadPlan.capability_graph` 必须记录 provided /
required / active capabilities、active capability provider selection、permission audit，
以及 active resource providers、host backends、plugin backends、codecs、bridges、
scheduler policies 和 workflows。Host capability 必须从这个 active graph 或实际
registry 生成，不能在裁剪后继续宣称已裁剪的 bridge、codec 或 resource strategy 可用。
RuntimeBootstrapper / host boot 必须在 CoreRuntime 启动前校验 active plugin backend
引用的 bridge deployment 与 codec 支持关系，并拒绝不匹配 active scheduler descriptor 的
host scheduler policy 实例。

`PluginManifest.requires` 只接受 typed `SurfaceRequirement { kind, surface_id, version }`，
依赖类型不再从字符串前缀、插件 id 或加载顺序推断。多个插件提供同一公共 surface 时，
`RuntimeProfile.surface_bindings` 必须用 canonical `<kind>:<surface-id>` key 显式选择 provider；
缺失或指向非 provider 的绑定必须结构化失败。resolver 只校验 load plan 内已声明 provider
descriptor 的版本，不负责下载、安装或跨版本依赖解算。插件声明的
effect / resource permission 必须能映射到 active effect、resource provider、resource type
或 resource operation；无法映射时 resolver 必须结构化失败，不能生成看似授权的 load plan。

Runner 使用 `task.call` 发出的 outbound protocol 必须在 SDK builder / macro 中声明为 typed
task-protocol requirement；Host 在 registry freeze 前解析并验证，运行时 adapter 再拒绝未声明
调用，避免依赖只存在于实现代码中。

插件兼容性只基于 contract/schema version、required capability/service/extension、permission、
platform 与 deployment support，不基于 `ApplicationId`。`PluginBusinessSurface` 保持应用无关；
应用或领域专用能力使用独立、versioned `PluginExtensionDescriptor` contribution surface。
每个 contribution 必须明确 required/optional：未知 optional extension 允许忽略，未知或不可用
required extension 返回结构化 resolution failure。Profile 只选择 contribution projection，
不能修改 plugin identity 或跳过 scope/generation lifecycle。同一 optional extension namespace
允许多个插件贡献可叠加 payload；未声明 consumer requirement 或 provider binding 时，resolver
记录所有 active contributors，不把它们误判成互斥 provider。required contribution 仍按明确
requirement、版本和 binding 选择并校验 provider。

Host-only scoped service dependency 明确区分 `Required`/`Optional` 与
`StaticAtActivation`/`Rebindable`。默认是 required static；只有 provider 与 consumer 均声明
可重绑定时，availability change 才能触发 suspend/re-resolve/reactivate。lookup 结果包含
provider scope 与 plugin generation；这些 Host composition facts 不进入公共 plugin ABI/wire。
SDK 内部可以为 typed Host service 做类型擦除，但跨 crate 搬运的只能是不可检查的
`HostServiceValue`；公共注册/解析面不得暴露 `Arc<dyn Any>`、`downcast` 或任意 concrete Host
object。可移植业务 service 必须使用 Task/Resource/capability contract。

Runtime surface（runner、handler binding、protocol、resource provider generation、permission/
occupancy contract）是 generation-bound declaration，不是普通 disposable registration。
它只能通过 `RuntimeLoadPlan` 与 Core prepared reload 激活/撤销，不能通过 effect handle 的
`Drop` 直接修改 active registry。

Builtin 插件必须仍通过 host 注册 runner/provider 能力，不能因为静态编译进 Host 就进入
Core 内建逻辑。ABI / WASM / process / Python 插件必须通过对应 host bridge 注册相同的
runner/task/resource 协议面；插件业务代码只能依赖统一插件 API 和 ResourceRef / plan /
Task descriptor，不得获得 builtin-only native 引用。

插件运行中不得动态注册未授权 capability。如需变更，必须生成新的 load plan 和
registry generation。

Host 执行面必须把部署形态限制在后端实现中：

- builtin / static 插件通过 Host actor 的 `TaskSubmitter`（`HostContext::task_submitter_ref`）和 provider-backed
  `LocalResourceClient` 使用本地快速路径；resource 创建和 plan 数据面必须经
  `ResourceProviderGateway`，不能回退到 core-managed descriptor/store。
- builtin / static 插件若在 load plan 中声明 active resource provider，必须随
  `LoadedPlugin` 注册同 id 的 `ResourceProviderGateway` 实例；Host 启动时按
  `RuntimeLoadPlan.capability_graph.active_resource_providers` 自动注入。active
  provider 缺少实例必须结构化失败，不能静默退回 core 兼容 store。
- ABI 插件通过 `AbiTaskClient`、`AbiResourceClient` 将同一 `Task` / resource plan
  wire shape 编码到 bridge。
- ABI 动态库入口只承载版本化 connection 与约定 codec 的 bytes request/response；ABI v2
  固定使用 typed MessagePack，guest-side shim 必须把这些 bytes 映射回上述既有 batch-first
  runner/task/resource 方法，禁止再定义一套按语言对象、Rust trait 或 native pointer 展开的
  插件 ABI。
- 两条路径不得向插件业务代码暴露 `Arc<T>`、`&T`、`&mut T`、`downcast` 或
  `with_native_*` 之类 builtin-only 能力。
- `ReadPlan` 的 collect / snapshot / stream open、`WritePlan` 的 commit，以及
  export / command / batch / saga plan 都必须在后端边界执行；构造 plan 本身不得读写资源。

系统扩展插件边界：

- `HostExtensionDescriptor` 只能声明 Host 内部 service/backend，例如 plugin backend、bridge、
  codec、trace sink、resource backend、permission policy 或 scheduler policy；Host shell
  本身不是插件。
- `PluginBackendDescriptor` 把 builtin / ABI / WASM / process / Python 部署形态映射到统一
  `TaskSubmitter` / `ResourcePlanGateway` 协议；插件业务代码不能根据部署形态获得 native-only 引用。
- `CodecDescriptor.connection_scoped = true` 表示 codec 在连接握手时确定，连接生命周期内不能切换。
- `BridgeDescriptor.drain_policy` 必须表达旧连接 drain / cancel / restart 需求；活跃 ABI call /
  IPC call 中途不得切换 bridge 或 codec。
- `SchedulerPolicyDescriptor.decision_scope` 当前只能是 host dispatch budget 类策略，不能选择
  具体 task、执行 task、修改 TaskPool 或读取真实资源本体。
- `WorkflowDescriptor.state_resource_kind` 必须指向外置 workflow instance resource；workflow
  实例状态不能藏在插件内存里作为热替换事实源。

## 8. Hot Reload

Contract surface 兼容性：

- Identical：可热重载。
- Additive：可热重载。
- Deprecated：可热重载，但禁止新增占用。
- Removed：必须 zero occupancy。
- Breaking：必须迁移、drain 或 restart。

Core 热重载必须使用新 registry / plugin generation，不原地替换 runner。切换时：

- ready task 可以 rebind 到新 registry generation。
- clean / local dirty running invocation 应通过原 runner 的 cancel 管理面回到
  ready，再交给新 generation 重试。
- polluted / unknown dirty running invocation 必须保留旧 generation drain，或由上层
  提供明确 compensation；不得强行 dispose。
- removed surface 的 zero occupancy 判定必须来自 TaskPool、ResourceManager 等当前
  事实源，而不是手动缓存。
- effect occupancy 来自 ready/running `ProtocolClass::Effect` task；stream occupancy 来自
  `ResourceAccess::Stream` 资源和显式 `SurfaceOccupancyHandle`；subscription/timer
  occupancy 来自显式 `SurfaceOccupancyHandle`。
- deprecated surface 禁止新增派生占用：task enqueue 必须检查 task protocol、effect kind、
  runner hint 和 required surfaces；stream/subscription/timer 注册入口必须检查目标
  surface。

registry generation 是 runner 实例的归属标识，不只是一个版本号。每个 registry 在 freeze
时记录自己的 generation，`TaskLease.registry_generation` 记录该 dispatch 是从哪个
registry 借出的实例。由此得到两条硬规则：

- **completion 按 lease generation 路由**。一个 dispatch 可能比替换它的 reload 活得更久；
  它的 completion 必须回到借出实例的那个 registry，而不是当时恰好 active 的 registry。
  否则 descriptor 会解析错（新 generation 可能已不再声明该 runner，报
  `runner.not_found`），且 draining registry 会因为永远等不到这次归还而无法 dispose。
- **旧 generation 实例只 dispose，不回流 active pool**。归还实例时必须校验
  generation 与 runner id 归属；不属于该 registry 的实例必须被退回给调用方并
  dispose，不能停在 active dispatch pool 里，否则下一次 claim 会把任务派给
  LoadPlan 已经退休的插件 generation。

`HandlerBinding` 是查询索引，不是 Core 内置分发规则。已经由插件编排过的输入不因新增
binding 自动重新 fan-out；补跑必须显式生成 migration/backfill task。

## 9. 标准错误码

| code | 场景 |
|---|---|
| `task.not_found` | task 不存在 |
| `task.duplicate` | 入池或派生 task 使用了已存在的 task id |
| `task.claim_conflict` | task completion/failure 与 claim runner 不匹配 |
| `task.expired` | runtime / host 将 task 结构化终止为 expired |
| `task.dead_letter` | runtime / host 将 task 结构化终止为 dead_letter |
| `task.unsupported` | core kernel 收到已授权但不支持的 kernel task |
| `task.cancel_policy_unsupported` | 等待中的 parent task 使用当前 Core 尚未实现的取消策略 |
| `task.self_call_blocked` | targeted SDK await 会回到当前 runner 且 self-call policy 禁止 |
| `runner.not_found` | runner 不存在 |
| `runner.purity_violation` | runner purity 与 task/result 不兼容 |
| `runner.awaitable_unsupported` | Python runner-side async adapter 收到非 Mutsuki awaitable |
| `runtime.not_accepting` | runtime 正在 Drain，不再接受新的外部 task |
| `runtime.aborted` | runtime 已 Abort，拒绝 submit、tick、claim 和 completion |
| `portable.schema_unsupported` | portable task envelope schema id/version 不受支持 |
| `checkpoint.incompatible` | checkpoint 与 task schema、实现 generation 或 input identity 不兼容 |
| `execution.no_variant` | 本地能力无法满足 variant 与显式质量/no-placement 策略 |
| `registry.frozen` | freeze 后动态注册 |
| `registry.unauthorized` | descriptor 超出 load plan 授权 |
| `registry.generation_mismatch` | task/descriptor registry generation 不匹配 |
| `state.conflict` | expected_version 不匹配 |
| `state.history_disabled` | `StateHistoryProfile` 关闭时提交 `core.state.rollback` |
| `state.history_unavailable` | 目标 version 已过期、被容量淘汰或不存在 |
| `resource.not_found` | value/resource ref 不存在 |
| `resource.lease_cross_await` | task await 前仍持有短期可变资源租约 |
| `resource.unsupported` | resource provider 不支持该 operation、target、resource semantic 或 experimental guarantee |
| `resource.lease_expired` | lease 过期 |
| `resource.generation_mismatch` | generation 不匹配或 stale lease |
| `plugin.reload_blocked` | hot reload 被 breaking/occupancy 阻断 |
| `capability.exhausted` | lease/capability 容量耗尽 |
| `runtime.host_failed` | host/runner 无法归类的失败 |
| `runner.failed` | runner 结果为失败但未给出更具体的结构化错误 |
| `state.delta_decode_failed` | Committer 收到无法解码为 `StateDelta` 的 kernel task |
| `event.decode_failed` | EventLog 收到无法解码的事件 payload |
| `resource.encode_failed` | value/resource 打包时序列化失败 |
| `sdk.decode_failed` | SDK typed task 无法把 payload 解码为声明的类型 |
| `sdk.serialize_failed` | SDK 无法把 typed 值序列化为 wire payload |
| `task.protocol_mismatch` | typed task handle 的 protocol 与声明的 protocol 不一致 |
| `runtime.tick.invalid` | runner loop 的目标 step 不晚于当前 step |
| `state.rollback_decode_failed` | Committer 收到无法解码为 `StateRollback` 的 kernel task |
| `resource.kind_mismatch` | typed resource handle 的 kind 与 ref 不一致 |
| `resource.semantic_mismatch` | resource semantic 不支持所请求的 handle 或 plan |
| `resource.lease_mode_invalid` | ResourceCell lease mode 既不是 shared 也不是 exclusive |
| `plugin.capability_unavailable` | 插件请求的 Host capability（task/resource gateway）未提供 |

## 10. Runtime Domain

- `RuntimeDomainId` 是 Host 一致性域的稳定标识。
- `DomainTaskHandle` 将普通 `TaskHandle` 与所属 RuntimeDomain 绑定，不能脱离 domain 使用。
- `CrossDomainTaskRequest` 必须显式包含 source/target domain、普通 Task、非空 request /
  idempotency key、正 timeout 与最大尝试次数。相同 idempotency key 只可重放同一请求事实；
  shape 不同必须结构化冲突。
- RuntimeDomain 之间不传递 TaskRecord、TaskLease、continuation、可变 StateStore 或
  ResourceManager 内部对象。Gateway 只在目标域创建普通 Task。

## 11. Python mirror 边界

错误码是闭集：Runner 收到不认识的 code 就无法做出正确的恢复决策。因此
`crates/mutsuki-runtime-contracts/src/error.rs` 的每个 `ERR_*` 常量都必须在
`kits/python-runner/src/mutsuki_runner_kit/contracts/errors.py` 有同名同值的镜像，
由 `kits/python-runner/tests/test_contracts_error_codes.py` 直接解析 Rust 源做门禁。
错误码只能以常量形式声明，不得在发出点写裸字符串字面量，否则镜像检查看不到它。

以下三组契约**明确不镜像到 Python**（后两组是独立 crate，不在 `mutsuki-runtime-contracts` 内）：

| 模块 | 不镜像的理由 |
|---|---|
| `domain.rs` | RuntimeDomain 是 Host 一致性域与跨域 gateway 的事实，Runner 只在单个域内执行 |
| `mutsuki-runtime-portability` | portable envelope 与 checkpoint 由 Core/分布式 sidecar 生成和校验 |
| `mutsuki-runtime-execution-policy` | variant 选择、质量策略与执行画像属于 Core 调度，Runner 不参与决策 |

判据是 Runner Link wire 面：这三个模块的类型不出现在
`crates/mutsuki-runtime-wire/schema/runtime-wire-v1.json` 的任何 operation 中，Python
Runner 永远不会收发它们。镜像它们等于在 Python 侧复制一份 Core 调度事实，违反
`kits/python-runner/AGENTS.md` 的「不实现第二套 Core」。若将来某个类型进入 wire 面，
必须同时补镜像并在本节移出。

## 12. Crate 对应

- `crates/mutsuki-runtime-contracts`：本文件协议对象。
- `crates/mutsuki-runtime-core`：CoreRuntime、TaskPool、RunnerRegistry、ResourceManager。
- `crates/mutsuki-runtime-host`：runtime bootstrapper、load-plan resolver、binary runner client。
- `crates/mutsuki-plugin-api`：领域中立 ABI v2 guest 侧契约——FFI-safe 类型、entry 符号、
  host gateway；只依赖 contracts + wire。
- `crates/mutsuki-plugin-host`：ABI v2 动态库加载与生命周期宿主；只消费 `mutsuki-plugin-api`
  与 contracts，不拥有 package discovery、配置选择或持久化。
- `crates/mutsuki-runtime-sdk`：Rust SDK async/task/resource helper，以及 host/plugin
  扩展基础 trait；provider lifecycle 的 wire DTO 由 contracts/wire 定义。
- `kits/python-runner`：Python mirror、runner backend、stdio bridge、resource manager。


## Provider descriptor invalidation (#184)

Provider lifecycle results carry explicit `ResourceDescriptorInvalidation` facts independently
of operation success or failure. Identity is provider id, ref id and resource generation (not
plugin registry generation). Host validates ownership and applies committed invalidations on
its Core actor before answering the caller. An invalidation wins over a descriptor update in
the same outcome. Unknown refs are idempotent; another owner or generation is rejected.
Creation, retention, delete, snapshots and partially failed batch/saga operations use this one
channel. Neither receipt status nor arbitrary output JSON is a lifecycle signal.

Providers declaring ordered execution have one operation in flight per provider id until actor
application, including across staged reload. Timeout/disconnection does not discard committed
lifecycle results. Panic with unknown effects poisons that provider lane. Pending work is bounded.
SQLite retains its create-before-insert sweep and capability exemption; ids are never reused.
Restoration remains boot-only. No permanent tombstone history or existence I/O is added to open.

Provider ABI lifecycle uses `ExecuteResourceProviderRequest` (opcode 0x300c, `resource.provider.execute`) and a `ResourceProviderResponse` containing result plus invalidations. Wire schema 1.4.0 handshake rejects older revisions; rebuild provider binaries. Native providers migrate to `execute`; no receipt-only fallback. Runner-facing resource replies retain their shapes. Python mirrors DTOs and registry/artifacts, without implementing a provider endpoint.

Host shutdown rejects queued resource work and drains executing ordered operations before releasing the actor, so a timed-out worker cannot mutate storage after same-process restart restoration.

Native async provider execute, including Future construction, runs only after executor capacity admission and under panic isolation. Inline provider panics also fail and poison the provider route. Prepared reload carries candidate providers; the actor validates affected routes before the Core switch and installs them only after success. Full reload requires explicit candidates for all active providers (including previously Host-injected routes); targeted reload preserves unaffected instances. Resource completion during Runner reload drain applies facts and releases the same provider lane. Reload does not restore.

Retain every offloaded/native-async provider invocation through actor result application, including Concurrent providers. A reload to Ordered fences all older invocations for that provider ID until the last result is applied; Concurrent execution otherwise remains parallel. Host shutdown drains all executing resource invocations.

## Async Host resource registry (#182)

AsyncResourceRegistryGateway provides owned-input descriptor open and blob/COW/capability
creation returning BoxRuntimeFuture<ResourceRef>. Successful creation includes actor descriptor
registration; provider work and Future construction remain off actor for async/Offloaded
providers. Sync Host plans also bridge native async providers. HostContext exposes the optional
registry and adds its constructor argument after the synchronous registry. Runtime-wire 1.4.0
and existing request/reply DTOs are unchanged. Migration and lifecycle details:
[async resource creation](../docs/architecture/async-resource-creation.md).

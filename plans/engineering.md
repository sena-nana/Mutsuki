# Mutsuki 工程实现规则

根目录是 Mutsuki Framework 单仓库兼容性基线。Rust Workspace 同时包含 runtime、Link、
Host、Agent、Bot 和标准插件 package；Python Runner Kit 与前端 package 位于同仓但保留
各自包管理边界。仓库合并不改变 Core 的极薄 Tick-first / Batch-first 职责。

## 1. 技术栈

- Rust 2024 + Cargo workspace。
- serde / serde_json 用于纯协议序列化。
- thiserror 用于 runtime failure wrapper。
- Python 3.13+ + uv 用于 `kits/python-runner`。

Rust crates 禁止依赖 Python、PyO3、产品协议 SDK、外部服务 provider 或领域语义。

## 2. 目录结构

```text
Mutsuki/
  Cargo.toml / Cargo.lock
  crates/                       # runtime crates, plugin ABI contracts/loader and Link
  hosts/                        # CLI, service, Tauri, Web, distributed
  kits/                         # AgentKit and Python Runner Kit
  plugins/                      # Bot and standard plugins
  products/bot/                # first-party Bot runtime, assembly and thin external-product scaffold
  plans/ / docs/ / performance/ / skills/
```

## 3. Crate 边界

- `mutsuki-runtime-contracts`：只定义纯数据结构，不包含 callable、socket、SDK client、
  真实 handle 或领域对象。
  `TransactionPlan`、`CommandBatch`、`SagaPlan` 和 `WorkflowDescriptor` 属于
  experimental descriptor：可作为 provider/workflow 边界 wire shape 保留，但默认不得被
  描述为 CoreRuntime 解释或执行的稳定语义。
- `mutsuki-runtime-core`：实现 TaskPool、TaskLease、RunnerRegistry、WorkBatch dispatch、
  ResultRouter、StateStore、ResourceManager、EventLog、TraceLog、hot-reload surface checks。
  Runner dispatch 可通过 `RunnerExecutor` 边界替换；core 默认只提供同步 inline
  执行器，不绑定线程模型。
- `mutsuki-runtime-host`：实现 native RuntimeBootstrapper/resolver、native runner wrapper 和
  stdio binary runner client，并提供默认 CoreActor / worker pool 隔离的
  `HostRuntime` 控制面门面。`RuntimeBootstrapper::into_runtime` 仍返回裸 `CoreRuntime`
  用于单线程测试、replay 和最小 host。Host backend / plugin backend 只能聚合统一
  `TaskSubmitter` / `ResourcePlanGateway` 和 host-side bridge/codec/service descriptor；不得把
  Host shell 整体做成插件。
- `mutsuki-runtime-sdk`：插件、Kit、Host 与产品访问内核类型（`Runner`、`RunnerContext`、
  `AsyncBatchHandler`、`RuntimeResult` 等）的唯一入口；除 `mutsuki-runtime-host` 外不得直接依赖
  `mutsuki-runtime-core`，由 `package-boundaries.toml` 强制。实现 Rust 插件作者侧 `RuntimeClient`（`TaskSubmitter` 的空标记子 trait；waker 钩子属于 `TaskSubmitter`，包装层必须转发）、`TaskHandleFuture`、
  `AsyncRunnerContext` 和 `TaskAwaitRunnerAdapter`；同时定义 host/plugin 扩展基础 trait：
  `PluginBuilder` / `PluginLoader`、`HostContext`、`HostServiceRegistry`、
  `CapabilityBroker`、`TaskSubmitter`、同步/异步 ResourcePlan gateway、`EventBridge`、
  `ConfigProvider` 和 `ShutdownController`。这些 trait 必须落回现有 contracts /
  host-side adapter，不得把 async runtime 语义或动态注册语义反向写入 Core。
- `mutsuki-runtime-sdk-macros`：只为 Rust 插件作者生成 `SdkProtocol`、
  `ResourceKind` / descriptor 和 async runner adapter glue；宏展开不得引入本地直调、
  workflow runtime、隐式调度或绕过 `TaskPool` 的执行路径。
- `mutsuki-plugin-api`：只定义领域中立 ABI v2 guest 侧契约（FFI-safe 类型、entry 符号、
  host gateway）；不得包含 task pool、executor、runtime actor 或产品语义。
- `mutsuki-plugin-host`：只负责单个已校验动态库连接的 ABI v2 加载与生命周期；
  package discovery、staging、配置选择和持久化归产品 Host，不得反灌进本 crate。
- `kits/python-runner`：镜像协议，提供 Python runner backend、stdio runner
  server、Python ResourceManager 测试实现、runner-side async adapter 和 typed public API；
  本仓库不包含该 Python 包源码。

## 4. 验证

根级 Rust 改动必须运行：

```powershell
cargo metadata --locked --format-version 1
cargo fmt --check
cargo test
bash scripts/check-distributed-boundary.sh
cargo bench-smoke
```

完整进程内矩阵使用 `cargo bench-full`；固定物理机器 reference 使用
`cargo bench-reference`。reference 命令必须把 system-allocator time lane 与
tracking-allocator allocation lane 放在不同进程，执行 warmup、多样本和多独立进程轮次，
输出 Mutsuki Performance Model v1 的 median/p95/p99/MAD/min/max、CPU/RSS、owner repository
revision snapshot、环境指纹和 correctness counters。公共 CI 的 smoke 只使用灾难性绝对上限，不把公共 runner
当微秒级稳定环境，也不通过 cache 或“最近一次结果”自动更新 baseline。release baseline
必须有显式 approval 文件且匹配 report SHA-256、repository revision snapshot hash 和
environment id。

改动 Python backend kit 时，在 `kits/python-runner` 运行其 `uv` 验证命令。

不得用部分检查宣称成功。

## 5. 横切公约

- TaskPool 是 ready task backlog / 调度索引，不是 Runner inbox。
- TaskPool 增量索引必须能从 TaskRecord 确定性重建；所有状态迁移同步更新 ready、wake、
  expectation、lease expiry 和 runner load 索引。调度热路径不得使用 `records()` 快照、
  克隆全部候选 Task、重新排序完整候选集合或为 byte budget 重复 JSON 编码 payload。
- builtin dispatch 必须使用 typed local payload，并允许 adapter 借用 `RunnerContext` 与
  `Task`；跨进程序列化仍保持 Row wire shape。TaskPool 内部只共享 `Arc<Task>` 到 dispatch
  生命周期，公开兼容 claim API 才返回 owned clone。
- registry freeze 后的 descriptor iteration 必须使用排序快照；ready backlog 计数必须由
  protocol/selector/step/generation 增量索引给出，不能在 load 计算和 claim 时重复扫描。
- Task terminal history 上限只能显式启用；默认保留既有无限 outcome 语义。启用时 terminal
  record、payload byte cache、wait link 与防重 tombstone 必须一起保持有界；被等待的 child 及其
  同批 child 在 parent 结束前不得淘汰，也不进入淘汰队列，使每次终结的淘汰成本保持均摊常数；
  累计统计不能随 record 淘汰回退。
- Task 一次只能通过一个 TaskLease 交给一个 Runner / Executor 执行。
- 小型 task 业务结果通过 `RunnerResult.output` 原子提交并由 terminal
  `TaskOutcome::Completed.output` 读取；大结果使用 provider-owned `output_ref`。生命周期
  Completed 不能替代业务结果，Continue 不得携带 output。
- Runner 是逻辑处理器，不是物理执行单元；Executor 是物理执行槽位。
- Rust `Runner` 必须是 `Send`；默认 host runtime 会把普通 runner 移动到 worker
  线程执行，CoreActor 不能直接执行插件 handler。
- `RunnerDescriptor.execution_class` 只用于 host 选择执行池，不改变 core 调度语义。
- Waiting task 释放 worker / lease，但继续占 runner 逻辑 inflight 配额。
- Runner inflight 只包含 Running 与 Waiting；Ready task 保留在 TaskPool backlog 中，
  不占用 inflight。Host `pool_queue_limit` 仅约束物理 worker dispatch 队列。
- HostRuntime cancel 先更新 Core task 状态，再通过 `Runner.cancel` 管理面投递。
  tick deadline 保持确定性取消语义；host-only wall-clock deadline、取消宽限和
  worker health timeout 可把卡死 native worker 隔离，但原线程退出前禁止补 replacement，
  达到隔离上限必须 degraded / 拒绝新 dispatch。process runner 可通过独立 termination
  handle kill 并重建；迟到 native completion 必须 drain / dispose，不能把旧结果或旧 runner
  重新放回 Core。
- 常驻 Host 应启用 event-driven driver；idle 时不得用固定 interval 调用 Tick。下一逻辑
  step 必须来自 TaskPool 增量索引与 running invocation deadline，timer 到期允许直接推进到
  目标 step。显式 tick 模式只用于 deterministic test、replay 和受控 embedding。
- Host shell 等待 terminal task 必须使用可关闭、可合并的 completion revision 唤醒，并以
  batch state query 回读 TaskPool 权威结果；禁止逐 task status/outcome polling 或无界通知缓存。
- 每次 claim 的 attempt generation 必须单调递增；Cancel、retry、reload、timeout 和 Abort
  之后，旧 TaskLease completion 必须原子拒绝。
- Drain 拒绝新的外部 submit 但允许已接收 task 完成；Abort 取消所有非 terminal task 并
  使 runtime 不可恢复。事件 outlet 必须有界、非阻塞且可关闭，正确性不得依赖消费者。
- runtime 累计统计只在 actor-owned 状态迁移上做常数成本更新；禁止为基础统计引入采样
  线程、逐 tick 事件、P95 或网络概念。
- EventLog/TraceLog 必须使用有界容器和单调 cursor；分页读取必须带 limit 并报告 lost /
  truncated。capacity=0 必须释放持久容器，trace 热路径必须在 attrs 构造前短路。
- scheduler decision 默认只做标量累计；逐 decision 明细和逐 dispatch span 必须由
  RuntimeProfile/Host 显式开启。
- 普通 runner 禁止直接副作用。
- StateStore 只能通过 `core.commit` task 修改。
- EventLog 只能通过 kernel event append 或 runtime 事件记录修改。
- Effectful runner 只处理 load plan 中显式标记为 `ProtocolClass::Effect` 的 task；协议前缀
  只允许用于 manifest 校验、legacy 导入和诊断。
- ResourceRef/ValueRef/ResourceCellRef/ResourceLease/StateRef 是跨边界 descriptor，不是语言对象引用。
- 长期资源状态归 ResourceManager / ResourceCell；runner 只能持有 step 期间的 ResourceLease。
- 具体资源数据读写归 backend / provider；ResourceManager 保留 descriptor、lease、
  occupancy 和 generation 事实源。
- 高级资源计划和 workflow 只能作为 provider/workflow plugin descriptor 暴露；
  CoreRuntime 不实现 transaction executor、command batch executor、Saga engine 或
  workflow runtime。
- Resource Provider 的运行中替换必须基于 `ResourceProviderReloadPolicy`、
  `ResourceProviderCompatibility` 和 live occupancy 判定；不能绕过 ResourceManager 的
  registry、lease、generation 规则。
- SDK 和 guest-side shim 是编译期/API 层，不是运行时插件；host-side shim / bridge 才能作为
  Host backend 替换。
- SDK 的 host/plugin 抽象只能用于 boot 前插件组装、host service 查询和统一 task/resource
  执行面；`HostServiceRegistry` freeze 后不得注册，`ConfigProvider` 不隐式读取环境变量或
  伪造默认值，`EventBridge` v1 只发布 outbound event。
- Core 不提供 TaskGroup、WaitSet、pipeline、broadcast、matcher、actor 或 endpoint runtime 实体。
- Rust SDK 可以提供 `ctx.call(...).await`，但其 wire 语义必须落到普通 task、
  `TaskAwait`、`Waiting`、wake 和 `TaskOutcome`。
- Runner capability 必须区分 `native_batch` 和 `scalar_adapter`；默认 capability 是
  scalar adapter 串行执行，`max_entry_concurrency = 1`、`preserve_order = true`、
  `side_effect = unknown`、`entry_cancel = false`，不能因为插件作者使用 scalar 写法而
  重新引入 single-task ABI。entry 并发声明不得超过 batch entry 上限。
- Runner instance model 必须由 `RunnerConcurrency` 声明：Exclusive 单批次、Reentrant
  共享 async handler 多批次、Sharded 固定实例。batch capability 的 inflight 声明必须
  一致；registry freeze 校验 sharded 实例数量和 descriptor；Host limits 只能收紧，不能
  扩张声明能力。
- Core crate 不得依赖 Tokio，也不得 poll Future。Host async executor 必须有固定线程数和
  invocation/entry/payload-byte 上限，并把 started/completed/timeout/panic 事件送回 CoreActor。
  cancel、timeout、drain、reload 与 late completion 均须经过 task lease、attempt generation、
  registry/plugin generation fence。
- `WorkResourcePlan` 必须在 dispatch 前给出 parallel_groups、serial_groups 和
  parallelism_limit；Host/SDK adapter 只能在资源计划、runner capability、HostCapacity
  和 scheduler budget 均允许时并行执行 scalar entries。
- JS/TS SDK 不在当前 workspace；不得添加未接 runtime driver 的占位 API。Python
  runner-side task-await adapter 位于 `kits/python-runner`，不作为 Core 内置业务 SDK，
  也不承诺调度任意 `asyncio` future。
- registry boot 后 freeze；能力变化必须走新 registry generation。
- 错误必须结构化，不能吞异常返回默认值。
- ID、时间、随机源必须可注入或由 runtime/host 控制。
- Core、contracts、SDK 与普通 Host 的分布式零侵入边界按
  `plans/distributed-zero-intrusion-boundary.md` 执行；禁止多节点专用类型、依赖和
  `distributed` feature 分支进入插件编程模型。
- portable/checkpoint/content contracts 必须保持独立可选；不得把 attempt lease、部署位置、
  复制策略或恢复调度写入 descriptor。SDK `Checkpointable` 只能作为 side contract，不能
  修改 `Runner::run_batch`。未启用时不得执行哈希扫描、持久化 I/O 或启动后台线程。
- execution policy/variant/profile contracts 必须保持本地、可选和显式：禁止静默降质、隐式
  stale cache/partial result；画像只能使用固定容量窗口/直方图或标量，并由 Host 显式记录，
  不得接入每 tick 事件或后台采样。

## 6. 多通路性能验收

`mutsuki-runtime-benchmarks --bin execution_domain_qos` 必须在 release 模式运行。单通路与
多通路必须使用相同 Task、Runner 和后台工作，只允许 ExecutionDomain topology 不同；
报告同时保存 p50/p95/p99/max 与明确门槛，不以线程吞吐替代交互尾延迟。

```powershell
cargo run -p mutsuki-runtime-benchmarks --release --bin execution_domain_qos -- `
  --samples 30 --background-ms 20 `
  --output artifacts/perf/issue43-execution-domain-qos.json
```

## 7. Git 与范围

- 公共协议、core runtime、ResourceManager、RuntimeBootstrapper、热重载或目录边界变化，提交前必须检查 diff 范围。
- 不覆盖用户或其他 Agent 的已有改动。

## Observability 性能验证与 CI 失败隔离（#185）

Core observability harness 只保留语义断言与诊断输出；优化 time smoke 通过独立
`core.observability.disabled-trace` case 检查 p99 <= 1 ms/decision，allocation 不判耗时。
细粒度回归要求固定机器多进程 reference 和批准基线。当前 case、双方指标及全部片段必须有效，
失败不得在合并、匹配或审批时丢失；具体规则与命令见 `docs/core-performance-model-v1.md`。
CI Lint、Performance smoke gate、Check fuzz targets 使用 `${{ !cancelled() }}` 并传播失败；
根 workspace checker 自动运行真实配置条件与性能报告回归测试。

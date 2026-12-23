[English](coding_standards.md) | **中文**

# Vela 开发与代码规范

> 本文档定义 Vela 项目的 Rust 开发与代码质量规范，结合 Core [整体架构设计](../core/doc/architecture.zh.md) 与 [公共消息契约与领域协议](../core/doc/foundation/protocol.zh.md) 制定，完全对齐 **Rust 官方风格指南、Rust API Guidelines 与 Clippy 最佳实践**，并对函数规模、列宽、复杂度与单一职责提出硬性约束。

---

## 1. 工具链与版本基线

- **Rust 版本**：使用当前最新稳定版（截至 2026-12-03 官方最新稳定版为 **`1.100.1`**；若本地版本较低，使用 `rustup update stable` 升级）。
- **Rust Edition**：统一使用 **`2024` Edition**。
- **MSRV 与工具链锁定**：初始化 Cargo Workspace 时在根目录提供 `rust-toolchain.toml`，确保本地与 CI 使用一致的 `stable` 工具链及 `rustfmt`、`clippy` 组件：

```toml
[toolchain]
channel = "stable"
components = ["rustfmt", "clippy"]
```

---

## 2. 物理结构、依赖边界与模块代码组织范式

### 2.1 Workspace 依赖边界与文件规模

为在编译期彻底落实 [core/doc/architecture.zh.md](../core/doc/architecture.zh.md)“**禁止业务模块横向直接引用**”的架构不变式：

1. **Cargo Workspace 多 Crate 隔离**：
   - 基础契约与路由底座独立成 Crate：`vela-protocol`（按 `core/`、`domain/`、`contracts/` 分层）与 `vela-bus`（纯进程内路由与运行时底座）。
   - 各业务实现模块（`config`、`session`、`tool`、`model`、`policy`、`context`、`orchestrator`、`gateway`）各自独立为 Crate，**严禁在 `Cargo.toml` 中互相依赖**，仅由顶层装配器 Crate（`vela-core`）统一装配并向同进程前端暴露 `vela-protocol` 接口。
   - **子系统分域隔离**：`core/`（`core/crates/vela-*`、`core/doc/`、`core/e2e/`）与 `tui/`（`vela-tui` 及 `tui/doc/`）在根目录并列。`tui` 与 `core-e2e` 仅允许依赖 `vela-core` 与 `vela-protocol` 公开门面，严禁反向穿透 `core` 内部实现模块。
2. **文件与测试规模约束**：
   - 单个 `.rs` 源文件的**生产代码**（`#[cfg(test)]` 之外的实现部分）建议 **≤ 400 行**；超过时按子职责拆分，禁止出现千行巨型文件。
   - **测试行数不占用该额度**：内联 `#[cfg(test)] mod tests` 与 `tests/` 下的测试文件单独计量（统计口径见 `scripts/line_split.sh`）。这样 400 行的含义保持稳定——一次通读即可覆盖该文件的全部实现。
   - 内联测试模块自身建议 **≤ 200 行**；超出时先判断是「文件职责过大」还是「测试应下沉为集成测试」，而不是把测试搬出主文件。**单元测试统一内联在文件尾部 `#[cfg(test)] mod tests`，全仓库保持唯一惯例**；黑盒集成测试统一放入对应 Crate 的 `tests/` 目录，且仅允许通过 Crate 根导出的公开 API 进行测试。

### 2.2 业务 Crate 标准四层骨架（Handler 驱动范式）

依据 [core/doc/architecture.zh.md](../core/doc/architecture.zh.md) 与 `core/doc/modules/` 的设计，全部挂载于 `Bus` 的 Core 业务与边缘模块采用**以 `handlers/` 为核心、`handle.rs` 独立对外**的统一四层组织骨架：

```text
core/crates/vela-<mod>/
├── Cargo.toml
├── src/
│   ├── lib.rs              # 【第1层：门面导出】Crate 文档、内部模块声明、统一 pub use 对外最小 API
│   │
│   ├── handle.rs           # 【第2层：模块运行时外壳】<Mod>Handle（复杂时可升为 handle/ 目录）
│   ├── config.rs           #   <Mod>ModuleConfig 与 DEFAULT_* 常量（vela-config 本身用 loader/state）
│   ├── metrics.rs          #   <Mod>MetricsSnapshot 与线程安全 <Mod>Metrics
│   ├── service.rs          #   <MOD>_MODULE_ID、spawn_<mod>_module、<Mod>ServiceState（仅状态与生命周期）
│   ├── worker.rs           #   （可选）后台线程 / Tokio 执行池 / 定时器与内部回调 Command（仅 IO/定时模块）
│   │
│   ├── handlers/           # 【第3层：核心消息处理器】模块围绕 handlers/ 建设，未来拓展的核心落点
│   │   ├── mod.rs          #   提供统一 register_handlers(...)，按分组挂载各子 handler
│   │   ├── <group_a>.rs    #   一类高内聚消息（含本组 register + handle_* + 对应单测）
│   │   ├── <group_b>.rs    #   ...
│   │   └── control.rs      #   控制面与生命周期消息（ShutdownSignal / RunCancelNotice 等）
│   │
│   └── <domain>/           # 【第4层：纯领域与后端实现】供 handlers 调用的纯逻辑/存储/适配/状态机
│       ├── mod.rs          #   Port Trait 定义与内部重导出（如 SessionStore、ProviderAdapter）
│       └── *.rs
│
└── tests/
    └── *_tests.rs          # 黑盒集成测试（仅依赖 Crate 根公开 API + BusRuntime）
```

各层固定职责与硬性边界如下：

| 位置 | 唯一职责 | 禁止事项 |
|---|---|---|
| `lib.rs` | 模块声明（默认 `mod` / `pub(crate)`）与顶层 `pub use` 统一导出 | 禁止写业务逻辑；原则上不通过 `pub mod` 暴露内部实现路径 |
| `handle.rs` | 定义 `<Mod>Handle`（封装 `mailbox`、`metrics` 及外部强类型便捷方法）；需多类句柄时可演进为 `handle/` | 禁止寄生在 `service.rs` 或 `metrics.rs` 中 |
| `config.rs` | 定义 `<Mod>ModuleConfig` 及默认常量、基础参数校验 | 禁止混放业务扩展 Trait（如 Handler/Store Trait）或运行时可变状态 |
| `metrics.rs` | 定义 `<Mod>MetricsSnapshot` 与线程安全 `<Mod>Metrics` | 禁止存放 `<Mod>Handle`、业务逻辑或反向依赖 `service.rs` |
| `service.rs` | 定义 `<MOD>_MODULE_ID`、`spawn_<mod>_module`、`<Mod>ServiceState` 及其初始化/`Drop` 收口 | 禁止堆积 `handle_*` 消息处理逻辑或路由注册样板代码 |
| `worker.rs` | （按需）封装内部后台线程 / Tokio 池 / 定时器及私有回调 `Command` | 主循环绝不阻塞等待其完成；非 IO/定时纯状态机模块不强设此文件 |
| `handlers/` | 模块业务核心：每个子文件自包含一组消息的 `register(...)` + `handle_*` + 单元测试；`mod.rs` 汇总挂载 | 禁止将大量底层存储/HTTP/解析细节堆入 handler，纯计算与底层 IO 须下沉到 `<domain>/` |
| `<domain>/` | 纯领域逻辑、状态表、Port Trait 与可插拔实现（如 `Store`、`Adapter`、`Transport`） | 禁止直接操作 `BusRuntime` 启停生命周期 |

### 2.3 目录收敛与可见性规则

1. **Crate 根强收口原则**：业务 Crate 内部子模块默认保持私有（`mod` 或 `pub(crate)`），仅在 `lib.rs` 通过 `pub use` 统一重导出稳定门面（`<MOD>_MODULE_ID`、`spawn_<mod>_module`、`<Mod>Handle`、`<Mod>ModuleConfig`、`<Mod>MetricsSnapshot` 及必要的扩展 Trait 与配置/诊断数据类型），隔离内部文件重组对外部与集成测试的影响。
2. **同域成目录规则（禁止根部碎片平铺）**：除标准外壳文件（`lib`、`handle`、`config`、`metrics`、`service`、`worker`）外，只要同一子域拆出 **≥ 2 个**关联 `.rs` 文件，**必须收拢为子目录 `<domain>/mod.rs`**；仅当正交子职责只有单个文件且 **≤ 250 行**时允许直接放在 `src/` 根下。
3. **接口与配置分离**：扩展契约 Trait（如 `ModeAToolHandler`、`SessionStore`、`ProviderAdapter`、`GatewayTransport`）必须放在对应的领域模块（如 `registry.rs` 或 `<domain>/mod.rs`），严禁混入 `config.rs`。
4. **内部自投回调归属**：模块异步工作器向自身邮箱回传的私有 `Command`（如 `ApplyReloadResult`、`ModeACompleted`、`InitTimeoutTick`），有 `worker.rs` 时统一定义在 `worker.rs`（`pub(crate)`），无 `worker.rs` 时放在 `service.rs`，并在 `handlers/` 中注册至 `DeliveryLane::High` 优先通道。
5. **增量扩展原则**：为既有模块新增外部协议或内部能力时，优先在 `handlers/` 下新增（或扩展）对应子模块并在 `handlers/mod.rs` 挂载注册，确保老代码改动最小化。

### 2.4 各模块标准布局参考

> 结合当前全部 13 个 `core/crates/` 实现提炼的完整模块代码组织范式（含各类型 `worker.rs` 形态、轻量化扩展插件变体与运行期协作模式），详见 [core/doc/module_organization.zh.md](../core/doc/module_organization.zh.md)。

| Crate | `handlers/` 划分 | `<domain>/` 与支撑层 | `worker.rs` |
|---|---|---|---|
| `vela-config` | `query.rs`、`reload.rs`、`models.rs`、`control.rs` | `pipeline/`、`validate/`、`model_edit/`、`loader.rs`、`state.rs`、`diagnostics.rs`、`models_dev.rs`、`remote.rs`、`cache.rs` | 配置读写和预设更新共用单线程 Tokio |
| `vela-tool` | `execute.rs`、`registry.rs`、`mode_a.rs`、`mode_b.rs`、`control.rs` | `registry.rs`、`dispatch/`、`builtin/` | Tokio 工作池 |
| `vela-session` | `session.rs`、`history.rs`、`folder.rs`、`control.rs` | `store/`（`guard.rs`、`memory/`、`sqlite/`） | SQLite 单写多读线程 |
| `vela-model` | `generate.rs`、`model_list.rs`、`config_sync.rs`、`control.rs` | `router.rs`、`transport/`、`adapter/` | 异步 HTTP Tokio 池 |
| `vela-policy` | `check.rs`、`approval.rs`、`config_sync.rs`、`control.rs` | `rules/`、`approval/`、`cache.rs` | 专用计算线程（`mpsc`） |
| `vela-context` | `assemble.rs`、`reduction.rs`、`invalidate.rs`、`config_sync.rs`、`control.rs` | `cache/`、`assembler/`、`pending.rs` | 专用组装线程（`mpsc`） |
| `vela-orchestrator` | `run_start.rs`、`step.rs`、`tool_exec.rs`、`subagent.rs`、`skills.rs`、`settlement.rs`、`trash_gate.rs`、`control.rs` | `locks.rs`、`run/` | `InitTimeout` 定时线程 |
| `vela-gateway` | `inbound.rs`、`outbound.rs`、`connection.rs`、`control.rs` | `routing.rs`、`codec/`、`transport/` | 传输 Tokio 池 |
| `vela-skill` | `catalog.rs`、`activate.rs`、`control.rs` | `discovery.rs`、`activation.rs` | 扫描线程（有界 `sync_channel`） |
| `vela-mcp` | `browse.rs`、`invoke.rs`（动态 Opcode）、`control.rs` | `bridge/`（`lifecycle`、`supervisor`、`client`、`tools`、`content`） | Tokio 工作池 |
| `vela-core` | —（顶层纯库装配器，非 Bus 业务模块） | `lib.rs`、`error.rs`、`metrics.rs`、`prelude.rs`、`config/`、`runtime/`、`client/` | — |

---

## 3. 代码格式与列数限制（`rustfmt`）

严格遵循官方 **Rust Style Guide**，全部格式问题由 `cargo fmt` 自动裁决，CI 强制校验 `cargo fmt --all -- --check`：

- **列数（行宽）硬限制**：**最大 `100` 列**（`max_width = 100`，包括注释与链式调用）。
- **缩进与换行**：4 空格缩进（禁止 Tab），统一 Unix `LF` 换行符。
- **导入与布局**：开启标准稳定项规范排版，在根目录提供 `rustfmt.toml`：

```toml
edition = "2024"
max_width = 100
tab_spaces = 4
newline_style = "Unix"
use_small_heuristics = "Default"
```

---

## 4. 命名规范（对齐 `RFC 430` 与 `Rust API Guidelines`）

| 实体类别 | 命名风格 | 说明与示例 |
|---|---|---|
| Crate / 模块 / 函数 / 方法 / 变量 / 字段 | `snake_case` | `session_id`、`commit_step`、`http_transport` |
| 结构体 / 枚举 / 枚举变体 / Trait / 类型参数 | `UpperCamelCase` | `StepRecord`、`ModelFacingError`、`SessionStore` |
| 常量 / 静态变量 | `SCREAMING_SNAKE_CASE` | `DEFAULT_MAX_STEPS`、`HIGH_WATERMARK_RATIO` |
| **缩写词规范** | 当作普通单词，仅首字母大写 | 用 `HttpTransport`、`JsonSchema`、`Uuid`，禁用 `HTTPTransport`、`UUID` |
| **所有权/开销转换前缀** | `as_` / `to_` / `into_` | `as_str(&self)`（零拷贝借用）、`to_summary(&self)`（有分配转换）、`into_inner(self)`（消耗所有权） |
| **Getter / Setter** | Getter 不加 `get_` 前缀 | 用 `fn session_id(&self) -> &SessionId`，不用 `get_session_id`；Setter 用 `set_*` |
| **迭代器方法** | `iter` / `iter_mut` / `into_iter` | 按标准集合约定命名 |

---

## 5. 函数约束：行数、复杂度与单一职责

为保持代码可读、可测且易于评审，对函数设定明确上限：

### 5.1 函数规模与复杂度硬指标

| 指标 | 目标推荐值 | 强制拦截上限 | 执行方式 |
|---|---|---|---|
| **单函数行数** | ≤ 50 行 | **≤ 80 行** | `clippy::too_many_lines`（`too-many-lines-threshold = 80`） |
| **单行最大列宽** | ≤ 100 列 | **≤ 100 列** | `rustfmt`（`max_width = 100`） |
| **认知复杂度** | ≤ 10 | **≤ 15** | `clippy::cognitive_complexity`（`cognitive-complexity-threshold = 15`） |
| **圈复杂度（分支路径数）** | ≤ 8 | **≤ 10** | 人工评审与静态度量守则，超标必须拆解分支 |
| **最大嵌套深度** | ≤ 3 层 | **≤ 3 层** | 必须用早返回、`?`、`let ... else` 拍平控制流 |
| **函数入参数量** | ≤ 4 个 | **≤ 5 个** | `clippy::too_many_arguments`（`too-many-arguments-threshold = 5`），超限封装为入参结构体 |

> 注：Rust Clippy 官方内置的是**认知复杂度（`cognitive_complexity`）**，它在圈复杂度基础上额外惩罚深层嵌套；同时在评审时配合“分支独立路径 ≤ 10”的圈复杂度约束，共同防止逻辑膨胀。测试函数若需构造较长样本数据，可局部按需允许 `#[allow(clippy::too_many_lines)]`，生产代码原则上**禁止豁免**。

### 5.2 函数功能单一性（SRP）

1. **一函数一件事**：每个函数只承担单一层级职责——例如将“参数校验”、“纯内存状态计算/转换”、“消息派发或 IO 执行”拆分为独立函数，禁止在同一个函数内混杂复杂解析、状态变更与外部调用。
2. **禁止布尔标志切换多行为**：不要通过 `fn process(dry_run: bool, force: bool)` 让一个函数承担多种互斥逻辑；应拆分为明确函数或使用语义清晰的 `enum` 策略分发。
3. **重复逻辑及时抽取**：两处以上出现相似逻辑（如跨 Provider 协议适配、批量工具结果组装）时，抽取共享私有辅助函数或用数据映射表驱动。

---

## 6. 类型与模块（“类”）的单一职责规范

在 Rust 中，面向对象“类”的职责对应于 **`struct` + `impl`、`trait` 与子模块**，必须遵守以下单一性设计约束：

1. **拒绝“上帝结构体”（God Struct）**：
   - 每个 `struct` 只封装一组高内聚的状态及其直接操作。
   - **字段规模控制**：单个核心状态结构体字段建议 **≤ 8 个**；若不断膨胀，必须按正交子职责组合拆分（参照各模块详设的做法：例如 `Model` 拆分为调度主循环 + `HttpTransport` + `ProviderAdapter`；`Context` 拆分为 `SessionHistoryCache` + `TokenCalibrator` + `PromptAssembler`）。
2. **状态机用枚举代替多个布尔字段**：
   - 启用 `clippy::struct_excessive_bools`，禁止在结构体中堆砌 `is_init: bool`、`is_running: bool`、`is_cancelled: bool`。
   - 必须通过 `enum`（如 `SessionLockState`、`StepPhase`、`ToolArguments`）让**非法状态在编译期不可表达**。
3. **Trait 接口最小化（ISP）**：
   - 每个 `trait` 只定义单一正交能力（如 `SessionStore`、`ProviderAdapter`、`Transport`），不定义包含不相关方法的大接口。
4. **私有字段 + 构造器守护不变式**：
   - 带有业务约束或校验规则的结构体，字段一律私有，通过 `new(...) -> Result<Self, ...>` 或类型安全的 Builder 构造；只读访问通过方法暴露。

---

## 7. Rust API 设计与错误处理最佳实践

全面对齐官方 **Rust API Guidelines**：

1. **通用 Trait 完备**：
   - 所有公开数据类型默认派生或实现 `Debug`；含密钥/凭据的类型（如 `SecretString`）必须手写 `Debug` 输出脱敏占位（如 `"***"`）。
   - 值语义与配置结构按需实现 `Clone`、`PartialEq`、`Eq`、`Default`。
2. **借用与切片泛化**：
   - 只读函数入参优先使用 `&str`（不用 `&String`）、`&[T]`（不用 `&Vec<T>`）、`&Path` 或 `impl AsRef<Path>`（不用 `&PathBuf`）。
3. **重要返回值防漏接**：
   - 返回句柄、状态守卫或易被误忽略的关键返回值必须标注 `#[must_use]`。
4. **双层错误处理铁律**：
   - **内核与契约层**：使用强类型错误枚举（如 `thiserror` 派生 `Error`），严格区分 [core/doc/foundation/protocol.zh.md](../core/doc/foundation/protocol.zh.md) 的 Tier 1 `ModelFacingError` 与 Tier 2 `SystemError`，错误信息遵循**小写开头、不加结尾句号**，**禁止在内核库代码中使用 `anyhow::Error` 抹除结构化错误码**（边缘 CLI 启动入口组装错误除外）。
   - **生产代码零 `panic!`**：非测试代码严禁使用 `.unwrap()`、`.expect()`、`panic!()`、`todo!()`、`dbg!()`；所有可能失败的分支必须显式通过 `?` 或结构化错误返回。
5. **文档注释要求**：
   - 所有 `pub` 模块使用 `//!`，所有 `pub` 结构体/枚举/函数/Trait 方法使用 `///` 编写简洁文档注释。
   - 若函数可能返回特定错误或存在特殊前置契约，必须在注释中包含 `# Errors` 小节；若启用局部 `unsafe`，必须附带 `# Safety` 及块内 `// SAFETY: ...` 注释。

---

## 8. 并发、非阻塞与安全红线（结合 Vela 架构）

1. **`unsafe` 禁令**：Workspace 默认开启 `unsafe_code = "forbid"`；涉及底层系统能力（如 `shell` 进程组强杀）优先采用经过审计的成熟安全 Crate（如 `process-wrap`），确需局部放开时必须经专门审查并写全 `// SAFETY:` 证明。
2. **主循环线程绝不阻塞**：
   - 任何挂载于 `Bus` 的模块主循环处理函数内，**严禁**调用 `std::fs`、`std::thread::sleep`、同步网络客户端（如 `reqwest::blocking`）或阻塞等待通道/锁；耗时操作一律派发至模块内部工作池或 `spawn_blocking`。
3. **异步锁纪律**：
   - 异步协程内严禁跨越 `.await` 持有标准库 `std::sync::MutexGuard` / `RwLockGuard`（由 `clippy::await_holding_lock` 强制拦截），且尽量缩小锁作用域。
4. **统一 `Tracing` 观测**：
   - 禁止使用 `println!` / `eprintln!` 打印运行日志（CLI 标准输出渲染通道除外），统一使用 `tracing` 结构化日志并关联 `session_id`、`run_id` 与 `step_index`。

---

## 9. 工程配置文件模板（可直接落地）

### 9.1 `clippy.toml`（阈值配置）

```toml
too-many-lines-threshold = 80
cognitive-complexity-threshold = 15
too-many-arguments-threshold = 5
```

### 9.2 根 `Cargo.toml` 中的 `[workspace.lints]`

```toml
[workspace.lints.rust]
unsafe_code = "forbid"
rust_2018_idioms = { level = "warn", priority = -1 }
missing_docs = "warn"

[workspace.lints.clippy]
# 基础与严格度组
all = { level = "warn", priority = -1 }
pedantic = { level = "warn", priority = -1 }

# 规模与复杂度约束（配合 clippy.toml）
too_many_lines = "warn"
cognitive_complexity = "warn"
too_many_arguments = "warn"
struct_excessive_bools = "warn"

# 生产可靠性与防阻塞安全
unwrap_used = "deny"
expect_used = "deny"
panic = "deny"
todo = "deny"
dbg_macro = "deny"
await_holding_lock = "deny"
await_holding_refcell_ref = "deny"
undocumented_unsafe_blocks = "deny"

# 按项目风格合理豁免的 pedantic 噪音项
module_name_repetitions = "allow"
```

> 各子 Crate 的 `Cargo.toml` 统一添加 `[lints] workspace = true` 继承全部规则；并在 CI 中执行：
> 1. `cargo fmt --all -- --check`
> 2. `cargo clippy --workspace --all-targets -- -D warnings`
> 3. `cargo test --workspace`

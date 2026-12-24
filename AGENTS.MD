# AGENTS.md

本文件定义本仓库（Windows 平台低延迟、低带宽 Rust 远程桌面系统）的**项目架构、性能红线、Rust 编程规范、测试体系、Git 版本管理规范与 AI Agent 协作守则**。所有代码编写、重构、提交与评审必须严格遵守以下条款。

---

## 1. 项目定位与核心目标

- **目标平台**：专注 **Windows 10/11 (x86_64)**，直接面向 Windows 原生图形与媒体管线优化，不做跨平台妥协。
- **核心指标**：
  - **低延迟**：局域网端到端（Glass-to-Glass）延迟目标 `< 30ms`，杜绝队列积压与队头阻塞。
  - **低带宽**：静态画面码率趋近 `0 Kbps`；动态画面优先使用 HEVC (H.265) / AV1 + Intra-Refresh，消除周期性大 I 帧带宽尖峰。
- **核心架构原则**：**显存零拷贝（GPU-Only Pipeline）** + **事件驱动编码** + **媒体面与控制面分离**。

---

## 2. 项目架构（Cargo Workspace）

### 2.1 目录结构

```text
.
├── Cargo.toml                  # Workspace 根配置、共享依赖与统一 lints
├── Cargo.lock                  # 锁定依赖树（含二进制产物，必须纳入 Git）
├── clippy.toml                 # Clippy 复杂度、函数长度与参数数量阈值配置
├── rustfmt.toml                # 代码格式化规则
├── .gitignore                  # Git 忽略规则
├── AGENTS.md                   # 本规范文件
├── testdata/                   # 跨 crate 共享测试夹具（码流样本、报文二进制、配置样本等）
├── crates/
│   ├── protocol/               # 报文结构、线协议编解码、版本协商与错误码
│   ├── capture/                # DXGI Desktop Duplication 桌面纹理与独立光标采集
│   ├── codec/                  # D3D11 色彩转换 (BGRA->NV12)、硬编/硬解与码率控制
│   ├── transport/              # QUIC / WebRTC 网络传输、分片重组、FEC/NACK 与拥塞反馈
│   ├── input/                  # 主控端键鼠采集、归一化坐标映射与被控端 SendInput 注入
│   ├── render/                 # winit 窗口 + 原生 D3D11 Flip-Model 零拷贝渲染与本地光标合成
│   └── audio/                  # (二期) WASAPI Loopback 采集与 Opus 编解码
└── bins/
    ├── host/                   # 被控端主程序（编排 capture -> codec -> transport + input）
    └── client/                 # 主控端主程序（编排 transport -> codec -> render + input）
```

### 2.2 依赖方向与模块边界（严格单向 DAG）

1. **`protocol` 保持绝对纯净**：严禁引入任何 `windows`、D3D11、网络库或异步运行时依赖，仅包含纯数据结构、序列化逻辑与协议常量。
2. **水平解耦**：`capture`、`codec`、`transport`、`input`、`render` 之间**禁止互相直接依赖**（均只可依赖 `protocol`）。跨模块管线编排只能在 `bins/host` 和 `bins/client` 中完成。
3. **显存上下文共享**：D3D11 设备（`ID3D11Device`）由顶层二进制统一创建并开启多线程保护（`ID3D10Multithread::SetMultithreadProtected(TRUE)`），通过显式参数注入到 `capture`、`codec`、`render`，禁止模块各自新建独立设备导致跨设备拷贝。
4. **Trait 抽象与可测性**：所有涉及硬件、网络或系统 API 的边界能力（`ScreenCapturer`、`VideoEncoder`、`VideoDecoder`、`PacketTransport`、`InputInjector`、`VideoRenderer`）必须对外暴露 Trait，确保业务与管线逻辑可在无 GPU / 无显示器环境中通过 Mock 完成测试。

### 2.3 数据面与控制面分离

```text
[媒体面 - 不可靠低延迟通道 (Datagram / RTP)]
  Host:   Capture(ID3D11Texture2D) -> ColorConvert(NV12) -> HwEncode -> Packetize -> Transport
  Client: Transport -> Depacketize/FEC -> HwDecode(ID3D11Texture2D) -> D3D11 Present

[控制面 - 可靠有序通道 (Stream / DataChannel)]
  握手与能力协商、分辨率/DPI 变更、光标形状位图(按 Hash 缓存)、键盘事件、剪贴板、PLI/FIR 关键帧请求、QoS 码率反馈
```

---

## 3. 性能与低延迟硬约束（红线）

热路径（帧采集、编码、分片、收包、解码、渲染）代码**严禁违背以下 6 条红线**：

1. **禁止热路径 GPU→CPU 回读**：正常串流路径中禁止将 `ID3D11Texture2D` 拷贝到 `D3D11_USAGE_STAGING` 内存再交给编码器或渲染器（仅允许在 `#[cfg(feature = "cpu-fallback")]` 或测试代码中回读）。
2. **静止画面零编码**：DXGI 返回 `DirtyRects` 为空且无强制刷新请求时，必须跳过编码与发包。
3. **光标与桌面分离**：采集纹理不包含鼠标指针；鼠标移动不触发视频帧重编码。光标位图仅在形状变化（Hash 变更）时通过可靠通道下发。
4. **编码器低延迟配置**：必须禁用 B 帧（`B-frames = 0`）、开启低延迟预设与周期性帧内刷新（Intra-Refresh）；仅在建连或收到客户端 `KeyFrameRequest (PLI)` 时生成 IDR 帧。
5. **严禁无界队列**：媒体管线各阶段间**禁止使用** `unbounded_channel`。视频队列必须有界（容量 `1~3`），满时采用 **Drop-Oldest / Latest-Only** 策略丢弃旧帧，确保最新画面优先上屏。
6. **热路径零频繁堆分配**：逐帧循环内避免重复 `Vec::new()` / `String` 分配；网络包与码流缓冲复用 `bytes::Bytes` / `bytes::BytesMut` 或预分配对象池。

---

## 4. Rust 编程规范

### 4.1 工具链与依赖管理（不硬编码版本）

- **版本跟随仓库配置**：不在本规范中固定 Rust 工具链版本、Edition 或第三方 Crate 的具体版本号。一切以仓库根目录 `Cargo.toml`（以及可选的 `rust-toolchain.toml`、`Cargo.lock`）为准，使用当前环境匹配的 Stable 工具链。
- **集中管理依赖**：所有第三方依赖统一在根 `Cargo.toml` 的 `[workspace.dependencies]` 中声明，子 crate 仅通过 `{ workspace = true }` 继承，禁止在子 crate 中分散填写不同版本。
- **最小特性集**：引入 `windows`、`tokio` 等大型 crate 时，必须在 `Cargo.toml` 中精确开启所需最小 `features`，禁止随意启用 `full` 或无关特性。
- **禁止擅自变更版本**：未经明确要求，不得在任务中顺手升级/降级 Rust Edition、MSRV 或无关依赖版本。

### 4.2 命名规范（严格遵循 Rust RFC 430）

| 元素类型 | 命名风格 | 规则与示例 |
| :--- | :--- | :--- |
| Crate / Module / 文件名 | `snake_case` | `crates/capture`, `dxgi_duplicator.rs`, `rate_control.rs` |
| Struct / Enum / Trait / 变体 | `UpperCamelCase` | 缩写词按普通单词处理，仅首字母大写：`D3d11Context`、`DxgiCapturer`、`Nv12Frame`、`QuicTransport`、`FecDecoder`（避免 `D3D11Context`、`QUICTransport`） |
| 函数 / 方法 / 局部变量 | `snake_case` | `capture_next_frame`, `encode_texture`, `dirty_rects` |
| 常量 / 静态变量 | `SCREAMING_SNAKE_CASE` | `MAX_DATAGRAM_PAYLOAD`, `DEFAULT_TARGET_FPS` |
| 泛型参数 / 生命周期 | 短大写 / 短小写 | 泛型 `T`, `E`, `S` 或语义化 `C: ScreenCapturer`；生命周期 `'a`, `'frame` |
| 布尔查询方法 | `is_` / `has_` / `can_` | `is_keyframe()`, `has_dirty_rects()`, `can_recover()` |
| Getter 方法 | 省略 `get_` 前缀 | 使用 `frame.timestamp_us()`、`config.bitrate_kbps()`，不使用 `get_timestamp_us()` |
| 类型转换方法 | `as_` / `to_` / `into_` | `as_` 零开销借用；`to_` 产生新分配或开销转换；`into_` 消耗所有权 |
| 错误类型 | `<模块>Error` | `ProtocolError`, `CaptureError`, `CodecError`, `TransportError` |

### 4.3 函数长度、文件规模与代码可读性

通过代码评审与 `clippy.toml` 共同约束模块复杂度，防止出现难以维护的“巨型函数”和“上帝文件”：

- **函数长度限制**：
  - 单个函数体建议 **≤ 50 行**，硬上限 **≤ 80 行**（测试函数及纯数据映射 `match` 表除外）。
  - 超过阈值必须按职责拆分为具名私有辅助函数（helper），确保主流程像目录一样清晰可读。
- **嵌套深度限制**：
  - 控制流嵌套层级 **≤ 3 层**。优先使用 Guard Clause（提前 `return` / `continue`）、`?` 运算符和 `let ... else` 拍平代码结构，避免深层 `if / match` 金字塔。
- **函数参数数量限制**：
  - 单个函数参数个数 **≤ 5 个**（不含 `self`）。超过时应封装为具名结构体（如 `EncoderConfig`、`FrameMetadata`）或使用 Builder 模式。
- **单文件规模与模块拆分**：
  - 单个 `.rs` 源码文件（不含内联单元测试模块）建议 **≤ 400 行**，硬上限 **≤ 600 行**。
  - 模块拆分优先采用 Rust 现代模块组织方式（`<module>.rs` + `<module>/<sub_module>.rs`），尽量避免堆积大量同名 `mod.rs` 文件。
- **最小可见性原则**：
  - 默认私有；跨模块内部共享使用 `pub(crate)` 或 `pub(super)`；仅对稳定外部接口使用 `pub`。
- **文档与注释**：
  - 所有 `pub` Trait、Struct、Enum、函数与模块入口必须编写 `///` 文档注释，说明职责、参数约束与可能返回的错误。
  - 注释解释 **Why（为什么这么做、不变量与取舍）**，而非复述代码字面含义（What）。

### 4.4 Lint 基线与所有权习惯

- **Workspace Lints**：在根 `Cargo.toml` 统一配置 `[workspace.lints]`，所有子 crate 声明 `[lints] workspace = true`：
  - `unsafe_op_in_unsafe_fn = "deny"`
  - `clippy::undocumented_unsafe_blocks = "deny"`
  - `clippy::unwrap_used = "deny"`（`#[cfg(test)]` 除外）
  - `clippy::expect_used = "warn"`（仅允许用于带 `// INVARIANT:` 说明的不可失败逻辑或启动期参数）
  - `clippy::todo = "deny"` / `clippy::unimplemented = "deny"`
  - 在 `clippy.toml` 中配置 `too-many-lines-threshold = 80`、`too-many-arguments-threshold = 5`、`cognitive-complexity-threshold = 20`。
- **避免无谓克隆**：函数入参优先接受切片与借用（`&[u8]`、`&str`、`&Path`），不要仅为了绕过借用检查器随手加 `.clone()`。

### 4.5 错误处理

- **库 Crate (`crates/*`)**：必须使用 `thiserror` 定义强类型错误枚举，禁止对外暴露 `anyhow::Error` 或 `Box<dyn Error>`。
- **二进制 Crate (`bins/*`)**：可使用 `anyhow` 聚合错误，并通过 `.context(...)` 补充上下文信息。
- **可恢复系统状态显式建模**：`DXGI_ERROR_ACCESS_LOST`、`DXGI_ERROR_DEVICE_REMOVED`、`DXGI_ERROR_WAIT_TIMEOUT` 等预期状态必须作为显式状态/错误变体处理并触发恢复或跳过，**严禁 `panic!`**。

### 4.6 `unsafe`、FFI 与 Windows COM 规范

- **强制安全注释**：每个 `unsafe` 块或 `unsafe fn` 实现上方必须标注 `// SAFETY: ...`，写明指针有效性、生命周期、内存对齐与线程安全前提。
- **隔离封装**：所有 `windows` 原始 API 调用、COM 接口操作和 C FFI 必须隔离在各 crate 私有的 `sys` / `win32` 子模块中，对外仅暴露符合 RAII 的安全 Rust 抽象。
- **COM 线程模型**：
  - 采集、编解码后台线程使用 `COINIT_MULTITHREADED`（MTA）。
  - 渲染窗口主线程遵循 Windows UI 线程要求（STA）。
  - 统一通过 RAII Guard 管理 `CoInitializeEx` / `CoUninitialize`，杜绝资源泄漏。
- **DPI 感知**：`host` 与 `client` 启动时必须开启 `PerMonitorV2` DPI 感知；协议层坐标统一归一化（如 `[0.0, 1.0]` 或 `0..=65535`）。

### 4.7 并发、线程模型与可观测性

- **同步阻塞与异步运行时严格分离**：
  - Tokio 仅用于异步网络 I/O、信令、心跳与定时器。
  - DXGI 采集、硬件编解码、D3D11 渲染均在具名 `std::thread::Builder` 独立 OS 线程运行，**严禁直接阻塞 Tokio worker 线程**；实时关键线程启用 Windows MMCSS（`AvSetMmThreadCharacteristicsW`）降低调度抖动。
- **优雅退出**：所有线程与异步任务统一监听退出信号（如 `CancellationToken` / `AtomicBool`），按逆序释放 D3D11 与网络资源。
- **日志与延迟埋点**：
  - 统一使用 `tracing`，生产代码严禁出现 `println!`、`eprintln!`、`dbg!`。
  - 逐帧热路径日志仅允许 `tracing::trace!`。
  - 帧元数据携带单调时钟微秒时间戳，覆盖 6 个打点以便统计 P50/P95/P99 延迟：
    `capture_ts_us` → `encode_done_ts_us` → `send_ts_us` → `recv_ts_us` → `decode_done_ts_us` → `present_ts_us`。

---

## 5. 测试规范（四层测试体系）

任何新增功能、协议变更或 Bug 修复必须附带对应层级的自动化测试；**无测试的新增核心逻辑不视为完成**。

### 5.1 单元测试（Unit Tests）

- **位置**：位于被测源码文件底部的 `#[cfg(test)] mod tests` 内（若测试代码过长，可拆分为同级 `<module>_tests.rs` 并通过 `#[cfg(test)] #[path = "..."] mod tests;` 引入）。
- **覆盖范围**：所有纯计算逻辑、协议编解码、状态机转换、分片/重组、FEC 恢复、ABR 码率估算、坐标归一化映射、队列 Drop-Oldest 策略及各类异常边界分支。
- **隔离要求**：通过 Trait Mock 替代 GPU/网卡/Win32 API，保证单元测试毫秒级执行、完全确定性（严禁依赖 `std::thread::sleep` 做竞态等待）。

### 5.2 文件 / 夹具测试（File-based & Fixture Tests）

- **位置**：测试样本存放在根目录 `testdata/` 或各 crate 的 `tests/fixtures/` 下（仅存放轻量化二进制/文本样本，单文件建议 `< 256 KB`，禁止提交大体积视频文件到 Git）。
- **覆盖范围**：
  - **协议兼容性黄金文件（Golden Files）**：固化已发布的二进制报文文件，验证新版解析器对历史报文的反序列化兼容性，防止破坏性变更。
  - **异常/畸形文件健壮性测试**：准备截断包、乱序包、非法魔数、超长字段、损坏配置 TOML 等测试文件，确保解析器安全返回 `Err(...)` 而绝不 `panic!` 或 OOM。
  - **媒体样本文件测试**：使用极小尺寸（如 `64x64`）的原始 BGRA/NV12 帧文件或单帧 H.265 Annex-B 码流文件，验证色彩转换、NALU 分割与解封装逻辑。

### 5.3 集成测试（Integration Tests）

- **位置**：位于各 crate 的 `tests/*.rs` 目录及顶层端到端测试模块中（仅通过目标 crate 的公开 API 调用，用于验证外部接口设计的合理性）。
- **覆盖范围**：
  - **协议与传输联调**：模拟本地回环（`127.0.0.1`）握手、可靠控制通道保序、不可靠媒体通道丢包/乱序/延迟注入下的恢复流程。
  - **管线联调**：串联 `capture (Mock) -> codec -> packetizer -> simulated lossy channel -> depacketizer -> decoder -> render (Mock)`，验证端到端帧完整性、PLI 恢复触发与延迟打点单调性。
  - **输入端到端映射**：验证不同 DPI 缩放与多分辨率比例下，主控端事件经协议传输到被控端注入参数转换的一致性。

### 5.4 文档测试（Doc Tests）

- **覆盖范围**：`crates/protocol` 及各 crate 对外暴露的核心 `pub` Trait、配置构造器与编码/解码入口，应在 `///` 文档注释中提供可编译、可运行的最小示例，由 `cargo test --doc` 自动校验，防止文档与代码漂移。

### 5.5 硬件依赖测试隔离与测试命名

- **无头环境友好**：默认执行 `cargo test --workspace` 必须在无显示器、无独立显卡的 CI/无头环境中 100% 通过。
- **硬件测试标记**：真正依赖物理 GPU（DXGI 采集、Media Foundation 硬编硬解、D3D11 SwapChain）或真实桌面会话的集成测试，必须标记 `#[ignore = "requires Windows GPU and interactive desktop session"]`，本地手动通过 `cargo test --workspace -- --ignored --nocapture` 验证。
- **测试命名规范**：采用 `<被测对象>_<场景条件>_<预期结果>` 格式，例如：
  - `packet_deframer_when_truncated_file_returns_unexpected_eof`
  - `frame_queue_when_full_drops_oldest_frame`
  - `abr_controller_under_high_loss_reduces_target_bitrate`

---

## 6. Git 版本管理规范

### 6.1 分支模型与开发流

- **`main` 分支保护**：`main` 必须始终处于**可编译、全量门禁测试通过**的健康状态，严禁直接在 `main` 上进行未经验证的实验性开发。
- **功能分支命名**：所有新特性、Bug 修复、重构与性能优化必须在独立短生命周期分支开发，命名采用 `<type>/<简短描述>`：
  - `feat/<topic>`：新功能或里程碑子任务（如 `feat/m1-protocol-frames`、`feat/dxgi-cursor-capture`）
  - `fix/<topic>`：缺陷修复（如 `fix/dxgi-access-lost-recovery`）
  - `perf/<topic>`：延迟或带宽性能优化（如 `perf/nv12-zero-copy-shader`）
  - `refactor/<topic>`：不改变外部行为的结构重构
  - `docs/<topic>` / `chore/<topic>`：文档、CI 或工程配置调整
- **合并前检查**：合并回 `main` 前，确保分支已同步最新 `main` 且全部门禁测试通过；每个里程碑（M1~M5）完成后在 `main` 上打附注标签（如 `git tag -a m1-protocol -m "..."`）作为阶段回滚锚点。

### 6.2 原子提交与 Commit Message 规范

- **原子化提交**：一次 commit 只做一件逻辑完整的事；**禁止**将“协议修改 + 业务逻辑 + 纯格式化重构”混在同一个提交中，方便 `git bisect` 定位性能退化或延迟抖动来源。
- **先测后交**：每次提交前必须保证 `fmt`、`clippy` 与 `test` 通过，禁止提交无法编译或测试标红的半成品到主干（本地临时保存请使用独立分支或 `git stash`）。
- **Conventional Commits 格式**：统一使用 `<type>(<scope>): <summary>`：
  - `type`：`feat` | `fix` | `perf` | `refactor` | `test` | `docs` | `build` | `chore`
  - `scope`：对应受影响的 crate 或目录，如 `protocol`、`capture`、`codec`、`transport`、`input`、`render`、`host`、`client`、`workspace`
  - 示例：
    - `feat(protocol): add packet header and golden file tests`
    - `fix(capture): recreate output duplication on DXGI_ERROR_ACCESS_LOST`
    - `perf(codec): switch media foundation encoder to low-latency intra-refresh`

### 6.3 检出检查点与安全回滚策略

- **改动前确认基线**：开始任何中等以上规模修改或跨 crate 重构前，先执行 `git status` 确认工作区干净，并记录当前 HEAD commit hash 作为回滚检查点。
- **止损回滚原则**：若某次实现方案引入连锁编译错误或破坏热路径不变量，且 2 轮局部修复未收敛，必须果断回退未提交改动（在确认无其他需保留变更的前提下按文件精准恢复），重新审视设计后再动手，严禁在污染的工作区上叠加补丁。

### 6.4 Git 安全红线（AI Agent 严格禁止）

- **严禁破坏性命令**：未经用户明确授权，**绝不允许**执行 `git push --force` / `-f`、`git reset --hard`、`git clean -fd`、重写已推送历史的 `git rebase` 或 `git commit --amend`。
- **严禁绕过校验**：禁止使用 `--no-verify` 跳过 pre-commit / pre-push 钩子。
- **禁止越权推送**：Agent 默认只可在本地进行 `git status`、`git diff`、`git log` 以及用户明确要求的本地分支/提交操作；**严禁未经用户明确指令执行 `git push` 或删除远程分支**。

### 6.5 仓库卫生与 `.gitignore` 规则

- **必须追踪的文件**：`Cargo.toml`、`Cargo.lock`（本仓库含 `host`/`client` 二进制产物，锁定依赖确保构建可复现）、`clippy.toml`、`rustfmt.toml`、`AGENTS.md`、轻量化 `testdata/` 样本。
- **严禁提交的内容**：
  - 构建产物与调试符号：`target/`、`*.pdb`、`*.exe`、`*.dll`
  - 本地环境与个人编辑器配置：`.vscode/`（除非明确共享模板）、`.idea/`、`*.user`
  - 敏感凭据与密钥：TLS 私钥（`*.key`、`*.pem`）、鉴权 Token、`.env`
  - 大体积二进制文件：录屏文件、未裁剪原始视频帧、转储文件（`*.dmp`、`*.mp4`、`*.yuv`）
- **换行符统一**：仓库根目录配置 `.gitattributes`，强制源码、TOML 与 Markdown 使用 `LF`，避免 Windows 环境下产生无意义的 CRLF diff 噪声。

---

## 7. AI Agent 执行与验证守则

1. **变更前先读状态与接口**：动手前先运行 `git status` 确认当前分支与工作区基线，并阅读 `crates/protocol` 与目标 crate 的 `lib.rs` 及 Trait 定义，严禁臆造字段或 API。
2. **小步原子修改**：每次任务聚焦当前里程碑相关 crate，禁止顺手重写无关模块或改动无关格式。
3. **禁止静默压制告警**：禁止随意使用 `#[allow(clippy::all)]`、`#[allow(dead_code)]` 或静默吞掉 `Result`；确需局部豁免必须在上一行写明原因。
4. **遵循测试先行或同步补测**：新增逻辑必须同步编写对应的单元测试 / 文件测试 / 集成测试；修 Bug 必须先补一个可复现该 Bug 的回归测试。
5. **强制验收门禁（Definition of Done）**：每次代码变更完成后、提交之前，**必须**依次运行以下检查并如实汇报结果（禁止跳过或编造输出）：
   ```powershell
   git diff --stat
   cargo fmt --all -- --check
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace --all-targets
   cargo test --workspace --doc
   ```
   涉及硬件管线变更时，补充说明本地硬件验证命令（如 `cargo test -p capture -- --ignored --nocapture`）。

---

## 8. 开发里程碑路由

- **M1（骨架与协议）**：初始化 Git 仓库与 `.gitignore`/`.gitattributes`、Cargo Workspace、根 `Cargo.toml` Lints、`clippy.toml`、`rustfmt.toml`、`crates/protocol` 报文与文件夹具测试、各模块核心 Trait 骨架。
- **M2（本地环回视频管线）**：实现 `capture` (DXGI) → `codec` (Media Foundation H.265 硬编硬解) → `render` (原生 D3D11) 本地显存零拷贝闭环与延迟打点。
- **M3（网络与控制闭环）**：接入 `transport`（MVP 优先 `quinn` QUIC Datagrams + Streams）与 `input`（`SendInput` + 硬件 ScanCode），跑通内网端到端远控。
- **M4（弱网与低带宽优化）**：补齐动态码率闭环 ABR、Intra-Refresh / PLI 恢复、独立光标合成与 FEC 抗丢包。
- **M5（工程化扩展）**：`audio` (WASAPI + Opus)、Windows Service Session 0（兼容 UAC/锁屏）、多显示器切换与公网穿透。
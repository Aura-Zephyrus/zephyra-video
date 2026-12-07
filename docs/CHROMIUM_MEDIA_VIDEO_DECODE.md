# Chromium `media/` 视频解码优化 → `zephyra-video` 可迁移清单与工作包规格

> 只读研究产物。**未改动任何源码 / Cargo.toml / 测试 / 其它文档。**
> 证据全部来自 `E:\example\chromium\media\` 的真实文件与行号；当前状态来自
> `E:\zephyra-workspace\zephyra-video\`（git `9f53d37` 之后的本地提交态）。
> 重点在**可迁移的算法 / 状态机**，不在 Chrome 的 IPC / sandbox / Mojo 管线。

---

## 0. 结论摘要

- 共清点 **22 个优化概念**：**15 个可转移（transferable，纯逻辑 / 安全 Rust 可复刻）**，**7 个边界（boundary，必须停在门外）**。
- `zephyra-video` 当前是一台**单缓冲、同步拉取的解码器集合**，不是一条**解码管线**。它已经有：配置 / 缓冲 / 帧布局 / 解码器选择 / H.264 位流解析 / DXVA2 参数 / 10 种软件后端 / 动态库加载；它**没有**：帧池、缓冲队列、背压、时间戳插值、cadence、丢帧、seek 索引、内存预算、缓冲状态机、指标。
- 最有价值的纯逻辑快赢（安全、可单测、无需硬件）：**帧/缓冲池复用**、**DecoderBufferQueue 内存记账 + 有序时长**、**背压预算 `CanDecodeMore`**、**capability 范围匹配与 fallback 状态机**、**cadence 估计器**、**内存预算表**、**buffering 状态机**。
- 与最近修的 **D3D12 readback staging-buffer 复用**同构的是 Chrome 的 `D3DPictureBuffer::shared_decode_fence_`（跨提交复用、前一访问完成前不再写入）+ `FrameBufferPool` 空闲链表 + `D3D11 CopyingTexture2DWrapper` 自持目标纹理。见 §7。

---

## 1. 清单表

图例：当前状态 = `implemented` / `partial` / `stub` / `missing`；可转移 = `yes` / `boundary`。
工作包编号见 §4。

| # | Chrome 优化机制 | 证据（文件:行） | zephyra-video 当前状态 | 可转移 | 工作包 |
|---|---|---|---|---|---|
| T1 | `VideoFramePool`：LRU 帧复用，`IsSameAllocation` 命中则改时间戳并清 metadata，未命中才新建；销毁观察器把内存还池；陈旧帧 10s 过期 | `media/base/video_frame_pool.h:19-26,34-43`；`video_frame_pool.cc:93-104,106-120,137-147` | **partial**：`Arc<[u8]>` + `Bytes::from_owner` 零拷贝出口（`frame.rs:447-500`）、`NativeResourceOwner::strong_count`（`frame.rs:36-63`）已具备"帧活得比解码器久"与零拷贝交付，但**没有可复用池** | yes | WP3 |
| T2 | `FrameBufferPool`：CPU 内存空闲链表；`held_by_library` / `held_by_frame` 双计数；复用不清零（仅首次 zero-init）；10s 陈旧驱逐；bytes_used/bytes_reserved 内存转储 | `media/base/frame_buffer_pool.h:23-34,103-125`；`frame_buffer_pool.cc:55-63,103-141,143-165,167-207,234-261` | **missing** | yes | WP3 + WP1(metrics) |
| T3 | `DecoderBufferQueue`：时间戳递增队列 + 独立的 in-order 子集算 `Duration()`；`GetMemoryUsage()` 累加/扣减；显式 non-thread-safe | `media/base/decoder_buffer_queue.h:19-26,58-72`；`decoder_buffer_queue.cc:20-46,53-64,78-85` | **missing**：`buffer.rs:9-18` 只有一个 `Vec<u8>` 单元，无 `memory_usage()`、无队列 | yes | WP2 |
| T4 | 解码背压：`CanDecodeMore()` = 还有缓冲 **且** `ready+unprepared+pending < GetMaxDecodeRequests()`；`GetMaxReadyOutputs()` 限制就绪输出数；平台解码器批量读 `max - pending` | `media/filters/decoder_stream.cc:340-351,289-293,327-333,781-785,1104`；`media/base/video_decoder.h:117-124` | **partial**：trait 已有 `can_read_without_stalling` / `max_decode_requests` / `frames_hold_external_resources`（`decoder.rs:106-127`），但**无任何管线消费它们** | yes | WP4 |
| T5 | 输出准备预算：`PrepareCB` 每次只准备固定数量输出（crbug.com/820167）；`SkipPrepareUntil` 跳过昂贵准备 | `media/filters/decoder_stream.h:99-118,270-278,303-304` | **missing** | yes | WP4 |
| T6 | `VideoCadenceEstimator`：N≤5 帧 cadence；`ConstructCadence(k,n)` 均匀分布；漂移约束 + 滞后（hysteresis）防抖；变帧率/低帧率禁用 | `media/filters/video_cadence_estimator.h:20-67,125-142`；`video_cadence_estimator.cc:47-75,116-204,239-309` | **missing** | yes | WP5 |
| T7 | 渲染呈现/丢帧：`VideoRendererAlgorithm` 按 wall-clock 选帧、cadence 感知的丢帧计数、`render_count`/`drop_count`、<1ms 近邻去重 | `media/filters/video_renderer_algorithm.cc:166-199,253-277,344-370` | **missing** | yes | WP5 |
| T8 | `TimeDeltaInterpolator`：按 playback_rate 在两个 TimeDelta 间插值，可设上下界并钳制；供 AV 同步/呈现时钟使用 | `media/base/time_delta_interpolator.h:18-68`；`time_delta_interpolator.cc:66-78` | **missing** | yes | WP5 |
| T9 | 能力范围探测：`SupportedVideoDecoderConfig`（profile 区间 + coded size 区间 + 加密约束）与 `IsVideoDecoderConfigSupported()` | `media/base/supported_video_decoder_config.h:18-73` | **partial**：`codec.rs` 有 profile→codec 归属与枚举，`config.rs:242-252` 有 `is_valid_config()`，但**没有后端能力区间表/匹配函数** | yes | WP2 |
| T10 | 解码器 fallback 状态机：`ResumeDecoderSelection` 保留根因 `reinit_cause`；`FilterAndSortAvailableDecoders` 去优先级/跳过/保持 prepended 平台解码器；liveness 影响选择 | `media/filters/decoder_selector.cc:59-73,160-169,357-400,241` | **partial**：`selector.rs:45-56,62-144` 实现了 360 高度分界与首次 select，但**无 decode 失败后的 resume/根因保留**，无能力区间过滤 | yes | WP2 |
| T11 | 关键帧/随机访问点锚点与 coded-frame group：`need random access point` 标志、`group_start/end_timestamp`、时间戳偏移（seek/丢弃后重新锚定） | `media/filters/frame_processor.h:24-25,59-61,79-80,109-129,183-200` | **stub**：`buffer.rs:89-95` 有 `is_key_frame` 字段与 setter，但**无 seek 索引、无 group 重锚定逻辑** | yes | WP4 |
| T12 | 内存足迹控制：`GetDemuxerStreamVideoMemoryLimit` 分档 150/80/30MB，Android very-low 15MB；低端设备选档 | `media/base/demuxer_memory_limit.h:35-63`；`demuxer_memory_limit_default.cc:11-29` | **missing** | yes | WP1 |
| T13 | Buffering 状态机：`BUFFERING_HAVE_NOTHING/HAVE_ENOUGH` + 原因（DEMUXER_UNDERFLOW / DECODER_UNDERFLOW） | `media/base/buffering_state.h:14-51` | **missing** | yes | WP4 |
| T14 | 指标/遥测：帧计数、cadence 变化次数、池 bytes_used/reserved、解码请求数——纯计数，可本地暴露而非 UMA | `media/filters/video_cadence_estimator.cc:33-39,214-217`；`frame_buffer_pool.cc:190-204` | **missing** | yes | WP1 |
| T15 | 位流封装与时间戳换算：H.264 AVCC↔Annex-B 转换、`ConvertToTimeBase/FromTimeBase`、FFmpeg 首次分配必须 zero-init 的约定 | `media/filters/ffmpeg_video_decoder.cc:252,375,437`；`media/filters/h264_to_annex_b_bitstream_converter.cc` | **implemented/partial**：`h264/converter.rs` + `config.rs:272-286` 已做 AVCC/Annex-B 与格式判定；时间戳换算/池化分配约定尚未抽象 | yes | WP1(时间基工具) |
| B1 | FFmpeg/libavcodec 解码器包装（native C 绑定、`CopyPlane`、LGPL） | `media/filters/ffmpeg_video_decoder.cc:409,510` | **missing** | boundary | — |
| B2 | 硬件解码表面池（D3D11/D3D12 picture buffer、VAAPI/Metal、GPU 纹理/栅栏/mailbox） | `media/gpu/windows/d3d_picture_buffer.h:48-148`；`media/gpu/windows/d3d11_copying_texture_wrapper.h:24-64` | **partial**：`dxva2/` 有 DPB/参数纯逻辑 + D3D11 后端（feature/unsafe），无 D3D12/VAAPI/Metal | boundary | — |
| B3 | Mojo IPC / GPU 进程 / sandbox 通道 | `media/mojo/`、`media/gpu/ipc/`（整目录） | **missing（刻意）** | boundary | — |
| B4 | CDM/DRM 解密解码链路（`DecryptingVideoDecoder` / key system） | `media/filters/decrypting_video_decoder.*`、`media/cdm/` | **stub**：`config.rs:130` 只有 `encrypted` 布尔 | boundary | — |
| B5 | SIMD/NEON 优化循环（native 汇编库内） | vendored C 库内部 / `media/base/vector_math.cc` | **boundary**：vendored C 里含 simde/汇编 | boundary | — |
| B6 | MSE 源缓冲解析/AppendWindow 管线（`FrameProcessor` 的容器侧、`ChunkDemuxer`、`SourceBufferStream`） | `media/filters/frame_processor.h:47-57,109-129`；`media/filters/source_buffer_stream.*` | **missing** | boundary | — |
| B7 | 跨 API 资源共享（mailbox / shared image / GPU fence 跨进程） | `media/gpu/windows/d3d_video_frame_mailbox_release_helper.*`、`d3d_picture_buffer.h:145-147` | **missing** | boundary | — |

---

## 2. 当前状态判定（能力盘点）

`zephyra-video` 已实现的是**解码器层**与**位流/配置层**，不是**播放管线层**：

- **已实现**：`VideoDecoderConfig` / `DecoderBuffer` / `VideoFrame` + `VideoFrameLayout`（含 stride/offset 推导）、`VideoDecoder` trait（同步拉取、6 个 backpressure 相关默认方法）、`DecoderSelector`（360 分界）、H.264 位流 reader/writer/NAL/parser/AVCC↔Annex-B converter、DXVA2 DPB/图片参数、AVS3 NAL 切分；10 个软件解码后端（uavs3d/dav1d/libvpx/libde265/xevd/OpenH264/vvdec/theora/libjpeg）+ 4 个音频后端；动态库加载与 `DynamicLoadReport`。证据：`src/lib.rs:19-61`、`Cargo.toml:11-22,91-95`、`README.md:33-72`。
- **部分实现**：帧的**零拷贝出口**（`Bytes::from_owner`）、原生资源**生命周期持有**（`NativeResourceOwner` / `strong_count` / `downcast_arc`），但**不是池**；选择器只覆盖首次初始化，不含失败后 fallback。
- **缺失 / stub**：`is_key_frame` 只是一个布尔字段；没有任何队列、池、背压执行器、时钟、cadence、丢帧、seek 索引、内存预算、缓冲状态机、指标。

含义：**管线算法这块几乎是空地**，而 Chrome 在这块积累的机制大多是**纯整数/状态机逻辑**，正好匹配本仓`默认零依赖、零 unsafe、可无 GPU 单测`的纪律。

---

## 3. 价值 vs 风险优先级

### 高价值 / 低风险（先做，纯逻辑、可单测、无硬件）
1. **WP3 帧/缓冲池复用**——直接命中"避免每帧分配"，与 D3D12 readback 修复同构（§7）。
2. **WP2 缓冲队列 + 内存记账 + 能力/fallback 表**——`DecoderBufferQueue` 与 `SupportedVideoDecoderConfig` 都是纯数据结构。
3. **WP4 背压 / buffering 状态机 / seek 索引**——`CanDecodeMore`、HAVE_ENOUGH/HAVE_NOTHING、关键帧锚点全是状态机。
4. **WP1 时间基工具 / 内存预算 / 指标**——为其它包提供无依赖原语。
5. **WP5 cadence / 呈现时钟 / 丢帧**——数学密集但可完全离线验证（给定 render_interval/frame_duration 的确定性测试）。

### 低价值或高风险（边界，禁止照搬）
- **B1 FFmpeg 绑定**：native + LGPL + `CopyPlane`，会把零依赖 crate 变成平台绑定包。
- **B2/B7 GPU 表面与跨 API 资源**：D3D11/D3D12/VAAPI/Metal mailbox、栅栏、共享纹理，必须 GPU 进程/sandbox。
- **B3 Mojo/IPC**：与独立 crate 的形状根本冲突——**不得复制**。
- **B4 DRM/CDM**：密钥系统、解密解码器——**不得复制**。
- **B5 SIMD/unsafe**：vendored C 内的汇编/simde 属于 native 边界，Rust 侧保持 `unsafe_code = deny`。
- **B6 MSE 容器管线**：浏览器专属 AppendWindow/SourceBuffer 编排不迁移；只取其中的"时间戳偏移 + 关键帧重锚定"纯逻辑（已归入 T11/WP4）。

---

## 4. 工作包（5 个，按依赖排序，文件所有权互斥）

> 所有权规则：`src/` 下**每个被改动/新增的文件恰好归属一个工作包**。
> `src/codecs.rs` 是仓库根的共享声明表，**不属于任何包、不改动**。
> 其余所有 `src/` 文件——`audio/`、`av1/`、`vp8/`、`vp9/`、`dxva2/`、`h264/`、`hevc/`、`evc/`、`mjpeg/`、`theora/`、`uavs3d/`、`vvc/`、`dynamic_loader.rs`、`ffi_util.rs`、`macros.rs`、`codec_registry.rs`、`geometry.rs`、`config.rs`、`status.rs`、`codec.rs`——**均不改动**，本轮不在优化范围。

### WP1 — 基础原语：时间基、内存预算、指标（无依赖）
**文件所有权（新增）**：`src/timestamp.rs`、`src/memory.rs`、`src/metrics.rs`
- `timestamp.rs`：i64 微秒时间基工具，`TimeBase` 换算（对齐 `ConvertToTimeBase/FromTimeBase` 的纯数学），`Interpolator` 的数据骨架（lower/upper bound、rate、clamp，对应 `time_delta_interpolator.cc:66-78` 的纯逻辑，时钟通过 trait 注入，默认构建不碰系统时钟）。
- `memory.rs`：`MemoryBudget`（按 tier 选 150/80/30MB 视频、12/5/2MB 音频，对齐 `demuxer_memory_limit.h:35-63`），预算查询/耗尽判定，**只读表 + 纯函数**。
- `metrics.rs`：`DecodeMetrics` 计数器（帧进/出、丢弃、池命中、bytes_used/reserved、cadence 切换次数），无 UMA/无全局副作用，调用方自取快照。

**验收（无需硬件/编解码）**：时间基换算往返一致；插值在上下界钳制正确；预算表 tier 选择与耗尽边界；计数器增减与快照。
**需 live 验证**：无（纯逻辑）。

### WP2 — 缓冲队列、能力表与 fallback（依赖 WP1）
**文件所有权**：`src/buffer.rs`（扩展）、`src/buffer_queue.rs`（新增）、`src/capabilities.rs`（新增）、`src/selector.rs`（扩展）
- `buffer.rs`：新增 `memory_usage()`（`data.len() + side_data` 大小，对齐 `GetMemoryUsage()`）与 discard padding / next-config side-data 的最小数据模型。
- `buffer_queue.rs`：`DecoderBufferQueue`——按时间戳递增维护队列 + in-order 子集算 `Duration()`；push/pop 同步增减 `memory_usage_in_bytes`；`kNoTimestamp` 与乱序跳过。纯 Rust，不用线程池。
- `capabilities.rs`：`SupportedDecoderConfig`（profile 区间、coded size 区间、加密约束）与 `is_config_supported()`，对齐 `supported_video_decoder_config.h:18-73`。
- `selector.rs`：在既有 360 分界之上补 **能力区间过滤** 与 **resume/根因保留**（对齐 `decoder_selector.cc:160-169,357-400`）：decode 失败后从下一个候选继续，最终错误用根因而非"候选耗尽"。

**验收（无需硬件）**：乱序/无时间戳输入的 duration 与内存账；pop 后账目归零；能力区间边界（含/不含、未知 profile）；去优先级排序稳定；resume 返回首个根因。
**需 live 验证**：能力表需按各软件后端真实支持的 profile/size 填写（可在无 GPU 的 feature 测试里校验，不需要解码输出）。

### WP3 — 帧/缓冲池与零拷贝复用（依赖 WP1 的 metrics）
**文件所有权**：`src/frame.rs`（扩展）、`src/frame_pool.rs`（新增）
- `frame.rs`：新增池友好 API：`is_same_allocation()`（对齐 `IsSameAllocation`）、`set_timestamp()` / `clear_metadata()`（对齐 `video_frame_pool.cc:100-101`）、"带归还观察器的包装帧"所需的最小接口（复用已有 `NativeResourceOwner` 强计数模型，不引入新 unsafe）。
- `frame_pool.rs`：`VideoFramePool` 等价物——LRU 空闲链表 + 命中复用 + 未命中新建 + 陈旧帧过期；以及 `FrameBufferPool` 等价物——CPU 内存空闲链表、`held_by_*` 借用计数、复用不清零、bytes_used/reserved 计数（喂给 WP1 metrics）。全部安全 Rust（`Arc<[u8]>` / `Weak` / `Vec`），不引入新依赖。

**验收（无需硬件）**：同参数取帧命中复用且引用计数/标识不变；参数变化触发新建；陈旧帧在注入的单调时钟推进后过期；`held_by_frame` 归零后缓冲可再借出；复用缓冲内容不被清零、新缓冲被清零（对齐 `frame_buffer_pool.h:31-34`）；池关闭后观察器不再归还。
**需 live 验证**：池命中率/峰值内存需真实解码回放测量；正确性不依赖硬件。

### WP4 — 解码管线状态机：背压 / preroll / buffering / seek（依赖 WP2、WP3、WP1）
**文件所有权**：`src/decoder.rs`（扩展）、`src/pipeline.rs`（新增）、`src/seek.rs`（新增）
- `decoder.rs`：把 trait 已有的 `can_read_without_stalling` / `max_decode_requests` / `frames_hold_external_resources` 语义补成可被管线消费的明确契约文档 + 新增 `DecoderBudget` 查询助手（不改现有方法签名，保持向后兼容）。
- `pipeline.rs`：`DecodePipeline`——`CanDecodeMore()` 预算（`ready + unprepared + pending < max_requests`）、`ready_outputs` 上限、preroll 与 `BufferingState`（HAVE_NOTHING/HAVE_ENOUGH + underflow 原因）、EOS flush 状态、输出准备预算（对齐 `decoder_stream.cc:340-351,289-293` 与 `buffering_state.h:14-51`）。
- `seek.rs`：`KeyframeIndex`——记录关键帧时间戳/字节偏移的有序索引，`nearest_keyframe(ts)` 供 seek 重锚定；coded-frame group 的 group_start/end 重锚定纯逻辑（对齐 `frame_processor.h:79-80,183-200`）。

**验收（无需硬件）**：`CanDecodeMore` 在三种计数和下的真值表；ready 输出达到上限后停止请求；EOS 后所有帧吐出且状态到 HAVE_ENOUGH；DECODER_UNDERFLOW / DEMUXER_UNDERFLOW 触发 HAVE_NOTHING；关键帧索引的最近邻/边界/空索引行为；reset 清空状态。
**需 live 验证**：真实流的 preroll 深度、首帧延迟、seek 落点需回放测量；状态机正确性不依赖硬件。

### WP5 — 呈现/节奏与公共接线（依赖 WP1、WP4）
**文件所有权**：`src/cadence.rs`（新增）、`src/presentation.rs`（新增）、`src/lib.rs`（扩展，**全仓唯一接线处，最后统一加 `pub mod` 与 re-export**）
- `cadence.rs`：`CadenceEstimator`——`ConstructCadence(k,n)` 均匀分布、漂移约束、滞后防抖、变帧率/低帧率禁用，对齐 `video_cadence_estimator.cc:47-75,116-204,239-309`。
- `presentation.rs`：呈现决策——基于注入时钟的插值选帧 + cadence 感知的 `render_count`/`drop_count` 丢帧计数 + <1ms 近邻去重，对齐 `video_renderer_algorithm.cc:166-199,344-370`。
- `lib.rs`：仅做模块声明和 crate 根 re-export；不改 feature 表、不引入依赖、不动 `unsafe_code = deny`。

**验收（无需硬件）**：30fps@60Hz→[2]、23.97fps@60Hz→[2:3] 等确定性 cadence；漂移上限内/外的切换；滞后阻止抖动；给定时间戳序列的丢帧/去重判定；插值钳制。
**需 live 验证**：主观流畅度与同步需真实回放；算法输出可完全离线断言。

---

## 5. 每个机会的验收策略与边界

- **可离线验收（无硬件/编解码）**：T1–T15 的全部状态机、队列、池、时间基、能力表、预算、cadence 与丢帧逻辑都用确定性单测覆盖；时钟通过 trait/参数注入，不读系统时间。
- **需要 live 验证（但不需要 GPU）**：能力表内容、preroll 深度、seek 落点、池命中率/峰值内存——用软件后端（dav1d/libvpx 等）+ `tests/real_streams.rs`/`playback.rs` 风格的回放测量。
- **需要真实硬件**：D3D11/DXVA2 相关路径（B2 已存在部分）——仅验证与新增纯逻辑的**接口契合**，不新增 GPU 代码。
- **明确不得复制的边界**：B3（Mojo/IPC/GPU 进程/sandbox）、B4（CDM/DRM/key system）、B1（FFmpeg native/LGPL 绑定）、B5（unsafe SIMD）、B7（跨进程 mailbox/fence）、B6 的容器侧管线。`config.rs` 已有的 `encrypted` 布尔保持原样，不向 CDM 延伸。

---

## 6. 与工作区纪律的一致性

- 所有新模块保持**默认零依赖**：只用 `std` + 已有的 `bytes`；不新增 feature、不改 `Cargo.toml`、`unsafe_code = deny` 不变。
- 英文标识符、中文文档 prose；每个新模块顶部用中文说明"对应 Chromium 哪个文件"，延续 `lib.rs:19-27` 的对照表风格。
- 门禁沿用 `README.md:113-138`：`cargo fmt --all -- --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test`（默认纯逻辑）、`cargo test --all-features`、`cargo doc --no-deps`。
- 不伪造指标：所有计数是真实快照，不写死任何分数。

---

## 7. 与 D3D12 readback staging-buffer 复用的类比（重点）

最近修的 D3D12 readback 是"**避免每次 capture 重新分配 staging buffer，改为保留并复用一块已分配的暂存资源，用前置访问完成信号保证不覆盖还在读的内容**"。Chrome media 里有三处同构机制，值得在 **WP3（纯逻辑层）** 复刻其**状态机**，而**不碰 GPU 代码**：

1. **`D3DPictureBuffer::shared_decode_fence_`**——`media/gpu/windows/d3d_picture_buffer.h:145-147`：
   > "Reused across submissions for this picture buffer. The buffer is not decoded into again until its previous accesses have completed."
   
   这正是 staging 复用的核心不变量：**资源沿用 + 前一访问完成前不再写入**。同文件 `in_client_use()` / `in_picture_use()`（`d3d_picture_buffer.h:99-113`）用计数区分"客户端在用的帧"与"解码器在写的图"，与"readback buffer 何时可再次写入"是同一个借用模型。
2. **`FrameBufferPool` 空闲链表 + `held_by_library` / `held_by_frame` 双计数**（`frame_buffer_pool.cc:55-63,143-165`）：库持有与帧持有分开计数；两者都归零才把缓冲放回候选；复用不重新分配、不清零。等价于"staging buffer 先回池，再借出时不重新分配"。
3. **`CopyingTexture2DWrapper` 自持目标纹理**（`d3d11_copying_texture_wrapper.h:24-25,55-64`）：每个实例拥有自己的 `output_texture_`，跨多次 `ProcessTexture` 复用，不在每次拷贝时新建目标。

**可迁移的部分**（WP3）：把"资源标识 + 借用计数 + 完成信号（用纯逻辑的 generation/lease token 表达，不需要 GPU fence） + 空闲链表 + 陈旧驱逐"做成一个安全 Rust 的 `LeasePool`/`FrameBufferPool`。这样视频帧管道与 D3D12 readback 共享同一套"**分配一次、多次借用、访问完成才复用**"的思路，而 GPU 栅栏/mailbox 仍留在各自后端，**不进入本 crate 的纯逻辑层**。

---

## 8. 证据索引（便于复核）

- 池与复用：`media/base/video_frame_pool.{h,cc}`、`media/base/frame_buffer_pool.{h,cc}`
- 队列与记账：`media/base/decoder_buffer_queue.{h,cc}`、`media/base/decoder_buffer.h`
- 背压与管线：`media/filters/decoder_stream.{h,cc}`、`media/base/video_decoder.h`
- 选择/fallback：`media/filters/decoder_selector.{h,cc}`、`media/base/supported_video_decoder_config.h`
- 时间/节奏/丢帧：`media/base/time_delta_interpolator.{h,cc}`、`media/filters/video_cadence_estimator.{h,cc}`、`media/filters/video_renderer_algorithm.cc`
- 内存/缓冲/seek：`media/base/demuxer_memory_limit*.{h,cc}`、`media/base/buffering_state.h`、`media/filters/frame_processor.h`
- 位流/时间戳：`media/filters/ffmpeg_video_decoder.cc`、`media/filters/h264_to_annex_b_bitstream_converter.cc`
- 资源复用边界：`media/gpu/windows/d3d_picture_buffer.h`、`media/gpu/windows/d3d11_copying_texture_wrapper.{h,cc}`

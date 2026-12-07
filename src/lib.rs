#![deny(rustdoc::broken_intra_doc_links)]
//! `zephyra-video`：视频解码 —— 按 Chromium `media/` 的形状组织的独立 crate。
//!
//! # 为什么是**独立 crate**而不是 `zephyra-core` 的一部分
//!
//! 视频解码不是 UI 词汇。GPUI、egui、iced、Qt、Flutter 没有一个把视频解码
//! 放进自己的框架 —— 那会让每个使用者都被迫装上编解码库，而绝大多数 UI
//! 根本不播视频。放进 `zephyra-core` 核心还会破坏它零依赖这条不变量，
//! 而那正是「迁移缝能被验证」的前提。
//!
//! 所以它是独立的 crate，并且**默认 feature 为空**：`cargo build` 与
//! `cargo test` 不编译任何设备代码。默认构建唯一的依赖是 `bytes`（纯 Rust、
//! 零平台 API），用于给 CPU 平面提供零拷贝 `Bytes` 出口。
//!
//! # 与 Chromium 的对应关系
//!
//! 本 crate 的每一个模块都能在 Chromium 里找到出处：
//!
//! | 本 crate | Chromium |
//! |---|---|
//! | [`config::VideoDecoderConfig`] | `media/base/video_decoder_config.h` |
//! | [`buffer::DecoderBuffer`] | `media/base/decoder_buffer.h` |
//! | [`frame::VideoFrame`] / [`frame::VideoFrameLayout`] | `media/base/video_frame.h` / `video_frame_layout.h` |
//! | [`decoder::VideoDecoder`] | `media/base/video_decoder.h` |
//! | [`selector::DecoderSelector`] | `media/filters/decoder_selector.cc` |
//! | [`timestamp`] / [`memory`] / [`metrics`] | `media/base/timestamp_constants.h` / `demuxer_memory_limit.h` / 各处纯计数 |
//! | [`buffer_queue`] / [`capabilities`] | `media/base/decoder_buffer_queue.{h,cc}` / `supported_video_decoder_config.h` |
//! | [`frame_pool`] | `media/base/video_frame_pool.{h,cc}` + `frame_buffer_pool.{h,cc}` |
//! | [`pipeline`] / [`seek`] | `media/filters/decoder_stream.{h,cc}` / `media/filters/frame_processor.h` |
//! | [`cadence`] / [`presentation`] | `media/filters/video_cadence_estimator.{h,cc}` / `video_renderer_algorithm.cc` |
//! | [`h264`] | `media/parsers/h264_parser.{h,cc}` + `media/filters/h264_to_annex_b_bitstream_converter.cc` |
//! | `dxva2`（Windows feature） | `media/gpu/windows/d3d11_video_decoder_wrapper.cc` + `d3d_h264_accelerator.cc` |
//!
//! AVS3 解码不在 Chromium 里：`native/uavs3d/` 是 BSD-3 许可的
//! [uavs3d](https://github.com/uavs3/uavs3) C 源码逐字节副本，由
//! [`uavs3d`] 模块包装成同一个 [`VideoDecoder`] 接口。
//!
//! AV1 / VP9 则照抄 Chromium 的选择：AV1 用 **dav1d**、VP9 用 **libvpx**，
//! 源码是 Chromium `DEPS` 里 pin 的同 commit 副本（配置与源码清单也一并抄来）。
//!
//! ⚠️ **许可证**：本 crate 自己的 Rust 代码是 `MIT OR Apache-2.0`，
//! 但 vendored 的 C/C++ 代码各有许可证：`native/uavs3d/` 与 `native/libvpx/`
//! 是 **BSD-3-Clause**，`native/dav1d/` 是 **BSD-2-Clause**，
//! `native/libde265/` 是 **LGPL-3.0-or-later**（注意：LGPL 的分发义务比 BSD 重）。
//! 各目录都保留了原始 `COPYING` / `LICENSE` / `PATENTS` 与源文件的版权头 ——
//! 分发时必须一并带上。
//!
//! # feature 与选择性编译
//!
//! | feature | 依赖 | 内容 |
//! |---|---|---|
//! | 无（默认） | 无 | 纯逻辑：配置 / 缓冲 / 帧 / 选择器 / H.264 位流 / DXVA2 参数 / AVS3 NAL 切分 |
//! | `dxva2` | `windows`（仅 Windows） | DXVA2 硬件解码（`ID3D11VideoDecoder`） |
//! | `uavs3d` | `cc`（构建期） | vendored uavs3d 的 C 解码器 + FFI（全平台，输出 NV12） |
//! | `av1` | `cc`（构建期） | vendored dav1d + FFI（全平台，输出 8bit I420） |
//! | `vp9` | `cc`（构建期） | vendored libvpx + FFI（全平台，输出 8bit I420） |
//! | `vp8` | `cc`（构建期） | 同一份 libvpx，换 VP8 codec iface（输出 8bit I420） |
//! | `hevc` | `cc`（构建期） | vendored libde265（LGPL-3.0+，输出 8bit I420） |
//! | `evc` | `cc`（构建期） | vendored xevd（BSD-3-Clause，输出 8bit I420） |
//! | `h264` | `cc`（构建期） | vendored OpenH264（BSD-2-Clause，输出 8bit I420） |
//! | `vvc` | `cc`（构建期） | vendored vvdec（Clear BSD，输出 8bit I420） |
//! | `theora` | `cc`（构建期） | vendored libtheora + libogg headers（BSD-3，输出 8bit I420） |
//! | `mjpeg` | `cc`（构建期） | vendored libjpeg-turbo（BSD-3/IJG，输出 8bit I420） |
//! | `mp3` / `opus` / `vorbis` / `flac` | `cc`（构建期） | 音频：vendored minimp3 / libopus / libvorbis / libFLAC（PCM 解码器默认可用，无 feature） |
//! | `dynamic` | `libloading`（运行期） | 把 vendored C 库编成共享库并运行时加载；缺库进 `DynamicLoadReport`，不让进程启动失败 |
//! | `video` / `audio` / `all-codecs` | 上方对应 feature 的并集 | 一键开启软件视频 / 音频 / 全部编解码器（均不含 `dxva2`、`dynamic`） |
//!
//! 后端接线只有一个声明处：仓库根的 `codecs.rs`。模块声明、crate 根
//! re-export、`load_all()` 的加载入口和 build.rs 的导出符号表都从它派生 ——
//! 新增复用现有 vendored 库的 codec 只改那一行加 `Cargo.toml` 的 feature。
//!
//! [`dxva2`] 模块**默认就存在** —— 里面的 DPB 与图片参数是纯逻辑，
//! 没有 GPU 的机器也要能单测它们。`dxva2` feature 只多出
//! `dxva2::decoder`（真正碰 D3D11 的那一半）。
//!
//! # 硬件解码为什么是 DXVA2 而不是 Media Foundation
//!
//! Chromium 在 Windows 上的**硬件**解码走的是 **DXVA2**
//! （`ID3D11VideoDevice::CreateVideoDecoder` +
//! `ID3D11VideoContext::DecoderBeginFrame` / `SubmitDecoderBuffers` / `DecoderEndFrame`），
//! **不是** Media Foundation：Chromium 的 `D3D11VideoDecoder` 直接对着
//! D3D11 视频设备建解码器，输出是 D3D11 纹理，**从不**落到系统内存。
//! MF 的 MFT 是**软件**路径（Chromium 的 Windows 硬件路径不经过它）。
//!
//! 所以本 crate 的 Windows 后端也走 DXVA2：形状与 Chromium 一致，
//! 输出同样是 GPU 纹理。

// 解码器后端的模块声明与 re-export 由 codecs.rs 的单一声明表生成。
// 必须排在 audio / dynamic_loader 之前：那两个模块会用这里定义的宏。
include!("codec_registry.rs");

// Allow the exact-value mutation-killer tests (kept under tests/unit/ like the
// other unit test files) to refer to this crate by its public name while being
// compiled as part of the library test binary. Building a single test target
// keeps mutation-test rebuilds fast.
#[cfg(test)]
extern crate self as zephyra_video;

pub mod audio;
pub mod buffer;
pub mod buffer_queue;
pub mod cadence;
pub mod capabilities;
pub mod codec;
pub mod config;
pub mod decoder;
pub mod dxva2;
#[cfg(feature = "dynamic")]
pub mod dynamic_loader;
#[allow(unsafe_code)]
pub mod ffi_util;
pub mod frame;
pub mod frame_pool;
pub mod geometry;
// h264 / uavs3d 的纯逻辑部分默认构建就在；解码器类型仍由声明表门控。
pub mod h264;
mod macros;
pub mod memory;
pub mod metrics;
pub mod pipeline;
pub mod presentation;
pub mod seek;
pub mod selector;
pub mod status;
pub mod timestamp;
pub mod uavs3d;

pub use audio::{
    AudioBuffer, AudioCodec, AudioDecoder, AudioDecoderConfig, AudioDecoderType, AudioFrame,
    AudioSampleFormat, PcmDecoder,
};
pub use buffer::{DecoderBuffer, DecoderBufferSideData, DiscardPadding, NextConfig};
// 冲突 1：`NO_TIMESTAMP` 也在 buffer_queue.rs（WP2）定义。crate 根只导出 WP1
// 的 timestamp::NO_TIMESTAMP 作为唯一规范符号；WP2 的哨兵保持
// `buffer_queue::NO_TIMESTAMP` 的限定路径可用（语义相同，不丢弃模块）。
pub use buffer_queue::{DecoderBufferQueue, PushError};
pub use cadence::{
    cadence_average, cadence_for_ratio, construct_cadence, Cadence, CadenceEstimator,
    CadenceHistory, DEFAULT_DRIFT_TOLERANCE_MICROS, DEFAULT_HYSTERESIS_FRAMES,
    DEFAULT_MAXIMUM_FRAME_TIME, DEFAULT_MINIMUM_FRAME_TIME, MAX_CADENCE, VARIABLE_FRAME_RATE_RATIO,
};
pub use capabilities::{
    is_config_supported, software_decoder_capabilities, CapabilityTable, SupportedDecoderConfig,
    MAX_SUPPORTED_PROFILE,
};
pub use codec::{VideoChromaSampling, VideoCodec, VideoCodecLevel, VideoCodecProfile};
pub use config::{
    bt601_color_space, bt709_color_space, level_8bit_420, AlphaMode, BitstreamFormat,
    VideoAspectRatio, VideoColorSpace, VideoDecoderConfig, VideoTransformation,
};
// `DecodeBudget`（selector，管线计数快照）与 `DecoderBudget`（decoder，trait 回答
// 快照）语义不同，按设计是两个独立符号，crate 根同时导出。
pub use decoder::{DecoderBudget, VideoDecoder, VideoDecoderType};
#[cfg(feature = "dynamic")]
pub use dynamic_loader::{
    current_report, library_status, load_all, DynamicLoadReport, LoadFailure,
};
pub use frame::{
    ColorPlaneLayout, FrameReleaseObserver, NativeResourceOwner, VideoFrame, VideoFrameLayout,
    VideoPixelFormat, VideoPlane,
};
// 冲突 2：`ManualClock` 也在 frame_pool.rs（WP3）定义（原子计数，供池共享）。
// crate 根只导出 WP1 的 timestamp::ManualClock；池版保持
// `frame_pool::ManualClock` 的限定路径可用。
pub use frame_pool::{
    BufferAllocator, BufferLease, FrameBufferHold, FrameBufferPool, FrameLease, LeaseToken,
    MonotonicClock, PoolClock, PoolUsage, VideoFramePool, ZeroizingAllocator, STALE_LIMIT_MICROS,
};
pub use geometry::{Rect, Size};
pub use memory::{
    add_bytes, buffer_memory_usage, eviction_candidates, is_eviction_candidate, is_stale,
    stale_eviction_candidates, sub_bytes, EvictionCandidate, MemoryBudget, MemoryTier, StreamKind,
    AUDIO_LIMIT_DEFAULT, AUDIO_LIMIT_LOW, AUDIO_LIMIT_MEDIUM, AUDIO_LIMIT_VERY_LOW, MIB,
    STALE_FRAME_LIMIT_MICROS, STALE_FRAME_LIMIT_SECS, VIDEO_LIMIT_DEFAULT, VIDEO_LIMIT_LOW,
    VIDEO_LIMIT_MEDIUM, VIDEO_LIMIT_VERY_LOW,
};
pub use metrics::{DecodeMetrics, MetricsSnapshot};
pub use pipeline::{
    BufferingState, DecodePipeline, DecodeProgress, EnqueueError, PipelinePhase, UnderflowReason,
};
pub use presentation::{
    PresentationClock, PresentationFrame, PresentationPolicy, RenderDecision, NEAR_DUPLICATE_MICROS,
};
pub use seek::{CodedFrameGroup, GroupAction, KeyframeEntry, KeyframeIndex, SeekError, SeekPlan};
pub use selector::{
    can_decode_more, can_read_without_stalling, max_ready_outputs, select_decoder_priority,
    DecodeBudget, DecoderCapabilityFilter, DecoderPriority, DecoderSelector, IsPlatformDecoder,
    SOFTWARE_DECODER_HEIGHT_CUTOFF,
};
pub use status::{ok, DecoderStatus, DecoderStatusCode};
pub use timestamp::{
    clamp_timestamp, interpolate_clamped, rescale, rescale_timestamp, saturating_duration,
    BoundsError, Interpolator, ManualClock, OrderedTimestampTracker, TickClock, TimeBase,
    INFINITE_DURATION, MICROS_PER_SECOND, NO_TIMESTAMP,
};

#[cfg(test)]
#[path = "../tests/unit/mutation_killers.rs"]
mod mutation_killers;
#[cfg(test)]
#[path = "../tests/unit/mutation_killers2.rs"]
mod mutation_killers2;

// ---------------------------------------------------------------------------
// WP5 唯一接线处：WP3 池快照 → WP1 指标
// ---------------------------------------------------------------------------

/// 一次 WP3 [`PoolUsage`] 快照相对上一次快照的真实增量，以及可直接覆盖 WP1
/// gauge 的当前字节数。
///
/// `usize → u64` 一律显式 `as u64`（目标平台 64 位，宽度不会丢失；即便未来
/// 32 位也不会截断）。这里用的是 WP3 自己统计的真实 hits / misses 差值，
/// 不推导、不写死任何命中率分数。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PoolUsageUpdate {
    /// 自上次快照以来新发生的池复用命中次数。
    pub new_hits: u64,
    /// 自上次快照以来新发生的池新建次数。
    pub new_misses: u64,
    /// 当前租出字节数（gauge）。
    pub bytes_used: u64,
    /// 当前预留字节数（gauge）。
    pub bytes_reserved: u64,
}

impl PoolUsageUpdate {
    /// 由前后两次快照计算真实增量；池重启导致计数回退时用饱和减法得到 0。
    pub fn between(previous: &PoolUsage, current: &PoolUsage) -> Self {
        Self {
            new_hits: current.hits.saturating_sub(previous.hits),
            new_misses: current.misses.saturating_sub(previous.misses),
            bytes_used: current.bytes_used as u64,
            bytes_reserved: current.bytes_reserved as u64,
        }
    }

    /// 把增量应用到 WP1 [`DecodeMetrics`]：逐次调用真实计数方法，并覆盖 gauge。
    pub fn apply(&self, metrics: &mut DecodeMetrics) {
        for _ in 0..self.new_hits {
            metrics.record_pool_hit();
        }
        for _ in 0..self.new_misses {
            metrics.record_pool_miss();
        }
        metrics.set_bytes_used(self.bytes_used);
        metrics.set_bytes_reserved(self.bytes_reserved);
    }
}

/// 记住上次池快照的桥接器：让调用方只需在每次取池 `stats()` 后调用
/// [`PoolMetricsBridge::sync`] 就能把真实增量喂给 WP1 指标。
#[derive(Debug, Clone, Default)]
pub struct PoolMetricsBridge {
    last: PoolUsage,
}

impl PoolMetricsBridge {
    pub fn new() -> Self {
        Self::default()
    }

    /// 同步一次池快照；返回本次实际写入的增量（便于调用方审计真实计数）。
    pub fn sync(&mut self, metrics: &mut DecodeMetrics, current: &PoolUsage) -> PoolUsageUpdate {
        let update = PoolUsageUpdate::between(&self.last, current);
        update.apply(metrics);
        self.last = *current;
        update
    }

    /// 上次同步过的快照（只读）。
    pub const fn last(&self) -> &PoolUsage {
        &self.last
    }

    /// 清空桥接器记忆；下一次 sync 会把当时的池快照视为起点（不计历史增量）。
    pub fn reset(&mut self) {
        self.last = PoolUsage::default();
    }
}

#[cfg(test)]
mod wp5_wiring_tests {
    use super::*;

    fn usage(hits: u64, misses: u64, used: usize, reserved: usize) -> PoolUsage {
        PoolUsage {
            hits,
            misses,
            returns: 0,
            stale_evictions: 0,
            bytes_used: used,
            bytes_reserved: reserved,
        }
    }

    #[test]
    fn pool_usage_update_uses_explicit_u64_conversion_and_real_deltas() {
        let before = usage(2, 1, 10, 20);
        let after = usage(5, 3, 30, 50);
        let update = PoolUsageUpdate::between(&before, &after);
        assert_eq!(
            update,
            PoolUsageUpdate {
                new_hits: 3,
                new_misses: 2,
                bytes_used: 30,
                bytes_reserved: 50,
            }
        );

        let mut metrics = DecodeMetrics::new();
        update.apply(&mut metrics);
        let snapshot = metrics.snapshot();
        assert_eq!((snapshot.pool_hits, snapshot.pool_misses), (3, 2));
        assert_eq!((snapshot.bytes_used, snapshot.bytes_reserved), (30, 50));
    }

    #[test]
    fn bridge_records_only_increments_since_the_last_sync() {
        let mut bridge = PoolMetricsBridge::new();
        let mut metrics = DecodeMetrics::new();
        assert_eq!(
            bridge.sync(&mut metrics, &usage(1, 1, 11, 22)),
            PoolUsageUpdate {
                new_hits: 1,
                new_misses: 1,
                bytes_used: 11,
                bytes_reserved: 22,
            }
        );
        assert_eq!(
            bridge.sync(&mut metrics, &usage(3, 1, 5, 22)),
            PoolUsageUpdate {
                new_hits: 2,
                new_misses: 0,
                bytes_used: 5,
                bytes_reserved: 22,
            }
        );
        let snapshot = metrics.snapshot();
        assert_eq!((snapshot.pool_hits, snapshot.pool_misses), (3, 1));
        assert_eq!((snapshot.bytes_used, snapshot.bytes_reserved), (5, 22));
    }

    #[test]
    fn counter_regression_yields_zero_delta_not_wrapping() {
        let update = PoolUsageUpdate::between(&usage(9, 9, 0, 0), &usage(2, 1, 0, 0));
        assert_eq!(update.new_hits, 0);
        assert_eq!(update.new_misses, 0);
    }

    #[test]
    fn canonical_root_symbols_resolve() {
        // 两个已知碰撞的根符号必须是 WP1 的规范版本。
        assert_eq!(NO_TIMESTAMP, i64::MIN);
        let clock = ManualClock::new(7);
        assert_eq!(clock.now_micros(), 7);
        // 非规范版本仍通过限定路径可用。
        assert_eq!(buffer_queue::NO_TIMESTAMP, NO_TIMESTAMP);
        let pool_clock = frame_pool::ManualClock::new(9);
        assert_eq!(PoolClock::now_micros(&pool_clock), 9);
    }
}

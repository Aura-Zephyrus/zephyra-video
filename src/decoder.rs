//! 解码器接口。
//!
//! 对应 Chromium `media/base/video_decoder.h` 的 `VideoDecoder`。
//!
//! # 与 Chromium 的形状差异
//!
//! Chromium 用**回调**（`InitCB` / `DecodeCB` / `OutputCB`）表达异步解码。
//! 本 crate 用**同步拉取**：`decode()` 进去一个缓冲，出来若干帧。
//!
//! 理由不是「Rust 不喜欢回调」，而是**本仓没有异步运行时可依赖**：
//! `zephyra-video` 是零依赖的独立 crate，引入 tokio 之类会把它变成
//! 「不是所有项目都需要」的包的反面例子。而同步拉取把「解码器输出帧的
//! 时刻由解码器决定」这件事表达成了「这一次调用返回几帧」—— 语义等价，
//! 且调用方能自己决定要不要把它搬到别的线程上。
//!
//! 代价是**硬件解码的流水线深度由调用方控制**：`max_decode_requests()`
//! 告诉你最多能同时喂几个缓冲。

use crate::buffer::DecoderBuffer;
use crate::config::VideoDecoderConfig;
use crate::frame::VideoFrame;
use crate::status::DecoderStatus;

/// 解码器的种类（用于统计与日志）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VideoDecoderType {
    Unknown,
    /// 纯软件解码。
    Software,
    /// Windows DXVA2（D3D11 `ID3D11VideoDecoder`）。
    D3D11,
    /// D3D12 视频解码。
    D3D12,
    /// FFmpeg（libavcodec）。
    Ffmpeg,
    /// libvpx（VP8/VP9）。
    Vpx,
    /// libdav1d（AV1）。
    Dav1d,
    /// vendored uavs3d（AVS3 软件解码）。
    Uavs3d,
    /// vendored libde265（HEVC 软件解码）。
    Hevc,
    /// vendored xevd（EVC 软件解码）。
    Xevd,
    /// vendored OpenH264（H.264 软件解码）。
    OpenH264,
    /// vendored vvdec（VVC 软件解码）。
    Vvdec,
    /// vendored libtheora（Theora 软件解码）。
    Theora,
    /// vendored libjpeg-turbo（MJPEG 软件解码）。
    Mjpeg,
}

impl VideoDecoderType {
    pub const fn as_str(self) -> &'static str {
        match self {
            VideoDecoderType::Unknown => "unknown",
            VideoDecoderType::Software => "software",
            VideoDecoderType::D3D11 => "d3d11",
            VideoDecoderType::D3D12 => "d3d12",
            VideoDecoderType::Ffmpeg => "ffmpeg",
            VideoDecoderType::Vpx => "vpx",
            VideoDecoderType::Dav1d => "dav1d",
            VideoDecoderType::Uavs3d => "uavs3d",
            VideoDecoderType::Hevc => "hevc",
            VideoDecoderType::Xevd => "xevd",
            VideoDecoderType::OpenH264 => "openh264",
            VideoDecoderType::Vvdec => "vvdec",
            VideoDecoderType::Theora => "theora",
            VideoDecoderType::Mjpeg => "mjpeg",
        }
    }
}

/// 视频解码器。
pub trait VideoDecoder {
    /// 用给定配置初始化解码器。
    ///
    /// 返回的状态码为 [`crate::status::DecoderStatusCode::Ok`] 表示成功；
    /// 任何其它码都表示失败（并带上说明）。**注意**：Chromium 的
    /// `Initialize()` 是异步的（可能先返回再回调），本 crate 刻意做成同步 ——
    /// 硬件解码器的设备与 profile 协商本来就是同步的
    /// （`CreateVideoDecoder` 会立刻失败或成功），把它拆成异步没有收益。
    fn initialize(&mut self, config: &VideoDecoderConfig, low_delay: bool) -> DecoderStatus;

    /// 解码一个缓冲。
    ///
    /// 返回这一调用产生的帧（硬件解码常常是 0 帧或 1 帧，软件解码在
    /// 低延迟模式下也可能是 0 帧）。流结束缓冲（[`DecoderBuffer::is_end_of_stream`]）
    /// 会把解码器里剩下的帧全部吐出来。
    fn decode(&mut self, buffer: &DecoderBuffer) -> Result<Vec<VideoFrame>, DecoderStatus>;

    /// 复位解码器状态，丢弃所有内部缓冲的帧。
    fn reset(&mut self);

    /// 该解码器是否需要**位流转换**（AVCC ↔ Annex-B）。
    ///
    /// 对应 Chromium `VideoDecoder::NeedsBitstreamConversion()`，基类默认
    /// 是 `false`。DXVA2 后端返回 `true`：它只吃 Annex-B，而容器里通常是 AVCC。
    fn needs_bitstream_conversion(&self) -> bool {
        false
    }

    /// 解码器当前能否在不等待的情况下继续接收缓冲。
    ///
    /// 对应 Chromium `VideoDecoder::CanReadWithoutStalling()`
    /// （`media/base/video_decoder.h:117-124`）。语义是"再喂一个缓冲不会因为
    /// 解码器内部队列满而阻塞"，**不是**"现在就有输出帧"。管线把它们组合成
    /// `ready > 0 || unprepared > 0 || decoder.can_read_without_stalling()`
    /// （`decoder_stream.cc:289-293`）——已经有输出可交付时，即便解码器说自己
    /// 暂时读不动，整体也不算 stall。默认 `true` 表示后端没有额外限制。
    fn can_read_without_stalling(&self) -> bool {
        true
    }

    /// 最多能**并行**解码几个缓冲。
    ///
    /// 对应 Chromium `VideoDecoder::GetMaxDecodeRequests()`，基类默认 1。
    /// DXVA2 后端返回 4（Chromium 的 `D3D11VideoDecoder::GetMaxDecodeRequests()`
    /// 同样是 4）。背压等式是 `ready + unprepared + pending < max_requests`
    /// （`decoder_stream.cc:340-351`）：三个计数**合起来**占用名额，不是各自
    /// 独立限额。Chromium 的重初始化期间会把这个答案临时当作 0
    /// （`decoder_stream.cc:301-308`）；本 crate 由调用方在切换解码器时体现。
    /// 返回 0 意味着拒绝所有新请求。
    fn max_decode_requests(&self) -> usize {
        1
    }

    /// 输出的帧是否持有**外部资源**（GPU 纹理）。
    ///
    /// 对应 Chromium `VideoDecoder::FramesHoldExternalResources()`，基类默认 `false`。
    /// `true` 只影响"输出准备"这一步的成本预期（ expensive prepare /
    /// `SkipPrepareUntil`），**不**改变背压名额的计算；本 crate 的纯逻辑层
    /// 不碰纹理，只把答案原样传给管线（见 [`DecoderBudget`]）。
    fn frames_hold_external_resources(&self) -> bool {
        false
    }

    /// 解码器种类（统计用）。
    fn decoder_type(&self) -> VideoDecoderType;

    /// 该解码器是不是**平台（硬件）**解码器。
    ///
    /// 对应 Chromium `Decoder::IsPlatformDecoder()`。默认 `false`（软件解码）。
    /// 这个答案决定 [`crate::selector::select_decoder_priority`] 给不给它
    /// 去优先级 —— 分界是可见区域高度 360 像素。
    fn is_platform_decoder(&self) -> bool {
        false
    }
}

/// 解码器预算的一次快照：把 trait 上三个背压相关答案一次性问清。
///
/// 对应 Chromium 在 `DecoderStream` 里反复调用的三个方法
/// （`media/filters/decoder_stream.cc:289-351`、`decoder_stream.h:99-118`）。
/// 管线每轮只取一次快照：同一个解码器的策略在"一个同步解码回合"内不应
/// 变化，反复问既浪费又可能在硬件后端给出前后不一致的答案。
///
/// 这里只保存解码器自己回答的问题；`ready` / `unprepared` / `pending` 三个
/// 计数属于管线状态，见 `pipeline.rs` 的 `DecodePipeline::decode_budget()`，
/// 与本类型分工明确——避免两处各自维护一套预算。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecoderBudget {
    max_decode_requests: usize,
    decoder_can_read: bool,
    holds_external_resources: bool,
}

impl DecoderBudget {
    /// 从解码器取一次快照。不改变解码器状态。
    pub fn observe(decoder: &dyn VideoDecoder) -> Self {
        Self {
            max_decode_requests: decoder.max_decode_requests(),
            decoder_can_read: decoder.can_read_without_stalling(),
            holds_external_resources: decoder.frames_hold_external_resources(),
        }
    }

    /// 纯构造：给离线状态机测试用，不需要真的解码器。
    pub const fn from_parts(
        max_decode_requests: usize,
        decoder_can_read: bool,
        holds_external_resources: bool,
    ) -> Self {
        Self {
            max_decode_requests,
            decoder_can_read,
            holds_external_resources,
        }
    }

    pub const fn max_decode_requests(&self) -> usize {
        self.max_decode_requests
    }

    /// `GetMaxReadyOutputs()` 与 `GetMaxDecodeRequests()` 取同一个值
    /// （`decoder_stream.cc:327-333`）。
    pub const fn max_ready_outputs(&self) -> usize {
        self.max_decode_requests
    }

    /// 解码器自己回答的 `CanReadWithoutStalling()`，未经管线计数修正。
    pub const fn decoder_can_read(&self) -> bool {
        self.decoder_can_read
    }

    /// 解码器是否输出外部资源帧。
    pub const fn holds_external_resources(&self) -> bool {
        self.holds_external_resources
    }

    /// 三个计数（ready + unprepared + pending）占用名额后还有没有余量。
    ///
    /// 对应 `num_decodes < GetMaxDecodeRequests()`（`decoder_stream.cc:346-350`）。
    /// 用比较而不是减法：即使传进饱和后的 `usize::MAX` 也不会回绕成"有名额"。
    pub const fn has_room_for(&self, outstanding: usize) -> bool {
        outstanding < self.max_decode_requests
    }

    /// 组合判定：管线已有输出就绪时不算 stall，否则才用解码器的答案。
    ///
    /// 对应 `!ready_outputs_.empty() || !unprepared_outputs_.empty() ||
    /// decoder_->CanReadWithoutStalling()`（`decoder_stream.cc:289-293`）。
    pub const fn can_read_without_stalling(&self, ready: usize, unprepared: usize) -> bool {
        ready > 0 || unprepared > 0 || self.decoder_can_read
    }
}

#[cfg(test)]
#[path = "../tests/unit/decoder_tests.rs"]
mod tests;

/// WP4 新增查询助手的内联断言（与历史测试文件分开，不改动 `tests/`）。
#[cfg(test)]
mod wp4_tests {
    use super::*;

    struct StubDecoder {
        max_requests: usize,
        can_read: bool,
        external: bool,
    }

    impl VideoDecoder for StubDecoder {
        fn initialize(&mut self, _config: &VideoDecoderConfig, _low_delay: bool) -> DecoderStatus {
            DecoderStatus::default()
        }

        fn decode(&mut self, _buffer: &DecoderBuffer) -> Result<Vec<VideoFrame>, DecoderStatus> {
            Ok(Vec::new())
        }

        fn reset(&mut self) {}

        fn can_read_without_stalling(&self) -> bool {
            self.can_read
        }

        fn max_decode_requests(&self) -> usize {
            self.max_requests
        }

        fn frames_hold_external_resources(&self) -> bool {
            self.external
        }

        fn decoder_type(&self) -> VideoDecoderType {
            VideoDecoderType::Software
        }
    }

    #[test]
    fn decoder_budget_observes_all_three_trait_answers() {
        let decoder = StubDecoder {
            max_requests: 4,
            can_read: false,
            external: true,
        };
        let budget = DecoderBudget::observe(&decoder);
        assert_eq!(budget, DecoderBudget::from_parts(4, false, true));
        assert_eq!(budget.max_decode_requests(), 4);
        assert_eq!(budget.max_ready_outputs(), 4);
        assert!(!budget.decoder_can_read());
        assert!(budget.holds_external_resources());
    }

    #[test]
    fn decoder_budget_has_room_uses_strict_inequality() {
        let budget = DecoderBudget::from_parts(3, true, false);
        assert!(budget.has_room_for(0));
        assert!(budget.has_room_for(2));
        assert!(!budget.has_room_for(3));
        assert!(!budget.has_room_for(usize::MAX));
        assert!(!DecoderBudget::from_parts(0, true, false).has_room_for(0));
    }

    #[test]
    fn decoder_budget_composed_read_predicate_prefers_queued_outputs() {
        let budget = DecoderBudget::from_parts(1, false, false);
        assert!(!budget.can_read_without_stalling(0, 0));
        assert!(budget.can_read_without_stalling(1, 0));
        assert!(budget.can_read_without_stalling(0, 1));
        let budget = DecoderBudget::from_parts(1, true, false);
        assert!(budget.can_read_without_stalling(0, 0));
    }

    #[test]
    fn decoder_budget_defaults_match_trait_defaults() {
        struct Plain;
        impl VideoDecoder for Plain {
            fn initialize(
                &mut self,
                _config: &VideoDecoderConfig,
                _low_delay: bool,
            ) -> DecoderStatus {
                DecoderStatus::default()
            }
            fn decode(
                &mut self,
                _buffer: &DecoderBuffer,
            ) -> Result<Vec<VideoFrame>, DecoderStatus> {
                Ok(Vec::new())
            }
            fn reset(&mut self) {}
            fn decoder_type(&self) -> VideoDecoderType {
                VideoDecoderType::Software
            }
        }
        assert_eq!(
            DecoderBudget::observe(&Plain),
            DecoderBudget::from_parts(1, true, false)
        );
    }
}

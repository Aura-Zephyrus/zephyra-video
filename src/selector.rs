//! 解码器选择：同一路流，该用硬件解码还是软件解码。
//!
//! 对应 Chromium `media/filters/decoder_selector.cc`。
//!
//! # 规则
//!
//! Chromium 只做**一个**检查 —— 可见区域高度是否达到 360：
//!
//! ```text
//! at_or_above_cutoff = visible_rect.height() >= 360
//! 优先级正常 ⟺ at_or_above_cutoff == decoder.IsPlatformDecoder()
//! ```
//!
//! 也就是：**够大就用平台（硬件）解码器，不够大就用软件解码器**。
//! 被「去优先级」的候选者排到列表**末尾**（不是丢弃）—— 硬件初始化失败时
//! 仍然能退回到软件解码。
//!
//! 为什么是 360 而不是别的数：Chromium 的注释写的是「只做高度检查，
//! 宁可偏向平台解码器」。分辨率太小时硬件解码的额外开销（显存往返、
//! 驱动同步）反而更贵，而且小画面本来用户也看不出差别。
//!
//! # WP2 补上的三块
//!
//! 1. **能力区间过滤**——[`DecoderSelector::set_capability_filter`] 接入
//!    `capabilities.rs` 的区间表；区间明确不支持的候选直接跳过（对应
//!    Chromium 的 `kSkipped`），未登记的种类一律不挡。
//! 2. **resume / 根因保留**——[`DecoderSelector::resume`] 对应 Chromium
//!    `ResumeDecoderSelection()`：解码失败后从下一个候选继续，最终错误返回
//!    **第一个** `reinit_cause`，而不是「候选耗尽」。
//! 3. **背压谓词可消费**——[`can_decode_more`] / [`can_read_without_stalling`]
//!    把 trait 上两个默认方法连同管线里的计数做成纯函数，
//!    对应 `decoder_stream.cc:286-351`。管线本身属于 WP4。

use crate::config::VideoDecoderConfig;
use crate::decoder::{VideoDecoder, VideoDecoderType};
use crate::status::{DecoderStatus, DecoderStatusCode};

/// 软件解码器的**高度**分界（可见区域高度）。
///
/// 来自 Chromium `decoder_selector.cc` 的 `kSoftwareDecoderHeightCutoff = 360`。
pub const SOFTWARE_DECODER_HEIGHT_CUTOFF: u32 = 360;

/// 候选解码器的优先级。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecoderPriority {
    /// 正常优先级。
    Normal,
    /// 去优先级 —— 排到列表末尾，但**不丢弃**。
    Deprioritized,
    /// 跳过 —— 完全不用。
    Skipped,
}

/// 按 Chromium 的规则给出候选解码器的优先级。
///
/// 对应 Chromium `SelectDecoderPriority()`。
pub fn select_decoder_priority(
    config: &VideoDecoderConfig,
    is_platform_decoder: bool,
) -> DecoderPriority {
    // 只做高度检查：宁可偏向平台解码器。
    let at_or_above_cutoff = config.visible_rect().height() >= SOFTWARE_DECODER_HEIGHT_CUTOFF;
    if at_or_above_cutoff == is_platform_decoder {
        DecoderPriority::Normal
    } else {
        DecoderPriority::Deprioritized
    }
}

/// 能力过滤器的抽象。
///
/// 这样 `selector.rs` 不需要直接依赖 `capabilities.rs`（后者要等 WP5 接线），
/// 又能让调用方把 `CapabilityTable::supports()` 之类的真实判定接进来。
/// 普通闭包 `Fn(VideoDecoderType, &VideoDecoderConfig) -> bool` 自动实现本 trait。
pub trait DecoderCapabilityFilter {
    /// `false` 表示该候选**明确**不支持这份配置，应从候选表移除。
    fn supports(&self, decoder_type: VideoDecoderType, config: &VideoDecoderConfig) -> bool;
}

impl<F> DecoderCapabilityFilter for F
where
    F: Fn(VideoDecoderType, &VideoDecoderConfig) -> bool,
{
    fn supports(&self, decoder_type: VideoDecoderType, config: &VideoDecoderConfig) -> bool {
        self(decoder_type, config)
    }
}

/// 背压计数快照。
///
/// 对应 Chromium `DecoderStream::CanDecodeMore()` 里的三个加数：
/// `ready_outputs_.size() + unprepared_outputs_.size() + pending_decode_requests_`。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DecodeBudget {
    /// 已解码、可以输出的帧数。
    pub ready: usize,
    /// 已解码但还没准备好输出的帧数。
    pub unprepared: usize,
    /// 已经递给解码器、尚未回来的请求数。
    pub pending: usize,
}

impl DecodeBudget {
    /// 三项之和（饱和加，避免极端值回绕成「还有余量」）。
    pub fn total(&self) -> usize {
        self.ready
            .saturating_add(self.unprepared)
            .saturating_add(self.pending)
    }
}

/// 能否继续向解码器送缓冲。
///
/// 对应 `DecoderStream::CanDecodeMore()`：`buffers_left` 是「还有缓冲或
/// 没有正在 flush 的 EOS」的抽象；总量必须**严格小于**
/// `VideoDecoder::max_decode_requests()`。返回 0 的解码器（例如 Chromium
/// 重初始化期间）会拒绝所有请求。
pub fn can_decode_more(
    decoder: &dyn VideoDecoder,
    buffers_left: bool,
    budget: DecodeBudget,
) -> bool {
    buffers_left && budget.total() < decoder.max_decode_requests()
}

/// 读缓冲时是否会卡住。
///
/// 对应 `DecoderStream::CanReadWithoutStalling()`：只要已经有输出（ready
/// 或 unprepared）就不算 stall，否则才问解码器自己的
/// `can_read_without_stalling()`。
pub fn can_read_without_stalling(
    decoder: &dyn VideoDecoder,
    ready: usize,
    unprepared: usize,
) -> bool {
    ready > 0 || unprepared > 0 || decoder.can_read_without_stalling()
}

/// 就绪输出的上限。Chromium 里 `GetMaxReadyOutputs()` 与
/// `GetMaxDecodeRequests()` 取同一个值。
pub fn max_ready_outputs(decoder: &dyn VideoDecoder) -> usize {
    decoder.max_decode_requests()
}

/// 解码器选择器。
///
/// 与 Chromium 的 `DecoderSelector` 同形：持有一串候选解码器，按优先级重排，
/// 然后**依次**尝试初始化 —— 第一个成功的胜出，全失败则报错。
pub struct DecoderSelector {
    /// 候选者。`None` 表示已被取走（已选中或已试过）。
    candidates: Vec<Option<Box<dyn VideoDecoder>>>,
    /// 试过但初始化失败的记录（按尝试顺序）。
    failures: Vec<DecoderStatus>,
    /// 第一个解码失败的根因；一旦记录就不再覆盖（对应 `reinit_cause`）。
    reinit_cause: Option<DecoderStatus>,
    /// 是否有候选者返回 `kTooManyDecoders`（对应 `ran_out_of_decoders_`）。
    ran_out_of_decoders: bool,
    /// 可选的能力过滤器；没设置时「不做能力过滤」，保持旧行为。
    capability_filter: Option<Box<dyn DecoderCapabilityFilter>>,
}

impl DecoderSelector {
    /// 新建一个选择器。候选者的顺序**就是**优先级顺序（Chromium 里是
    /// `DefaultDecoderFactory::CreateVideoDecoders()` 给出的顺序）。
    pub fn new(decoders: Vec<Box<dyn VideoDecoder>>) -> Self {
        Self {
            candidates: decoders.into_iter().map(Some).collect(),
            failures: Vec::new(),
            reinit_cause: None,
            ran_out_of_decoders: false,
            capability_filter: None,
        }
    }

    /// 建造器风格地设置能力过滤器。
    pub fn with_capability_filter<F>(mut self, filter: F) -> Self
    where
        F: DecoderCapabilityFilter + 'static,
    {
        self.capability_filter = Some(Box::new(filter));
        self
    }

    /// 设置 / 替换能力过滤器。`None` 表示恢复为不过滤。
    pub fn set_capability_filter<F>(&mut self, filter: Option<F>)
    where
        F: DecoderCapabilityFilter + 'static,
    {
        self.capability_filter =
            filter.map(|filter| Box::new(filter) as Box<dyn DecoderCapabilityFilter>);
    }

    /// 已记录的解码失败根因（第一个）。
    pub fn decode_failure_cause(&self) -> Option<&DecoderStatus> {
        self.reinit_cause.as_ref()
    }

    /// 是否曾遇到 `kTooManyDecoders`。
    pub fn ran_out_of_decoders(&self) -> bool {
        self.ran_out_of_decoders
    }

    /// 候选者数量。
    pub fn len(&self) -> usize {
        self.candidates.len()
    }

    /// 是否没有候选者了。
    pub fn is_empty(&self) -> bool {
        self.candidates.is_empty()
    }

    /// 初始化失败的记录（按尝试顺序）。
    pub fn failures(&self) -> &[DecoderStatus] {
        &self.failures
    }

    /// 按能力过滤 + 优先级重排：明确不支持的候选被移除，被去优先级的排到末尾。
    ///
    /// 对应 Chromium `FilterAndSortAvailableDecoders()`。Chromium 那一版还
    /// 会跳过「不支持解密」的候选者 —— 本 crate 不做 CDM，能力过滤器可以
    /// 把「加密约束」那段区间判定接进来（见 `capabilities.rs`）。
    ///
    /// 排序是**稳定**的：同组内保持调用方传入的相对顺序。
    pub fn filter_and_sort(&mut self, config: &VideoDecoderConfig) {
        let filter = self.capability_filter.as_ref();
        let mut normal = Vec::new();
        let mut deprioritized = Vec::new();
        for candidate in self.candidates.drain(..) {
            let Some(candidate) = candidate else { continue };
            if filter.is_some_and(|filter| !filter.supports(candidate.decoder_type(), config)) {
                continue;
            }
            match select_decoder_priority(config, candidate.is_platform_decoder()) {
                DecoderPriority::Skipped => continue,
                DecoderPriority::Normal => normal.push(Some(candidate)),
                DecoderPriority::Deprioritized => deprioritized.push(Some(candidate)),
            }
        }
        normal.extend(deprioritized);
        self.candidates = normal;
    }

    /// 依次尝试初始化候选者，返回第一个成功的解码器。
    ///
    /// 这是**首次**选择：清空上一轮的失败记录与根因（对应 Chromium
    /// `SelectDecoderInternal(needs_new_decoders = true)`）。
    pub fn select(
        &mut self,
        config: &VideoDecoderConfig,
        low_delay: bool,
    ) -> Result<Box<dyn VideoDecoder>, DecoderStatus> {
        self.failures.clear();
        self.reinit_cause = None;
        self.ran_out_of_decoders = false;
        self.try_initialize_next(config, low_delay)
    }

    /// 解码失败后从**下一个**候选继续。
    ///
    /// 对应 Chromium `ResumeDecoderSelection()`：`reinit_cause` 只在首次
    /// 为空时被设置，后续 resume 不会把根因覆盖成「候选耗尽」；候选也不
    /// 重建，接着上次停下的位置走。
    pub fn resume(
        &mut self,
        config: &VideoDecoderConfig,
        low_delay: bool,
        cause: DecoderStatus,
    ) -> Result<Box<dyn VideoDecoder>, DecoderStatus> {
        if self.reinit_cause.is_none() {
            self.reinit_cause = Some(cause);
        }
        self.try_initialize_next(config, low_delay)
    }

    /// 依次尝试剩余的候选者。
    fn try_initialize_next(
        &mut self,
        config: &VideoDecoderConfig,
        low_delay: bool,
    ) -> Result<Box<dyn VideoDecoder>, DecoderStatus> {
        while let Some(slot) = self.candidates.iter_mut().find(|slot| slot.is_some()) {
            let mut candidate = slot.take().expect("checked is_some");
            let status = candidate.initialize(config, low_delay);
            if status.is_ok() {
                return Ok(candidate);
            }
            if status.code() == DecoderStatusCode::TooManyDecoders {
                self.ran_out_of_decoders = true;
            }
            self.failures.push(status);
        }
        Err(self.selection_error())
    }

    /// 全部候选者都失败时的错误。
    ///
    /// 优先级与 Chromium `GetAndInitializeNextDecoder()` 一致：
    /// 解码失败的**根因** > `kTooManyDecoders` > 最后一次初始化失败 >
    /// `kUnsupportedConfig`。
    fn selection_error(&self) -> DecoderStatus {
        if let Some(cause) = &self.reinit_cause {
            return cause.clone();
        }
        if self.ran_out_of_decoders {
            return DecoderStatus::new(DecoderStatusCode::TooManyDecoders);
        }
        match self.failures.last() {
            Some(status) => status.clone(),
            None => DecoderStatus::with_message(
                DecoderStatusCode::UnsupportedConfig,
                "no decoder candidates",
            ),
        }
    }
}

/// 供 [`VideoDecoder`] 实现者回答「我是不是平台（硬件）解码器」。
///
/// Chrome 的同名方法是 `Decoder::IsPlatformDecoder()`
/// （`media/base/decoder.h`，`VideoDecoder` 从它继承）。
pub trait IsPlatformDecoder {
    fn is_platform_decoder(&self) -> bool;
}

#[cfg(test)]
#[path = "../tests/unit/selector_tests.rs"]
mod tests;

/// WP2 新增逻辑的内联断言（能力过滤 / resume 根因 / 背压谓词）。
#[cfg(test)]
mod wp2_tests {
    use super::*;
    use crate::buffer::DecoderBuffer;
    use crate::frame::VideoFrame;

    struct FakeDecoder {
        init_code: DecoderStatusCode,
        platform: bool,
        kind: VideoDecoderType,
        max_requests: usize,
        can_read: bool,
    }

    impl FakeDecoder {
        fn new(init_code: DecoderStatusCode, platform: bool, kind: VideoDecoderType) -> Self {
            Self {
                init_code,
                platform,
                kind,
                max_requests: 1,
                can_read: true,
            }
        }

        fn with_budget(mut self, max_requests: usize, can_read: bool) -> Self {
            self.max_requests = max_requests;
            self.can_read = can_read;
            self
        }
    }

    impl VideoDecoder for FakeDecoder {
        fn initialize(&mut self, _config: &VideoDecoderConfig, _low_delay: bool) -> DecoderStatus {
            DecoderStatus::new(self.init_code)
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

        fn decoder_type(&self) -> VideoDecoderType {
            self.kind
        }

        fn is_platform_decoder(&self) -> bool {
            self.platform
        }
    }

    fn error_of(result: Result<Box<dyn VideoDecoder>, DecoderStatus>) -> DecoderStatus {
        match result {
            Ok(_) => panic!("expected a selection error"),
            Err(status) => status,
        }
    }

    fn config(height: u32) -> VideoDecoderConfig {
        use crate::codec::{VideoCodec, VideoCodecProfile};
        use crate::config::{level_8bit_420, AlphaMode, VideoTransformation};
        use crate::geometry::{Rect, Size};

        VideoDecoderConfig::new(
            VideoCodec::H264,
            VideoCodecProfile::H264Baseline,
            level_8bit_420(),
            AlphaMode::IsOpaque,
            crate::config::bt709_color_space(),
            VideoTransformation::None,
            Size::new(640, height),
            Rect::new(0, 0, 640, height),
            Size::new(640, height),
            Vec::new(),
        )
    }

    #[test]
    fn capability_filter_drops_explicitly_unsupported_candidates() {
        let config = config(360);
        let mut selector = DecoderSelector::new(vec![
            Box::new(FakeDecoder::new(
                DecoderStatusCode::Ok,
                true,
                VideoDecoderType::D3D11,
            )),
            Box::new(FakeDecoder::new(
                DecoderStatusCode::Ok,
                false,
                VideoDecoderType::OpenH264,
            )),
        ])
        .with_capability_filter(|kind: VideoDecoderType, _config: &VideoDecoderConfig| {
            kind != VideoDecoderType::D3D11
        });

        selector.filter_and_sort(&config);
        assert_eq!(selector.len(), 1, "unsupported candidate must be removed");
        let selected = selector.select(&config, false).expect("software decoder");
        assert_eq!(selected.decoder_type(), VideoDecoderType::OpenH264);
    }

    #[test]
    fn deprioritized_sort_keeps_relative_order() {
        let mut selector = DecoderSelector::new(vec![
            Box::new(FakeDecoder::new(
                DecoderStatusCode::Ok,
                false,
                VideoDecoderType::OpenH264,
            )),
            Box::new(FakeDecoder::new(
                DecoderStatusCode::Ok,
                true,
                VideoDecoderType::D3D11,
            )),
            Box::new(FakeDecoder::new(
                DecoderStatusCode::Ok,
                false,
                VideoDecoderType::Vpx,
            )),
        ]);
        selector.filter_and_sort(&config(360));
        let platform_flags: Vec<bool> = selector
            .candidates
            .iter()
            .map(|slot| slot.as_ref().unwrap().is_platform_decoder())
            .collect();
        assert_eq!(
            platform_flags,
            vec![true, false, false],
            "normal group first, deprioritized keeps input order"
        );
    }

    #[test]
    fn resume_continues_with_next_candidate_and_keeps_first_root_cause() {
        let config = config(360);
        let mut selector = DecoderSelector::new(vec![
            Box::new(FakeDecoder::new(
                DecoderStatusCode::Ok,
                true,
                VideoDecoderType::D3D11,
            )),
            Box::new(FakeDecoder::new(
                DecoderStatusCode::Ok,
                false,
                VideoDecoderType::OpenH264,
            )),
            Box::new(FakeDecoder::new(
                DecoderStatusCode::Ok,
                false,
                VideoDecoderType::Vpx,
            )),
        ]);
        selector.filter_and_sort(&config);
        let first = selector.select(&config, false).expect("first decoder");
        assert_eq!(first.decoder_type(), VideoDecoderType::D3D11);

        let root_cause = DecoderStatus::new(DecoderStatusCode::PlatformDecodeFailure);
        let second = selector
            .resume(&config, false, root_cause.clone())
            .expect("second decoder");
        assert_eq!(second.decoder_type(), VideoDecoderType::OpenH264);
        assert_eq!(selector.decode_failure_cause(), Some(&root_cause));

        let third = selector
            .resume(
                &config,
                false,
                DecoderStatus::new(DecoderStatusCode::MalformedBitstream),
            )
            .expect("third decoder");
        assert_eq!(third.decoder_type(), VideoDecoderType::Vpx);
        assert_eq!(selector.decode_failure_cause(), Some(&root_cause));

        let error = error_of(selector.resume(
            &config,
            false,
            DecoderStatus::new(DecoderStatusCode::Failed),
        ));
        assert_eq!(error.code(), DecoderStatusCode::PlatformDecodeFailure);
    }

    #[test]
    fn resume_with_no_candidates_reports_root_cause_not_exhaustion() {
        let config = config(360);
        let mut selector = DecoderSelector::new(Vec::new());
        let error = error_of(selector.resume(
            &config,
            false,
            DecoderStatus::new(DecoderStatusCode::MalformedBitstream),
        ));
        assert_eq!(error.code(), DecoderStatusCode::MalformedBitstream);
    }

    #[test]
    fn too_many_decoders_precedes_last_init_failure() {
        let config = config(360);
        let mut selector = DecoderSelector::new(vec![
            Box::new(FakeDecoder::new(
                DecoderStatusCode::TooManyDecoders,
                false,
                VideoDecoderType::OpenH264,
            )),
            Box::new(FakeDecoder::new(
                DecoderStatusCode::UnsupportedProfile,
                false,
                VideoDecoderType::Vpx,
            )),
        ]);
        let error = error_of(selector.select(&config, false));
        assert_eq!(error.code(), DecoderStatusCode::TooManyDecoders);
        assert!(selector.ran_out_of_decoders());
    }

    #[test]
    fn fresh_select_clears_previous_root_cause() {
        let config = config(360);
        let mut selector = DecoderSelector::new(vec![Box::new(FakeDecoder::new(
            DecoderStatusCode::Ok,
            false,
            VideoDecoderType::OpenH264,
        ))]);
        let _ = selector.resume(
            &config,
            false,
            DecoderStatus::new(DecoderStatusCode::MalformedBitstream),
        );
        assert!(selector.decode_failure_cause().is_some());
        let error = error_of(selector.select(&config, false));
        assert_eq!(error.code(), DecoderStatusCode::UnsupportedConfig);
        assert!(selector.decode_failure_cause().is_none());
    }

    #[test]
    fn can_decode_more_matches_chromium_budget_rule() {
        let decoder = FakeDecoder::new(DecoderStatusCode::Ok, false, VideoDecoderType::OpenH264)
            .with_budget(4, true);
        assert!(can_decode_more(
            &decoder,
            true,
            DecodeBudget {
                ready: 1,
                unprepared: 1,
                pending: 1,
            }
        ));
        assert!(!can_decode_more(
            &decoder,
            true,
            DecodeBudget {
                ready: 2,
                unprepared: 1,
                pending: 1,
            }
        ));
        assert!(!can_decode_more(&decoder, false, DecodeBudget::default()));
    }

    #[test]
    fn zero_max_decode_requests_disallows_everything() {
        let decoder = FakeDecoder::new(DecoderStatusCode::Ok, false, VideoDecoderType::OpenH264)
            .with_budget(0, true);
        assert!(!can_decode_more(&decoder, true, DecodeBudget::default()));
        assert_eq!(max_ready_outputs(&decoder), 0);
    }

    #[test]
    fn can_read_without_stalling_considers_queued_outputs() {
        let decoder = FakeDecoder::new(DecoderStatusCode::Ok, false, VideoDecoderType::OpenH264)
            .with_budget(4, false);
        assert!(!can_read_without_stalling(&decoder, 0, 0));
        assert!(can_read_without_stalling(&decoder, 1, 0));
        assert!(can_read_without_stalling(&decoder, 0, 1));

        let decoder = decoder.with_budget(4, true);
        assert!(can_read_without_stalling(&decoder, 0, 0));
        assert_eq!(max_ready_outputs(&decoder), 4);
    }

    #[test]
    fn decode_budget_total_saturates() {
        let budget = DecodeBudget {
            ready: usize::MAX,
            unprepared: 1,
            pending: 1,
        };
        assert_eq!(budget.total(), usize::MAX);
    }
}

//! 解码器能力区间：profile 范围 + coded size 范围 + 加密约束。
//!
//! 对应 Chromium `media/base/supported_video_decoder_config.{h,cc}` 的
//! `SupportedVideoDecoderConfig` / `IsVideoDecoderConfigSupported()`。
//! 纯数据 + 纯函数：填表、比对、查询，不碰解码器实例、不碰 GPU。
//!
//! # 关于填充的真实性
//!
//! [`software_decoder_capabilities()`] 的 profile 区间来自 `codec.rs` 的
//! `VideoCodecProfile::codec()` 归属（这是本仓真实存在的声明），尺寸区间
//! 刻意取 **1×1 .. u32::MAX×u32::MAX**，表示「不按尺寸拒绝」——因为各软件
//! 后端的 `initialize()` 目前只校验 codec，没有任何实测过的尺寸上限。
//! 把猜测的数字写进表里等于伪造能力，所以这里留空并明确标注为待 live 验证项。
//! 同理，D3D11/D3D12 的 H.264 能力由设备在运行期通过
//! `CheckVideoDecoderFormat()` 回答，静态表无法表达；AVS3 在 `codec.rs` 里
//! 没有专属 `VideoCodecProfile`，也无法用 profile 区间表达。

use crate::codec::VideoCodecProfile;
use crate::config::VideoDecoderConfig;
use crate::decoder::VideoDecoderType;
use crate::geometry::Size;

/// 本 crate 定义的最大 profile（`VIDEO_CODEC_PROFILE_MAX` 的对应物）。
pub const MAX_SUPPORTED_PROFILE: VideoCodecProfile = VideoCodecProfile::MjpegAny;

/// 一段「该解码器支持哪些配置」的闭区间。
///
/// 字段语义与 Chromium 同名结构体一致；`profile` 与 `coded_size` 都是
/// **含端点**的区间。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupportedDecoderConfig {
    pub profile_min: VideoCodecProfile,
    pub profile_max: VideoCodecProfile,
    pub coded_size_min: Size,
    pub coded_size_max: Size,
    /// 为 `true` 时该区间可以匹配加密配置（本仓无 CDM，仅作数据模型）。
    pub allow_encrypted: bool,
    /// 为 `true` 时**只**匹配加密配置。
    pub require_encrypted: bool,
}

impl Default for SupportedDecoderConfig {
    fn default() -> Self {
        Self {
            profile_min: VideoCodecProfile::Unknown,
            profile_max: VideoCodecProfile::Unknown,
            coded_size_min: Size::default(),
            coded_size_max: Size::default(),
            allow_encrypted: true,
            require_encrypted: false,
        }
    }
}

impl SupportedDecoderConfig {
    /// 构造一段完整的能力区间。
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        profile_min: VideoCodecProfile,
        profile_max: VideoCodecProfile,
        coded_size_min: Size,
        coded_size_max: Size,
        allow_encrypted: bool,
        require_encrypted: bool,
    ) -> Self {
        Self {
            profile_min,
            profile_max,
            coded_size_min,
            coded_size_max,
            allow_encrypted,
            require_encrypted,
        }
    }

    /// 无尺寸上限的区间（profile 闭区间，尺寸 1×1 .. u32::MAX×u32::MAX）。
    pub fn unconstrained(profile_min: VideoCodecProfile, profile_max: VideoCodecProfile) -> Self {
        Self::new(
            profile_min,
            profile_max,
            Size::new(1, 1),
            Size::new(u32::MAX, u32::MAX),
            true,
            false,
        )
    }

    /// 配置是否落在这段区间内。对应 Chromium `SupportedVideoDecoderConfig::Matches()`。
    pub fn matches(&self, config: &VideoDecoderConfig) -> bool {
        let profile = config.profile() as i32;
        if profile < self.profile_min as i32 || profile > self.profile_max as i32 {
            return false;
        }

        if config.is_encrypted() {
            if !self.allow_encrypted {
                return false;
            }
        } else if self.require_encrypted {
            return false;
        }

        let size = config.coded_size();
        if size.width < self.coded_size_min.width || size.height < self.coded_size_min.height {
            return false;
        }
        if size.width > self.coded_size_max.width || size.height > self.coded_size_max.height {
            return false;
        }

        true
    }

    /// 区间本身是否自洽。对应 Chromium `SupportedVideoDecoderConfig::IsValid()`。
    pub fn is_valid(&self) -> bool {
        !self.coded_size_min.is_empty()
            && !self.coded_size_max.is_empty()
            && self.coded_size_min.width <= self.coded_size_max.width
            && self.coded_size_min.height <= self.coded_size_max.height
            && self.profile_min as i32 <= self.profile_max as i32
            && self.profile_min as i32 > VideoCodecProfile::Unknown as i32
            && self.profile_max as i32 <= MAX_SUPPORTED_PROFILE as i32
            && !(self.require_encrypted && !self.allow_encrypted)
    }
}

/// 依次询问一组区间，任意一个匹配即支持。
///
/// 对应 Chromium `IsVideoDecoderConfigSupported()`。
pub fn is_config_supported(
    supported_configs: &[SupportedDecoderConfig],
    config: &VideoDecoderConfig,
) -> bool {
    supported_configs.iter().any(|entry| entry.matches(config))
}

/// 按解码器种类索引的能力表。
#[derive(Debug, Clone, Default)]
pub struct CapabilityTable {
    entries: Vec<(VideoDecoderType, Vec<SupportedDecoderConfig>)>,
}

impl CapabilityTable {
    /// 空表：任何种类都「未知」。
    pub fn new() -> Self {
        Self::default()
    }

    /// 建造器风格地登记一个种类的能力区间。
    pub fn with_entry(
        mut self,
        decoder_type: VideoDecoderType,
        configs: Vec<SupportedDecoderConfig>,
    ) -> Self {
        self.insert(decoder_type, configs);
        self
    }

    /// 登记 / 替换某个种类的能力区间。
    pub fn insert(&mut self, decoder_type: VideoDecoderType, configs: Vec<SupportedDecoderConfig>) {
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|(kind, _)| *kind == decoder_type)
        {
            entry.1 = configs;
        } else {
            self.entries.push((decoder_type, configs));
        }
    }

    /// 某个种类已登记的区间；未登记返回 `None`。
    pub fn supported_for(
        &self,
        decoder_type: VideoDecoderType,
    ) -> Option<&[SupportedDecoderConfig]> {
        self.entries
            .iter()
            .find(|(kind, _)| *kind == decoder_type)
            .map(|(_, configs)| configs.as_slice())
    }

    /// 该种类能否解码这份配置。
    ///
    /// `None` 表示**表里没有这个种类**——调用方应当据此「不过滤，让
    /// `initialize()` 自己判断」，而不是把未知当成不支持。
    pub fn supports(
        &self,
        decoder_type: VideoDecoderType,
        config: &VideoDecoderConfig,
    ) -> Option<bool> {
        self.supported_for(decoder_type)
            .map(|configs| is_config_supported(configs, config))
    }

    /// 已登记的种类数。
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 表是否为空。
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// 由本仓现有声明派生的**软件后端**能力表。
///
/// 见模块文档对真实性边界的说明：这里只把「codec → profile 归属」落实到
/// 区间，尺寸刻意不设上限。解码器种类一律使用 `VideoDecoderType`（不依赖
/// 任何 codec feature），因此默认构建也能单测这张表。
pub fn software_decoder_capabilities() -> CapabilityTable {
    use VideoCodecProfile as P;
    use VideoDecoderType as T;

    let full = |min: VideoCodecProfile, max: VideoCodecProfile| {
        vec![SupportedDecoderConfig::unconstrained(min, max)]
    };

    CapabilityTable::new()
        .with_entry(T::Vpx, {
            let mut v = full(P::VP8Any, P::VP8Any);
            v.extend(full(P::VP9Profile0, P::VP9Profile3));
            v
        })
        .with_entry(T::Dav1d, full(P::AV1ProfileMain, P::AV1ProfilePro))
        .with_entry(
            T::Hevc,
            full(P::HEVCMain, P::HEVCHighThroughputScreenExtended),
        )
        .with_entry(T::Xevd, full(P::EvcProfileMain, P::EvcProfileMain))
        .with_entry(T::OpenH264, full(P::H264Baseline, P::H264MultiviewHigh))
        .with_entry(T::Vvdec, full(P::VvcProfileMain10, P::VvcProfileMain10))
        .with_entry(T::Theora, full(P::TheoraAny, P::TheoraAny))
        .with_entry(T::Mjpeg, full(P::MjpegAny, P::MjpegAny))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::VideoCodec;
    use crate::codec::VideoCodecProfile as P;
    use crate::config::{level_8bit_420, AlphaMode, VideoTransformation};
    use crate::geometry::Rect;

    fn config(
        codec: VideoCodec,
        profile: VideoCodecProfile,
        width: u32,
        height: u32,
    ) -> VideoDecoderConfig {
        VideoDecoderConfig::new(
            codec,
            profile,
            level_8bit_420(),
            AlphaMode::IsOpaque,
            crate::config::bt709_color_space(),
            VideoTransformation::None,
            Size::new(width, height),
            Rect::new(0, 0, width, height),
            Size::new(width, height),
            Vec::new(),
        )
    }

    #[test]
    fn profile_range_is_inclusive_at_both_ends() {
        let supported = SupportedDecoderConfig::unconstrained(P::H264Baseline, P::H264High);
        assert!(supported.matches(&config(VideoCodec::H264, P::H264Baseline, 64, 64)));
        assert!(supported.matches(&config(VideoCodec::H264, P::H264High, 64, 64)));
        assert!(!supported.matches(&config(VideoCodec::H264, P::H264High10, 64, 64)));
    }

    #[test]
    fn unknown_profile_is_not_matched_by_a_valid_range() {
        let supported = SupportedDecoderConfig::unconstrained(P::VP8Any, P::VP8Any);
        assert!(!supported.matches(&config(VideoCodec::H264, P::Unknown, 64, 64)));
    }

    #[test]
    fn coded_size_is_inclusive_and_checked_per_component() {
        let supported = SupportedDecoderConfig::new(
            P::VP8Any,
            P::VP8Any,
            Size::new(16, 16),
            Size::new(1920, 1080),
            true,
            false,
        );
        assert!(supported.matches(&config(VideoCodec::VP8, P::VP8Any, 16, 16)));
        assert!(supported.matches(&config(VideoCodec::VP8, P::VP8Any, 1920, 1080)));
        assert!(!supported.matches(&config(VideoCodec::VP8, P::VP8Any, 15, 1080)));
        assert!(!supported.matches(&config(VideoCodec::VP8, P::VP8Any, 1920, 1081)));
    }

    #[test]
    fn encryption_flags_are_honored() {
        let mut clear_only = SupportedDecoderConfig::unconstrained(P::VP8Any, P::VP8Any);
        clear_only.allow_encrypted = false;
        let mut encrypted = config(VideoCodec::VP8, P::VP8Any, 64, 64);
        encrypted.set_is_encrypted(true);
        assert!(!clear_only.matches(&encrypted));

        let mut encrypted_only = SupportedDecoderConfig::unconstrained(P::VP8Any, P::VP8Any);
        encrypted_only.require_encrypted = true;
        assert!(!encrypted_only.matches(&config(VideoCodec::VP8, P::VP8Any, 64, 64)));
        assert!(encrypted_only.matches(&encrypted));
    }

    #[test]
    fn is_valid_rejects_malformed_ranges() {
        assert!(SupportedDecoderConfig::unconstrained(P::VP8Any, P::VP8Any).is_valid());
        assert!(!SupportedDecoderConfig::default().is_valid());

        let empty_size = SupportedDecoderConfig::new(
            P::VP8Any,
            P::VP8Any,
            Size::new(0, 1),
            Size::new(100, 100),
            true,
            false,
        );
        assert!(!empty_size.is_valid());

        let inverted = SupportedDecoderConfig::new(
            P::H264High,
            P::H264Baseline,
            Size::new(1, 1),
            Size::new(100, 100),
            true,
            false,
        );
        assert!(!inverted.is_valid());

        let unknown_min = SupportedDecoderConfig::unconstrained(P::Unknown, P::H264High);
        assert!(!unknown_min.is_valid());

        let impossible_encryption = SupportedDecoderConfig::new(
            P::VP8Any,
            P::VP8Any,
            Size::new(1, 1),
            Size::new(100, 100),
            false,
            true,
        );
        assert!(!impossible_encryption.is_valid());
    }

    #[test]
    fn is_config_supported_checks_any_entry() {
        let configs = vec![
            SupportedDecoderConfig::unconstrained(P::VP9Profile0, P::VP9Profile3),
            SupportedDecoderConfig::unconstrained(P::H264Baseline, P::H264High),
        ];
        assert!(is_config_supported(
            &configs,
            &config(VideoCodec::H264, P::H264Main, 64, 64)
        ));
        assert!(is_config_supported(
            &configs,
            &config(VideoCodec::VP9, P::VP9Profile2, 64, 64)
        ));
        assert!(!is_config_supported(
            &configs,
            &config(VideoCodec::AV1, P::AV1ProfileMain, 64, 64)
        ));
        assert!(!is_config_supported(
            &[],
            &config(VideoCodec::H264, P::H264Main, 64, 64)
        ));
    }

    #[test]
    fn table_distinguishes_unknown_from_unsupported() {
        let table = CapabilityTable::new().with_entry(
            VideoDecoderType::Vpx,
            vec![SupportedDecoderConfig::unconstrained(P::VP8Any, P::VP8Any)],
        );
        assert_eq!(table.len(), 1);
        assert_eq!(
            table.supports(
                VideoDecoderType::Vpx,
                &config(VideoCodec::VP8, P::VP8Any, 64, 64)
            ),
            Some(true)
        );
        assert_eq!(
            table.supports(
                VideoDecoderType::Vpx,
                &config(VideoCodec::VP9, P::VP9Profile0, 64, 64)
            ),
            Some(false)
        );
        assert_eq!(
            table.supports(
                VideoDecoderType::Dav1d,
                &config(VideoCodec::AV1, P::AV1ProfileMain, 64, 64)
            ),
            None
        );
    }

    #[test]
    fn software_table_entries_are_all_valid_and_profile_aware() {
        let table = software_decoder_capabilities();
        for (_, configs) in &table.entries {
            for entry in configs {
                assert!(entry.is_valid(), "invalid entry: {entry:?}");
            }
        }
        assert_eq!(
            table.supports(
                VideoDecoderType::OpenH264,
                &config(VideoCodec::H264, P::H264High, 64, 64)
            ),
            Some(true)
        );
        assert_eq!(
            table.supports(
                VideoDecoderType::OpenH264,
                &config(VideoCodec::VP9, P::VP9Profile0, 64, 64)
            ),
            Some(false)
        );
        // VPX 后端同时登记 VP8 / VP9 两段区间。
        assert_eq!(
            table.supports(
                VideoDecoderType::Vpx,
                &config(VideoCodec::VP9, P::VP9Profile3, 64, 64)
            ),
            Some(true)
        );
    }

    struct FakeDecoder(VideoDecoderType);

    impl crate::decoder::VideoDecoder for FakeDecoder {
        fn initialize(
            &mut self,
            _config: &VideoDecoderConfig,
            _low_delay: bool,
        ) -> crate::status::DecoderStatus {
            crate::status::ok()
        }

        fn decode(
            &mut self,
            _buffer: &crate::buffer::DecoderBuffer,
        ) -> Result<Vec<crate::frame::VideoFrame>, crate::status::DecoderStatus> {
            Ok(Vec::new())
        }

        fn reset(&mut self) {}

        fn decoder_type(&self) -> VideoDecoderType {
            self.0
        }
    }

    #[test]
    fn capability_table_drives_selector_filtering() {
        use crate::selector::DecoderSelector;

        let table = software_decoder_capabilities();
        let vp9_config = config(VideoCodec::VP9, P::VP9Profile0, 64, 64);
        let mut selector = DecoderSelector::new(vec![
            Box::new(FakeDecoder(VideoDecoderType::OpenH264)),
            Box::new(FakeDecoder(VideoDecoderType::Vpx)),
        ])
        .with_capability_filter(
            move |kind: VideoDecoderType, config: &VideoDecoderConfig| {
                table.supports(kind, config).unwrap_or(true)
            },
        );

        selector.filter_and_sort(&vp9_config);
        assert_eq!(selector.len(), 1, "OpenH264 must be filtered out for VP9");
        let selected = selector.select(&vp9_config, false).expect("VPX decoder");
        assert_eq!(selected.decoder_type(), VideoDecoderType::Vpx);
    }
}

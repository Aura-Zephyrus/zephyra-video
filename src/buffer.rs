//! 送进解码器的一帧码流。
//!
//! 对应 Chromium `media/base/decoder_buffer.h`。时间戳用**微秒**（`i64`），
//! 与 `base::TimeDelta` 的内部单位一致；用 `i64` 而不是 `f64` 是因为时间戳
//! 要能精确比较与去重，而浮点相等是这类代码最常见的坑。
//!
//! WP2 在本文件补上两块纯数据：
//! - [`DecoderBuffer::memory_usage()`]：对应 `DecoderBuffer::GetMemoryUsage()`，
//!   只统计**堆上存在**的字节（码流数据 + 侧数据里的变长字段），与
//!   `decoder_buffer_queue` 的记账口径一致；
//! - [`DecoderBufferSideData`]：`DecoderBufferSideData::DiscardPadding` 与
//!   `next_config` 的最小 Rust 模型，对应 `media/base/decoder_buffer_side_data.h`。

use crate::config::VideoDecoderConfig;

/// 解码后应从帧的首尾丢弃的时长（微秒）。
///
/// 对应 `DecoderBufferSideData::DiscardPadding`（Chromium 里是
/// `std::pair<base::TimeDelta, base::TimeDelta>`）。首端为 `kNoTimestamp`
/// 语义时表示整帧丢弃 —— 本 crate 用 `buffer_queue::NO_TIMESTAMP`
/// 的同一哨兵值表达，但 buffer.rs 本身不依赖队列模块。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DiscardPadding {
    pub discard_before: i64,
    pub discard_after: i64,
}

/// 流结束缓冲携带的「下一份配置」。
///
/// 对应 `DecoderBufferSideData::next_config`。`Same` 表示普通 EOS，
/// `Changed` 表示配置变更点（解码器可据此提前做重分配决策）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NextConfig {
    Same,
    Changed(VideoDecoderConfig),
}

/// 结构化侧数据的最小模型。
///
/// 只保留与解码/记账真正相关的四个字段；Chromium 里的 `hdr_metadata`、
/// `secure_handle`、`decrypt_config` 属于本仓刻意不迁移的边界（HDR、CDM）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DecoderBufferSideData {
    pub discard_padding: Option<DiscardPadding>,
    pub next_config: Option<NextConfig>,
    /// VP9 空间层索引（对应 `spatial_layers`）。
    pub spatial_layers: Vec<u32>,
    /// VP9 alpha 平面的字节数（对应 `alpha_data`）。
    pub alpha_data: Vec<u8>,
}

impl DecoderBufferSideData {
    /// 侧数据的堆内存占用（字节）。
    ///
    /// 与 Chromium `GetMemoryUsage()` 的口径一致：`discard_padding` 与
    /// `next_config` 的枚举标签是内联值，不计；变长的
    /// `spatial_layers` / `alpha_data` 按实际容量计入；`Changed` 变体额外
    /// 计入配置对象本身及其 `extra_data`。
    pub fn memory_usage(&self) -> usize {
        self.spatial_layers.len() * std::mem::size_of::<u32>()
            + self.alpha_data.len()
            + match &self.next_config {
                Some(NextConfig::Changed(config)) => {
                    std::mem::size_of::<VideoDecoderConfig>() + config.extra_data().len()
                }
                _ => 0,
            }
    }
}

/// 一个待解码的码流单元（通常是**一个访问单元**）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecoderBuffer {
    data: Vec<u8>,
    timestamp: i64,
    duration: i64,
    is_key_frame: bool,
    is_end_of_stream: bool,
    discontinuity: bool,
    /// 该单元在原始码流中的字节偏移（用于日志与回溯）。
    offset: u64,
    /// 结构化侧数据。默认 `None`：绝大多数缓冲没有它，不该为每个缓冲付堆分配。
    side_data: Option<DecoderBufferSideData>,
}

impl DecoderBuffer {
    /// 新建一个普通码流单元。
    pub fn new(data: Vec<u8>, timestamp: i64, duration: i64) -> Self {
        Self {
            data,
            timestamp,
            duration,
            is_key_frame: false,
            is_end_of_stream: false,
            discontinuity: false,
            offset: 0,
            side_data: None,
        }
    }

    /// 新建一个**关键帧**单元（I 帧 / IDR）。
    pub fn key_frame(data: Vec<u8>, timestamp: i64, duration: i64) -> Self {
        Self {
            data,
            timestamp,
            duration,
            is_key_frame: true,
            is_end_of_stream: false,
            discontinuity: false,
            offset: 0,
            side_data: None,
        }
    }

    /// 新建一个**流结束**单元。
    ///
    /// 它没有数据，作用是让解码器把队列里剩下的帧全部吐出来（flush）。
    /// 对应 Chromium `DecoderBuffer::is_end_of_stream()`。
    pub fn end_of_stream(timestamp: i64) -> Self {
        Self {
            data: Vec::new(),
            timestamp,
            duration: 0,
            is_key_frame: false,
            is_end_of_stream: true,
            discontinuity: false,
            offset: 0,
            side_data: None,
        }
    }

    /// 新建一个**配置变更点**的流结束缓冲。
    ///
    /// 对应 Chromium `DecoderBuffer::CreateEOSBuffer(next_config)`：解码器
    /// 可以提前知道即将切换配置，从而优化重分配与 flush。
    pub fn end_of_stream_with_next_config(timestamp: i64, config: VideoDecoderConfig) -> Self {
        let mut buffer = Self::end_of_stream(timestamp);
        buffer.side_data = Some(DecoderBufferSideData {
            next_config: Some(NextConfig::Changed(config)),
            ..DecoderBufferSideData::default()
        });
        buffer
    }

    pub fn data(&self) -> &[u8] {
        &self.data
    }

    pub fn into_data(self) -> Vec<u8> {
        self.data
    }

    /// 呈现时间戳（微秒）。
    pub fn timestamp(&self) -> i64 {
        self.timestamp
    }

    pub fn set_timestamp(&mut self, timestamp: i64) {
        self.timestamp = timestamp;
    }

    /// 持续时间（微秒）。
    pub fn duration(&self) -> i64 {
        self.duration
    }

    pub fn set_duration(&mut self, duration: i64) {
        self.duration = duration;
    }

    /// 是否是关键帧。关键帧可以**独立**解码，是 seek 与错误恢复的锚点。
    pub fn is_key_frame(&self) -> bool {
        self.is_key_frame
    }

    pub fn set_is_key_frame(&mut self, is_key_frame: bool) {
        self.is_key_frame = is_key_frame;
    }

    /// 是否是流结束单元。
    pub fn is_end_of_stream(&self) -> bool {
        self.is_end_of_stream
    }

    /// 是否存在**不连续**（丢帧、时间戳跳变）。
    ///
    /// 解码器据此决定是否要重新同步。对应 Chromium 的 `discontinuity`。
    pub fn discontinuity(&self) -> bool {
        self.discontinuity
    }

    pub fn set_discontinuity(&mut self, discontinuity: bool) {
        self.discontinuity = discontinuity;
    }

    /// 在原始码流中的字节偏移。
    pub fn offset(&self) -> u64 {
        self.offset
    }

    pub fn set_offset(&mut self, offset: u64) {
        self.offset = offset;
    }

    /// 单元是否为空（没有数据且不是流结束）。
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// 侧数据（没有则为 `None`）。
    pub fn side_data(&self) -> Option<&DecoderBufferSideData> {
        self.side_data.as_ref()
    }

    /// 可写侧数据；首次访问时按默认值为其分配。
    ///
    /// 与 Chromium 的 `WritableSideData()` 同形：侧数据是可选堆对象，
    /// 只有真正要写字段的缓冲才付出分配。
    pub fn side_data_mut(&mut self) -> &mut DecoderBufferSideData {
        self.side_data
            .get_or_insert_with(DecoderBufferSideData::default)
    }

    /// 整体替换侧数据。
    pub fn set_side_data(&mut self, side_data: DecoderBufferSideData) {
        self.side_data = Some(side_data);
    }

    /// 该缓冲的丢弃填充（若有）。
    pub fn discard_padding(&self) -> Option<DiscardPadding> {
        self.side_data
            .as_ref()
            .and_then(|side_data| side_data.discard_padding)
    }

    /// 设置丢弃填充（同时确保侧数据存在）。
    pub fn set_discard_padding(&mut self, padding: DiscardPadding) {
        self.side_data_mut().discard_padding = Some(padding);
    }

    /// 该缓冲携带的下一份配置（只有配置变更 EOS 才有）。
    pub fn next_config(&self) -> Option<&VideoDecoderConfig> {
        self.side_data.as_ref().and_then(|side_data| {
            side_data.next_config.as_ref().and_then(|next| match next {
                NextConfig::Changed(config) => Some(config),
                NextConfig::Same => None,
            })
        })
    }

    /// 该缓冲占用的堆内存（字节）。
    ///
    /// = 码流数据长度 + 侧数据变长字段。这是 `buffer_queue::DecoderBufferQueue`
    /// 做内存记账的唯一口径；EOS 缓冲通常只有 0 字节数据，但配置变更 EOS
    /// 仍会为 `next_config` 计一笔。
    pub fn memory_usage(&self) -> usize {
        self.data.len()
            + self
                .side_data
                .as_ref()
                .map_or(0, DecoderBufferSideData::memory_usage)
    }
}

#[cfg(test)]
#[path = "../tests/unit/buffer_tests.rs"]
mod tests;

/// WP2 新增数据模型的内联断言（与上面的历史测试文件分开，避免改动 tests/ 所有权）。
#[cfg(test)]
mod wp2_tests {
    use super::*;
    use crate::codec::{VideoCodec, VideoCodecProfile};
    use crate::config::{level_8bit_420, AlphaMode, VideoTransformation};
    use crate::geometry::{Rect, Size};

    fn sample_config(extra_data_len: usize) -> VideoDecoderConfig {
        VideoDecoderConfig::new(
            VideoCodec::H264,
            VideoCodecProfile::H264Main,
            level_8bit_420(),
            AlphaMode::IsOpaque,
            crate::config::bt709_color_space(),
            VideoTransformation::None,
            Size::new(640, 360),
            Rect::new(0, 0, 640, 360),
            Size::new(640, 360),
            vec![0u8; extra_data_len],
        )
    }

    #[test]
    fn memory_usage_counts_only_data_by_default() {
        let buffer = DecoderBuffer::new(vec![1; 17], 0, 0);
        assert_eq!(buffer.memory_usage(), 17);
        assert!(buffer.side_data().is_none());
    }

    #[test]
    fn memory_usage_counts_side_data_variable_fields() {
        let mut buffer = DecoderBuffer::new(vec![1, 2, 3], 0, 0);
        let side_data = DecoderBufferSideData {
            discard_padding: Some(DiscardPadding {
                discard_before: 10,
                discard_after: 20,
            }),
            next_config: None,
            spatial_layers: vec![0, 1, 2],
            alpha_data: vec![9; 5],
        };
        buffer.set_side_data(side_data);
        assert_eq!(buffer.memory_usage(), 3 + 3 * 4 + 5);
        assert_eq!(
            buffer.discard_padding(),
            Some(DiscardPadding {
                discard_before: 10,
                discard_after: 20,
            })
        );
    }

    #[test]
    fn side_data_mut_lazily_allocates_and_preserves_fields() {
        let mut buffer = DecoderBuffer::new(vec![7], 0, 0);
        buffer.side_data_mut().spatial_layers.push(3);
        buffer.side_data_mut().alpha_data.extend_from_slice(&[1, 2]);
        assert_eq!(buffer.side_data().unwrap().spatial_layers, vec![3]);
        assert_eq!(buffer.side_data().unwrap().alpha_data, vec![1, 2]);
        assert_eq!(buffer.memory_usage(), 1 + 4 + 2);
    }

    #[test]
    fn end_of_stream_carries_next_config() {
        let buffer = DecoderBuffer::end_of_stream_with_next_config(99, sample_config(6));
        assert!(buffer.is_end_of_stream());
        let config = buffer.next_config().expect("next config must be present");
        assert_eq!(config.coded_size(), Size::new(640, 360));
        assert_eq!(config.extra_data().len(), 6);
        assert!(buffer.memory_usage() >= std::mem::size_of::<VideoDecoderConfig>() + 6);
    }

    #[test]
    fn plain_end_of_stream_has_no_next_config() {
        let buffer = DecoderBuffer::end_of_stream(1);
        assert!(buffer.next_config().is_none());
        assert_eq!(buffer.memory_usage(), 0);
    }
}

//! 内存预算表、字节算术与驱逐候选（只读表 + 纯函数）。
//!
//! 对应 Chromium：
//!
//! | 本模块 | Chromium |
//! |---|---|
//! | [`MemoryBudget`] / [`MemoryTier`] | `media/base/demuxer_memory_limit.h:35-63` 与 `demuxer_memory_limit_default.cc:11-29` |
//! | [`buffer_memory_usage`] / [`add_bytes`] | `media/base/decoder_buffer.cc:300-324` 的 `GetMemoryUsage()` 与 `decoder_buffer_queue.cc:24,57-59` 的加减账 |
//! | [`STALE_FRAME_LIMIT_SECS`] / [`eviction_candidates`] | `media/base/frame_buffer_pool.h:77` 的 `kStaleFrameLimitSecs` 与 `.cc` 的 `IsUsedLocked` / `EraseUnusedResourcesLocked` |
//!
//! 这里是**纯数据**：不读 `SysInfo::IsLowEndDevice()`、不分配缓冲、不碰文件系统。
//! 档位由调用方选择；"非常低"档对应 Chromium 的 512MiB Android Go 特例，
//! 但本 crate 是平台中立的，只在显式选中 `VeryLow` 时才生效。

/// 1 MiB（Chromium `base::MiB(n)` 的字节数）。
pub const MIB: u64 = 1_048_576;

/// 默认音频上限：12MiB（`demuxer_memory_limit.h:35-39`）。
pub const AUDIO_LIMIT_DEFAULT: u64 = 12 * MIB;
/// 中等音频上限：5MiB（`:40-41`）。
pub const AUDIO_LIMIT_MEDIUM: u64 = 5 * MIB;
/// 低档音频上限：2MiB（`:42-43`）。
pub const AUDIO_LIMIT_LOW: u64 = 2 * MIB;
/// 极低档音频上限：1MiB（Android Go，`:55-60`）。
pub const AUDIO_LIMIT_VERY_LOW: u64 = MIB;

/// 默认视频上限：150MiB（`demuxer_memory_limit.h:45-49`）。
pub const VIDEO_LIMIT_DEFAULT: u64 = 150 * MIB;
/// 中等视频上限：80MiB（`:50-51`）。
pub const VIDEO_LIMIT_MEDIUM: u64 = 80 * MIB;
/// 低档视频上限：30MiB（`:52-53`）。
pub const VIDEO_LIMIT_LOW: u64 = 30 * MIB;
/// 极低档视频上限：15MiB（Android Go，`:55-62`）。
pub const VIDEO_LIMIT_VERY_LOW: u64 = 15 * MIB;

/// 预算档位。对应 Chromium 依据设备能力选择的 default / medium / low /
/// very-low 四组常量；本 crate 让调用方显式传入，不探测设备。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum MemoryTier {
    #[default]
    Default,
    Medium,
    Low,
    VeryLow,
}

/// 预算适用的流类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StreamKind {
    Audio,
    Video,
}

/// 一条只读预算表：档位 + 由档位查表得到的音频 / 视频字节上限。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MemoryBudget {
    tier: MemoryTier,
    audio_limit: u64,
    video_limit: u64,
}

impl MemoryBudget {
    /// 按档位查表构造预算。
    pub const fn new(tier: MemoryTier) -> Self {
        let (audio_limit, video_limit) = match tier {
            MemoryTier::Default => (AUDIO_LIMIT_DEFAULT, VIDEO_LIMIT_DEFAULT),
            MemoryTier::Medium => (AUDIO_LIMIT_MEDIUM, VIDEO_LIMIT_MEDIUM),
            MemoryTier::Low => (AUDIO_LIMIT_LOW, VIDEO_LIMIT_LOW),
            MemoryTier::VeryLow => (AUDIO_LIMIT_VERY_LOW, VIDEO_LIMIT_VERY_LOW),
        };
        Self {
            tier,
            audio_limit,
            video_limit,
        }
    }

    pub const fn tier(&self) -> MemoryTier {
        self.tier
    }

    pub const fn audio_limit(&self) -> u64 {
        self.audio_limit
    }

    pub const fn video_limit(&self) -> u64 {
        self.video_limit
    }

    /// 音频 + 视频总上限（对应 `demuxer_memory_limit_default.cc:26-29`）。
    pub const fn total_limit(&self) -> u64 {
        self.audio_limit + self.video_limit
    }

    /// 查某类流的字节上限。
    pub const fn limit(&self, kind: StreamKind) -> u64 {
        match kind {
            StreamKind::Audio => self.audio_limit,
            StreamKind::Video => self.video_limit,
        }
    }

    /// 剩余额度；已经超支时返回 0（饱和，不回绕）。
    pub const fn remaining(&self, kind: StreamKind, used: u64) -> u64 {
        self.limit(kind).saturating_sub(used)
    }

    pub const fn remaining_video(&self, used: u64) -> u64 {
        self.remaining(StreamKind::Video, used)
    }

    pub const fn remaining_audio(&self, used: u64) -> u64 {
        self.remaining(StreamKind::Audio, used)
    }

    /// 耗尽判定是**闭区间边界**：`used == limit` 即为耗尽。
    pub const fn is_exhausted(&self, kind: StreamKind, used: u64) -> bool {
        used >= self.limit(kind)
    }

    pub const fn is_video_exhausted(&self, used: u64) -> bool {
        self.is_exhausted(StreamKind::Video, used)
    }

    pub const fn is_audio_exhausted(&self, used: u64) -> bool {
        self.is_exhausted(StreamKind::Audio, used)
    }

    /// 新增 `additional` 字节后是否仍在预算内；用减法避免 `used + additional`
    /// 在 `u64` 上溢出。
    pub const fn can_fit(&self, kind: StreamKind, used: u64, additional: u64) -> bool {
        let limit = self.limit(kind);
        used <= limit && additional <= limit - used
    }

    pub const fn can_fit_video(&self, used: u64, additional: u64) -> bool {
        self.can_fit(StreamKind::Video, used, additional)
    }

    pub const fn can_fit_audio(&self, used: u64, additional: u64) -> bool {
        self.can_fit(StreamKind::Audio, used, additional)
    }

    /// 超出预算的字节数；未超支时为 0。可作为驱逐压力的纯函数度量。
    pub const fn over_budget_by(&self, kind: StreamKind, used: u64) -> u64 {
        used.saturating_sub(self.limit(kind))
    }
}

impl Default for MemoryBudget {
    fn default() -> Self {
        Self::new(MemoryTier::Default)
    }
}

/// 字节加法；溢出返回 `None`（对应队列 push 时的 `memory_usage_ += size`）。
pub const fn add_bytes(current: u64, delta: u64) -> Option<u64> {
    current.checked_add(delta)
}

/// 字节减法；`delta > current` 返回 `None`（对应 pop 时的扣减，绝不允许下溢）。
pub const fn sub_bytes(current: u64, delta: u64) -> Option<u64> {
    current.checked_sub(delta)
}

/// 数据 + 侧数据的内存占用。
///
/// Chromium 的 `DecoderBuffer::GetMemoryUsage()` 还会加上 `sizeof(DecoderBuffer)`
/// 与解密配置容量；这里只做可移植的字节求和，调用方（WP2 的 `buffer.rs`）
/// 自己加它的结构体记账项。
pub const fn buffer_memory_usage(data_bytes: u64, side_data_bytes: u64) -> Option<u64> {
    add_bytes(data_bytes, side_data_bytes)
}

/// `FrameBufferPool::kStaleFrameLimitSecs`（`frame_buffer_pool.h:77`）。
pub const STALE_FRAME_LIMIT_SECS: u64 = 10;

const MICROS_PER_SECOND: i64 = 1_000_000;

/// 同上，换算成微秒；供注入单调时钟的测试比较。
pub const STALE_FRAME_LIMIT_MICROS: i64 = STALE_FRAME_LIMIT_SECS as i64 * MICROS_PER_SECOND;

/// 一个可被驱逐的资源条目。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EvictionCandidate {
    /// 条目标识（例如池内部 id）。
    pub id: u64,
    /// 最后一次使用时的单调时钟读数（微秒）。
    pub last_used_micros: i64,
    /// 是否仍被借用。`FrameBufferPool` 的 `held_by_library` / `held_by_frame`
    /// 任一非零即视为借用中 —— 借用中的条目绝不驱逐。
    pub borrowed: bool,
}

/// 判断某次使用是否已经陈旧：`now - last_used >= max_age`。
///
/// 时钟回退（负数差值）不算陈旧；`max_age <= 0` 表示禁用基于年龄的驱逐。
pub const fn is_stale(last_used_micros: i64, now_micros: i64, max_age_micros: i64) -> bool {
    if max_age_micros <= 0 {
        return false;
    }
    let age = now_micros.saturating_sub(last_used_micros);
    age >= max_age_micros
}

/// 单条判断：未借用且已陈旧。
pub const fn is_eviction_candidate(
    entry: &EvictionCandidate,
    now_micros: i64,
    max_age_micros: i64,
) -> bool {
    !entry.borrowed && is_stale(entry.last_used_micros, now_micros, max_age_micros)
}

/// 按注入的"当前时间"筛出所有驱逐候选的 id，保持输入顺序（确定性）。
pub fn eviction_candidates(
    entries: &[EvictionCandidate],
    now_micros: i64,
    max_age_micros: i64,
) -> Vec<u64> {
    entries
        .iter()
        .filter(|entry| is_eviction_candidate(entry, now_micros, max_age_micros))
        .map(|entry| entry.id)
        .collect()
}

/// 用 Chromium 默认的 10 秒陈旧阈值筛选驱逐候选。
pub fn stale_eviction_candidates(entries: &[EvictionCandidate], now_micros: i64) -> Vec<u64> {
    eviction_candidates(entries, now_micros, STALE_FRAME_LIMIT_MICROS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: u64, last_used_micros: i64, borrowed: bool) -> EvictionCandidate {
        EvictionCandidate {
            id,
            last_used_micros,
            borrowed,
        }
    }

    #[test]
    fn table_matches_chromium_default_limits() {
        let budget = MemoryBudget::new(MemoryTier::Default);
        assert_eq!(budget.video_limit(), 150 * MIB);
        assert_eq!(budget.audio_limit(), 12 * MIB);
        assert_eq!(budget.total_limit(), 162 * MIB);
        assert_eq!(budget, MemoryBudget::default());
        assert_eq!(MemoryTier::default(), MemoryTier::Default);
    }

    #[test]
    fn table_matches_chromium_medium_and_low_limits() {
        let medium = MemoryBudget::new(MemoryTier::Medium);
        assert_eq!(medium.video_limit(), 80 * MIB);
        assert_eq!(medium.audio_limit(), 5 * MIB);
        let low = MemoryBudget::new(MemoryTier::Low);
        assert_eq!(low.video_limit(), 30 * MIB);
        assert_eq!(low.audio_limit(), 2 * MIB);
    }

    #[test]
    fn very_low_tier_matches_android_go_limits() {
        let budget = MemoryBudget::new(MemoryTier::VeryLow);
        assert_eq!(budget.video_limit(), 15 * MIB);
        assert_eq!(budget.audio_limit(), MIB);
        assert_eq!(budget.tier(), MemoryTier::VeryLow);
    }

    #[test]
    fn limit_lookup_by_stream_kind() {
        let budget = MemoryBudget::new(MemoryTier::Low);
        assert_eq!(budget.limit(StreamKind::Video), 30 * MIB);
        assert_eq!(budget.limit(StreamKind::Audio), 2 * MIB);
    }

    #[test]
    fn remaining_saturates_at_zero() {
        let budget = MemoryBudget::new(MemoryTier::Low);
        assert_eq!(budget.remaining_video(10 * MIB), 20 * MIB);
        assert_eq!(budget.remaining_video(30 * MIB), 0);
        assert_eq!(budget.remaining_video(u64::MAX), 0);
        assert_eq!(budget.remaining_audio(MIB), MIB);
    }

    #[test]
    fn exhaustion_boundary_is_inclusive() {
        let budget = MemoryBudget::new(MemoryTier::Medium);
        assert!(!budget.is_video_exhausted(80 * MIB - 1));
        assert!(budget.is_video_exhausted(80 * MIB));
        assert!(budget.is_video_exhausted(u64::MAX));
        assert!(!budget.is_audio_exhausted(4 * MIB));
        assert!(budget.is_audio_exhausted(5 * MIB));
    }

    #[test]
    fn can_fit_respects_boundary_and_overflow() {
        let budget = MemoryBudget::new(MemoryTier::Low);
        assert!(budget.can_fit_video(20 * MIB, 10 * MIB));
        assert!(!budget.can_fit_video(20 * MIB, 10 * MIB + 1));
        assert!(!budget.can_fit_video(u64::MAX, 1));
        assert!(!budget.can_fit_video(31 * MIB, 0));
        assert!(budget.can_fit_audio(MIB, MIB));
    }

    #[test]
    fn over_budget_by_is_zero_under_limit() {
        let budget = MemoryBudget::new(MemoryTier::VeryLow);
        assert_eq!(budget.over_budget_by(StreamKind::Video, 15 * MIB), 0);
        assert_eq!(budget.over_budget_by(StreamKind::Video, 15 * MIB + 7), 7);
    }

    #[test]
    fn byte_add_and_sub_are_checked() {
        assert_eq!(add_bytes(10, 5), Some(15));
        assert_eq!(add_bytes(u64::MAX, 1), None);
        assert_eq!(sub_bytes(10, 5), Some(5));
        assert_eq!(sub_bytes(5, 10), None);
    }

    #[test]
    fn buffer_memory_usage_sums_data_and_side_data() {
        assert_eq!(buffer_memory_usage(100, 20), Some(120));
        assert_eq!(buffer_memory_usage(u64::MAX, 1), None);
    }

    #[test]
    fn stale_threshold_is_ten_seconds() {
        assert_eq!(STALE_FRAME_LIMIT_SECS, 10);
        assert_eq!(STALE_FRAME_LIMIT_MICROS, 10_000_000);
        assert!(!is_stale(
            0,
            STALE_FRAME_LIMIT_MICROS - 1,
            STALE_FRAME_LIMIT_MICROS
        ));
        assert!(is_stale(
            0,
            STALE_FRAME_LIMIT_MICROS,
            STALE_FRAME_LIMIT_MICROS
        ));
    }

    #[test]
    fn borrowed_entry_is_never_an_eviction_candidate() {
        let borrowed = entry(1, 0, true);
        assert!(!is_eviction_candidate(
            &borrowed,
            1_000_000,
            STALE_FRAME_LIMIT_MICROS
        ));
    }

    #[test]
    fn clock_rollback_and_disabled_age_are_not_stale() {
        assert!(!is_stale(1_000, 500, STALE_FRAME_LIMIT_MICROS));
        assert!(!is_stale(0, i64::MAX, 0));
        assert!(!is_stale(0, i64::MAX, -1));
    }

    #[test]
    fn eviction_candidates_keep_input_order_and_filter_borrowed() {
        let entries = [
            entry(7, 0, false),
            entry(3, 5_000_000, true),
            entry(9, 0, false),
            entry(4, 9_999_999, false),
        ];
        assert_eq!(
            eviction_candidates(&entries, 10_000_000, STALE_FRAME_LIMIT_MICROS),
            vec![7, 9]
        );
    }

    #[test]
    fn stale_eviction_candidates_uses_default_ten_seconds() {
        let entries = [entry(1, 0, false), entry(2, 9_000_000, false)];
        assert_eq!(stale_eviction_candidates(&entries, 10_000_000), vec![1]);
    }

    #[test]
    fn eviction_candidates_empty_when_nothing_stale() {
        let entries = [entry(1, 10_000_000, false)];
        assert!(stale_eviction_candidates(&entries, 0).is_empty());
    }
}

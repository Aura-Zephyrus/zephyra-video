//! 时间基、时间戳数学与插值原语。
//!
//! 对应 Chromium 的以下文件（纯数学部分，不碰定时器 / 系统时钟）：
//!
//! | 本模块 | Chromium |
//! |---|---|
//! | [`NO_TIMESTAMP`] / [`INFINITE_DURATION`] | `media/base/timestamp_constants.h:12-16` |
//! | [`TimeBase`] / [`rescale`] | `media/ffmpeg/ffmpeg_common.cc:120-131` 的 `ConvertFromTimeBase` / `ConvertToTimeBase`（底层 `av_rescale_q`） |
//! | [`OrderedTimestampTracker`] | `media/base/decoder_buffer_queue.cc:20-46,78-85` 的 in-order 子集与 `Duration()` |
//! | [`Interpolator`] | `media/base/time_delta_interpolator.{h,cc}`（`.cc:66-78` 是插值核心） |
//!
//! 全部用 `i64` 微秒表示时间：时间戳要能精确比较与去重，浮点相等是这类代码
//! 最常见的坑。时钟通过 [`TickClock`] trait 注入；默认构建不读系统时间。
//! 溢出按 **饱和**（`i64::MIN`/`i64::MAX`）处理，绝不静默回绕。

/// 无效 / 缺失时间戳。对应 Chromium `kNoTimestamp = base::TimeDelta::Min()`。
pub const NO_TIMESTAMP: i64 = i64::MIN;

/// 无限流时长。对应 Chromium `kInfiniteDuration = base::TimeDelta::Max()`。
pub const INFINITE_DURATION: i64 = i64::MAX;

/// 每秒微秒数（`base::Time::kMicrosecondsPerSecond`）。
pub const MICROS_PER_SECOND: i64 = 1_000_000;

/// 有理数时间基：一"滴答"等于 `num / den` 秒（FFmpeg `AVRational` 的形状）。
///
/// `den` 必须为正；`num` 也要求为正（只表示正长度的时间单位，避免 rescale
/// 的符号规则变得难以推理）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TimeBase {
    num: i32,
    den: i32,
}

impl TimeBase {
    /// 微秒时间基 `{1, 1_000_000}`，即 `ffmpeg_common.cc:120` 的 `kMicrosBase`。
    pub const MICROS: Self = Self {
        num: 1,
        den: MICROS_PER_SECOND as i32,
    };

    /// 构造时间基；分子 / 分母非正时返回 `None`。
    pub const fn new(num: i32, den: i32) -> Option<Self> {
        if num <= 0 || den <= 0 {
            None
        } else {
            Some(Self { num, den })
        }
    }

    pub const fn num(&self) -> i32 {
        self.num
    }

    pub const fn den(&self) -> i32 {
        self.den
    }

    /// 该时间基的 ticks → 微秒（对应 `ConvertFromTimeBase`）。
    pub const fn to_micros(&self, ticks: i64) -> i64 {
        rescale_timestamp(ticks, *self, Self::MICROS)
    }

    /// 微秒 → 该时间基的 ticks（对应 `ConvertToTimeBase`）。
    pub const fn from_micros(&self, micros: i64) -> i64 {
        rescale_timestamp(micros, Self::MICROS, *self)
    }
}

/// 把 `n / d` 四舍五入到最近整数，**恰好一半时远离零**（`av_rescale` 的
/// `AV_ROUND_NEAR_INF` 规则）。前置条件 `d > 0`。
const fn round_div_half_away(n: i128, d: i128) -> i128 {
    let half = d / 2;
    if n >= 0 {
        (n + half) / d
    } else {
        -((-n + half) / d)
    }
}

/// 有理数时间基之间的纯整数换算：`value` 从 `from` 换到 `to`。
///
/// 计算 `value * (from.num / from.den) / (to.num / to.den)`，用 `i128` 做中间
/// 运算，按 `AV_ROUND_NEAR_INF` 取整，最后饱和到 `i64` 范围。等价于
/// `av_rescale_q(value, from, to)` 的可移植纯 Rust 实现。
pub const fn rescale(value: i64, from: TimeBase, to: TimeBase) -> i64 {
    let numerator = (value as i128) * (from.num as i128) * (to.den as i128);
    let denominator = (from.den as i128) * (to.num as i128);
    let rounded = round_div_half_away(numerator, denominator);
    if rounded > i64::MAX as i128 {
        i64::MAX
    } else if rounded < i64::MIN as i128 {
        i64::MIN
    } else {
        rounded as i64
    }
}

/// 带哨兵语义的换算：[`NO_TIMESTAMP`] 与 [`INFINITE_DURATION`] 原样保留，
/// 其余值走 [`rescale`] 并饱和。
pub const fn rescale_timestamp(timestamp: i64, from: TimeBase, to: TimeBase) -> i64 {
    if timestamp == NO_TIMESTAMP || timestamp == INFINITE_DURATION {
        timestamp
    } else {
        rescale(timestamp, from, to)
    }
}

/// 把时间戳钳制到闭区间 `[lower, upper]`（前置条件 `lower <= upper`）。
pub const fn clamp_timestamp(value: i64, lower: i64, upper: i64) -> i64 {
    if value < lower {
        lower
    } else if value > upper {
        upper
    } else {
        value
    }
}

/// 两个时间戳之间的时长；`i64` 溢出时饱和而不是回绕。
pub const fn saturating_duration(start: i64, end: i64) -> i64 {
    end.saturating_sub(start)
}

/// 按时间戳递增维护一个 in-order 子集，并据此推断时长。
///
/// 对应 `DecoderBufferQueue`：`kNoTimestamp` 跳过；比当前最后一个有效时间戳
/// 更小的（乱序）也跳过；其余进入子集。Chromium 头文件写的是 "strictly
/// increasing"，但 `.cc:37` 用的是 `<`，所以**相等时间戳会被保留** —— 本实现
/// 按代码行为。`Duration()` 只在子集至少有 2 项时取 `last - first`。
///
/// 这是 WP2 `DecoderBufferQueue` 可直接复用的纯逻辑内核。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrderedTimestampTracker {
    first: i64,
    last: i64,
    count: usize,
}

impl OrderedTimestampTracker {
    pub const fn new() -> Self {
        Self {
            first: NO_TIMESTAMP,
            last: NO_TIMESTAMP,
            count: 0,
        }
    }

    /// 记录一个时间戳；返回它是否进入了 in-order 子集。
    pub fn push(&mut self, timestamp: i64) -> bool {
        if timestamp == NO_TIMESTAMP {
            return false;
        }
        if self.count == 0 {
            self.first = timestamp;
            self.last = timestamp;
            self.count = 1;
            return true;
        }
        if timestamp < self.last {
            return false;
        }
        self.last = timestamp;
        self.count += 1;
        true
    }

    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub const fn in_order_count(&self) -> usize {
        self.count
    }

    pub const fn first_timestamp(&self) -> i64 {
        self.first
    }

    pub const fn last_timestamp(&self) -> i64 {
        self.last
    }

    /// 子集不足 2 项时为 0；否则为 `last - first`（饱和）。
    pub const fn duration(&self) -> i64 {
        if self.count < 2 {
            0
        } else {
            saturating_duration(self.first, self.last)
        }
    }

    pub fn clear(&mut self) {
        *self = Self::new();
    }
}

impl Default for OrderedTimestampTracker {
    fn default() -> Self {
        Self::new()
    }
}

/// 最小单调时钟抽象：返回当前"tick"，单位是微秒。
///
/// 调用方注入实现；本模块不引用 `std::time`，默认构建不碰系统时钟。
pub trait TickClock {
    fn now_micros(&self) -> i64;
}

/// 测试 / 离线推演用的手动时钟：只在你显式推进时前进。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ManualClock {
    now_micros: i64,
}

impl ManualClock {
    pub const fn new(now_micros: i64) -> Self {
        Self { now_micros }
    }

    pub fn set(&mut self, now_micros: i64) {
        self.now_micros = now_micros;
    }

    /// 以饱和加法推进（不会回绕到负数）。
    pub fn advance(&mut self, delta_micros: i64) {
        self.now_micros = self.now_micros.saturating_add(delta_micros);
    }

    pub const fn now_micros(&self) -> i64 {
        self.now_micros
    }
}

impl TickClock for ManualClock {
    fn now_micros(&self) -> i64 {
        self.now_micros
    }
}

/// 纯插值核心：从 `lower` 出发，按 `rate` 走过 `elapsed_micros`，
/// 最后钳制到可选的上界。
///
/// 对应 `time_delta_interpolator.cc:66-78`：非有限 rate 归零（Rust 侧硬化，
/// Chromium 未定义 NaN rate 的行为）；`f64 → i64` 的 cast 截断向零并在
/// 越界时饱和；上界为 `None` 表示 `kNoTimestamp` 的"无上界"情形。
pub fn interpolate_clamped(lower: i64, upper: Option<i64>, rate: f64, elapsed_micros: i64) -> i64 {
    let rate = if rate.is_finite() { rate } else { 0.0 };
    let delta = ((elapsed_micros as f64) * rate) as i64;
    let value = lower.saturating_add(delta);
    match upper {
        Some(bound) => value.min(bound),
        None => value,
    }
}

/// 设置插值边界时的错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundsError {
    /// 收到 [`NO_TIMESTAMP`] 哨兵；它不是可用的边界。
    NoTimestamp,
    /// 上界小于下界。
    UpperBeforeLower,
}

impl std::fmt::Display for BoundsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoTimestamp => write!(f, "kNoTimestamp is not a valid bound"),
            Self::UpperBeforeLower => write!(f, "upper bound precedes lower bound"),
        }
    }
}

impl std::error::Error for BoundsError {}

/// 在两个 `TimeDelta` 之间按播放速率插值；形状对齐
/// `media/base/time_delta_interpolator.{h,cc}`。
///
/// 与 Chromium 一样**只钳制上界**：`lower_bound` 是插值起点，不是下限。
/// 时钟通过方法参数注入（等价于 Chromium 构造函数持有的 `TickClock*`），
/// 所以同一个 `Interpolator` 可以在离线测试里用 [`ManualClock`] 驱动。
///
/// 默认播放速率为 `0.0`：`ffmpeg_common` 之外的 `.cc:21` 初始化为 `0`，
/// `.h:47` 的注释也写 "The default rate is 0"（`.h:24` 的 "rate of 1.0" 与之
/// 矛盾，本实现按代码）。
#[derive(Debug, Clone, PartialEq)]
pub struct Interpolator {
    lower_bound: i64,
    upper_bound: Option<i64>,
    playback_rate: f64,
    interpolating: bool,
    reference_micros: i64,
}

impl Interpolator {
    pub const fn new() -> Self {
        Self {
            lower_bound: 0,
            upper_bound: None,
            playback_rate: 0.0,
            interpolating: false,
            reference_micros: 0,
        }
    }

    fn interpolated_at(&self, now_micros: i64) -> i64 {
        if !self.interpolating {
            return self.lower_bound;
        }
        interpolate_clamped(
            self.lower_bound,
            self.upper_bound,
            self.playback_rate,
            now_micros.saturating_sub(self.reference_micros),
        )
    }

    /// 开始插值：以当前 tick 为参考点，返回下界（对应 `StartInterpolating`）。
    pub fn start_interpolating(&mut self, clock: &dyn TickClock) -> i64 {
        self.reference_micros = clock.now_micros();
        self.interpolating = true;
        self.lower_bound
    }

    /// 停止插值：先把当前插值结果冻结为新下界（对应 `StopInterpolating`）。
    pub fn stop_interpolating(&mut self, clock: &dyn TickClock) -> i64 {
        let now = clock.now_micros();
        self.lower_bound = self.interpolated_at(now);
        self.interpolating = false;
        self.lower_bound
    }

    /// 设置播放速率；先冻结当前值，再以当前 tick 重新锚定
    /// （对应 `SetPlaybackRate`）。非有限速率归零。
    pub fn set_playback_rate(&mut self, rate: f64, clock: &dyn TickClock) {
        let now = clock.now_micros();
        self.lower_bound = self.interpolated_at(now);
        self.reference_micros = now;
        self.playback_rate = if rate.is_finite() { rate } else { 0.0 };
    }

    /// 设置插值区间与参考 tick（对应 `SetBounds`）。
    ///
    /// `lower == NO_TIMESTAMP` 报错；负值按 Chromium 的做法钳到 0；
    /// `upper == NO_TIMESTAMP` 在本实现里表示**无上界**（Chromium 的
    /// `SetBounds` 会把它钳成 0，那会让插值失去意义 —— 这是有意的差异）。
    pub fn set_bounds(
        &mut self,
        lower: i64,
        upper: i64,
        capture_time_micros: i64,
    ) -> Result<(), BoundsError> {
        if lower == NO_TIMESTAMP {
            return Err(BoundsError::NoTimestamp);
        }
        let effective_lower = lower.max(0);
        let effective_upper = if upper == NO_TIMESTAMP {
            None
        } else {
            Some(upper.max(0))
        };
        if let Some(bound) = effective_upper {
            if bound < effective_lower {
                return Err(BoundsError::UpperBeforeLower);
            }
        }
        self.lower_bound = effective_lower;
        self.upper_bound = effective_upper;
        self.reference_micros = capture_time_micros;
        Ok(())
    }

    /// 只换上界；当前插值结果变为新下界（对应 `SetUpperBound`）。
    /// `NO_TIMESTAMP` 在这里按 Chromium 的 `DCHECK` 语义视为非法。
    pub fn set_upper_bound(
        &mut self,
        upper: i64,
        clock: &dyn TickClock,
    ) -> Result<(), BoundsError> {
        if upper == NO_TIMESTAMP {
            return Err(BoundsError::NoTimestamp);
        }
        let now = clock.now_micros();
        self.lower_bound = self.interpolated_at(now);
        self.reference_micros = now;
        self.upper_bound = Some(upper.max(0));
        Ok(())
    }

    /// 当前插值结果（对应 `GetInterpolatedTime`）。
    pub fn get_interpolated_time(&self, clock: &dyn TickClock) -> i64 {
        self.interpolated_at(clock.now_micros())
    }

    pub const fn lower_bound(&self) -> i64 {
        self.lower_bound
    }

    pub const fn upper_bound(&self) -> Option<i64> {
        self.upper_bound
    }

    pub const fn playback_rate(&self) -> f64 {
        self.playback_rate
    }

    pub const fn is_interpolating(&self) -> bool {
        self.interpolating
    }

    pub const fn reference_micros(&self) -> i64 {
        self.reference_micros
    }
}

impl Default for Interpolator {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base(num: i32, den: i32) -> TimeBase {
        TimeBase::new(num, den).expect("positive rational")
    }

    #[test]
    fn time_base_rejects_non_positive_components() {
        assert_eq!(TimeBase::new(0, 1), None);
        assert_eq!(TimeBase::new(1, 0), None);
        assert_eq!(TimeBase::new(-1, 1), None);
        assert_eq!(TimeBase::new(1, -1), None);
        assert_eq!(TimeBase::MICROS, base(1, 1_000_000));
    }

    #[test]
    fn convert_from_time_base_matches_chromium_example() {
        // ffmpeg_common.h:162-165: 11025 @ {1,44100} == 0.25s.
        assert_eq!(base(1, 44_100).to_micros(11_025), 250_000);
    }

    #[test]
    fn convert_to_time_base_matches_chromium_example() {
        // ffmpeg_common.h:169-172: 0.5s @ {1,44100} == 22050.
        assert_eq!(base(1, 44_100).from_micros(500_000), 22_050);
    }

    #[test]
    fn round_trip_through_positive_time_bases() {
        for (num, den, ticks) in [
            (1, 1_000, 1_234),
            (1, 44_100, 11_025),
            (1, 90_000, 90_000),
            (1_001, 30_000, 30_000),
        ] {
            let tb = base(num, den);
            assert_eq!(tb.from_micros(tb.to_micros(ticks)), ticks, "{num}/{den}");
        }
    }

    #[test]
    fn rescale_rounds_half_away_from_zero() {
        let whole = base(1, 1);
        let half = base(2, 1);
        assert_eq!(rescale(1, whole, half), 1);
        assert_eq!(rescale(-1, whole, half), -1);
        assert_eq!(rescale(2, whole, half), 1);
        assert_eq!(rescale(-2, whole, half), -1);
        // 1/3 秒 = 333333.33µs；-2/3 秒 = -666666.67µs。
        assert_eq!(base(1, 3).to_micros(1), 333_333);
        assert_eq!(base(1, 3).to_micros(-2), -666_667);
    }

    #[test]
    fn rescale_saturates_on_overflow() {
        // 把 i64::MAX 微秒换到纳秒基会超出 i64，必须饱和而不是回绕。
        let nanos = base(1, 1_000_000_000);
        assert_eq!(nanos.from_micros(i64::MAX), i64::MAX);
        assert_eq!(nanos.from_micros(i64::MIN), i64::MIN);
    }

    #[test]
    fn rescale_preserves_timestamp_sentinels() {
        assert_eq!(base(1, 1_000).to_micros(NO_TIMESTAMP), NO_TIMESTAMP);
        assert_eq!(
            base(1, 1_000).from_micros(INFINITE_DURATION),
            INFINITE_DURATION
        );
    }

    #[test]
    fn clamp_and_duration_helpers_are_pure() {
        assert_eq!(clamp_timestamp(5, 0, 10), 5);
        assert_eq!(clamp_timestamp(-1, 0, 10), 0);
        assert_eq!(clamp_timestamp(11, 0, 10), 10);
        assert_eq!(saturating_duration(i64::MIN, i64::MAX), i64::MAX);
        assert_eq!(saturating_duration(100, 40), -60);
    }

    #[test]
    fn ordered_tracker_skips_no_timestamp() {
        let mut tracker = OrderedTimestampTracker::new();
        assert!(!tracker.push(NO_TIMESTAMP));
        assert!(tracker.is_empty());
        assert_eq!(tracker.duration(), 0);
    }

    #[test]
    fn ordered_tracker_ignores_out_of_order_timestamps() {
        let mut tracker = OrderedTimestampTracker::new();
        assert!(tracker.push(1_000));
        assert!(tracker.push(2_000));
        assert!(!tracker.push(1_500));
        assert_eq!(tracker.in_order_count(), 2);
        assert_eq!(tracker.last_timestamp(), 2_000);
        assert_eq!(tracker.duration(), 1_000);
    }

    #[test]
    fn ordered_tracker_accepts_equal_timestamps() {
        let mut tracker = OrderedTimestampTracker::new();
        assert!(tracker.push(0));
        assert!(tracker.push(0));
        assert_eq!(tracker.in_order_count(), 2);
        assert_eq!(tracker.duration(), 0);
    }

    #[test]
    fn ordered_tracker_infers_duration_from_first_and_last() {
        let mut tracker = OrderedTimestampTracker::new();
        for ts in [10, 30, 20, 50, 40] {
            tracker.push(ts);
        }
        assert_eq!(tracker.first_timestamp(), 10);
        assert_eq!(tracker.last_timestamp(), 50);
        assert_eq!(tracker.duration(), 40);
    }

    #[test]
    fn ordered_tracker_duration_uses_saturating_arithmetic() {
        let mut tracker = OrderedTimestampTracker::new();
        assert!(tracker.push(i64::MIN + 1));
        assert!(tracker.push(i64::MAX));
        assert_eq!(tracker.duration(), i64::MAX);
    }

    #[test]
    fn ordered_tracker_clear_resets_state() {
        let mut tracker = OrderedTimestampTracker::new();
        tracker.push(1);
        tracker.push(2);
        tracker.clear();
        assert_eq!(tracker, OrderedTimestampTracker::new());
        assert_eq!(tracker.duration(), 0);
    }

    #[test]
    fn manual_clock_advances_without_system_time() {
        let mut clock = ManualClock::new(100);
        clock.advance(50);
        assert_eq!(clock.now_micros(), 150);
        clock.set(-20);
        assert_eq!(clock.now_micros(), -20);
    }

    #[test]
    fn interpolate_clamped_enforces_upper_bound() {
        assert_eq!(interpolate_clamped(1_000, Some(5_000), 1.0, 10_000), 5_000);
        assert_eq!(interpolate_clamped(1_000, Some(5_000), 1.0, 500), 1_500);
        assert_eq!(interpolate_clamped(1_000, None, 1.0, 500), 1_500);
        assert_eq!(interpolate_clamped(1_000, Some(5_000), -1.0, 500), 500);
    }

    #[test]
    fn interpolate_clamped_handles_non_finite_rate() {
        assert_eq!(interpolate_clamped(7, None, f64::NAN, 100), 7);
        assert_eq!(interpolate_clamped(7, None, f64::INFINITY, 100), 7);
    }

    #[test]
    fn interpolator_defaults_match_chromium_code() {
        let it = Interpolator::new();
        assert_eq!(it.lower_bound(), 0);
        assert_eq!(it.upper_bound(), None);
        assert_eq!(it.playback_rate(), 0.0);
        assert!(!it.is_interpolating());
        assert_eq!(it.reference_micros(), 0);
        assert_eq!(it, Interpolator::default());
    }

    #[test]
    fn interpolator_returns_lower_bound_when_stopped() {
        let clock = ManualClock::new(10_000);
        let mut it = Interpolator::new();
        assert_eq!(it.set_bounds(1_000, 9_000, clock.now_micros()), Ok(()));
        assert_eq!(it.get_interpolated_time(&clock), 1_000);
        assert_eq!(it.lower_bound(), 1_000);
        assert_eq!(it.upper_bound(), Some(9_000));
    }

    #[test]
    fn interpolator_interpolates_at_playback_rate() {
        let mut clock = ManualClock::new(0);
        let mut it = Interpolator::new();
        it.set_bounds(0, 10_000, 0).expect("valid bounds");
        it.set_playback_rate(2.0, &clock);
        assert_eq!(it.start_interpolating(&clock), 0);
        clock.advance(1_000);
        assert_eq!(it.get_interpolated_time(&clock), 2_000);
    }

    #[test]
    fn interpolator_clamps_to_upper_bound() {
        let mut clock = ManualClock::new(0);
        let mut it = Interpolator::new();
        it.set_bounds(1_000, 5_000, 0).expect("valid bounds");
        it.set_playback_rate(1.0, &clock);
        it.start_interpolating(&clock);
        clock.advance(100_000);
        assert_eq!(it.get_interpolated_time(&clock), 5_000);
    }

    #[test]
    fn interpolator_set_bounds_clamps_negative_to_zero() {
        let mut it = Interpolator::new();
        it.set_bounds(-500, -100, 42).expect("valid bounds");
        assert_eq!(it.lower_bound(), 0);
        assert_eq!(it.upper_bound(), Some(0));
        assert_eq!(it.reference_micros(), 42);
    }

    #[test]
    fn interpolator_set_bounds_rejects_invalid_bounds() {
        let mut it = Interpolator::new();
        assert_eq!(
            it.set_bounds(NO_TIMESTAMP, 10, 0),
            Err(BoundsError::NoTimestamp)
        );
        assert_eq!(it.set_bounds(10, 5, 0), Err(BoundsError::UpperBeforeLower));
        assert_eq!(it.lower_bound(), 0);
    }

    #[test]
    fn interpolator_upper_sentinel_means_unbounded() {
        let mut it = Interpolator::new();
        it.set_bounds(100, NO_TIMESTAMP, 0).expect("unbounded");
        assert_eq!(it.upper_bound(), None);
    }

    #[test]
    fn interpolator_stop_freezes_current_value() {
        let mut clock = ManualClock::new(0);
        let mut it = Interpolator::new();
        it.set_bounds(0, 10_000, 0).expect("valid bounds");
        it.set_playback_rate(1.0, &clock);
        it.start_interpolating(&clock);
        clock.advance(2_000);
        assert_eq!(it.stop_interpolating(&clock), 2_000);
        assert!(!it.is_interpolating());
        clock.advance(5_000);
        assert_eq!(it.get_interpolated_time(&clock), 2_000);
    }

    #[test]
    fn interpolator_set_playback_rate_anchors_at_now() {
        let mut clock = ManualClock::new(1_000);
        let mut it = Interpolator::new();
        it.set_bounds(0, 100_000, 0).expect("valid bounds");
        it.set_playback_rate(1.0, &clock);
        it.start_interpolating(&clock);
        clock.advance(1_000);
        it.set_playback_rate(0.5, &clock); // 冻结在 1000，重新锚定
        assert_eq!(it.lower_bound(), 1_000);
        assert_eq!(it.reference_micros(), 2_000);
        clock.advance(1_000);
        assert_eq!(it.get_interpolated_time(&clock), 1_500);
    }

    #[test]
    fn interpolator_set_upper_bound_anchors_and_rejects_sentinel() {
        let mut clock = ManualClock::new(0);
        let mut it = Interpolator::new();
        it.set_bounds(0, 100, 0).expect("valid bounds");
        it.set_playback_rate(1.0, &clock);
        it.start_interpolating(&clock);
        clock.advance(10);
        assert_eq!(
            it.set_upper_bound(NO_TIMESTAMP, &clock),
            Err(BoundsError::NoTimestamp)
        );
        assert_eq!(it.set_upper_bound(50, &clock), Ok(()));
        assert_eq!(it.lower_bound(), 10);
        assert_eq!(it.upper_bound(), Some(50));
        clock.advance(1_000);
        assert_eq!(it.get_interpolated_time(&clock), 50);
    }

    #[test]
    fn interpolator_sanitizes_non_finite_rate() {
        let mut clock = ManualClock::new(0);
        let mut it = Interpolator::new();
        it.set_bounds(0, 100, 0).expect("valid bounds");
        it.start_interpolating(&clock);
        it.set_playback_rate(f64::NAN, &clock);
        assert_eq!(it.playback_rate(), 0.0);
        clock.advance(10);
        assert_eq!(it.get_interpolated_time(&clock), 0);
    }

    #[test]
    fn bounds_error_implements_display() {
        assert_eq!(
            BoundsError::UpperBeforeLower.to_string(),
            "upper bound precedes lower bound"
        );
    }
}

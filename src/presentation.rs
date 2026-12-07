//! 呈现时钟与呈现策略：基于注入时钟的插值选帧、cadence 感知的丢弃计数、
//! 以及 <1ms 近邻去重。
//!
//! 对应 Chromium `media/filters/video_renderer_algorithm.{h,cc}`：
//!
//! | 本模块 | Chromium |
//! |---|---|
//! | [`PresentationClock`] | `video_renderer_algorithm.cc` 的 wall-clock 选帧 + `time_delta_interpolator.{h,cc}` 的插值钳制 |
//! | [`PresentationPolicy::select_for_target`] | `.cc:166-199,344-370`（按呈现时刻取帧并更新 `render_count` / `drop_count`） |
//! | [`PresentationPolicy::enqueue`] 的去重 | `.cc` 的近邻帧合并（时间戳差 < 1ms 视为同一帧） |
//!
//! # 设计边界
//!
//! 时钟通过 WP1 的 [`crate::timestamp::TickClock`] trait 注入，本模块**从不**读
//! 系统时间；媒体时间由 WP1 [`crate::timestamp::Interpolator`] 插值得到，上界钳制
//! 与 NaN rate 硬化都在那里完成。帧用最小的 [`PresentationFrame`] 值类型表示，
//! 不依赖 `VideoFrame`，因此整条判定链可以在离线测试里逐帧断言。
//!
//! 所有标识符为英文，文档与注释为中文。

use std::collections::VecDeque;

use crate::cadence::Cadence;
use crate::timestamp::{BoundsError, Interpolator, TickClock, NO_TIMESTAMP};

/// 近邻去重阈值（微秒）：时间戳差 **严格小于** 1ms 的两帧视为同一帧。
pub const NEAR_DUPLICATE_MICROS: i64 = 1_000;

/// 一帧参与呈现决策所需的最小信息（不依赖 `VideoFrame` 的像素数据）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentationFrame {
    /// 呈现时间戳（微秒）。
    pub timestamp: i64,
    /// 帧时长（微秒）；负数按 0 处理。
    pub duration: i64,
}

impl PresentationFrame {
    pub const fn new(timestamp: i64, duration: i64) -> Self {
        Self {
            timestamp,
            duration,
        }
    }

    /// 帧呈现结束时刻（饱和加法；负时长按 0 处理）。
    pub fn end_timestamp(&self) -> i64 {
        self.timestamp.saturating_add(self.duration.max(0))
    }

    /// 与给定时间戳是否落在 <1ms 的近邻窗口内（用 i128 算差，避免极值回绕）。
    pub fn is_near(&self, timestamp: i64) -> bool {
        let distance = (i128::from(self.timestamp) - i128::from(timestamp)).unsigned_abs();
        distance < NEAR_DUPLICATE_MICROS as u128
    }
}

/// 一次成功呈现所附带的真实统计。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderDecision {
    /// 被选中呈现的帧。
    pub frame: PresentationFrame,
    /// 在它之前为了追上目标时刻而丢弃的帧数。
    pub dropped_before: u64,
}

/// 呈现时钟：把媒体时间区间绑定到注入时钟，提供当前应呈现的媒体时间。
///
/// 内部就是 WP1 的 [`Interpolator`]，所以：上界钳制、`NO_TIMESTAMP` 哨兵语义、
/// 非有限播放速率归零等规则与 WP1 完全一致，不在本模块重复实现。
#[derive(Debug, Clone)]
pub struct PresentationClock {
    interpolator: Interpolator,
}

impl Default for PresentationClock {
    fn default() -> Self {
        Self::new()
    }
}

impl PresentationClock {
    pub fn new() -> Self {
        Self {
            interpolator: Interpolator::new(),
        }
    }

    /// 设置媒体时间区间并锚定到注入时钟（对应 `Interpolator::set_bounds`）。
    /// `lower` / `upper` 的哨兵与钳制规则由 WP1 定义。
    pub fn set_bounds(
        &mut self,
        lower: i64,
        upper: i64,
        capture_micros: i64,
    ) -> Result<(), BoundsError> {
        self.interpolator.set_bounds(lower, upper, capture_micros)
    }

    /// 设置播放速率；先冻结当前插值结果再以注入时钟重新锚定。
    pub fn set_playback_rate(&mut self, rate: f64, clock: &dyn TickClock) {
        self.interpolator.set_playback_rate(rate, clock);
    }

    /// 开始插值，返回当前媒体时间下界。
    pub fn start(&mut self, clock: &dyn TickClock) -> i64 {
        self.interpolator.start_interpolating(clock)
    }

    /// 停止插值并冻结当前媒体时间。
    pub fn stop(&mut self, clock: &dyn TickClock) -> i64 {
        self.interpolator.stop_interpolating(clock)
    }

    /// 当前应呈现的媒体时间（微秒），已按上界钳制；未开始插值时为下界。
    pub fn media_time(&self, clock: &dyn TickClock) -> i64 {
        self.interpolator.get_interpolated_time(clock)
    }

    /// 底层 WP1 插值器的只读引用。
    pub const fn interpolator(&self) -> &Interpolator {
        &self.interpolator
    }
}

/// 呈现策略：持有按时间戳升序排列的帧队列，按目标媒体时间取帧并计数。
///
/// 每处理一帧依次经过三道门：
///
/// 1. **近邻去重**：与上一次呈现的时间戳差 <1ms 的帧直接计入
///    `near_duplicate_count()` 并跳过（对齐 renderer 的 <1ms 合并）；
/// 2. **过期丢弃**：帧已经完全结束（`end_timestamp + late_tolerance < target`）
///    时计入 `drop_count()`；
/// 3. **cadence 门控**：把 cadence 展开成"呈现 / 跳过"的掩码，例如 `[2]` →
///    `[present, skip]`，`[2, 3]` → `[present, skip, present, skip, skip]`，
///    跳过时同样计入 `drop_count()`。
///
/// 所有计数都是真实事件计数；本模块不写死任何命中率或流畅度分数。
#[derive(Debug, Clone)]
pub struct PresentationPolicy {
    frames: VecDeque<PresentationFrame>,
    cadence: Cadence,
    cadence_mask: Option<Vec<bool>>,
    cadence_phase: usize,
    last_rendered: Option<i64>,
    render_count: u64,
    drop_count: u64,
    near_duplicate_count: u64,
    late_tolerance: i64,
}

impl Default for PresentationPolicy {
    fn default() -> Self {
        Self::new()
    }
}

impl PresentationPolicy {
    pub fn new() -> Self {
        Self {
            frames: VecDeque::new(),
            cadence: Vec::new(),
            cadence_mask: None,
            cadence_phase: 0,
            last_rendered: None,
            render_count: 0,
            drop_count: 0,
            near_duplicate_count: 0,
            late_tolerance: 0,
        }
    }

    /// 设置帧完全结束后还允许多久才被判为过期（微秒）。负数按 0 处理。
    pub fn with_late_tolerance(mut self, micros: i64) -> Self {
        self.late_tolerance = micros.max(0);
        self
    }

    /// 设置 cadence：展开成真实的呈现掩码并从头开始走相位。
    /// 空 cadence 或全零步长表示不做 cadence 门控。
    pub fn with_cadence(mut self, cadence: &[u32]) -> Self {
        self.set_cadence(cadence);
        self
    }

    /// 同 [`Self::with_cadence`]，但就地替换（换流 / cadence 切换时调用）。
    pub fn set_cadence(&mut self, cadence: &[u32]) {
        self.cadence = cadence.to_vec();
        let mut mask = Vec::new();
        for &step in cadence {
            if step == 0 {
                continue;
            }
            mask.push(true);
            mask.extend(std::iter::repeat_n(false, step as usize - 1));
        }
        if mask.is_empty() {
            self.cadence_mask = None;
        } else {
            self.cadence_mask = Some(mask);
        }
        self.cadence_phase = 0;
    }

    /// 当前 cadence 掩码（只读；未设置时为 `None`）。
    pub fn cadence_mask(&self) -> Option<&[bool]> {
        self.cadence_mask.as_deref()
    }

    /// 设置进来的原始 cadence 步长（未展开为掩码）。
    pub fn cadence(&self) -> &Cadence {
        &self.cadence
    }

    /// 追加一帧；按时间戳升序插入（相同时间戳保持插入顺序）。
    /// `NO_TIMESTAMP` 的帧不参与呈现决策，直接忽略。
    pub fn enqueue(&mut self, frame: PresentationFrame) {
        if frame.timestamp == NO_TIMESTAMP {
            return;
        }
        let position = self
            .frames
            .iter()
            .position(|queued| queued.timestamp > frame.timestamp)
            .unwrap_or(self.frames.len());
        self.frames.insert(position, frame);
    }

    /// 待呈现帧数。
    pub fn pending_len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// 已真实呈现的帧数。
    pub const fn render_count(&self) -> u64 {
        self.render_count
    }

    /// 因过期或 cadence 跳过而真实丢弃的帧数。
    pub const fn drop_count(&self) -> u64 {
        self.drop_count
    }

    /// 因 <1ms 近邻而合并掉的帧数。
    pub const fn near_duplicate_count(&self) -> u64 {
        self.near_duplicate_count
    }

    /// 上一次呈现的时间戳；尚未呈现时为 `None`。
    pub const fn last_rendered(&self) -> Option<i64> {
        self.last_rendered
    }

    /// 按目标媒体时间选择一帧；没有到点的帧时返回 `None`。
    ///
    /// 队列中时间戳早于目标的帧会被逐帧消费：去重 / 过期 / cadence 跳过的
    /// 帧计入各自的计数并继续看下一帧；第一个通过的帧被呈现并返回。
    pub fn select_for_target(&mut self, target_micros: i64) -> Option<RenderDecision> {
        let mut dropped_before = 0u64;
        while let Some(frame) = self.frames.front().copied() {
            if frame.timestamp > target_micros {
                break;
            }
            self.frames.pop_front();

            // 门 1：<1ms 近邻去重。
            if self.last_rendered.is_some_and(|last| frame.is_near(last)) {
                self.near_duplicate_count = self.near_duplicate_count.saturating_add(1);
                continue;
            }

            // 门 2：已经结束且超过宽容期的帧不再值得呈现。
            if frame.end_timestamp().saturating_add(self.late_tolerance) < target_micros {
                self.drop_count = self.drop_count.saturating_add(1);
                dropped_before = dropped_before.saturating_add(1);
                continue;
            }

            // 门 3：cadence 掩码决定这一帧呈现还是跳过。
            if let Some(mask) = &self.cadence_mask {
                let present = mask[self.cadence_phase % mask.len()];
                self.cadence_phase = (self.cadence_phase + 1) % mask.len();
                if !present {
                    self.drop_count = self.drop_count.saturating_add(1);
                    dropped_before = dropped_before.saturating_add(1);
                    continue;
                }
            }

            self.last_rendered = Some(frame.timestamp);
            self.render_count = self.render_count.saturating_add(1);
            return Some(RenderDecision {
                frame,
                dropped_before,
            });
        }
        None
    }

    /// 用呈现时钟 + 注入时钟取一次决策（等价于先算目标时刻再调用
    /// [`Self::select_for_target`]）。
    pub fn select_at(
        &mut self,
        clock: &PresentationClock,
        tick_clock: &dyn TickClock,
    ) -> Option<RenderDecision> {
        let target = clock.media_time(tick_clock);
        self.select_for_target(target)
    }

    /// 清空队列与所有计数（seek / 换流后调用）。
    pub fn reset(&mut self) {
        let late_tolerance = self.late_tolerance;
        let cadence = self.cadence.clone();
        *self = Self::new()
            .with_late_tolerance(late_tolerance)
            .with_cadence(&cadence);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cadence::construct_cadence;
    use crate::timestamp::ManualClock;

    const VSYNC_60HZ: i64 = 16_667;

    #[test]
    fn near_duplicate_threshold_is_strictly_below_one_millisecond() {
        let frame = PresentationFrame::new(1_000, 0);
        assert!(frame.is_near(1_000));
        assert!(frame.is_near(1_999));
        assert!(!frame.is_near(2_000));
        assert!(!frame.is_near(0));
    }

    #[test]
    fn end_timestamp_clamps_negative_duration() {
        let frame = PresentationFrame::new(100, -5);
        assert_eq!(frame.end_timestamp(), 100);
        assert_eq!(
            PresentationFrame::new(i64::MAX, 10).end_timestamp(),
            i64::MAX
        );
    }

    #[test]
    fn enqueue_sorts_by_timestamp_and_ignores_no_timestamp() {
        let mut policy = PresentationPolicy::new();
        policy.enqueue(PresentationFrame::new(300, 0));
        policy.enqueue(PresentationFrame::new(100, 0));
        policy.enqueue(PresentationFrame::new(NO_TIMESTAMP, 0));
        policy.enqueue(PresentationFrame::new(200, 0));
        assert_eq!(
            policy
                .frames
                .iter()
                .map(|f| f.timestamp)
                .collect::<Vec<_>>(),
            vec![100, 200, 300]
        );
        assert_eq!(policy.pending_len(), 3);
    }

    #[test]
    fn select_for_target_renders_latest_frame_at_or_before_target() {
        let mut policy = PresentationPolicy::new();
        for timestamp in [0, VSYNC_60HZ, 2 * VSYNC_60HZ] {
            policy.enqueue(PresentationFrame::new(timestamp, VSYNC_60HZ));
        }
        let decision = policy
            .select_for_target(VSYNC_60HZ + 1_000)
            .expect("a frame is due");
        assert_eq!(decision.frame.timestamp, VSYNC_60HZ);
        assert_eq!(decision.dropped_before, 1);
        assert_eq!(policy.render_count(), 1);
        assert_eq!(policy.drop_count(), 1); // 时间戳 0 的帧已经结束
    }

    #[test]
    fn select_for_target_skips_future_frames() {
        let mut policy = PresentationPolicy::new();
        policy.enqueue(PresentationFrame::new(10_000, 0));
        assert_eq!(policy.select_for_target(9_999), None);
        assert_eq!(policy.pending_len(), 1);
        assert_eq!(policy.render_count(), 0);
    }

    #[test]
    fn near_duplicate_frames_are_merged_not_rendered() {
        let mut policy = PresentationPolicy::new();
        policy.enqueue(PresentationFrame::new(0, VSYNC_60HZ));
        policy.enqueue(PresentationFrame::new(500, VSYNC_60HZ));
        policy.enqueue(PresentationFrame::new(2_000, VSYNC_60HZ));

        assert_eq!(
            policy.select_for_target(2_000).map(|d| d.frame.timestamp),
            Some(0)
        );
        assert_eq!(
            policy.select_for_target(2_000).map(|d| d.frame.timestamp),
            Some(2_000)
        );
        assert_eq!(policy.render_count(), 2);
        assert_eq!(policy.near_duplicate_count(), 1);
    }

    #[test]
    fn late_frames_count_as_drops() {
        let mut policy = PresentationPolicy::new();
        policy.enqueue(PresentationFrame::new(0, 1_000));
        policy.enqueue(PresentationFrame::new(2_000, 1_000));
        let decision = policy
            .select_for_target(2_000)
            .expect("the second frame is due");
        assert_eq!(decision.frame.timestamp, 2_000);
        assert_eq!(decision.dropped_before, 1);
        assert_eq!(policy.drop_count(), 1);
    }

    #[test]
    fn late_tolerance_delays_the_drop_decision() {
        let mut policy = PresentationPolicy::new().with_late_tolerance(20_000);
        policy.enqueue(PresentationFrame::new(0, 1_000));
        assert_eq!(
            policy.select_for_target(10_000).map(|d| d.frame.timestamp),
            Some(0),
            "frame is still within the late window"
        );
        assert_eq!(policy.drop_count(), 0);
    }

    #[test]
    fn cadence_two_renders_every_other_frame() {
        let mut policy = PresentationPolicy::new().with_cadence(&[2]);
        for index in 0..4 {
            policy.enqueue(PresentationFrame::new(index * VSYNC_60HZ, 0));
        }
        let mut rendered = Vec::new();
        for index in 0..4 {
            if let Some(decision) = policy.select_for_target(index * VSYNC_60HZ) {
                rendered.push(decision.frame.timestamp);
            }
        }
        assert_eq!(rendered, vec![0, 2 * VSYNC_60HZ]);
        assert_eq!(policy.render_count(), 2);
        assert_eq!(policy.drop_count(), 2);
    }

    #[test]
    fn cadence_two_three_alternates_the_drop_pattern() {
        let cadence = construct_cadence(2, 5).expect("2:3 cadence");
        let mut policy = PresentationPolicy::new().with_cadence(&cadence);
        for index in 0..5 {
            policy.enqueue(PresentationFrame::new(index * VSYNC_60HZ, 0));
        }
        let mut rendered = Vec::new();
        for index in 0..5 {
            if let Some(decision) = policy.select_for_target(index * VSYNC_60HZ) {
                rendered.push(decision.frame.timestamp);
            }
        }
        assert_eq!(rendered, vec![0, 2 * VSYNC_60HZ]);
        assert_eq!(policy.render_count(), 2);
        assert_eq!(policy.drop_count(), 3);
        assert_eq!(
            policy.cadence_mask(),
            Some(&[true, false, true, false, false][..])
        );
    }

    #[test]
    fn empty_cadence_disables_gating() {
        let mut policy = PresentationPolicy::new().with_cadence(&[]);
        for index in 0..3 {
            policy.enqueue(PresentationFrame::new(index * VSYNC_60HZ, 0));
        }
        for index in 0..3 {
            assert!(policy.select_for_target(index * VSYNC_60HZ).is_some());
        }
        assert_eq!(policy.render_count(), 3);
        assert_eq!(policy.drop_count(), 0);
    }

    #[test]
    fn presentation_clock_interpolates_from_an_injected_clock() {
        let mut clock = ManualClock::new(0);
        let mut presentation = PresentationClock::new();
        assert_eq!(presentation.set_bounds(0, 10_000, 0), Ok(()));
        presentation.set_playback_rate(2.0, &clock);
        assert_eq!(presentation.start(&clock), 0);
        clock.advance(1_000);
        assert_eq!(presentation.media_time(&clock), 2_000);
    }

    #[test]
    fn presentation_clock_clamps_to_the_upper_bound() {
        let mut clock = ManualClock::new(0);
        let mut presentation = PresentationClock::new();
        presentation
            .set_bounds(1_000, 5_000, 0)
            .expect("valid bounds");
        presentation.set_playback_rate(1.0, &clock);
        presentation.start(&clock);
        clock.advance(100_000);
        assert_eq!(presentation.media_time(&clock), 5_000);
        assert_eq!(presentation.stop(&clock), 5_000);
        clock.advance(10);
        assert_eq!(presentation.media_time(&clock), 5_000);
    }

    #[test]
    fn select_at_uses_the_clock_and_advances_the_policy() {
        let mut clock = ManualClock::new(0);
        let mut presentation = PresentationClock::new();
        presentation.set_bounds(0, 10_000, 0).expect("bounds");
        presentation.set_playback_rate(1.0, &clock);
        presentation.start(&clock);

        let mut policy = PresentationPolicy::new();
        for timestamp in [0, 1_000, 2_000] {
            policy.enqueue(PresentationFrame::new(timestamp, 1_000));
        }
        clock.advance(1_500);
        assert_eq!(
            policy
                .select_at(&presentation, &clock)
                .map(|d| d.frame.timestamp),
            Some(1_000)
        );
    }

    #[test]
    fn reset_clears_frames_and_counters_but_keeps_configuration() {
        let mut policy = PresentationPolicy::new()
            .with_late_tolerance(7)
            .with_cadence(&[2]);
        policy.enqueue(PresentationFrame::new(0, 0));
        policy.select_for_target(0);
        assert_eq!(policy.render_count(), 1);
        policy.reset();
        assert!(policy.is_empty());
        assert_eq!(policy.render_count(), 0);
        assert_eq!(policy.drop_count(), 0);
        assert_eq!(policy.near_duplicate_count(), 0);
        assert_eq!(policy.last_rendered(), None);
        assert!(
            policy.cadence_mask().is_some(),
            "cadence setting survives reset"
        );
    }
}

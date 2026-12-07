//! Cadence（重复呈现节奏）估计：均匀分布构造、漂移约束、滞后防抖。
//!
//! 对应 Chromium `media/filters/video_cadence_estimator.{h,cc}`：
//!
//! | 本模块 | Chromium |
//! |---|---|
//! | [`Cadence`] / [`construct_cadence`] | `video_cadence_estimator.cc:47-75` 的 `ConstructCadence(k, n)` |
//! | [`CadenceEstimator::update_cadence_estimate`] | `.cc:116-204`（帧时长 / vsync 间隔 → 候选 cadence） |
//! | 漂移约束 + 滞后 | `.cc:239-309`（`IsCadenceBetter` / 抖动抑制） |
//!
//! # 什么是 cadence
//!
//! cadence 是"每几个 vsync 呈现一帧"的**步长序列**，周期性地重复。例如：
//!
//! - `[2]`：30fps @ 60Hz，每隔一个 vsync 呈现一帧；
//! - `[2, 3]`：23.976fps @ 60Hz，呈现间隔交替为 2、3 个 vsync（平均 2.5）；
//! - `[1]`：逐 vsync 呈现（等于关闭跳帧）。
//!
//! 全部用 `i64` 微秒表示时间；比例计算用 `f64`，但**比较与判定**最终都回到
//! 整数步长的平均值，避免浮点相等成为抖动的来源。本模块不读系统时钟、
//! 不分配任何与帧有关的资源、不依赖任何 feature。
//!
//! # 英文标识符 / 中文文档 prose
//!
//! 本模块所有公开标识符均为英文；文档与注释使用中文。

use std::collections::VecDeque;

/// 一个 cadence：每个元素是"距离上一次呈现经过几个 vsync"。
pub type Cadence = Vec<u32>;

/// Chromium `kMaxCadence`：考虑的最大单步 cadence。
pub const MAX_CADENCE: u32 = 5;

/// 默认最小帧时长（微秒）：短于它的帧率被视为可变刷新率 / 超高帧率，禁用 cadence。
pub const DEFAULT_MINIMUM_FRAME_TIME: i64 = 7_000;

/// 默认最大帧时长（微秒）：长于它的帧率被视为低帧率，禁用 cadence。
pub const DEFAULT_MAXIMUM_FRAME_TIME: i64 = 100_000;

/// 默认滞后帧数：同一候选连续出现这么多次才允许切换。
pub const DEFAULT_HYSTERESIS_FRAMES: u32 = 2;

/// 默认漂移容差（微秒）：候选 cadence 推算的帧时长与观测值之差超过它就拒绝切换。
pub const DEFAULT_DRIFT_TOLERANCE_MICROS: i64 = 500;

/// 变帧率判定阈值：相邻帧时长相对变化超过 50% 视为变帧率并禁用 cadence。
pub const VARIABLE_FRAME_RATE_RATIO: i64 = 2;

/// 由 `(k, n)` 构造**均匀分布**的 cadence。
///
/// 语义：把 `n` 个 vsync 均分到 `k` 个呈现步里，每步是 `n / k` 或 `n / k + 1`，
/// 步长之差不超过 1，余数产生的较大步**靠后**（小步优先），对齐 Chromium
/// `ConstructCadence` 的均匀分布做法。
///
/// 例：`construct_cadence(2, 4) == Some([2, 2])`（30fps@60Hz）；
/// `construct_cadence(2, 5) == Some([2, 3])`（23.976fps@60Hz 的 2:3 节奏）。
/// `k == 0`、`n < k` 或 `n / k == 0` 时返回 `None`。
pub fn construct_cadence(k: u32, n: u32) -> Option<Cadence> {
    if k == 0 || n < k {
        return None;
    }
    let base = n / k;
    if base == 0 {
        return None;
    }
    let remainder = n % k;
    let mut cadence = Vec::with_capacity(k as usize);
    for index in 0..k {
        let before = (index as u64 * remainder as u64) / k as u64;
        let after = ((index as u64 + 1) * remainder as u64) / k as u64;
        // u64 的整除在 remainder < k 时单调不减，after - before 不会下溢。
        cadence.push(base + (after - before) as u32);
    }
    Some(cadence)
}

/// cadence 的平均步长（每呈现一帧平均占几个 vsync）。
pub fn cadence_average(cadence: &[u32]) -> f64 {
    if cadence.is_empty() {
        return 0.0;
    }
    let total: u64 = cadence.iter().map(|&step| u64::from(step)).sum();
    total as f64 / cadence.len() as f64
}

/// 在给定最大步长内，找一个平均步长最接近 `ratio` 的 cadence。
///
/// 枚举周期长度 `period`（即 cadence 的元素个数，1..=max_step），把
/// `ratio * period` 四舍五入成该周期内的 vsync 总数，再用 [`construct_cadence`]
/// 均匀分布。误差最小者胜出；误差相同时取**更短**的周期（更简单、切换代价更小）。
pub fn cadence_for_ratio(ratio: f64, max_step: u32) -> Option<Cadence> {
    if !ratio.is_finite() || ratio < 1.0 || max_step == 0 {
        return None;
    }
    let mut best: Option<(Cadence, f64)> = None;
    for period in 1..=max_step as usize {
        let total_vsyncs = (ratio * period as f64).round();
        if !total_vsyncs.is_finite() || total_vsyncs < 1.0 {
            continue;
        }
        let total = total_vsyncs as u64;
        let Some(cadence) = construct_cadence(period as u32, total.min(u32::MAX as u64) as u32)
        else {
            continue;
        };
        if cadence.iter().any(|&step| step > max_step) {
            continue;
        }
        let error = (cadence_average(&cadence) - ratio).abs();
        let better = match &best {
            None => true,
            Some((_, best_error)) => error < *best_error,
        };
        if better {
            best = Some((cadence, error));
        }
    }
    best.map(|(cadence, _)| cadence)
}

/// cadence 估计器。
///
/// 每一次 `update_cadence_estimate()` 用当前帧时长与 vsync 间隔推断候选节奏，
/// 依次经过**漂移约束**、**滞后防抖**、**变帧率 / 高低帧率禁用**三道门：
///
/// 1. 候选 cadence 推算的帧时长与观测帧时长相差超过 `drift_tolerance` 时拒绝；
/// 2. 候选必须与当前 cadence 不同且连续出现 `hysteresis_frames` 次才切换；
/// 3. 帧率超出配置区间、相邻帧时长突变（变帧率）、或比例超出最大步长时禁用。
///
/// 每次真实切换都会增加 `cadence_changes()`（可直接喂给 WP1 `DecodeMetrics`
/// 的 `record_cadence_change()`，本模块不依赖它）。
#[derive(Debug, Clone)]
pub struct CadenceEstimator {
    minimum_frame_time: i64,
    maximum_frame_time: i64,
    max_cadence: u32,
    drift_tolerance: i64,
    hysteresis_frames: u32,
    cadence: Cadence,
    candidate: Cadence,
    candidate_streak: u32,
    cadence_changes: u64,
    last_frame_duration: i64,
    enabled: bool,
}

impl Default for CadenceEstimator {
    fn default() -> Self {
        Self::new(DEFAULT_MINIMUM_FRAME_TIME, DEFAULT_MAXIMUM_FRAME_TIME)
    }
}

impl CadenceEstimator {
    /// 用帧时长合法区间构造估计器；其余参数取 Chromium 同类的合理默认值。
    ///
    /// `minimum > maximum` 时不会 panic，但所有输入都会被判为禁用（无合法区间）。
    pub fn new(minimum_frame_time: i64, maximum_frame_time: i64) -> Self {
        Self {
            minimum_frame_time,
            maximum_frame_time,
            max_cadence: MAX_CADENCE,
            drift_tolerance: DEFAULT_DRIFT_TOLERANCE_MICROS,
            hysteresis_frames: DEFAULT_HYSTERESIS_FRAMES,
            cadence: vec![1],
            candidate: vec![1],
            candidate_streak: 0,
            cadence_changes: 0,
            last_frame_duration: 0,
            enabled: true,
        }
    }

    /// 覆盖最大单步 cadence（0 表示完全禁用 cadence）。
    pub fn with_max_cadence(mut self, max_step: u32) -> Self {
        self.max_cadence = max_step;
        self
    }

    /// 覆盖漂移容差（微秒）；负数按 0 处理。
    pub fn with_drift_tolerance(mut self, tolerance: i64) -> Self {
        self.drift_tolerance = tolerance.max(0);
        self
    }

    /// 覆盖滞后帧数；0 表示不做滞后（同一候选立即生效），至少 1 表示按次数确认。
    pub fn with_hysteresis_frames(mut self, frames: u32) -> Self {
        self.hysteresis_frames = frames;
        self
    }

    /// 当前已生效的 cadence；未生效过时为 `[1]`（逐帧呈现）。
    pub fn cadence(&self) -> &[u32] {
        &self.cadence
    }

    /// 已确认的 cadence 切换次数（真实计数，不是估计值）。
    pub const fn cadence_changes(&self) -> u64 {
        self.cadence_changes
    }

    /// 最近一次更新后估计器是否启用。
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub const fn minimum_frame_time(&self) -> i64 {
        self.minimum_frame_time
    }

    pub const fn maximum_frame_time(&self) -> i64 {
        self.maximum_frame_time
    }

    pub const fn max_cadence(&self) -> u32 {
        self.max_cadence
    }

    pub const fn drift_tolerance(&self) -> i64 {
        self.drift_tolerance
    }

    pub const fn hysteresis_frames(&self) -> u32 {
        self.hysteresis_frames
    }

    /// 回到初始状态（换流 / seek 后调用）；切换次数也归零。
    pub fn reset(&mut self) {
        *self = Self::new(self.minimum_frame_time, self.maximum_frame_time)
            .with_max_cadence(self.max_cadence)
            .with_drift_tolerance(self.drift_tolerance)
            .with_hysteresis_frames(self.hysteresis_frames);
    }

    /// 禁用：回到逐帧呈现，清掉候选与抖动状态。
    fn disable(&mut self) {
        self.cadence = vec![1];
        self.candidate = vec![1];
        self.candidate_streak = 0;
        self.last_frame_duration = 0;
        self.enabled = false;
    }

    /// 用一帧的时长与 vsync 间隔更新估计。
    ///
    /// 返回本次更新后**已生效**的 cadence；估计被禁用时返回 `None`。
    /// 注意滞后机制：第一次看到新候选时通常仍返回旧 cadence，连续
    /// `hysteresis_frames` 次一致后才真正切换（并递增 `cadence_changes`）。
    pub fn update_cadence_estimate(
        &mut self,
        frame_duration: i64,
        render_interval: i64,
    ) -> Option<Cadence> {
        // 帧率合法性：间隔必须为正；帧时长必须落在配置区间内。
        if render_interval <= 0
            || frame_duration <= 0
            || frame_duration < self.minimum_frame_time
            || frame_duration > self.maximum_frame_time
        {
            self.disable();
            return None;
        }

        // 变帧率：相邻帧时长相对变化超过阈值。用 i128 避免极值相减回绕。
        if self.last_frame_duration > 0 {
            let delta = (i128::from(frame_duration) - i128::from(self.last_frame_duration)).abs();
            let scale = i128::from(frame_duration.max(self.last_frame_duration));
            if delta.saturating_mul(i128::from(VARIABLE_FRAME_RATE_RATIO)) > scale {
                self.disable();
                return None;
            }
        }
        self.last_frame_duration = frame_duration;
        self.enabled = true;

        let ratio = frame_duration as f64 / render_interval as f64;
        // 刷新率高于帧率（每帧占不到一个 vsync）：没有可跳的帧，禁用。
        if ratio < 1.0 {
            self.disable();
            return None;
        }
        let Some(candidate) = cadence_for_ratio(ratio, self.max_cadence) else {
            self.disable();
            return None;
        };

        // 漂移约束：候选推算的帧时长必须与观测值足够接近。
        let implied = cadence_average(&candidate) * render_interval as f64;
        let drift = (implied - frame_duration as f64).abs();
        if drift > self.drift_tolerance as f64 {
            // 漂移过大只拒绝本次候选，不禁用整个估计器。
            self.candidate_streak = 0;
            return Some(self.cadence.clone());
        }

        if candidate == self.cadence {
            self.candidate_streak = 0;
            return Some(self.cadence.clone());
        }

        if candidate == self.candidate {
            self.candidate_streak = self.candidate_streak.saturating_add(1);
        } else {
            self.candidate = candidate;
            self.candidate_streak = 1;
        }

        let required = self.hysteresis_frames.max(1);
        if self.candidate_streak >= required {
            self.cadence = self.candidate.clone();
            self.cadence_streak_reset();
            self.cadence_changes = self.cadence_changes.saturating_add(1);
        }
        Some(self.cadence.clone())
    }

    fn cadence_streak_reset(&mut self) {
        self.candidate_streak = 0;
    }

    /// 最近一次可见的候选（可能尚未通过滞后确认）。
    pub fn candidate(&self) -> &[u32] {
        &self.candidate
    }

    /// 当前候选连续出现的次数（调试 / 断言滞后行为用）。
    pub const fn candidate_streak(&self) -> u32 {
        self.candidate_streak
    }
}

/// 记一段历史候选，便于后续扩展为更复杂的滞后策略（当前保留只读接口）。
#[derive(Debug, Clone, Default)]
pub struct CadenceHistory {
    recent: VecDeque<Cadence>,
    capacity: usize,
}

impl CadenceHistory {
    pub fn new(capacity: usize) -> Self {
        Self {
            recent: VecDeque::new(),
            capacity,
        }
    }

    pub fn push(&mut self, cadence: Cadence) {
        if self.capacity == 0 {
            return;
        }
        if self.recent.len() == self.capacity {
            self.recent.pop_front();
        }
        self.recent.push_back(cadence);
    }

    pub fn recent(&self) -> impl Iterator<Item = &Cadence> {
        self.recent.iter()
    }

    pub fn len(&self) -> usize {
        self.recent.len()
    }

    pub fn is_empty(&self) -> bool {
        self.recent.is_empty()
    }

    pub fn clear(&mut self) {
        self.recent.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VSYNC_60HZ: i64 = 16_667;

    fn settle(estimator: &mut CadenceEstimator, frame_duration: i64, interval: i64) -> Cadence {
        let mut result = Vec::new();
        for _ in 0..4 {
            if let Some(cadence) = estimator.update_cadence_estimate(frame_duration, interval) {
                result = cadence;
            }
        }
        result
    }

    #[test]
    fn construct_cadence_distributes_vsyncs_uniformly() {
        assert_eq!(construct_cadence(2, 4), Some(vec![2, 2]));
        assert_eq!(construct_cadence(2, 5), Some(vec![2, 3]));
        assert_eq!(construct_cadence(3, 10), Some(vec![3, 3, 4]));
        assert_eq!(construct_cadence(1, 2), Some(vec![2]));
        // 步长差不超过 1，且总和守恒。
        let cadence = construct_cadence(5, 12).expect("valid cadence");
        assert_eq!(cadence.iter().sum::<u32>(), 12);
        assert_eq!(
            cadence.iter().max().unwrap() - cadence.iter().min().unwrap(),
            1
        );
    }

    #[test]
    fn construct_cadence_rejects_invalid_arguments() {
        assert_eq!(construct_cadence(0, 4), None);
        assert_eq!(construct_cadence(3, 2), None);
        assert_eq!(construct_cadence(3, 1), None);
    }

    #[test]
    fn cadence_average_is_the_mean_step() {
        assert_eq!(cadence_average(&[2]), 2.0);
        assert_eq!(cadence_average(&[2, 3]), 2.5);
        assert_eq!(cadence_average(&[]), 0.0);
    }

    #[test]
    fn cadence_for_ratio_keeps_the_simplest_best_fit() {
        assert_eq!(cadence_for_ratio(2.0, 5), Some(vec![2]));
        assert_eq!(cadence_for_ratio(2.5, 5), Some(vec![2, 3]));
        assert_eq!(cadence_for_ratio(3.0, 5), Some(vec![3]));
        assert_eq!(cadence_for_ratio(0.5, 5), None);
        assert_eq!(cadence_for_ratio(f64::NAN, 5), None);
        assert_eq!(cadence_for_ratio(2.0, 0), None);
    }

    #[test]
    fn thirty_fps_at_sixty_hertz_settles_on_two() {
        let mut estimator = CadenceEstimator::default();
        let result = settle(&mut estimator, 33_333, VSYNC_60HZ);
        assert_eq!(result, vec![2]);
        assert_eq!(estimator.cadence(), &[2]);
        assert!(estimator.is_enabled());
    }

    #[test]
    fn twenty_three_ninety_seven_fps_settles_on_two_three() {
        let mut estimator = CadenceEstimator::default();
        let result = settle(&mut estimator, 41_667, VSYNC_60HZ);
        assert_eq!(result, vec![2, 3]);
        assert_eq!(estimator.cadence(), &[2, 3]);
    }

    #[test]
    fn hysteresis_blocks_a_single_jittering_sample() {
        let mut estimator = CadenceEstimator::default();
        settle(&mut estimator, 33_333, VSYNC_60HZ);
        assert_eq!(estimator.cadence(), &[2]);

        // 单个 23.976fps 样本只建立候选，不足以切换。
        let once = estimator
            .update_cadence_estimate(41_667, VSYNC_60HZ)
            .expect("enabled");
        assert_eq!(once, vec![2], "one sample must not flip the cadence");
        assert_eq!(estimator.candidate(), &[2, 3]);
        assert_eq!(estimator.candidate_streak(), 1);
        assert_eq!(estimator.cadence_changes(), 1);

        // 第二个一致样本才确认切换。
        let twice = estimator
            .update_cadence_estimate(41_667, VSYNC_60HZ)
            .expect("enabled");
        assert_eq!(twice, vec![2, 3]);
        assert_eq!(estimator.cadence_changes(), 2);
    }

    #[test]
    fn drift_outside_tolerance_rejects_the_candidate() {
        let mut estimator = CadenceEstimator::default().with_drift_tolerance(100);
        // 2.55 的最佳整数 vsync 表示是 5/2 = 2.5，推算 41667µs，
        // 与 42500µs 相差 833µs > 100µs，候选被拒。
        let result = estimator
            .update_cadence_estimate(42_500, VSYNC_60HZ)
            .expect("still enabled");
        assert_eq!(result, vec![1], "drift must reject the new candidate");
        assert_eq!(estimator.cadence_changes(), 0);
        assert_eq!(estimator.candidate_streak(), 0);
    }

    #[test]
    fn drift_inside_tolerance_accepts_after_hysteresis() {
        let mut estimator = CadenceEstimator::default().with_drift_tolerance(100);
        let result = settle(&mut estimator, 41_700, VSYNC_60HZ);
        // 41.7ms 与 2.5 * 16.667ms = 41.6675ms 只差 32.5µs。
        assert_eq!(result, vec![2, 3]);
    }

    #[test]
    fn high_and_low_frame_rates_disable_cadence() {
        let mut estimator = CadenceEstimator::default();
        assert_eq!(estimator.update_cadence_estimate(5_000, VSYNC_60HZ), None);
        assert!(!estimator.is_enabled());
        assert_eq!(estimator.cadence(), &[1]);

        assert_eq!(estimator.update_cadence_estimate(200_000, VSYNC_60HZ), None);
        assert!(!estimator.is_enabled());
    }

    #[test]
    fn variable_frame_rate_disables_cadence() {
        let mut estimator = CadenceEstimator::default();
        assert!(estimator
            .update_cadence_estimate(33_333, VSYNC_60HZ)
            .is_some());
        // 33ms → 80ms 超过 50% 突变，视为变帧率。
        assert_eq!(estimator.update_cadence_estimate(80_000, VSYNC_60HZ), None);
        assert!(!estimator.is_enabled());
    }

    #[test]
    fn refresh_rate_above_frame_rate_disables_cadence() {
        let mut estimator = CadenceEstimator::default();
        // 33ms 帧配 50ms vsync（20Hz）：每帧不到一个 vsync，没有可跳的帧。
        // 帧时长本身在合法区间内，因此走的是 ratio < 1 的禁用分支。
        assert_eq!(estimator.update_cadence_estimate(33_333, 50_000), None);
    }

    #[test]
    fn invalid_interval_disables_and_invalid_frame_duration_never_enables() {
        let mut estimator = CadenceEstimator::default();
        assert_eq!(estimator.update_cadence_estimate(33_333, 0), None);
        assert_eq!(estimator.update_cadence_estimate(0, VSYNC_60HZ), None);
        assert!(!estimator.is_enabled());
    }

    #[test]
    fn max_cadence_zero_disables_all_estimates() {
        let mut estimator = CadenceEstimator::default().with_max_cadence(0);
        assert_eq!(estimator.update_cadence_estimate(33_333, VSYNC_60HZ), None);
        assert!(!estimator.is_enabled());
    }

    #[test]
    fn reset_clears_state_but_keeps_configuration() {
        let mut estimator = CadenceEstimator::default()
            .with_max_cadence(4)
            .with_drift_tolerance(1_000)
            .with_hysteresis_frames(3);
        settle(&mut estimator, 33_333, VSYNC_60HZ);
        assert_eq!(estimator.cadence_changes(), 1);
        estimator.reset();
        assert_eq!(estimator.cadence(), &[1]);
        assert_eq!(estimator.cadence_changes(), 0);
        assert_eq!(estimator.max_cadence(), 4);
        assert_eq!(estimator.drift_tolerance(), 1_000);
        assert_eq!(estimator.hysteresis_frames(), 3);
        assert!(estimator.is_enabled());
    }

    #[test]
    fn hysteresis_one_switches_immediately() {
        let mut estimator = CadenceEstimator::default().with_hysteresis_frames(1);
        let result = estimator
            .update_cadence_estimate(33_333, VSYNC_60HZ)
            .expect("enabled");
        assert_eq!(result, vec![2]);
        assert_eq!(estimator.cadence_changes(), 1);
    }

    #[test]
    fn cadence_history_is_bounded_and_clearable() {
        let mut history = CadenceHistory::new(2);
        history.push(vec![1]);
        history.push(vec![2]);
        history.push(vec![3]);
        assert_eq!(history.len(), 2);
        assert_eq!(
            history.recent().cloned().collect::<Vec<_>>(),
            vec![vec![2], vec![3]]
        );
        history.clear();
        assert!(history.is_empty());
    }
}

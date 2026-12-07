//! 解码指标计数器（无 UMA、无全局副作用）。
//!
//! 对应 Chromium 里几处"纯计数"观测点：
//!
//! | 本模块 | Chromium |
//! |---|---|
//! | [`DecodeMetrics::record_cadence_change`] | `media/filters/video_cadence_estimator.cc:33-39,214-217`（`HistogramCadenceChangeCount(++cadence_changes_)`） |
//! | [`DecodeMetrics::set_bytes_used`] / [`DecodeMetrics::set_bytes_reserved`] | `media/base/frame_buffer_pool.cc:190-204`（内存转储里的 `bytes_used` / `bytes_reserved`） |
//! | [`DecodeMetrics::record_decode_request`] | `media/filters/decoder_stream.cc:340-351` 的 `max_decode_requests` / pending 计数 |
//! | 帧进出与丢弃 | `media/filters/video_renderer_algorithm.cc` 的 `render_count` / `drop_count` |
//!
//! 所有计数都是**真实快照**：这里没有全局单例、没有直方图上报、没有写死的
//! 分数；调用方自己调 [`DecodeMetrics::snapshot`] 取值。计数器用饱和加法，
//! 溢出时停在 `u64::MAX` 而不是回绕。

/// 某一时刻的指标快照。所有字段都是截至取值时的真实累计值（除两个
/// `bytes_*` 是当前占用量的观测值，不是累计量）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MetricsSnapshot {
    /// 送入解码器的帧 / 缓冲数。
    pub frames_in: u64,
    /// 成功输出的帧数。
    pub frames_out: u64,
    /// 主动丢弃的帧数。
    pub frames_dropped: u64,
    /// 池复用命中次数。
    pub pool_hits: u64,
    /// 池未命中（新建）次数。
    pub pool_misses: u64,
    /// 池当前在用的字节数（gauge）。
    pub bytes_used: u64,
    /// 池当前预留的字节数（gauge）。
    pub bytes_reserved: u64,
    /// cadence 切换次数（对应 `cadence_changes_`）。
    pub cadence_changes: u64,
    /// 发出的解码请求数。
    pub decode_requests: u64,
}

/// 一组可变的解码计数器。调用方持有实例，按事件调用 `record_*`，
/// 通过 [`snapshot`](Self::snapshot) 取不可变副本。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DecodeMetrics {
    snapshot: MetricsSnapshot,
}

impl DecodeMetrics {
    pub fn new() -> Self {
        Self::default()
    }

    // —— 计数器：饱和自增 ——

    pub fn record_frame_in(&mut self) {
        self.snapshot.frames_in = self.snapshot.frames_in.saturating_add(1);
    }

    pub fn record_frame_out(&mut self) {
        self.snapshot.frames_out = self.snapshot.frames_out.saturating_add(1);
    }

    pub fn record_frame_drop(&mut self) {
        self.snapshot.frames_dropped = self.snapshot.frames_dropped.saturating_add(1);
    }

    pub fn record_pool_hit(&mut self) {
        self.snapshot.pool_hits = self.snapshot.pool_hits.saturating_add(1);
    }

    pub fn record_pool_miss(&mut self) {
        self.snapshot.pool_misses = self.snapshot.pool_misses.saturating_add(1);
    }

    pub fn record_decode_request(&mut self) {
        self.snapshot.decode_requests = self.snapshot.decode_requests.saturating_add(1);
    }

    pub fn record_cadence_change(&mut self) {
        self.snapshot.cadence_changes = self.snapshot.cadence_changes.saturating_add(1);
    }

    // —— gauge：直接观测当前值，不累计 ——

    pub fn set_bytes_used(&mut self, bytes: u64) {
        self.snapshot.bytes_used = bytes;
    }

    pub fn set_bytes_reserved(&mut self, bytes: u64) {
        self.snapshot.bytes_reserved = bytes;
    }

    /// 取一份快照副本；修改快照不会影响计数器。
    pub const fn snapshot(&self) -> MetricsSnapshot {
        self.snapshot
    }

    /// 清零所有计数与 gauge（用于 seek / 重新配置后的新一轮统计）。
    pub fn reset(&mut self) {
        self.snapshot = MetricsSnapshot::default();
    }

    /// 尚未离开的帧数：`frames_in - frames_out - frames_dropped`，饱和处理。
    /// 这是从真实计数器**推导**的值，不是额外采集的指标。
    pub fn frames_in_flight(&self) -> u64 {
        let left = self
            .snapshot
            .frames_out
            .saturating_add(self.snapshot.frames_dropped);
        self.snapshot.frames_in.saturating_sub(left)
    }

    /// 池尝试次数（命中 + 未命中），饱和处理。
    pub fn pool_attempts(&self) -> u64 {
        self.snapshot
            .pool_hits
            .saturating_add(self.snapshot.pool_misses)
    }

    /// 池命中率；一次尝试都没有时为 `None`。由真实计数推导，不是写死分数。
    pub fn pool_hit_rate(&self) -> Option<f64> {
        let attempts = self.pool_attempts();
        if attempts == 0 {
            None
        } else {
            Some(self.snapshot.pool_hits as f64 / attempts as f64)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn new_metrics_start_at_zero() {
        assert_eq!(DecodeMetrics::new(), DecodeMetrics::default());
        assert_eq!(DecodeMetrics::new().snapshot(), MetricsSnapshot::default());
    }

    #[test]
    fn metrics_are_send_and_sync() {
        assert_send_sync::<DecodeMetrics>();
        assert_send_sync::<MetricsSnapshot>();
    }

    #[test]
    fn frame_counters_increment_independently() {
        let mut metrics = DecodeMetrics::new();
        metrics.record_frame_in();
        metrics.record_frame_in();
        metrics.record_frame_out();
        metrics.record_frame_drop();
        let s = metrics.snapshot();
        assert_eq!((s.frames_in, s.frames_out, s.frames_dropped), (2, 1, 1));
    }

    #[test]
    fn pool_hit_and_miss_counters_are_independent() {
        let mut metrics = DecodeMetrics::new();
        metrics.record_pool_hit();
        metrics.record_pool_hit();
        metrics.record_pool_miss();
        let s = metrics.snapshot();
        assert_eq!((s.pool_hits, s.pool_misses), (2, 1));
        assert_eq!(metrics.pool_attempts(), 3);
        assert_eq!(metrics.pool_hit_rate(), Some(2.0 / 3.0));
    }

    #[test]
    fn pool_hit_rate_is_none_without_attempts() {
        assert_eq!(DecodeMetrics::new().pool_hit_rate(), None);
    }

    #[test]
    fn bytes_are_gauges_not_accumulators() {
        let mut metrics = DecodeMetrics::new();
        metrics.set_bytes_used(100);
        metrics.set_bytes_used(40);
        metrics.set_bytes_reserved(200);
        let s = metrics.snapshot();
        assert_eq!((s.bytes_used, s.bytes_reserved), (40, 200));
    }

    #[test]
    fn cadence_change_counter_tracks_each_switch() {
        let mut metrics = DecodeMetrics::new();
        for _ in 0..3 {
            metrics.record_cadence_change();
        }
        assert_eq!(metrics.snapshot().cadence_changes, 3);
    }

    #[test]
    fn decode_request_counter_increments() {
        let mut metrics = DecodeMetrics::new();
        metrics.record_decode_request();
        metrics.record_decode_request();
        assert_eq!(metrics.snapshot().decode_requests, 2);
    }

    #[test]
    fn snapshot_is_a_copy_and_does_not_alias() {
        let mut metrics = DecodeMetrics::new();
        metrics.record_frame_in();
        let mut s = metrics.snapshot();
        s.frames_in = 999;
        assert_eq!(s.frames_in, 999);
        assert_eq!(metrics.snapshot().frames_in, 1);
    }

    #[test]
    fn reset_clears_every_field() {
        let mut metrics = DecodeMetrics::new();
        metrics.record_frame_in();
        metrics.record_frame_out();
        metrics.record_frame_drop();
        metrics.record_pool_hit();
        metrics.record_pool_miss();
        metrics.record_decode_request();
        metrics.record_cadence_change();
        metrics.set_bytes_used(1);
        metrics.set_bytes_reserved(2);
        metrics.reset();
        assert_eq!(metrics.snapshot(), MetricsSnapshot::default());
    }

    #[test]
    fn counters_saturate_instead_of_panicking() {
        // 子模块可访问私有字段：把计数推到边界后再自增。
        let mut metrics = DecodeMetrics {
            snapshot: MetricsSnapshot {
                frames_in: u64::MAX,
                pool_hits: u64::MAX,
                ..MetricsSnapshot::default()
            },
        };
        metrics.record_frame_in();
        metrics.record_pool_hit();
        assert_eq!(metrics.snapshot().frames_in, u64::MAX);
        assert_eq!(metrics.snapshot().pool_hits, u64::MAX);
    }

    #[test]
    fn in_flight_is_saturating_and_derived() {
        let mut metrics = DecodeMetrics::new();
        metrics.record_frame_in();
        metrics.record_frame_in();
        metrics.record_frame_out();
        metrics.record_frame_drop();
        assert_eq!(metrics.frames_in_flight(), 0);
        metrics.record_frame_in();
        assert_eq!(metrics.frames_in_flight(), 1);
    }

    #[test]
    fn snapshot_default_is_all_zero() {
        let s = MetricsSnapshot::default();
        assert_eq!(
            [
                s.frames_in,
                s.frames_out,
                s.frames_dropped,
                s.pool_hits,
                s.pool_misses,
                s.bytes_used,
                s.bytes_reserved,
                s.cadence_changes,
                s.decode_requests,
            ],
            [0; 9]
        );
    }
}

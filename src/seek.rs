//! 关键帧索引、seek 落点与 coded-frame group 重锚定（纯状态数学）。
//!
//! 对应 Chromium 的以下文件（只取**时间戳 / 关键帧**那部分，不碰 MSE 容器管线）：
//!
//! | 本模块 | Chromium |
//! |---|---|
//! | [`KeyframeIndex`] / [`KeyframeIndex::nearest_keyframe`] | `media/filters/frame_processor.h:79-80` 的 `need random access point` 与 seek 时的关键帧落点 |
//! | [`CodedFrameGroup`] / [`CodedFrameGroup::reanchor`] | `media/filters/frame_processor.h:183-200` 的 `group_start_timestamp_` / `group_end_timestamp_` / `pending_notify_all_group_start_` |
//! | 时间戳哨兵与饱和时长 | WP1 `crate::timestamp` 的 `NO_TIMESTAMP` / `saturating_duration`（对应 `timestamp_constants.h`）|
//!
//! # 刻意不迁移的部分
//!
//! 真实的 demuxer seek 要读容器索引、驱动解复用器与解码器复位；这些属于
//! B6（MSE 容器侧管线）边界，本模块只回答"给定一张关键帧表，target 落在
//! 哪一帧、group 的起止时间戳怎么改"。字节偏移来自调用方（例如容器索引），
//! 本模块**不读文件、不解码、不猜偏移**。
//!
//! 时间戳哨兵与饱和算术一律用 WP1 的 `crate::timestamp` 限定路径，避免与
//! `buffer_queue::NO_TIMESTAMP`、`frame_pool::ManualClock` 的同名定义混用。

use crate::timestamp;

/// 索引里的一条关键帧记录。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyframeEntry {
    /// 该关键帧的呈现时间戳（微秒）。
    pub timestamp: i64,
    /// 该关键帧在原始码流中的字节偏移（由调用方填入）。
    pub byte_offset: u64,
}

/// 索引写入 / seek 查询的失败原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeekError {
    /// `NO_TIMESTAMP` 不能作为关键帧锚点。
    NoTimestamp,
    /// 同一时间戳已经有记录；索引以时间戳为键，不接受重复。
    DuplicateTimestamp,
}

impl std::fmt::Display for SeekError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoTimestamp => f.write_str("kNoTimestamp is not a seek anchor"),
            Self::DuplicateTimestamp => f.write_str("duplicate keyframe timestamp"),
        }
    }
}

impl std::error::Error for SeekError {}

/// 有序关键帧索引：按呈现时间戳升序保存 `(timestamp, byte_offset)`。
///
/// 插入允许乱序（内部二分定位），查询全部是 O(log n) 或 O(n) 的纯只读数学。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyframeIndex {
    entries: Vec<KeyframeEntry>,
}

impl KeyframeIndex {
    pub fn new() -> Self {
        Self::default()
    }

    /// 插入一条关键帧。重复时间戳原地**不覆盖**——重复锚点会产生两个互相
    /// 矛盾的 seek 落点，调用方应先决定该保留哪一条。
    pub fn insert(&mut self, timestamp: i64, byte_offset: u64) -> Result<(), SeekError> {
        if timestamp == timestamp::NO_TIMESTAMP {
            return Err(SeekError::NoTimestamp);
        }
        match self
            .entries
            .binary_search_by_key(&timestamp, |entry| entry.timestamp)
        {
            Ok(_) => Err(SeekError::DuplicateTimestamp),
            Err(position) => {
                self.entries.insert(
                    position,
                    KeyframeEntry {
                        timestamp,
                        byte_offset,
                    },
                );
                Ok(())
            }
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn entries(&self) -> &[KeyframeEntry] {
        &self.entries
    }

    /// 清掉整张索引（重新 seek / 换流时调用）。
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// 距离 `timestamp` 最近的关键帧：距离相等时取**较早**的那个。
    ///
    /// 用 `i128` 算绝对距离，避免 `i64::MIN`/`i64::MAX` 两端相减回绕。
    /// 空索引或 `NO_TIMESTAMP` 查询返回 `None`。
    pub fn nearest_keyframe(&self, timestamp: i64) -> Option<&KeyframeEntry> {
        if timestamp == timestamp::NO_TIMESTAMP || self.entries.is_empty() {
            return None;
        }
        self.entries.iter().min_by_key(|entry| {
            let distance = (i128::from(timestamp) - i128::from(entry.timestamp)).unsigned_abs();
            (distance, entry.timestamp)
        })
    }

    /// seek 真正可用的落点：**不晚于**目标时间戳的最后一个关键帧。
    ///
    /// 关键帧之后的帧无法独立解码，所以 seek 不能选"最近但在目标之后"的
    /// 关键帧；只有目标落在首关键帧之前时才退回首帧。
    pub fn keyframe_at_or_before(&self, timestamp: i64) -> Option<&KeyframeEntry> {
        if timestamp == timestamp::NO_TIMESTAMP {
            return None;
        }
        self.entries
            .iter()
            .take_while(|entry| entry.timestamp <= timestamp)
            .last()
    }

    /// 不早于目标时间戳的第一个关键帧（正向扫描 / 边界测试用）。
    pub fn keyframe_at_or_after(&self, timestamp: i64) -> Option<&KeyframeEntry> {
        if timestamp == timestamp::NO_TIMESTAMP {
            return None;
        }
        self.entries
            .iter()
            .find(|entry| entry.timestamp >= timestamp)
    }

    /// 生成一份 seek 计划：锚点 + 目标相对锚点的时间戳偏移。
    ///
    /// 偏移用饱和减法，极端时间戳不会回绕。调用方随后可把该偏移交给
    /// [`CodedFrameGroup::reanchor`] 重设 group 起止时间。
    pub fn plan_seek(&self, requested_timestamp: i64) -> Option<SeekPlan> {
        if requested_timestamp == timestamp::NO_TIMESTAMP {
            return None;
        }
        let anchor = self
            .keyframe_at_or_before(requested_timestamp)
            .or_else(|| self.entries.first())?;
        Some(SeekPlan {
            anchor: *anchor,
            requested_timestamp,
            timestamp_offset: requested_timestamp.saturating_sub(anchor.timestamp),
        })
    }
}

/// 一次 seek 的纯数学结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeekPlan {
    /// 落在的关键帧（含字节偏移）。
    pub anchor: KeyframeEntry,
    /// 调用方请求的呈现时间戳。
    pub requested_timestamp: i64,
    /// `requested_timestamp - anchor.timestamp`（饱和）。
    pub timestamp_offset: i64,
}

impl SeekPlan {
    /// 把任意旧时间戳按本次 seek 的偏移重锚（饱和加法）。
    pub fn rebased_timestamp(&self, old_timestamp: i64) -> i64 {
        old_timestamp.saturating_add(self.timestamp_offset)
    }
}

/// 一帧进入 coded-frame group 后的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupAction {
    /// 帧被接受，返回重算后的 group 起止时间戳。
    Accepted { group_start: i64, group_end: i64 },
    /// 还需要随机访问点：非关键帧被丢弃，group 不变。
    WaitForRandomAccessPoint,
    /// `NO_TIMESTAMP` 的帧不参与 group 计算。
    IgnoreNoTimestamp,
}

/// coded-frame group 的起止时间戳与"需要随机访问点"标志。
///
/// 对应 `frame_processor.h:183-200`：`group_start_timestamp_` 初始为
/// `kNoTimestamp`，`group_end_timestamp_` 初始为 0，
/// `pending_notify_all_group_start_` 初始为 `true`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodedFrameGroup {
    group_start: i64,
    group_end: i64,
    needs_random_access_point: bool,
}

impl Default for CodedFrameGroup {
    fn default() -> Self {
        Self::new()
    }
}

impl CodedFrameGroup {
    pub const fn new() -> Self {
        Self {
            group_start: timestamp::NO_TIMESTAMP,
            group_end: 0,
            needs_random_access_point: true,
        }
    }

    pub const fn group_start(&self) -> i64 {
        self.group_start
    }

    pub const fn group_end(&self) -> i64 {
        self.group_end
    }

    pub const fn needs_random_access_point(&self) -> bool {
        self.needs_random_access_point
    }

    /// `group_end - group_start`（饱和）；group 尚未开始时为 0。
    pub const fn duration(&self) -> i64 {
        if self.group_start == timestamp::NO_TIMESTAMP {
            0
        } else {
            timestamp::saturating_duration(self.group_start, self.group_end)
        }
    }

    /// 设置"下一个可接受的必须是关键帧"（seek / parser reset 后的常规做法）。
    pub fn require_random_access_point(&mut self) {
        self.needs_random_access_point = true;
    }

    /// 常规消费一帧：关键帧到达时会清掉随机访问点标志并把 group 重锚到它。
    ///
    /// `duration < 0` 视为 0：异常负时长不能让 `group_end` 倒退。
    pub fn accept_frame(
        &mut self,
        frame_timestamp: i64,
        frame_duration: i64,
        is_key_frame: bool,
    ) -> GroupAction {
        if frame_timestamp == timestamp::NO_TIMESTAMP {
            return GroupAction::IgnoreNoTimestamp;
        }
        if self.needs_random_access_point {
            if !is_key_frame {
                return GroupAction::WaitForRandomAccessPoint;
            }
            self.needs_random_access_point = false;
            self.group_start = frame_timestamp;
            self.group_end = frame_timestamp;
        }
        if self.group_start == timestamp::NO_TIMESTAMP {
            self.group_start = frame_timestamp;
        }
        let end = frame_timestamp.saturating_add(frame_duration.max(0));
        if end > self.group_end {
            self.group_end = end;
        }
        GroupAction::Accepted {
            group_start: self.group_start,
            group_end: self.group_end,
        }
    }

    /// 用 seek 计划重锚整个 group：起点是请求的目标时间，终点是目标 + 首帧时长。
    ///
    /// 锚点本身是关键帧，所以这里直接清掉"需要随机访问点"标志。
    pub fn reanchor(&mut self, plan: &SeekPlan, first_frame_duration: i64) {
        self.group_start = plan.requested_timestamp;
        self.group_end = plan
            .requested_timestamp
            .saturating_add(first_frame_duration.max(0));
        self.needs_random_access_point = false;
    }

    /// 显式开始一个 group（DTS 不连续 / parser reset 后）。
    pub fn begin_group(&mut self, start_timestamp: i64, duration: i64) {
        self.group_start = start_timestamp;
        self.group_end = start_timestamp.saturating_add(duration.max(0));
        self.needs_random_access_point = true;
    }

    /// 回到初始状态（对应 `FrameProcessor::Reset()` 的种子状态）。
    pub fn reset(&mut self) {
        *self = Self::new();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index_with(entries: &[(i64, u64)]) -> KeyframeIndex {
        let mut index = KeyframeIndex::new();
        for &(timestamp, offset) in entries {
            index.insert(timestamp, offset).expect("valid keyframe");
        }
        index
    }

    #[test]
    fn empty_index_has_no_nearest_keyframe() {
        let index = KeyframeIndex::new();
        assert!(index.is_empty());
        assert_eq!(index.len(), 0);
        assert_eq!(index.nearest_keyframe(0), None);
        assert_eq!(index.keyframe_at_or_before(0), None);
        assert_eq!(index.keyframe_at_or_after(0), None);
        assert_eq!(index.plan_seek(0), None);
    }

    #[test]
    fn nearest_keyframe_picks_closest_with_earlier_tie_break() {
        let index = index_with(&[(0, 10), (1_000, 20), (2_000, 30)]);
        assert_eq!(
            index.nearest_keyframe(900).map(|e| e.timestamp),
            Some(1_000)
        );
        assert_eq!(
            index.nearest_keyframe(1_400).map(|e| e.timestamp),
            Some(1_000)
        );
        // 500 到 0 与 1000 等距：取较早的 0。
        assert_eq!(index.nearest_keyframe(500).map(|e| e.timestamp), Some(0));
    }

    #[test]
    fn nearest_keyframe_handles_extreme_boundaries_without_overflow() {
        let index = index_with(&[(i64::MIN + 1, 1), (i64::MAX, 2)]);
        assert_eq!(
            index.nearest_keyframe(i64::MAX).map(|e| e.byte_offset),
            Some(2)
        );
        assert_eq!(
            index.nearest_keyframe(i64::MIN + 1).map(|e| e.byte_offset),
            Some(1)
        );
        assert_eq!(index.nearest_keyframe(timestamp::NO_TIMESTAMP), None);
    }

    #[test]
    fn at_or_before_and_at_or_after_cover_search_boundaries() {
        let index = index_with(&[(100, 1), (300, 2), (500, 3)]);
        assert_eq!(index.keyframe_at_or_before(99), None);
        assert_eq!(
            index.keyframe_at_or_before(100).map(|e| e.timestamp),
            Some(100)
        );
        assert_eq!(
            index.keyframe_at_or_before(450).map(|e| e.timestamp),
            Some(300)
        );
        assert_eq!(
            index.keyframe_at_or_after(100).map(|e| e.timestamp),
            Some(100)
        );
        assert_eq!(index.keyframe_at_or_after(501), None);
    }

    #[test]
    fn insert_sorts_out_of_order_entries_and_rejects_duplicates() {
        let mut index = KeyframeIndex::new();
        assert_eq!(index.insert(300, 3), Ok(()));
        assert_eq!(index.insert(100, 1), Ok(()));
        assert_eq!(index.insert(200, 2), Ok(()));
        assert_eq!(index.insert(200, 99), Err(SeekError::DuplicateTimestamp));
        assert_eq!(
            index.insert(timestamp::NO_TIMESTAMP, 0),
            Err(SeekError::NoTimestamp)
        );
        assert_eq!(
            index
                .entries()
                .iter()
                .map(|e| e.timestamp)
                .collect::<Vec<_>>(),
            vec![100, 200, 300]
        );
        assert_eq!(index.len(), 3);
    }

    #[test]
    fn plan_seek_uses_keyframe_at_or_before_and_computes_offset() {
        let index = index_with(&[(100, 11), (300, 22), (500, 33)]);
        let plan = index.plan_seek(450).expect("seek plan");
        assert_eq!(
            plan.anchor,
            KeyframeEntry {
                timestamp: 300,
                byte_offset: 22
            }
        );
        assert_eq!(plan.timestamp_offset, 150);
        assert_eq!(plan.rebased_timestamp(320), 470);
        // 目标早于首关键帧时退回首帧。
        let plan = index.plan_seek(50).expect("seek plan");
        assert_eq!(plan.anchor.timestamp, 100);
        assert_eq!(plan.timestamp_offset, -50);
        assert_eq!(index.plan_seek(timestamp::NO_TIMESTAMP), None);
    }

    #[test]
    fn clear_resets_the_index() {
        let mut index = index_with(&[(100, 1), (200, 2)]);
        index.clear();
        assert!(index.is_empty());
        assert_eq!(index.nearest_keyframe(100), None);
        assert_eq!(index, KeyframeIndex::new());
    }

    #[test]
    fn group_waits_for_random_access_point_then_reanchors_on_keyframe() {
        let mut group = CodedFrameGroup::new();
        assert_eq!(group.group_start(), timestamp::NO_TIMESTAMP);
        assert_eq!(group.group_end(), 0);
        assert!(group.needs_random_access_point());
        assert_eq!(group.duration(), 0);

        assert_eq!(
            group.accept_frame(10, 5, false),
            GroupAction::WaitForRandomAccessPoint
        );
        assert_eq!(group.group_start(), timestamp::NO_TIMESTAMP);
        assert_eq!(
            group.accept_frame(20, 10, true),
            GroupAction::Accepted {
                group_start: 20,
                group_end: 30,
            }
        );
        assert!(!group.needs_random_access_point());
        assert_eq!(group.duration(), 10);
        assert_eq!(
            group.accept_frame(30, 10, false),
            GroupAction::Accepted {
                group_start: 20,
                group_end: 40,
            }
        );
    }

    #[test]
    fn group_reanchor_uses_seek_plan_and_clears_rap_flag() {
        let index = index_with(&[(100, 7), (400, 8)]);
        let plan = index.plan_seek(350).expect("seek plan");
        let mut group = CodedFrameGroup::new();
        group.reanchor(&plan, 20);
        assert_eq!(group.group_start(), 350);
        assert_eq!(group.group_end(), 370);
        assert_eq!(group.duration(), 20);
        assert!(!group.needs_random_access_point());

        // group 重锚后仍接受普通帧并推进 group_end。
        group.accept_frame(370, 20, false);
        assert_eq!(group.group_end(), 390);
    }

    #[test]
    fn group_ignores_no_timestamp_and_clamps_negative_duration() {
        let mut group = CodedFrameGroup::new();
        assert_eq!(
            group.accept_frame(timestamp::NO_TIMESTAMP, 10, true),
            GroupAction::IgnoreNoTimestamp
        );
        assert!(group.needs_random_access_point());
        group.require_random_access_point();
        group.accept_frame(50, -100, true);
        assert_eq!(group.group_start(), 50);
        assert_eq!(group.group_end(), 50);
        assert_eq!(group.duration(), 0);
    }

    #[test]
    fn group_reset_and_begin_group_restore_seed_state() {
        let mut group = CodedFrameGroup::new();
        group.accept_frame(10, 10, true);
        group.begin_group(100, 0);
        assert_eq!(group.group_start(), 100);
        assert!(group.needs_random_access_point());
        group.reset();
        assert_eq!(group, CodedFrameGroup::new());

        let mut group = CodedFrameGroup::new();
        group.accept_frame(i64::MAX - 5, 10, true);
        assert_eq!(group.group_end(), i64::MAX, "duration must saturate");
    }

    #[test]
    fn seek_error_implements_display() {
        assert_eq!(
            SeekError::NoTimestamp.to_string(),
            "kNoTimestamp is not a seek anchor"
        );
        assert_eq!(
            SeekError::DuplicateTimestamp.to_string(),
            "duplicate keyframe timestamp"
        );
    }
}

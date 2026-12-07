//! 有序解码缓冲队列：时间戳排序、in-order 时长、内存记账。
//!
//! 对应 Chromium `media/base/decoder_buffer_queue.{h,cc}`。逐条对齐其语义：
//!
//! - 队列本身按**入队顺序**保存所有缓冲；只有时间戳非 `kNoTimestamp` 且
//!   **不小于**已见最大有效时间戳的缓冲才进入 in-order 子集；
//! - [`DecoderBufferQueue::duration()`] 只看 in-order 子集的首尾时间戳之差，
//!   单个缓冲的 `duration` 字段**完全不参与**计算；
//! - push / pop 同步增减 `memory_usage_in_bytes`，口径由
//!   [`crate::buffer::DecoderBuffer::memory_usage()`] 定义。
//!
//! 非线程安全：与 Chromium 一样，同步由调用方保证。纯 Rust，无线程池、
//! 无 unsafe、无新依赖。

use std::collections::VecDeque;
use std::fmt;

use crate::buffer::DecoderBuffer;

/// 无效 / 缺失时间戳（`base::TimeDelta::Min()` 的本 crate 表达）。
///
/// WP1 若另有同名常量，WP5 接线时可统一 re-export；此处不依赖 WP1，
/// 以保证本模块独立可测。
pub const NO_TIMESTAMP: i64 = i64::MIN;

/// `push()` 失败的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushError {
    /// Chromium 明确禁止把 EOS 缓冲放进队列（`DCHECK(!buffer->end_of_stream())`）。
    EndOfStream,
}

impl fmt::Display for PushError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EndOfStream => f.write_str("end-of-stream buffer cannot be queued"),
        }
    }
}

impl std::error::Error for PushError {}

/// 队列内部条目。`id` 是入队时分配的唯一序号，用来在 pop 时精确判断
/// 该缓冲是否位于 in-order 子集头部——Chromium 用 `scoped_refptr` 的指针
/// 相等做这件事，本 crate 的缓冲是按值持有的，所以用 id 代替。
#[derive(Debug)]
struct QueueEntry {
    id: u64,
    buffer: DecoderBuffer,
}

/// 维护一串时间戳递增的缓冲，并单独跟踪其中的 in-order 子集。
#[derive(Debug)]
pub struct DecoderBufferQueue {
    queue: VecDeque<QueueEntry>,
    /// in-order 子集的 `(id, timestamp)`，顺序与子集在队列中的顺序一致。
    in_order: VecDeque<(u64, i64)>,
    /// 已见的最大有效时间戳。
    earliest_valid_timestamp: i64,
    memory_usage_in_bytes: usize,
    next_id: u64,
}

impl Default for DecoderBufferQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl DecoderBufferQueue {
    /// 新建空队列。
    pub fn new() -> Self {
        Self {
            queue: VecDeque::new(),
            in_order: VecDeque::new(),
            earliest_valid_timestamp: NO_TIMESTAMP,
            memory_usage_in_bytes: 0,
            next_id: 0,
        }
    }

    /// 把缓冲追加到队尾，并同步记账。
    ///
    /// - EOS 缓冲被拒绝，账目不变；
    /// - 无时间戳的缓冲进入主队列、计入内存，但不进 in-order 子集；
    /// - 时间戳小于「目前为止见过的最大有效时间戳」的乱序缓冲同样只进
    ///   主队列。等于最大值的缓冲按 Chromium 的实现**保留**（其判断是 `<`，
    ///   尽管头文件注释写的是 strictly increasing）。
    pub fn push(&mut self, buffer: DecoderBuffer) -> Result<(), PushError> {
        if buffer.is_end_of_stream() {
            return Err(PushError::EndOfStream);
        }

        self.memory_usage_in_bytes += buffer.memory_usage();
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        let timestamp = buffer.timestamp();
        self.queue.push_back(QueueEntry { id, buffer });

        if timestamp == NO_TIMESTAMP {
            return Ok(());
        }
        if self.earliest_valid_timestamp == NO_TIMESTAMP {
            self.earliest_valid_timestamp = timestamp;
        }
        if timestamp < self.earliest_valid_timestamp {
            return Ok(());
        }
        self.earliest_valid_timestamp = timestamp;
        self.in_order.push_back((id, timestamp));
        Ok(())
    }

    /// 队首缓冲的只读引用；空队列返回 `None`。
    pub fn front(&self) -> Option<&DecoderBuffer> {
        self.queue.front().map(|entry| &entry.buffer)
    }

    /// 队首缓冲的可写引用。
    ///
    /// Chromium 允许调用方原地修改 `Front()` 返回的缓冲。注意：修改
    /// `timestamp()` 会让 in-order 子集的缓存失效——这与 Chromium 的行为
    /// 一致，调用方不应在队列里改写时间戳。
    pub fn front_mut(&mut self) -> Option<&mut DecoderBuffer> {
        self.queue.front_mut().map(|entry| &mut entry.buffer)
    }

    /// 弹出队首，同步扣减内存账；空队列返回 `None`。
    pub fn pop(&mut self) -> Option<DecoderBuffer> {
        let entry = self.queue.pop_front()?;
        let usage = entry.buffer.memory_usage();
        self.memory_usage_in_bytes = self
            .memory_usage_in_bytes
            .checked_sub(usage)
            .expect("queue memory accounting underflow");
        if self.in_order.front().is_some_and(|(id, _)| *id == entry.id) {
            self.in_order.pop_front();
        }
        Some(entry.buffer)
    }

    /// 清空所有缓冲并归零账目（对应 Chromium `Clear()`）。
    pub fn clear(&mut self) {
        self.queue.clear();
        self.in_order.clear();
        self.earliest_valid_timestamp = NO_TIMESTAMP;
        self.memory_usage_in_bytes = 0;
    }

    /// 队列是否为空。
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// 主队列里的缓冲数。
    pub fn len(&self) -> usize {
        self.queue.len()
    }

    /// Chromium 的同名查询，等价于 [`Self::len`]。
    pub fn queue_size(&self) -> usize {
        self.queue.len()
    }

    /// in-order 子集的缓冲数。少于 2 个时 [`Self::duration`] 为 0。
    pub fn in_order_len(&self) -> usize {
        self.in_order.len()
    }

    /// in-order 子集首尾时间戳之差（微秒）。
    ///
    /// 单个缓冲自带的 `duration` 字段**不参与**计算：队列时长完全由
    /// 时间戳推断。Chromium 的注释明确要求「至少 2 个有序缓冲」才算。
    pub fn duration(&self) -> i64 {
        if self.in_order.len() < 2 {
            return 0;
        }
        let start = self.in_order.front().expect("checked len").1;
        let end = self.in_order.back().expect("checked len").1;
        end - start
    }

    /// 当前记账的字节数。
    pub fn memory_usage_in_bytes(&self) -> usize {
        self.memory_usage_in_bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::DecoderBufferSideData;

    #[test]
    fn empty_queue_has_zero_duration_and_memory() {
        let mut queue = DecoderBufferQueue::new();
        assert!(queue.is_empty());
        assert_eq!(queue.len(), 0);
        assert_eq!(queue.in_order_len(), 0);
        assert_eq!(queue.duration(), 0);
        assert_eq!(queue.memory_usage_in_bytes(), 0);
        assert!(queue.front().is_none());
        assert!(queue.pop().is_none());
    }

    #[test]
    fn push_and_pop_keep_memory_accounting_in_sync() {
        let mut queue = DecoderBufferQueue::new();
        queue.push(DecoderBuffer::new(vec![0; 4], 0, 10)).unwrap();
        queue.push(DecoderBuffer::new(vec![0; 6], 10, 10)).unwrap();
        assert_eq!(queue.memory_usage_in_bytes(), 10);
        assert_eq!(queue.len(), 2);
        assert_eq!(queue.duration(), 10);

        let first = queue.pop().expect("first buffer");
        assert_eq!(first.timestamp(), 0);
        assert_eq!(queue.memory_usage_in_bytes(), 6);
        assert_eq!(queue.in_order_len(), 1);
        assert_eq!(queue.duration(), 0);

        queue.pop().expect("second buffer");
        assert_eq!(queue.memory_usage_in_bytes(), 0);
        assert!(queue.is_empty());
    }

    #[test]
    fn side_data_bytes_are_counted_in_memory_accounting() {
        let mut buffer = DecoderBuffer::new(vec![1, 2], 0, 0);
        buffer.set_side_data(DecoderBufferSideData {
            spatial_layers: vec![0, 1],
            alpha_data: vec![7; 3],
            ..DecoderBufferSideData::default()
        });
        let mut queue = DecoderBufferQueue::new();
        queue.push(buffer).unwrap();
        assert_eq!(queue.memory_usage_in_bytes(), 2 + 2 * 4 + 3);
        queue.pop();
        assert_eq!(queue.memory_usage_in_bytes(), 0);
    }

    #[test]
    fn no_timestamp_buffer_is_counted_but_excluded_from_duration() {
        let mut queue = DecoderBufferQueue::new();
        queue
            .push(DecoderBuffer::new(vec![1; 2], NO_TIMESTAMP, 0))
            .unwrap();
        queue.push(DecoderBuffer::new(vec![1], 100, 0)).unwrap();
        queue.push(DecoderBuffer::new(vec![1], 200, 0)).unwrap();

        assert_eq!(queue.len(), 3);
        assert_eq!(queue.memory_usage_in_bytes(), 4);
        assert_eq!(queue.in_order_len(), 2);
        assert_eq!(queue.duration(), 100);
    }

    #[test]
    fn out_of_order_buffer_is_counted_but_excluded_from_duration() {
        let mut queue = DecoderBufferQueue::new();
        queue.push(DecoderBuffer::new(vec![1], 100, 0)).unwrap();
        // 乱序：时间戳小于已见的 100。
        queue.push(DecoderBuffer::new(vec![1], 50, 0)).unwrap();
        queue.push(DecoderBuffer::new(vec![1], 300, 0)).unwrap();

        assert_eq!(queue.len(), 3);
        assert_eq!(queue.memory_usage_in_bytes(), 3);
        assert_eq!(queue.in_order_len(), 2);
        assert_eq!(queue.duration(), 200);

        // 弹出乱序缓冲时 in-order 子集不受影响。
        queue.pop();
        queue.pop();
        assert_eq!(queue.in_order_len(), 1);
        assert_eq!(queue.duration(), 0);
    }

    #[test]
    fn equal_timestamps_stay_in_order_like_chromium() {
        let mut queue = DecoderBufferQueue::new();
        queue.push(DecoderBuffer::new(vec![1], 100, 0)).unwrap();
        queue.push(DecoderBuffer::new(vec![1], 100, 0)).unwrap();
        assert_eq!(queue.in_order_len(), 2);
        assert_eq!(queue.duration(), 0);
    }

    #[test]
    fn end_of_stream_push_is_rejected_without_touching_accounts() {
        let mut queue = DecoderBufferQueue::new();
        queue.push(DecoderBuffer::new(vec![1, 2], 0, 0)).unwrap();
        let before = queue.memory_usage_in_bytes();
        assert_eq!(
            queue.push(DecoderBuffer::end_of_stream(10)),
            Err(PushError::EndOfStream)
        );
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.memory_usage_in_bytes(), before);
    }

    #[test]
    fn clear_resets_everything() {
        let mut queue = DecoderBufferQueue::new();
        queue.push(DecoderBuffer::new(vec![1, 2, 3], 0, 0)).unwrap();
        queue.push(DecoderBuffer::new(vec![1], 10, 0)).unwrap();
        queue.clear();
        assert!(queue.is_empty());
        assert_eq!(queue.in_order_len(), 0);
        assert_eq!(queue.duration(), 0);
        assert_eq!(queue.memory_usage_in_bytes(), 0);
    }

    #[test]
    fn front_and_front_mut_expose_the_queued_buffer() {
        let mut queue = DecoderBufferQueue::new();
        queue.push(DecoderBuffer::new(vec![5], 7, 0)).unwrap();
        assert_eq!(queue.front().unwrap().timestamp(), 7);
        queue.front_mut().unwrap().set_duration(42);
        assert_eq!(queue.front().unwrap().duration(), 42);
    }
}

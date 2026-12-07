//! 帧与 CPU 缓冲的复用池（WP3）。
//!
//! 对应 Chromium `media/base/video_frame_pool.{h,cc}`（LRU 空闲链表、命中改时间戳、
//! 参数变化清池、10 秒陈旧驱逐、销毁观察器归还）与
//! `media/base/frame_buffer_pool.{h,cc}`（CPU 内存空闲链表、`held_by_library` /
//! `held_by_frame` 双计数、复用不清零、bytes_used / bytes_reserved 记账）。
//!
//! # 与 D3D12 readback staging 复用的同构点
//!
//! 文档 §7 点出的三处 Chromium 机制在这里只用**纯逻辑**表达：
//!
//! - `D3DPictureBuffer::shared_decode_fence_`（`d3d_picture_buffer.h:145-147`）
//!   的"前一访问完成前不再写入"，对应本模块的 [`LeaseToken`] + 借用计数：
//!   资源仍被租出时不会回到空闲链表，因此不可能被覆盖；租约消失即"访问完成"。
//! - `in_client_use()` / `in_picture_use()` 的两类借用，对应
//!   [`BufferLease`]（库持有）与 [`FrameBufferHold`]（帧持有）—— 两者都归零
//!   才允许复用，正是 `FrameBufferPool::IsUsedLocked` 的双计数模型。
//! - `CopyingTexture2DWrapper` 自持目标纹理，对应租约在 drop 之前一直持有
//!   自己的分配（含 `Arc`/`NativeResourceOwner`），不会每次访问都新建。
//!
//! GPU 栅栏、mailbox、共享纹理仍留在各自后端；本模块只做安全 Rust 的整数与
//! 状态机，不引入依赖、不引入 `unsafe`、不读系统时间（时钟由 [`PoolClock`] 注入）。

use crate::frame::{FrameReleaseObserver, VideoFrame, VideoFrameLayout, VideoPixelFormat};
use crate::geometry::{Rect, Size};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Instant;

/// 陈旧帧/缓冲的时限：10 秒。对应 `video_frame_pool.cc:140` 的
/// `kStaleFrameLimit` 与 `frame_buffer_pool.h:77` 的 `kStaleFrameLimitSecs`。
pub const STALE_LIMIT_MICROS: i64 = 10_000_000;

/// 池使用的单调时钟（微秒）。测试注入 [`ManualClock`]，生产用 [`MonotonicClock`]。
/// 池自己**从不**直接读系统时间。
pub trait PoolClock: Send + Sync {
    fn now_micros(&self) -> i64;
}

/// 生产用单调时钟：`Instant` 起点 + 经过的微秒，不会因系统时间调整而倒退。
#[derive(Debug)]
pub struct MonotonicClock {
    origin: Instant,
}

impl Default for MonotonicClock {
    fn default() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl PoolClock for MonotonicClock {
    fn now_micros(&self) -> i64 {
        self.origin.elapsed().as_micros() as i64
    }
}

/// 可注入的手动单调时钟：多个句柄共享同一个原子值，推进后池立刻看到。
#[derive(Debug, Clone, Default)]
pub struct ManualClock {
    now: Arc<AtomicI64>,
}

impl ManualClock {
    pub fn new(initial_micros: i64) -> Self {
        Self {
            now: Arc::new(AtomicI64::new(initial_micros)),
        }
    }

    pub fn set(&self, micros: i64) {
        self.now.store(micros, Ordering::SeqCst);
    }

    pub fn advance(&self, delta_micros: i64) {
        self.now.fetch_add(delta_micros, Ordering::SeqCst);
    }
}

impl PoolClock for ManualClock {
    fn now_micros(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }
}

/// 租约标识：`id` 是分配身份，`generation` 是同一身份内的重分配代数。
///
/// 这是"访问完成信号"的纯逻辑版本：`id` 不变说明命中复用（地址/持有者不变）；
/// `generation` 递增说明旧槽被新分配替换，此时拿旧 token 的归还回调**不能**
/// 误伤新分配（对应栅栏未完成时不得覆盖同一资源）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LeaseToken {
    id: u64,
    generation: u64,
}

impl LeaseToken {
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }
}

/// 池的真实计数快照（可直接喂给 WP1 `metrics::DecodeMetrics`，本模块不依赖它）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PoolUsage {
    /// 命中空闲链表、直接复用的次数。
    pub hits: u64,
    /// 需要新建分配（或分配失败）的次数。
    pub misses: u64,
    /// 租约归还到池的次数。
    pub returns: u64,
    /// 因超过 10 秒陈旧时限被驱逐的次数。
    pub stale_evictions: u64,
    /// 当前仍被租出的字节数。
    pub bytes_used: usize,
    /// 当前池持有的全部字节数（含租出与空闲）。
    pub bytes_reserved: usize,
}

/// 不因单个 Mutex 中毒就 panic —— 归还发生在 drop 路径里。
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

// ---------------------------------------------------------------------------
// VideoFramePool：LRU 空闲链表 + 销毁观察器归还
// ---------------------------------------------------------------------------

struct FrameEntry {
    frame: VideoFrame,
    id: u64,
    generation: u64,
    last_use_micros: i64,
    bytes: usize,
}

struct FramePoolInner {
    /// 对应 `circular_deque<FrameEntry> frames_`；**back 是最近使用**，
    /// 命中时从 back 弹出（Chromium 的 LRU 策略），front 最陈旧。
    free: Vec<FrameEntry>,
    next_id: u64,
    is_shutdown: bool,
    clock: Arc<dyn PoolClock>,
    stale_limit_micros: i64,
    budget_bytes: Option<usize>,
    leased_bytes: usize,
    hits: u64,
    misses: u64,
    returns: u64,
    stale_evictions: u64,
}

impl FramePoolInner {
    fn now(&self) -> i64 {
        self.clock.now_micros()
    }

    fn reserved_bytes(&self) -> usize {
        self.leased_bytes + self.free.iter().map(|entry| entry.bytes).sum::<usize>()
    }

    fn evict_stale(&mut self, now: i64) {
        let limit = self.stale_limit_micros;
        let before = self.free.len();
        self.free.retain(|entry| {
            !(now > entry.last_use_micros && now.saturating_sub(entry.last_use_micros) > limit)
        });
        self.stale_evictions += (before - self.free.len()) as u64;
    }

    /// 观察器回调：最后一个包装帧克隆析构时把真实分配还回空闲链表。
    fn return_frame(&mut self, frame: VideoFrame, token: LeaseToken, bytes: usize) {
        let now = self.now();
        self.leased_bytes = self.leased_bytes.saturating_sub(bytes);
        if self.is_shutdown {
            // 池关闭后观察器不再归还（对齐 `FrameReleased()` 的 is_shutdown_ 检查）。
            return;
        }
        self.free.push(FrameEntry {
            frame,
            id: token.id,
            generation: token.generation,
            last_use_micros: now,
            bytes,
        });
        self.returns += 1;
        self.evict_stale(now);
    }
}

/// 视频帧池：对应 Chromium `VideoFramePool`。
///
/// 命中复用时平面数据**不清零**（只有新建才分配全零缓冲），只改时间戳并清元数据。
/// 池关闭后所有在外的租约都只会被丢弃，不再归还。
pub struct VideoFramePool {
    inner: Arc<Mutex<FramePoolInner>>,
}

impl Default for VideoFramePool {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoFramePool {
    pub fn new() -> Self {
        Self::with_clock(Arc::new(MonotonicClock::default()))
    }

    pub fn with_clock(clock: Arc<dyn PoolClock>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(FramePoolInner {
                free: Vec::new(),
                next_id: 1,
                is_shutdown: false,
                clock,
                stale_limit_micros: STALE_LIMIT_MICROS,
                budget_bytes: None,
                leased_bytes: 0,
                hits: 0,
                misses: 0,
                returns: 0,
                stale_evictions: 0,
            })),
        }
    }

    /// 覆盖陈旧时限（微秒）；负数按 0 处理。
    pub fn with_stale_limit(self, micros: i64) -> Self {
        lock(&self.inner).stale_limit_micros = micros.max(0);
        self
    }

    /// 设置内存预算（字节）。新建分配会使 `bytes_reserved` 超预算时返回 `None`；
    /// 命中复用不分配，因此不受预算影响。具体预算档位由 WP1 `memory.rs` 决定。
    pub fn with_budget(self, max_bytes: usize) -> Self {
        lock(&self.inner).budget_bytes = Some(max_bytes);
        self
    }

    /// 从池取帧：命中则复用并改时间戳，未命中则新建全零帧（对齐
    /// `VideoFramePool::CreateFrame()`）。参数不合法或预算不足返回 `None`。
    #[allow(clippy::too_many_arguments)]
    pub fn create_frame(
        &self,
        format: VideoPixelFormat,
        coded_size: Size,
        visible_rect: Rect,
        natural_size: Size,
        timestamp: i64,
    ) -> Option<FrameLease> {
        let mut inner = lock(&self.inner);
        if inner.is_shutdown {
            return None;
        }
        let now = inner.now();
        inner.evict_stale(now);

        // LRU：从 back 往 front 找；按 Chromium 的行为，未命中会 drain 整个池。
        while let Some(entry) = inner.free.pop() {
            if entry
                .frame
                .is_same_allocation(format, coded_size, visible_rect, natural_size)
            {
                let mut frame = entry.frame;
                frame.set_timestamp(timestamp);
                frame.clear_metadata();
                let token = LeaseToken {
                    id: entry.id,
                    generation: entry.generation,
                };
                inner.leased_bytes += entry.bytes;
                inner.hits += 1;
                drop(inner);
                return Some(self.wrap(frame, token, entry.bytes));
            }
        }

        let bytes = VideoFrameLayout::create(format, coded_size)
            .map(|layout| layout.required_buffer_size())
            .unwrap_or(0);
        if let Some(budget) = inner.budget_bytes {
            if inner.reserved_bytes().saturating_add(bytes) > budget {
                inner.misses += 1;
                return None;
            }
        }
        let Some(frame) =
            Self::new_zero_frame(format, coded_size, visible_rect, natural_size, timestamp)
        else {
            inner.misses += 1;
            return None;
        };
        let id = inner.next_id;
        inner.next_id += 1;
        inner.leased_bytes += bytes;
        inner.misses += 1;
        let token = LeaseToken { id, generation: 0 };
        drop(inner);
        Some(self.wrap(frame, token, bytes))
    }

    fn new_zero_frame(
        format: VideoPixelFormat,
        coded_size: Size,
        visible_rect: Rect,
        natural_size: Size,
        timestamp: i64,
    ) -> Option<VideoFrame> {
        let layout = VideoFrameLayout::create(format, coded_size)?;
        let planes = (0..layout.num_planes())
            .map(|index| {
                let geom = layout.planes()[index];
                vec![0u8; geom.stride * layout.plane_rows(index)]
            })
            .collect();
        // 只有新建才走这条路径 —— 新缓冲全零；复用路径绝不调用它。
        VideoFrame::from_cpu(
            format,
            coded_size,
            visible_rect,
            natural_size,
            planes,
            timestamp,
            0,
        )
    }

    /// 造包装帧：真实分配交给观察器闭包，调用方只拿到共享同一块数据的包装。
    /// 这条链里没有任何强引用回指池（闭包持 `Weak`），所以池可以被正常 drop。
    fn wrap(&self, frame: VideoFrame, token: LeaseToken, bytes: usize) -> FrameLease {
        let weak = Arc::downgrade(&self.inner);
        let original = frame.clone();
        let observer = FrameReleaseObserver::new(move || {
            if let Some(pool) = weak.upgrade() {
                lock(&pool).return_frame(original, token, bytes);
            }
        });
        FrameLease {
            frame: frame.with_release_observer(observer),
            token,
            bytes,
        }
    }

    /// 空闲帧数（对应 `GetPoolSizeForTesting()`）。
    pub fn pool_size(&self) -> usize {
        lock(&self.inner).free.len()
    }

    pub fn stats(&self) -> PoolUsage {
        let inner = lock(&self.inner);
        PoolUsage {
            hits: inner.hits,
            misses: inner.misses,
            returns: inner.returns,
            stale_evictions: inner.stale_evictions,
            bytes_used: inner.leased_bytes,
            bytes_reserved: inner.reserved_bytes(),
        }
    }

    /// 关闭池：释放空闲帧；之后的归还与新取帧都不再生效。
    pub fn shutdown(&self) {
        let mut inner = lock(&self.inner);
        inner.is_shutdown = true;
        inner.free.clear();
    }
}

/// 池取出的帧（对应 Chromium `WrapVideoFrame` 后的 `scoped_refptr`）。
///
/// 解引用即可拿到 [`VideoFrame`]，包括既有零拷贝 `bytes()` 出口。
/// 租约本身没有 drop 逻辑：归还完全由帧上的归还观察器负责，因此** cloned
/// 包装帧全部析构后**才归还，而不是第一次 clone 析构就归还。
pub struct FrameLease {
    frame: VideoFrame,
    token: LeaseToken,
    bytes: usize,
}

impl std::ops::Deref for FrameLease {
    type Target = VideoFrame;

    fn deref(&self) -> &Self::Target {
        &self.frame
    }
}

impl FrameLease {
    /// 底层的包装帧（与 `Deref` 同一个对象）。
    pub fn frame(&self) -> &VideoFrame {
        &self.frame
    }

    pub fn token(&self) -> LeaseToken {
        self.token
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }
}

// ---------------------------------------------------------------------------
// FrameBufferPool：CPU 内存空闲链表 + held_by_* 双计数
// ---------------------------------------------------------------------------

/// CPU 缓冲分配器。注入它可以观测"只在首次分配时要求清零"，也便于测试
/// 用标记字节验证复用不清零。
pub trait BufferAllocator: Send + Sync {
    fn allocate(&self, min_size: usize, zero_initialize: bool) -> Option<Arc<[u8]>>;
}

/// 默认分配器。安全 Rust 无法把未初始化字节交给调用方，所以无论
/// `zero_initialize` 是否为真，新分配都以 0 填充；该参数仍透传给注入的
/// 分配器，让策略差异是可观测的真实计数而不是空话。
#[derive(Debug, Default)]
pub struct ZeroizingAllocator;

impl BufferAllocator for ZeroizingAllocator {
    fn allocate(&self, min_size: usize, _zero_initialize: bool) -> Option<Arc<[u8]>> {
        let mut data = Vec::new();
        data.try_reserve_exact(min_size).ok()?;
        data.resize(min_size, 0);
        Some(data.into())
    }
}

struct BufferEntry {
    data: Arc<[u8]>,
    held_by_library: bool,
    held_by_frame: u32,
    last_use_micros: i64,
    id: u64,
    generation: u64,
}

impl BufferEntry {
    /// 对应 `FrameBufferPool::IsUsedLocked`：两个来源任意一个还在就算在用。
    fn is_used(&self) -> bool {
        self.held_by_library || self.held_by_frame > 0
    }
}

struct BufferPoolInner {
    buffers: Vec<BufferEntry>,
    next_id: u64,
    is_shutdown: bool,
    clock: Arc<dyn PoolClock>,
    stale_limit_micros: i64,
    zero_initialize: bool,
    allocator: Arc<dyn BufferAllocator>,
    budget_bytes: Option<usize>,
    hits: u64,
    misses: u64,
    stale_evictions: u64,
}

impl BufferPoolInner {
    fn now(&self) -> i64 {
        self.clock.now_micros()
    }

    fn bytes_used(&self) -> usize {
        self.buffers
            .iter()
            .filter(|entry| entry.is_used())
            .map(|entry| entry.data.len())
            .sum()
    }

    fn bytes_reserved(&self) -> usize {
        self.buffers.iter().map(|entry| entry.data.len()).sum()
    }

    fn find(&self, token: LeaseToken) -> Option<usize> {
        self.buffers
            .iter()
            .position(|entry| entry.id == token.id && entry.generation == token.generation)
    }

    fn evict_stale(&mut self, now: i64) {
        let limit = self.stale_limit_micros;
        let before = self.buffers.len();
        self.buffers.retain(|entry| {
            entry.is_used()
                || !(now > entry.last_use_micros
                    && now.saturating_sub(entry.last_use_micros) > limit)
        });
        self.stale_evictions += (before - self.buffers.len()) as u64;
    }

    fn erase_unused(&mut self) {
        self.buffers.retain(|entry| entry.is_used());
    }

    /// 对应 `ReleaseFrameBuffer`：库用完缓冲，但帧可能还持有它。
    fn release_library(&mut self, token: LeaseToken) {
        if let Some(index) = self.find(token) {
            self.buffers[index].held_by_library = false;
            let now = self.now();
            if !self.buffers[index].is_used() {
                self.buffers[index].last_use_micros = now;
            }
        }
    }

    /// 对应 `OnVideoFrameDestroyed`：帧持有计数减一，归零后更新使用时间并驱逐陈旧项。
    fn release_frame_hold(&mut self, token: LeaseToken) {
        if let Some(index) = self.find(token) {
            self.buffers[index].held_by_frame = self.buffers[index].held_by_frame.saturating_sub(1);
            let now = self.now();
            if !self.buffers[index].is_used() {
                self.buffers[index].last_use_micros = now;
            }
            if self.is_shutdown {
                self.erase_unused();
            } else {
                self.evict_stale(now);
            }
        }
    }
}

/// CPU 缓冲池：对应 Chromium `FrameBufferPool`。
pub struct FrameBufferPool {
    inner: Arc<Mutex<BufferPoolInner>>,
}

impl Default for FrameBufferPool {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameBufferPool {
    pub fn new() -> Self {
        Self::with_clock(Arc::new(MonotonicClock::default()))
    }

    pub fn with_clock(clock: Arc<dyn PoolClock>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(BufferPoolInner {
                buffers: Vec::new(),
                next_id: 1,
                is_shutdown: false,
                clock,
                stale_limit_micros: STALE_LIMIT_MICROS,
                zero_initialize: true,
                allocator: Arc::new(ZeroizingAllocator),
                budget_bytes: None,
                hits: 0,
                misses: 0,
                stale_evictions: 0,
            })),
        }
    }

    /// 覆盖陈旧时限（微秒）。
    pub fn with_stale_limit(self, micros: i64) -> Self {
        lock(&self.inner).stale_limit_micros = micros.max(0);
        self
    }

    /// 新分配是否要求清零。默认 `true`（FFmpeg 首次分配必须 zero-init 的约定）；
    /// 复用**永远不清零**，与 `zero_initialize_memory` 无关。
    pub fn with_zero_initialize(self, enabled: bool) -> Self {
        lock(&self.inner).zero_initialize = enabled;
        self
    }

    /// 替换分配器（测试可用标记字节验证"复用不清零"）。
    pub fn with_allocator(self, allocator: Arc<dyn BufferAllocator>) -> Self {
        lock(&self.inner).allocator = allocator;
        self
    }

    /// 设置内存预算（字节）。新分配会让 `bytes_reserved` 超预算时返回 `None`。
    pub fn with_budget(self, max_bytes: usize) -> Self {
        lock(&self.inner).budget_bytes = Some(max_bytes);
        self
    }

    fn fits_budget(inner: &BufferPoolInner, additional_bytes: usize) -> bool {
        match inner.budget_bytes {
            Some(max) => inner.bytes_reserved().saturating_add(additional_bytes) <= max,
            None => true,
        }
    }

    /// 借出一块至少 `min_size` 字节的缓冲（对应 `GetFrameBuffer()`）。
    /// 空闲条目优先复用；不够大才在**同一槽**重分配并递增 `generation`。
    pub fn get_frame_buffer(&self, min_size: usize) -> Option<BufferLease> {
        let mut inner = lock(&self.inner);
        if inner.is_shutdown {
            return None;
        }
        let now = inner.now();
        inner.evict_stale(now);

        let slot = inner.buffers.iter().position(|entry| !entry.is_used());
        let (index, token, data) = if let Some(index) = slot {
            let existing_len = inner.buffers[index].data.len();
            if existing_len >= min_size {
                inner.hits += 1;
                inner.buffers[index].held_by_library = true;
                let token = LeaseToken {
                    id: inner.buffers[index].id,
                    generation: inner.buffers[index].generation,
                };
                (index, token, Arc::clone(&inner.buffers[index].data))
            } else {
                // 复用槽位但重分配（Chromium 先释放旧内存再 AllocateMemory）。
                let delta = min_size.saturating_sub(existing_len);
                if !Self::fits_budget(&inner, delta) {
                    inner.misses += 1;
                    return None;
                }
                let allocated = (inner.allocator).allocate(min_size, inner.zero_initialize);
                let Some(data) = allocated else {
                    // 分配失败：移除该条目（对齐 `frame_buffers_.erase(it)`）。
                    inner.buffers.remove(index);
                    inner.misses += 1;
                    return None;
                };
                let generation = inner.buffers[index].generation + 1;
                inner.buffers[index].generation = generation;
                inner.buffers[index].data = Arc::clone(&data);
                inner.buffers[index].held_by_library = true;
                let token = LeaseToken {
                    id: inner.buffers[index].id,
                    generation,
                };
                inner.misses += 1;
                (index, token, data)
            }
        } else {
            if !Self::fits_budget(&inner, min_size) {
                inner.misses += 1;
                return None;
            }
            let allocated = (inner.allocator).allocate(min_size, inner.zero_initialize);
            let Some(data) = allocated else {
                inner.misses += 1;
                return None;
            };
            let id = inner.next_id;
            inner.next_id += 1;
            let token = LeaseToken { id, generation: 0 };
            inner.buffers.push(BufferEntry {
                data: Arc::clone(&data),
                held_by_library: true,
                held_by_frame: 0,
                last_use_micros: now,
                id,
                generation: 0,
            });
            inner.misses += 1;
            (inner.buffers.len() - 1, token, data)
        };
        debug_assert_eq!(inner.buffers[index].id, token.id);
        drop(inner);
        Some(BufferLease {
            data,
            pool: Arc::downgrade(&self.inner),
            id: token.id,
            generation: token.generation,
            released: false,
        })
    }

    /// 当前分配条目数（对应 `get_pool_size_for_testing()`）。
    pub fn pool_size(&self) -> usize {
        lock(&self.inner).buffers.len()
    }

    pub fn stats(&self) -> PoolUsage {
        let inner = lock(&self.inner);
        PoolUsage {
            hits: inner.hits,
            misses: inner.misses,
            returns: 0,
            stale_evictions: inner.stale_evictions,
            bytes_used: inner.bytes_used(),
            bytes_reserved: inner.bytes_reserved(),
        }
    }

    /// 关闭池：清掉库持有标志、回收空闲缓冲；之后的借出无效，
    /// 仍在外的帧持有在析构时也不会把缓冲放回可用集合。
    pub fn shutdown(&self) {
        let mut inner = lock(&self.inner);
        inner.is_shutdown = true;
        for entry in &mut inner.buffers {
            entry.held_by_library = false;
        }
        inner.erase_unused();
    }
}

/// 库侧缓冲租约（对应 `GetFrameBuffer()` + `ReleaseFrameBuffer()`）。
///
/// `Drop` 会调用 [`Self::release`]；也可以提前显式 release。两者幂等，
/// 不会把 `held_by_library` 减成负数。
pub struct BufferLease {
    data: Arc<[u8]>,
    pool: Weak<Mutex<BufferPoolInner>>,
    id: u64,
    generation: u64,
    released: bool,
}

impl BufferLease {
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// 零拷贝共享句柄（可直接交给契约层的 `Bytes::from_owner`）。
    pub fn arc(&self) -> &Arc<[u8]> {
        &self.data
    }

    pub fn token(&self) -> LeaseToken {
        LeaseToken {
            id: self.id,
            generation: self.generation,
        }
    }

    /// 释放库持有计数；幂等。
    pub fn release(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let Some(pool) = self.pool.upgrade() else {
            return;
        };
        lock(&pool).release_library(self.token());
    }

    /// 帧持有计数 +1（对应 `CreateFrameCallback()`）。
    /// 返回的守卫析构时 -1；库租约先释放也不会让缓冲被复用。
    pub fn hold_for_frame(&self) -> Option<FrameBufferHold> {
        let pool = self.pool.upgrade()?;
        let mut inner = lock(&pool);
        if inner.is_shutdown {
            return None;
        }
        let token = self.token();
        let index = inner.find(token)?;
        inner.buffers[index].held_by_frame = inner.buffers[index].held_by_frame.checked_add(1)?;
        Some(FrameBufferHold {
            data: Arc::clone(&self.data),
            pool: Arc::downgrade(&pool),
            id: self.id,
            generation: self.generation,
        })
    }
}

impl Drop for BufferLease {
    fn drop(&mut self) {
        self.release();
    }
}

/// 帧侧持有守卫（对应 `CreateFrameCallback()` 返回的 closure）。
/// 它自己持有数据 `Arc`，所以即使池被销毁，帧里的句柄仍然有效。
pub struct FrameBufferHold {
    data: Arc<[u8]>,
    pool: Weak<Mutex<BufferPoolInner>>,
    id: u64,
    generation: u64,
}

impl FrameBufferHold {
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    pub fn token(&self) -> LeaseToken {
        LeaseToken {
            id: self.id,
            generation: self.generation,
        }
    }
}

impl Drop for FrameBufferHold {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.upgrade() {
            lock(&pool).release_frame_hold(self.token());
        }
    }
}

#[cfg(test)]
mod tests {
    //! 无 GPU、无依赖的纯逻辑断言：LRU 命中、双计数、陈旧驱逐、预算、零拷贝身份。

    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn sample_params() -> (VideoPixelFormat, Size, Rect, Size) {
        let size = Size::new(16, 8);
        (VideoPixelFormat::I420, size, Rect::new(0, 0, 16, 8), size)
    }

    // ---- VideoFramePool ----

    #[test]
    fn frame_pool_reuses_matching_allocation_and_keeps_identity() {
        let pool = VideoFramePool::new();
        let (format, coded, visible, natural) = sample_params();
        let first = pool
            .create_frame(format, coded, visible, natural, 10)
            .expect("first frame");
        let address = first.cpu_allocation_address();
        let token = first.token();
        assert_eq!(first.timestamp(), 10);
        assert_eq!(first.duration(), 0);
        assert_eq!(pool.pool_size(), 0);
        drop(first);
        assert_eq!(pool.pool_size(), 1);

        let reused = pool
            .create_frame(format, coded, visible, natural, 20)
            .expect("reused frame");
        assert_eq!(reused.token(), token, "hit must keep allocation identity");
        assert_eq!(reused.cpu_allocation_address(), address, "no reallocation");
        assert_eq!(reused.timestamp(), 20);
        assert_eq!(reused.duration(), 0);
        let stats = pool.stats();
        assert_eq!(stats.hits, 1);
        assert_eq!(stats.misses, 1);
        assert_eq!(stats.returns, 1);
        assert_eq!(stats.bytes_used, reused.bytes());
    }

    #[test]
    fn frame_pool_new_allocation_for_changed_parameters() {
        let pool = VideoFramePool::new();
        let (format, coded, visible, natural) = sample_params();
        let first = pool
            .create_frame(format, coded, visible, natural, 0)
            .expect("first frame");
        let first_id = first.token().id();
        drop(first);

        let other_size = Size::new(32, 8);
        let changed = pool
            .create_frame(format, other_size, Rect::new(0, 0, 32, 8), other_size, 0)
            .expect("changed frame");
        assert_ne!(changed.token().id(), first_id);
        assert_eq!(pool.stats().misses, 2);
        assert_eq!(pool.stats().hits, 0);
        assert_eq!(pool.pool_size(), 0, "a miss drains the pool");
    }

    #[test]
    fn frame_pool_expires_stale_frames_on_advanced_clock() {
        let clock = Arc::new(ManualClock::new(100));
        let pool = VideoFramePool::with_clock(clock.clone()).with_stale_limit(50);
        let (format, coded, visible, natural) = sample_params();
        let first = pool
            .create_frame(format, coded, visible, natural, 0)
            .expect("first frame");
        let old_id = first.token().id();
        drop(first);
        assert_eq!(pool.pool_size(), 1);

        clock.advance(51);
        let fresh = pool
            .create_frame(format, coded, visible, natural, 0)
            .expect("fresh frame");
        assert_ne!(fresh.token().id(), old_id);
        assert_eq!(pool.stats().stale_evictions, 1);
    }

    #[test]
    fn frame_pool_shutdown_stops_returns_and_new_frames() {
        let pool = VideoFramePool::new();
        let (format, coded, visible, natural) = sample_params();
        let lease = pool
            .create_frame(format, coded, visible, natural, 0)
            .expect("frame");
        pool.shutdown();
        drop(lease);
        assert_eq!(
            pool.pool_size(),
            0,
            "observer must not return after shutdown"
        );
        assert!(pool
            .create_frame(format, coded, visible, natural, 0)
            .is_none());
    }

    #[test]
    fn frame_pool_budget_rejects_oversized_allocation() {
        let pool = VideoFramePool::new().with_budget(8);
        let (format, coded, visible, natural) = sample_params();
        assert!(pool
            .create_frame(format, coded, visible, natural, 0)
            .is_none());
        assert_eq!(pool.stats().bytes_reserved, 0);
    }

    #[test]
    fn frame_pool_keeps_zero_copy_bytes_across_reuse() {
        let pool = VideoFramePool::new();
        let (format, coded, visible, natural) = sample_params();
        let first = pool
            .create_frame(format, coded, visible, natural, 0)
            .expect("first frame");
        let plane_arc = Arc::clone(first.planes()[0].cpu_arc().expect("CPU plane"));
        let source_ptr = plane_arc.as_ptr();
        let strong_count = Arc::strong_count(&plane_arc);
        let bytes = first.planes()[0].bytes().expect("Bytes export");
        assert_eq!(bytes.as_ptr(), source_ptr, "from_owner must not copy");
        drop(bytes);
        drop(first);

        let reused = pool
            .create_frame(format, coded, visible, natural, 1)
            .expect("reused frame");
        let same_arc = reused.planes()[0].cpu_arc().expect("CPU plane");
        assert!(Arc::ptr_eq(&plane_arc, same_arc), "reuse keeps the Arc");
        assert_eq!(same_arc.as_ptr(), source_ptr);
        assert_eq!(
            Arc::strong_count(same_arc),
            strong_count,
            "reuse must not add or drop an owner"
        );
    }

    #[test]
    fn frame_pool_cloned_wrapper_delays_the_return() {
        let pool = VideoFramePool::new();
        let (format, coded, visible, natural) = sample_params();
        let lease = pool
            .create_frame(format, coded, visible, natural, 0)
            .expect("frame");
        let kept_clone = lease.frame().clone();
        drop(lease);
        assert_eq!(pool.pool_size(), 0, "one wrapper clone is still alive");
        assert_eq!(
            pool.stats().bytes_used,
            kept_clone.layout().required_buffer_size()
        );
        drop(kept_clone);
        assert_eq!(pool.pool_size(), 1, "return fires after the last clone");
    }

    // ---- FrameBufferPool ----

    #[derive(Default)]
    struct MarkerAllocator {
        calls: Arc<AtomicUsize>,
        zero_flags: Arc<Mutex<Vec<bool>>>,
    }

    impl BufferAllocator for MarkerAllocator {
        fn allocate(&self, min_size: usize, zero_initialize: bool) -> Option<Arc<[u8]>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.zero_flags.lock().unwrap().push(zero_initialize);
            Some(vec![0xA5u8; min_size].into())
        }
    }

    #[test]
    fn buffer_pool_new_buffer_is_zero_initialized() {
        let pool = FrameBufferPool::new();
        let lease = pool.get_frame_buffer(64).expect("buffer");
        assert_eq!(lease.data().len(), 64);
        assert!(lease.data().iter().all(|byte| *byte == 0));
        assert_eq!(pool.stats().bytes_used, 64);
        assert_eq!(pool.stats().bytes_reserved, 64);
    }

    #[test]
    fn buffer_pool_reuse_keeps_bytes_and_does_not_reallocate() {
        let allocator = Arc::new(MarkerAllocator::default());
        let pool = FrameBufferPool::new().with_allocator(allocator.clone());
        let first = pool.get_frame_buffer(64).expect("buffer");
        assert!(first.data().iter().all(|byte| *byte == 0xA5));
        let address = first.data().as_ptr();
        let token = first.token();
        drop(first);

        let reused = pool.get_frame_buffer(64).expect("reused buffer");
        assert_eq!(reused.data().as_ptr(), address, "same allocation");
        assert!(
            reused.data().iter().all(|byte| *byte == 0xA5),
            "not cleared"
        );
        assert_eq!(reused.token(), token);
        assert_eq!(allocator.calls.load(Ordering::SeqCst), 1);
        assert_eq!(allocator.zero_flags.lock().unwrap().as_slice(), &[true]);
        let stats = pool.stats();
        assert_eq!(stats.hits, 1);
        assert_eq!(stats.misses, 1);
    }

    #[test]
    fn held_by_frame_blocks_reuse_until_the_hold_drops() {
        let pool = FrameBufferPool::new();
        let mut lease = pool.get_frame_buffer(32).expect("buffer");
        let original_ptr = lease.data().as_ptr();
        let hold = lease.hold_for_frame().expect("frame hold");
        lease.release();
        assert_eq!(pool.stats().bytes_used, 32, "still held by the frame");

        // 所有条目都在用 -> 只能新分配一块；原来的那块不会被覆盖。
        let fresh = pool.get_frame_buffer(32).expect("fresh buffer");
        assert_ne!(fresh.data().as_ptr(), original_ptr);
        drop(fresh);
        drop(hold);
        assert_eq!(pool.stats().bytes_used, 0);

        let again = pool.get_frame_buffer(32).expect("original buffer");
        assert_eq!(again.data().as_ptr(), original_ptr);
    }

    #[test]
    fn library_and_frame_counts_are_independent() {
        let pool = FrameBufferPool::new();
        let lease = pool.get_frame_buffer(16).expect("buffer");
        let first_hold = lease.hold_for_frame().expect("first hold");
        let second_hold = lease.hold_for_frame().expect("second hold");
        let ptr = lease.data().as_ptr();
        drop(lease); // 库先放手

        drop(first_hold);
        assert_eq!(pool.stats().bytes_used, 16, "one frame hold remains");
        drop(second_hold);
        assert_eq!(pool.stats().bytes_used, 0, "both counts must reach zero");

        let reused = pool.get_frame_buffer(16).expect("reused buffer");
        assert_eq!(reused.data().as_ptr(), ptr);
    }

    #[test]
    fn buffer_pool_expires_stale_free_buffers() {
        let clock = Arc::new(ManualClock::new(0));
        let pool = FrameBufferPool::with_clock(clock.clone());
        let lease = pool.get_frame_buffer(8).expect("buffer");
        let old_token = lease.token();
        drop(lease);
        assert_eq!(pool.pool_size(), 1);

        clock.advance(STALE_LIMIT_MICROS + 1);
        let fresh = pool.get_frame_buffer(8).expect("fresh buffer");
        // 不比裸指针：分配器完全可以合法地把刚释放的同一块内存再交回来。
        // 确定性判据是租约身份与计数：陈旧条目若没被驱逐，这里会命中复用
        // （hits=1、id 不变）；驱逐后必然是一次新分配（misses=2、新 id）。
        let stats = pool.stats();
        assert_eq!(stats.stale_evictions, 1);
        assert_ne!(
            fresh.token().id(),
            old_token.id(),
            "stale entry must be replaced"
        );
        assert_eq!(
            fresh.token().generation(),
            0,
            "a new allocation starts at gen 0"
        );
        assert_eq!(stats.hits, 0);
        assert_eq!(stats.misses, 2);
        assert_eq!(stats.bytes_used, 8);
        assert_eq!(stats.bytes_reserved, 8);
        assert_eq!(pool.pool_size(), 1);
    }

    #[test]
    fn buffer_pool_growth_reuses_slot_but_bumps_generation() {
        let pool = FrameBufferPool::new();
        let small = pool.get_frame_buffer(8).expect("small buffer");
        let token = small.token();
        drop(small);

        let grown = pool.get_frame_buffer(16).expect("grown buffer");
        assert_eq!(grown.token().id(), token.id(), "same slot");
        assert_eq!(
            grown.token().generation(),
            token.generation() + 1,
            "old token must not match the new allocation"
        );
        assert!(grown.data().iter().all(|byte| *byte == 0));
        assert_eq!(pool.pool_size(), 1);
    }

    #[test]
    fn buffer_pool_budget_blocks_new_allocation() {
        let pool = FrameBufferPool::new().with_budget(10);
        assert!(pool.get_frame_buffer(11).is_none());
        let lease = pool.get_frame_buffer(10).expect("buffer");
        assert!(pool.get_frame_buffer(1).is_none(), "reserved is already 10");
        drop(lease);
        assert_eq!(pool.stats().bytes_reserved, 10);
    }

    #[test]
    fn buffer_pool_shutdown_releases_everything() {
        let pool = FrameBufferPool::new();
        let mut lease = pool.get_frame_buffer(8).expect("buffer");
        let hold = lease.hold_for_frame().expect("frame hold");
        pool.shutdown();
        lease.release();
        drop(hold);
        assert_eq!(pool.pool_size(), 0);
        assert!(pool.get_frame_buffer(8).is_none());
    }

    #[test]
    fn buffer_lease_release_is_idempotent() {
        let pool = FrameBufferPool::new();
        let mut lease = pool.get_frame_buffer(4).expect("buffer");
        lease.release();
        lease.release();
        drop(lease);
        assert_eq!(pool.stats().bytes_used, 0);
    }

    #[test]
    fn manual_clock_is_shared_with_the_pool() {
        let clock = Arc::new(ManualClock::new(7));
        let observer_clock = clock.clone();
        let pool = FrameBufferPool::with_clock(clock.clone());
        assert_eq!(observer_clock.now_micros(), 7);
        clock.set(42);
        assert_eq!(observer_clock.now_micros(), 42);
        let lease = pool.get_frame_buffer(4).expect("buffer");
        drop(lease);
        assert_eq!(pool.pool_size(), 1);
    }
}

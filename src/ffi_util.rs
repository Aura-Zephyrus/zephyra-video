//! 共享 FFI 帧构造：vendored 解码器的 C 平面指针 → [`VideoFrame`]。
//!
//! 各解码器的 shim 把输出摊平成 `(w, h, bpc, layout, 三平面指针与字节 stride)`。
//! 这里统一负责按位深决定每采样字节数、按 layout 选像素格式，并把 C 平面拷成
//! 紧密排列的 Rust `Arc<[u8]>`（跳过 padding，直接写进 `Arc` 的存储）。8bit 出
//! I420，10/12bit 出 YUV420P10/P12。
//!
//! 平面缓冲跨帧复用：帧析构时由归还观察器送回 [`PlanePool`]，下一帧直接命中
//! 同一块热内存（1080p 一帧实测 0.87 ms → 0.21 ms，见 `probe_copy_plane_throughput`）。
//!
//! 只有这一小块用 `unsafe`（C 指针）；crate 的其它部分仍是零 unsafe。

use std::cell::Cell;
use std::ffi::{c_int, c_void};
use std::mem::MaybeUninit;
use std::sync::{Arc, Mutex};

use crate::frame::{FrameReleaseObserver, VideoFrame, VideoPixelFormat};
use crate::geometry::{Rect, Size};

/// 归一化色度布局：4:2:0 三平面（Y/U/V）。
pub const LAYOUT_I420: c_int = 1;

thread_local! {
    /// 当前正在解码的缓冲的时基。C 回调拿不到 Rust 的 `DecoderBuffer`，
    /// 所以在调用 shim 前把它放进线程局部，`on_frame` 造帧时取用。
    static CURRENT_TIMESTAMP: Cell<i64> = const { Cell::new(0) };
    static CURRENT_DURATION: Cell<i64> = const { Cell::new(0) };
}

/// 在调用 C 解码器前设置当前缓冲的时基。
pub fn set_decode_timing(timestamp: i64, duration: i64) {
    CURRENT_TIMESTAMP.with(|c| c.set(timestamp));
    CURRENT_DURATION.with(|c| c.set(duration));
}

/// 从三个 C 平面构造一帧紧密排列的 CPU 帧。
///
/// `bpc` 是位深（8/10/12），`layout` 取 [`LAYOUT_I420`]，各 `*_stride` 是
/// C 报告的行距（**字节**）。任一步不合法就返回 `None`，绝不为坏数据造帧。
#[allow(clippy::too_many_arguments)]
pub fn frame_from_planes(
    w: c_int,
    h: c_int,
    bpc: c_int,
    layout: c_int,
    y: *const u8,
    y_stride: isize,
    u: *const u8,
    u_stride: isize,
    v: *const u8,
    v_stride: isize,
) -> Option<VideoFrame> {
    let format = pixel_format(layout, bpc)?;
    let bytes = bytes_per_sample(format);
    let width = usize::try_from(w).ok()?;
    let height = usize::try_from(h).ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    let chroma_width = width.div_ceil(2);
    let chroma_height = height.div_ceil(2);

    let plane_y = copy_plane(y, y_stride, width, height, bytes)?;
    let plane_u = copy_plane(u, u_stride, chroma_width, chroma_height, bytes)?;
    let plane_v = copy_plane(v, v_stride, chroma_width, chroma_height, bytes)?;

    let size = Size::new(u32::try_from(width).ok()?, u32::try_from(height).ok()?);
    let visible = Rect::new(0, 0, size.width, size.height);
    // 帧析构时把三个平面还给池：观察器持有同一批 `Arc` 的克隆，最后一个帧
    // 克隆消失前它们不会被回收（与 WP3 `VideoFramePool` 的归还模型一致）。
    let recyclable = vec![
        Arc::clone(&plane_y),
        Arc::clone(&plane_u),
        Arc::clone(&plane_v),
    ];
    let frame = VideoFrame::from_cpu(
        format,
        size,
        visible,
        size,
        vec![plane_y, plane_u, plane_v],
        CURRENT_TIMESTAMP.with(|c| c.get()),
        CURRENT_DURATION.with(|c| c.get()),
    )?;
    Some(
        frame.with_release_observer(FrameReleaseObserver::new(move || {
            return_planes(recyclable);
        })),
    )
}

fn pixel_format(layout: c_int, bpc: c_int) -> Option<VideoPixelFormat> {
    match (layout, bpc) {
        (LAYOUT_I420, 8) => Some(VideoPixelFormat::I420),
        (LAYOUT_I420, 10) => Some(VideoPixelFormat::YUV420P10),
        (LAYOUT_I420, 12) => Some(VideoPixelFormat::YUV420P12),
        _ => None,
    }
}

const fn bytes_per_sample(format: VideoPixelFormat) -> usize {
    match format {
        VideoPixelFormat::I420 => 1,
        VideoPixelFormat::YUV420P10 | VideoPixelFormat::YUV420P12 => 2,
        _ => 1,
    }
}

/// 跨帧复用的平面缓冲池。
///
/// 每帧解码都要把 C 平面拷进新的 `Arc<[u8]>`：分配 + 首次触页是这条路径的
/// 主要成本（1080p 一个 Y 平面实测约 1 ms，其中真正的 `memcpy` 只有约 60 µs）。
/// 帧析构后把平面收回，下一帧直接复用同一块热内存。
///
/// 只按**精确大小**复用：`copy_plane` 每次都写满整个缓冲，所以复用不可能看到
/// 上一帧的像素；精确匹配也保证平面长度与布局推导完全一致（不会把超长缓冲
/// 交给零拷贝出口）。
struct PlanePool {
    free: Vec<Arc<[u8]>>,
    retained_bytes: usize,
    hits: u64,
    misses: u64,
    returns: u64,
}

/// 池保留的字节上限；超出时丢最旧的。1080p I420 一帧约 3.1 MB。
const PLANE_POOL_MAX_BYTES: usize = 64 * 1024 * 1024;

static PLANE_POOL: Mutex<PlanePool> = Mutex::new(PlanePool {
    free: Vec::new(),
    retained_bytes: 0,
    hits: 0,
    misses: 0,
    returns: 0,
});

fn lock_plane_pool() -> std::sync::MutexGuard<'static, PlanePool> {
    PLANE_POOL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 平面池的永久计数快照（探针用；不改变任何行为）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PlanePoolStats {
    /// 从池里拿到同尺寸热缓冲的次数。
    pub hits: u64,
    /// 池里没有同尺寸缓冲、必须新分配的次数。
    pub misses: u64,
    /// 帧析构后归还到池的次数。
    pub returns: u64,
    /// 当前池保留的总字节数。
    pub retained_bytes: usize,
    /// 当前池保留的缓冲数。
    pub retained_buffers: usize,
}

/// 读平面池计数（永久探针）。
pub fn plane_pool_stats() -> PlanePoolStats {
    let pool = lock_plane_pool();
    PlanePoolStats {
        hits: pool.hits,
        misses: pool.misses,
        returns: pool.returns,
        retained_bytes: pool.retained_bytes,
        retained_buffers: pool.free.len(),
    }
}

/// 把一个平面还给池；超上限时先丢最旧的。
fn return_planes(planes: Vec<Arc<[u8]>>) {
    let mut pool = lock_plane_pool();
    for plane in planes {
        if plane.len() > PLANE_POOL_MAX_BYTES {
            continue;
        }
        while pool.retained_bytes + plane.len() > PLANE_POOL_MAX_BYTES && !pool.free.is_empty() {
            let evicted = pool.free.swap_remove(0);
            pool.retained_bytes -= evicted.len();
        }
        pool.retained_bytes += plane.len();
        pool.free.push(plane);
        pool.returns += 1;
    }
}

/// 从池里取一块**恰好** `total` 字节的热缓冲。
fn take_plane(total: usize) -> Option<Arc<[u8]>> {
    let mut pool = lock_plane_pool();
    let index = pool.free.iter().position(|plane| plane.len() == total)?;
    let plane = pool.free.swap_remove(index);
    pool.retained_bytes -= plane.len();
    pool.hits += 1;
    Some(plane)
}

/// 把源平面的 `height` 行拷进 `dst`（每行 `row_bytes`，紧密排列）。
///
/// # Safety
/// - `dst` 至少 `row_bytes * height` 字节可写；
/// - `src` 至少 `(height - 1) * stride + row_bytes` 字节可读（上游保证）；
/// - 两者不重叠。
unsafe fn fill_plane(
    dst: *mut u8,
    src: *const u8,
    stride: usize,
    row_bytes: usize,
    height: usize,
) -> Option<()> {
    if stride == row_bytes {
        // 紧密排列（解码器最常见的情况）：一次整块 memcpy，而不是 height 次。
        let total = row_bytes.checked_mul(height)?;
        std::ptr::copy_nonoverlapping(src, dst, total);
        return Some(());
    }
    for row in 0..height {
        // 恶意码流可能报告超大 stride；乘法溢出会让 add() 落到任意地址。
        let offset = row.checked_mul(stride)?;
        // SAFETY: 上游保证该平面有 `height` 行、每行 `stride` 字节。
        let from = src.add(offset);
        let to = dst.add(row * row_bytes);
        // SAFETY: 源是 C 所有、目标是池内或新建存储，二者不重叠。
        std::ptr::copy_nonoverlapping(from, to, row_bytes);
    }
    Some(())
}

/// 把 C 平面拷进一个 `Arc<[u8]>`；`stride` 是 C 的行距（字节）。
///
/// 优先复用池里的同尺寸热缓冲；没有才新建，并直接在 `Arc` 的存储里写，
/// 不走「先 `Vec` 再转 `Arc`」那条整平面交接拷贝。复用的缓冲会被逐字节
/// 覆盖，因此不会看到上一帧的内容。
fn copy_plane(
    src: *const u8,
    stride: isize,
    width: usize,
    height: usize,
    bytes_per_sample: usize,
) -> Option<Arc<[u8]>> {
    if src.is_null() || stride <= 0 {
        return None;
    }
    let stride = usize::try_from(stride).ok()?;
    let row_bytes = width.checked_mul(bytes_per_sample)?;
    if stride < row_bytes {
        return None;
    }
    let total = row_bytes.checked_mul(height)?;

    if let Some(mut plane) = take_plane(total) {
        // 池只保留已无其它引用的缓冲；万一有共享（不应发生），退回新分配，
        // 绝不写进别人还在读的内存。
        if let Some(out) = Arc::get_mut(&mut plane) {
            // SAFETY: 池只保留精确大小的缓冲，`out` 正好 total 字节；源平面由上游保证。
            unsafe { fill_plane(out.as_mut_ptr(), src, stride, row_bytes, height)? };
            return Some(plane);
        }
    }

    lock_plane_pool().misses += 1;
    let mut plane: Arc<[MaybeUninit<u8>]> = Arc::new_uninit_slice(total);
    {
        let out = Arc::get_mut(&mut plane).expect("freshly created plane Arc is uniquely owned");
        // SAFETY: 目标是未初始化但已分配好的 total 字节存储，写入即初始化。
        unsafe {
            fill_plane(
                out.as_mut_ptr().cast::<u8>(),
                src,
                stride,
                row_bytes,
                height,
            )?;
        }
    }
    // SAFETY: `fill_plane` 写满了整个存储（紧密路径写 total 字节；逐行路径写入
    // [row*row_bytes, (row+1)*row_bytes) 的并集，恰好也是 total 字节）。
    Some(unsafe { plane.assume_init() })
}

/// 真正复位一个 C 解码器：关闭旧上下文再开一个新的。
///
/// 各软件解码器的 `reset()` 只清 Rust 输出是不够的 —— C 侧的参考帧 / DPB
/// 仍残留。这里统一做 close + reopen；若 reopen 失败，把 `initialized`
/// 置为 `false`，后续 `decode()` 会返回 `NotInitialized` 而不是用坏句柄。
pub fn reopen_decoder<O, C>(handle: &mut *mut c_void, initialized: &mut bool, close: C, open: O)
where
    O: Fn(*mut *mut c_void) -> c_int,
    C: Fn(*mut c_void),
{
    if !*initialized || handle.is_null() {
        return;
    }
    close(*handle);
    *handle = std::ptr::null_mut();
    let mut fresh: *mut c_void = std::ptr::null_mut();
    if open(&mut fresh) == 0 && !fresh.is_null() {
        *handle = fresh;
    } else {
        *initialized = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_bit_depths_to_planar_formats() {
        assert_eq!(pixel_format(LAYOUT_I420, 8), Some(VideoPixelFormat::I420));
        assert_eq!(
            pixel_format(LAYOUT_I420, 10),
            Some(VideoPixelFormat::YUV420P10)
        );
        assert_eq!(
            pixel_format(LAYOUT_I420, 12),
            Some(VideoPixelFormat::YUV420P12)
        );
        assert_eq!(pixel_format(LAYOUT_I420, 16), None);
        assert_eq!(pixel_format(0, 8), None);
    }

    #[test]
    fn samples_per_pixel_follow_bit_depth() {
        assert_eq!(bytes_per_sample(VideoPixelFormat::I420), 1);
        assert_eq!(bytes_per_sample(VideoPixelFormat::YUV420P10), 2);
        assert_eq!(bytes_per_sample(VideoPixelFormat::YUV420P12), 2);
    }

    /// 有 padding 的 stride：每行只拷 row_bytes，输出必须紧密排列。
    #[test]
    fn padded_stride_copies_rows_tightly() {
        let (width, height, stride) = (4usize, 3usize, 8usize);
        let mut src = vec![0u8; stride * height];
        for row in 0..height {
            for col in 0..width {
                src[row * stride + col] = (row * 16 + col) as u8;
            }
            // padding 里放毒值，确保它不会被拷进输出。
            for col in width..stride {
                src[row * stride + col] = 0xEE;
            }
        }
        let plane = copy_plane(src.as_ptr(), stride as isize, width, height, 1).expect("plane");
        assert_eq!(plane.len(), width * height, "tightly packed output");
        let expected: Vec<u8> = (0..height)
            .flat_map(|row| (0..width).map(move |col| (row * 16 + col) as u8))
            .collect();
        assert_eq!(&plane[..], &expected[..]);
    }

    /// 10bit：每个采样 2 字节，stride 是字节数。
    #[test]
    fn ten_bit_plane_copies_two_bytes_per_sample() {
        let (width, height) = (3usize, 2usize);
        let row_bytes = width * 2;
        let src: Vec<u8> = (0..row_bytes * height).map(|i| i as u8).collect();
        let plane = copy_plane(src.as_ptr(), row_bytes as isize, width, height, 2).expect("plane");
        assert_eq!(&plane[..], &src[..]);
    }

    /// 池化后的平面必须被逐字节覆盖，且同尺寸复用同一块分配。
    /// 用独特的 82x46 尺寸避免与并行测试的池条目互相干扰。
    #[test]
    fn pooled_planes_are_reused_and_fully_overwritten() {
        let (w, h) = (82usize, 46usize);
        let build = |fill: u8| {
            let y = vec![fill; w * h];
            let u = vec![fill ^ 0xFF; w.div_ceil(2) * h.div_ceil(2)];
            let v = vec![fill ^ 0x0F; w.div_ceil(2) * h.div_ceil(2)];
            frame_from_planes(
                w as c_int,
                h as c_int,
                8,
                LAYOUT_I420,
                y.as_ptr(),
                w as isize,
                u.as_ptr(),
                w.div_ceil(2) as isize,
                v.as_ptr(),
                w.div_ceil(2) as isize,
            )
            .expect("valid frame")
        };

        let first = build(0xAA);
        let first_addr = first.planes()[0].cpu_arc().expect("cpu").as_ptr();
        drop(first);

        let second = build(0xBB);
        let second_addr = second.planes()[0].cpu_arc().expect("cpu").as_ptr();
        assert_eq!(first_addr, second_addr, "same-size plane must be pooled");
        let expected = [0xBBu8, 0xBB ^ 0xFF, 0xBB ^ 0x0F];
        for (plane, expected) in second.planes().iter().zip(expected) {
            assert!(
                plane
                    .cpu_data()
                    .expect("cpu")
                    .iter()
                    .all(|&b| b == expected),
                "reused plane leaked bytes from the previous frame"
            );
        }
        assert!(plane_pool_stats().returns >= 1);
    }

    /// 永久探针：copy_plane / frame_from_planes 是每帧每平面的唯一像素拷贝点。
    /// 1080p Y 平面，紧密 stride 与对齐 stride 各测一次，打印真实吞吐；
    /// 再测带池化归还的整帧路径（帧析构 → 平面回池 → 下一帧命中）。
    #[test]
    fn probe_copy_plane_throughput() {
        use std::hint::black_box;
        use std::time::Instant;

        let (width, height) = (1920usize, 1080usize);
        let row_bytes = width;
        let iters = 50u32;
        for stride in [row_bytes, row_bytes + 128] {
            let src = vec![0xA5u8; stride * height];
            // 预热
            for _ in 0..5 {
                black_box(copy_plane(src.as_ptr(), stride as isize, width, height, 1));
            }
            let start = Instant::now();
            for _ in 0..iters {
                let plane = copy_plane(src.as_ptr(), stride as isize, width, height, 1);
                black_box(&plane);
            }
            let per = start.elapsed() / iters;
            let mb = (row_bytes * height) as f64 / (1024.0 * 1024.0);
            println!(
                "probe copy_plane_1080p stride={stride}: {:>9} ns  {:>6.3} ms  {:>6.2} GB/s",
                per.as_nanos(),
                per.as_secs_f64() * 1e3,
                mb / 1024.0 / per.as_secs_f64()
            );
        }

        // 整帧路径、未池化对照：Y/U/V 三次 copy_plane 后立即丢弃（没有观察器，
        // 缓冲不回池）。与下面的池化路径在同一进程内测量，机器负载相互抵消。
        let chroma_w = width.div_ceil(2);
        let chroma_h = height.div_ceil(2);
        let y = vec![0xA5u8; row_bytes * height];
        let u = vec![0x5Au8; chroma_w * chroma_h];
        let v = vec![0x3Cu8; chroma_w * chroma_h];
        let start = Instant::now();
        for _ in 0..iters {
            black_box(copy_plane(y.as_ptr(), row_bytes as isize, width, height, 1));
            black_box(copy_plane(
                u.as_ptr(),
                chroma_w as isize,
                chroma_w,
                chroma_h,
                1,
            ));
            black_box(copy_plane(
                v.as_ptr(),
                chroma_w as isize,
                chroma_w,
                chroma_h,
                1,
            ));
        }
        let per = start.elapsed() / iters;
        println!(
            "probe frame_copy_1080p unpooled: {:>9} ns  {:>6.3} ms",
            per.as_nanos(),
            per.as_secs_f64() * 1e3
        );

        // 整帧路径（带池化归还）：Y/U/V 三平面，帧 drop 后平面回池。
        let before = plane_pool_stats();
        let start = Instant::now();
        for _ in 0..iters {
            let frame = frame_from_planes(
                width as c_int,
                height as c_int,
                8,
                LAYOUT_I420,
                y.as_ptr(),
                row_bytes as isize,
                u.as_ptr(),
                chroma_w as isize,
                v.as_ptr(),
                chroma_w as isize,
            );
            black_box(&frame);
            drop(frame);
        }
        let per = start.elapsed() / iters;
        let after = plane_pool_stats();
        println!(
            "probe frame_from_planes_1080p pooled: {:>9} ns  {:>6.3} ms  hits={} misses={} returns={} retained={} B",
            per.as_nanos(),
            per.as_secs_f64() * 1e3,
            after.hits - before.hits,
            after.misses - before.misses,
            after.returns - before.returns,
            after.retained_bytes
        );

        // A/B 对照：旧实现（Vec 零初始化 + Vec→Arc 交接 + 逐行拷贝）与新实现
        // 在**同一进程内交替**计时，抵消机器负载漂移。保留旧实现是为了让这条
        // 对照可以随时重跑（绝对耗时随机器负载变化，A/B 比值才可信）。
        fn legacy(
            src: *const u8,
            stride: isize,
            width: usize,
            height: usize,
            bytes_per_sample: usize,
        ) -> Option<std::sync::Arc<[u8]>> {
            if src.is_null() || stride <= 0 {
                return None;
            }
            let stride = usize::try_from(stride).ok()?;
            let row_bytes = width.checked_mul(bytes_per_sample)?;
            if stride < row_bytes {
                return None;
            }
            let total = row_bytes.checked_mul(height)?;
            let mut plane: std::sync::Arc<[u8]> = vec![0u8; total].into();
            let out = std::sync::Arc::get_mut(&mut plane).expect("fresh arc");
            for row in 0..height {
                let offset = row.checked_mul(stride)?;
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        src.add(offset),
                        out[row * row_bytes..(row + 1) * row_bytes].as_mut_ptr(),
                        row_bytes,
                    );
                }
            }
            Some(plane)
        }

        let src = vec![0xA5u8; row_bytes * height];
        let (mut old_ns, mut new_ns) = (0u128, 0u128);
        for _ in 0..iters {
            let t = Instant::now();
            black_box(legacy(src.as_ptr(), row_bytes as isize, width, height, 1));
            old_ns += t.elapsed().as_nanos();
            let t = Instant::now();
            black_box(copy_plane(
                src.as_ptr(),
                row_bytes as isize,
                width,
                height,
                1,
            ));
            new_ns += t.elapsed().as_nanos();
        }
        println!(
            "probe copy_plane_ab_1080p legacy: {:>9} ns   current: {:>9} ns   speedup: {:.2}x",
            old_ns / iters as u128,
            new_ns / iters as u128,
            old_ns as f64 / new_ns as f64
        );
    }
}

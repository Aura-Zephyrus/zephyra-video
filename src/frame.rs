//! 解码出来的帧：像素格式、平面布局与数据。
//!
//! 对应 Chromium 的 `media/base/video_frame.h` + `video_frame_layout.h`。
//! 刻意只保留**渲染需要**的那部分：Chromium 的 `VideoFrame` 还带
//! `gfx::NativePixmapHandle`、色彩空间变换矩阵、参考帧 DPB 索引等一堆
//! 本仓用不上的状态；搬进来只会让「这个字段没人读」变成常态。
//!
//! # 平面模型
//!
//! 与 Chromium 一致，**半平面格式（NV12）也是两个平面**：Y 一个、交错的 UV 一个。
//! 把 NV12 当成「一个大平面」会让「平面数」这件事在两种格式之间含义漂移，
//! 而平面数是纹理上传路径要按它分支的。

use crate::geometry::{Rect, Size};
use bytes::Bytes;
use std::any::Any;
use std::sync::Arc;

/// 平台原生资源的**持有者**。
///
/// [`VideoPlane::Native`] 里的 `handle` 是**裸指针**（本 crate 的 Windows
/// 后端传的是 `ID3D11Texture2D *`）。裸指针不持有任何东西 —— 资源一旦
/// 被释放，句柄就悬空了，而悬空的句柄不会立刻崩，它会在几帧之后画出
/// 垃圾画面。
///
/// 把持有者放进帧里，「帧活得比解码器久」这件事才在**类型**上成立：
/// 消费方拿着帧的时候，底层资源一定还在。
///
/// 之所以用 `dyn Any` 而不是具体类型：帧模型是**平台无关**的，
/// `ID3D11Texture2D` 不该出现在这一层。
#[derive(Clone)]
pub struct NativeResourceOwner {
    inner: Arc<dyn Any + Send + Sync>,
}

impl NativeResourceOwner {
    /// 用一个具体类型的共享所有权造一个持有者。
    pub fn new<T: Any + Send + Sync>(resource: Arc<T>) -> Self {
        Self {
            inner: resource as Arc<dyn Any + Send + Sync>,
        }
    }

    /// 共享所有权的引用计数。
    ///
    /// 只有解码器自己持有（计数为 1）时，资源才可以安全地回收。
    pub fn strong_count(&self) -> usize {
        Arc::strong_count(&self.inner)
    }

    /// 把持有者向下转型为具体平台资源类型。
    ///
    /// 视频解码器（如 DXVA2）在原生平面里放的是 `ID3D11Texture2D*` 的共享
    /// 持有者；上层渲染后端需要按真实类型取出该句柄才能做零拷贝导入。
    /// 类型不匹配时返回 `None`。
    pub fn downcast_ref<T: Any + Send + Sync>(&self) -> Option<&T> {
        self.inner.downcast_ref::<T>()
    }

    /// 取回底层 `Arc`，用于跨 API 共享（例如 D3D11 → D3D12 共享句柄）。
    pub fn downcast_arc<T: Any + Send + Sync>(&self) -> Option<Arc<T>> {
        Arc::clone(&self.inner).downcast::<T>().ok()
    }
}

impl std::fmt::Debug for NativeResourceOwner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "NativeResourceOwner(strong_count={})",
            self.strong_count()
        )
    }
}

impl PartialEq for NativeResourceOwner {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

impl Eq for NativeResourceOwner {}

/// 帧销毁观察器：最后一个帧克隆被丢弃时，回调**恰好触发一次**。
///
/// 对应 Chromium `VideoFrame::AddDestructionObserver()` + `WrapVideoFrame()`：
/// 池把真正的分配放进观察器闭包里，交给调用方的只是共享同一块分配的包装帧；
/// 包装帧消失后，观察器才能把分配还给池。
///
/// 用 `Arc<ReleaseOnDrop>` 而不是给每个 `VideoFrame` 克隆各存一个回调：
/// 那样第一次克隆析构就归还，而别的克隆还在读像素 —— 正是要避免的悬空复用。
#[derive(Clone)]
pub struct FrameReleaseObserver {
    inner: Arc<ReleaseOnDrop>,
}

struct ReleaseOnDrop {
    // FnOnce：析构时恰好调用一次；用 Option 才能在 &mut self 的 drop 里取走它。
    callback: Option<Box<dyn FnOnce() + Send + Sync>>,
}

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        if let Some(callback) = self.callback.take() {
            callback();
        }
    }
}

impl FrameReleaseObserver {
    /// 造一个观察器；`callback` 在最后一个持有它的帧克隆析构时触发一次。
    pub fn new<F>(callback: F) -> Self
    where
        F: FnOnce() + Send + Sync + 'static,
    {
        Self {
            inner: Arc::new(ReleaseOnDrop {
                callback: Some(Box::new(callback)),
            }),
        }
    }

    /// 当前共享这个观察器的帧克隆数（最后一个归零时回调触发）。
    pub fn clone_count(&self) -> usize {
        Arc::strong_count(&self.inner)
    }
}

impl std::fmt::Debug for FrameReleaseObserver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FrameReleaseObserver")
    }
}

/// 像素格式。判别值与 Chromium `VideoPixelFormat` 对齐。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(i32)]
pub enum VideoPixelFormat {
    Unknown = 0,
    /// 12bpp YUV 平面，4:2:0（又名 YU12）。
    I420 = 1,
    /// 12bpp YVU 平面，4:2:0。
    YV12 = 2,
    /// 16bpp YUV 平面，4:2:2。
    I422 = 3,
    /// 20bpp YUVA 平面，4:2:0。
    I420A = 4,
    /// 24bpp YUV 平面，无下采样。
    I444 = 5,
    /// 12bpp：Y 平面 + 2×2 交错的 UV 平面。
    NV12 = 6,
    /// 12bpp：Y 平面 + 2×2 交错的 VU 平面。
    NV21 = 7,
    /// 16bpp 交错 UYVY。
    UYVY = 8,
    /// 16bpp 交错 YUY2。
    YUY2 = 9,
    /// 32bpp BGRA。
    ARGB = 10,
    /// 24bpp BGRX。
    XRGB = 11,
    /// 24bpp BGR。
    RGB24 = 12,
    /// MJPEG 压缩数据。
    MJPEG = 14,
    /// 15bpp YUV 平面 4:2:0（I010）。
    YUV420P10 = 17,
    /// 20bpp YUV 平面 4:2:2。
    YUV422P10 = 19,
    /// 30bpp YUV 平面 4:4:4。
    YUV444P10 = 21,
    /// 18bpp YUV 平面 4:2:0。
    YUV420P12 = 22,
    /// 24bpp YUV 平面 4:2:2。
    YUV422P12 = 23,
    /// 36bpp YUV 平面 4:4:4。
    YUV444P12 = 24,
    /// 单个 16bpp 平面。
    Y16 = 26,
    /// 32bpp RGBA。
    ABGR = 27,
    /// 24bpp RGBX。
    XBGR = 28,
    /// 15bpp YUV 平面 4:2:0，10 bit，little-endian。
    P010LE = 29,
    /// 32bpp BGRX，10 bit。
    XR30 = 30,
    /// 32bpp RGBX，10 bit。
    XB30 = 31,
    /// 32bpp BGRA。
    BGRA = 32,
    /// 64bpp 半浮点 RGBA。
    RGBAF16 = 33,
    /// 24bpp YUVA 平面 4:2:2。
    I422A = 34,
    /// 32bpp YUVA 平面 4:4:4。
    I444A = 35,
    /// YUVA 平面，10 bit，4:2:0。
    YUV420AP10 = 36,
    /// YUVA 平面，10 bit，4:2:2。
    YUV422AP10 = 37,
    /// YUVA 平面，10 bit，4:4:4。
    YUV444AP10 = 38,
    /// 20bpp YUVA 平面 4:2:0。
    NV12A = 39,
    /// 16bpp YUV 平面 4:2:2，交错 UV。
    NV16 = 40,
    /// 24bpp YUV 平面 4:4:4，交错 UV。
    NV24 = 41,
    /// 30bpp YUV 平面 4:2:0，10 bit。
    P210LE = 42,
    /// 36bpp YUV 平面 4:4:4，10 bit。
    P410LE = 43,
}

impl VideoPixelFormat {
    /// 该格式有几个颜色平面。
    ///
    /// 对应 Chromium `VideoFrameLayout::NumPlanes()`。
    pub const fn num_planes(self) -> usize {
        match self {
            VideoPixelFormat::Unknown => 0,
            VideoPixelFormat::UYVY
            | VideoPixelFormat::YUY2
            | VideoPixelFormat::ARGB
            | VideoPixelFormat::BGRA
            | VideoPixelFormat::XRGB
            | VideoPixelFormat::RGB24
            | VideoPixelFormat::MJPEG
            | VideoPixelFormat::Y16
            | VideoPixelFormat::ABGR
            | VideoPixelFormat::XBGR
            | VideoPixelFormat::XR30
            | VideoPixelFormat::XB30
            | VideoPixelFormat::RGBAF16 => 1,
            VideoPixelFormat::NV12
            | VideoPixelFormat::NV16
            | VideoPixelFormat::NV21
            | VideoPixelFormat::NV24
            | VideoPixelFormat::P010LE
            | VideoPixelFormat::P210LE
            | VideoPixelFormat::P410LE => 2,
            VideoPixelFormat::I420
            | VideoPixelFormat::YV12
            | VideoPixelFormat::I422
            | VideoPixelFormat::I444
            | VideoPixelFormat::NV12A
            | VideoPixelFormat::YUV420P10
            | VideoPixelFormat::YUV422P10
            | VideoPixelFormat::YUV444P10
            | VideoPixelFormat::YUV420P12
            | VideoPixelFormat::YUV422P12
            | VideoPixelFormat::YUV444P12 => 3,
            VideoPixelFormat::I420A
            | VideoPixelFormat::I422A
            | VideoPixelFormat::I444A
            | VideoPixelFormat::YUV420AP10
            | VideoPixelFormat::YUV422AP10
            | VideoPixelFormat::YUV444AP10 => 4,
        }
    }

    /// 该格式是否为 **4:2:0**（本仓唯一走通的上传路径）。
    pub const fn is_420(self) -> bool {
        matches!(
            self,
            VideoPixelFormat::I420
                | VideoPixelFormat::YV12
                | VideoPixelFormat::NV12
                | VideoPixelFormat::NV21
                | VideoPixelFormat::NV12A
        )
    }

    /// 每像素的字节数（半平面与交错格式按整帧算，这里只给「每像素」的平均值）。
    ///
    /// 仅用于日志与预算估算；精确的字节数要看 [`VideoFrameLayout`]。
    pub const fn bytes_per_pixel(self) -> f32 {
        match self {
            VideoPixelFormat::I420
            | VideoPixelFormat::YV12
            | VideoPixelFormat::NV12
            | VideoPixelFormat::NV21 => 1.5,
            VideoPixelFormat::I422 | VideoPixelFormat::NV16 => 2.0,
            VideoPixelFormat::I444 | VideoPixelFormat::NV24 => 3.0,
            VideoPixelFormat::ARGB
            | VideoPixelFormat::BGRA
            | VideoPixelFormat::ABGR
            | VideoPixelFormat::XRGB
            | VideoPixelFormat::XBGR
            | VideoPixelFormat::XR30
            | VideoPixelFormat::XB30 => 4.0,
            VideoPixelFormat::RGB24 => 3.0,
            // 10/12-bit 4:2:0：每像素 1.5 个 16-bit 采样 = 3 字节。
            VideoPixelFormat::YUV420P10
            | VideoPixelFormat::YUV420P12
            | VideoPixelFormat::P010LE
            | VideoPixelFormat::YUV420AP10 => 3.0,
            VideoPixelFormat::YUV422P10
            | VideoPixelFormat::YUV422P12
            | VideoPixelFormat::YUV422AP10
            | VideoPixelFormat::P210LE => 4.0,
            VideoPixelFormat::YUV444P10
            | VideoPixelFormat::YUV444P12
            | VideoPixelFormat::YUV444AP10
            | VideoPixelFormat::P410LE => 6.0,
            _ => 0.0,
        }
    }
}

/// 一个颜色平面在缓冲区里的位置。
///
/// 对应 Chromium `media/base/color_plane_layout.h` 的 `ColorPlaneLayout`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ColorPlaneLayout {
    /// 平面起始偏移（相对整帧缓冲区）。
    pub offset: usize,
    /// 每行字节数。
    pub stride: usize,
}

/// 一帧的**几何**布局：格式、尺寸、每个平面的偏移与步长。
///
/// 对应 Chromium `VideoFrameLayout`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoFrameLayout {
    format: VideoPixelFormat,
    coded_size: Size,
    planes: Vec<ColorPlaneLayout>,
}

impl VideoFrameLayout {
    /// 按格式与尺寸推导布局（CPU 帧用）。
    ///
    /// 对应 Chromium `VideoFrameLayout::Create()`，但 Chromium 那一版把
    /// stride / offset 全部留 0（「无法从参数可靠推断」）。本 crate 推导出来，
    /// 因为本仓的纹理上传路径**需要** stride —— 而推导规则是确定的
    /// （H.264 的 4:2:0 帧宽高必是偶数，色度平面宽高各减半）。
    pub fn create(format: VideoPixelFormat, coded_size: Size) -> Option<Self> {
        let width = coded_size.width as usize;
        let height = coded_size.height as usize;
        if format == VideoPixelFormat::Unknown || width == 0 || height == 0 {
            return None;
        }
        let chroma_width = width.div_ceil(2);
        let chroma_height = height.div_ceil(2);
        let planes = match format {
            VideoPixelFormat::I420 => vec![
                ColorPlaneLayout {
                    offset: 0,
                    stride: width,
                },
                ColorPlaneLayout {
                    offset: width * height,
                    stride: chroma_width,
                },
                ColorPlaneLayout {
                    offset: width * height + chroma_width * chroma_height,
                    stride: chroma_width,
                },
            ],
            VideoPixelFormat::YV12 => vec![
                ColorPlaneLayout {
                    offset: 0,
                    stride: width,
                },
                ColorPlaneLayout {
                    offset: width * height,
                    stride: chroma_width,
                },
                ColorPlaneLayout {
                    offset: width * height + chroma_width * chroma_height,
                    stride: chroma_width,
                },
            ],
            VideoPixelFormat::NV12 | VideoPixelFormat::NV21 => vec![
                ColorPlaneLayout {
                    offset: 0,
                    stride: width,
                },
                ColorPlaneLayout {
                    offset: width * height,
                    stride: chroma_width * 2,
                },
            ],
            VideoPixelFormat::I444 => vec![
                ColorPlaneLayout {
                    offset: 0,
                    stride: width,
                },
                ColorPlaneLayout {
                    offset: width * height,
                    stride: width,
                },
                ColorPlaneLayout {
                    offset: 2 * width * height,
                    stride: width,
                },
            ],
            // 10-bit 4:2:0 planar：每个采样 2 字节。
            VideoPixelFormat::YUV420P10 | VideoPixelFormat::YUV420P12 => vec![
                ColorPlaneLayout {
                    offset: 0,
                    stride: width * 2,
                },
                ColorPlaneLayout {
                    offset: width * height * 2,
                    stride: chroma_width * 2,
                },
                ColorPlaneLayout {
                    offset: (width * height + chroma_width * chroma_height) * 2,
                    stride: chroma_width * 2,
                },
            ],
            // 10-bit 4:2:0 semi-planar：Y + 交错 UV。
            VideoPixelFormat::P010LE => vec![
                ColorPlaneLayout {
                    offset: 0,
                    stride: width * 2,
                },
                ColorPlaneLayout {
                    offset: width * height * 2,
                    stride: chroma_width * 4,
                },
            ],
            _ => {
                // 其余格式的 stride 规则各不相同，先不给它们编布局 ——
                // 「猜一个错的 stride」比「没有布局」糟得多。
                return None;
            }
        };
        Some(Self {
            format,
            coded_size,
            planes,
        })
    }

    pub fn format(&self) -> VideoPixelFormat {
        self.format
    }

    pub fn coded_size(&self) -> Size {
        self.coded_size
    }

    pub fn planes(&self) -> &[ColorPlaneLayout] {
        &self.planes
    }

    pub fn num_planes(&self) -> usize {
        self.planes.len()
    }

    /// 第 `index` 个平面有多少**行**。
    ///
    /// 色度平面的行数是亮度的一半（4:2:0），而交错平面的**宽度**补回来
    /// （NV12 的 UV 一行有两个字节，但行数仍然减半）。把这两件事分开算，
    /// 是为了「缓冲区至少要多大」与「平面数据够不够」两处判定用**同一条**
    /// 规则 —— 否则「够不够」会算错（4:2:0 的第三个平面按亮度行数判，
    /// 会把合法的帧判成越界）。
    pub fn plane_rows(&self, index: usize) -> usize {
        let height = self.coded_size.height as usize;
        match self.format {
            VideoPixelFormat::I420
            | VideoPixelFormat::YV12
            | VideoPixelFormat::YUV420P10
            | VideoPixelFormat::YUV420P12 => {
                if index == 0 {
                    height
                } else {
                    height.div_ceil(2)
                }
            }
            VideoPixelFormat::NV12 | VideoPixelFormat::NV21 | VideoPixelFormat::P010LE => {
                if index == 0 {
                    height
                } else {
                    height.div_ceil(2)
                }
            }
            _ => height,
        }
    }

    /// 整帧缓冲区至少要多大（最后一个平面的末尾）。
    pub fn required_buffer_size(&self) -> usize {
        self.planes
            .iter()
            .enumerate()
            .map(|(i, plane)| plane.offset + plane.stride * self.plane_rows(i))
            .max()
            .unwrap_or(0)
    }
}

/// 一个颜色平面的数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoPlane {
    /// 系统内存里的像素。
    ///
    /// 用 `Arc<[u8]>` 而不是 `Vec<u8>`：解码器交出平面后，帧在压缩缓冲
    /// 复用 / 解码器销毁之后仍然有效；`Vec<u8> -> Arc<[u8]>` 转移的是
    /// 原来的分配，不复制一个字节，渲染侧也能把同一个 `Arc` 直接借给契约层。
    Cpu { data: Arc<[u8]> },
    /// 平台原生资源。`handle` 是**不透明**的，含义由生产方与消费方约定。
    ///
    /// 本 crate 的 Windows 后端用它携带 `ID3D11Texture2D` 指针 ——
    /// 硬件解码的输出**从不**落到系统内存（Chromium 同理，见
    /// `media/gpu/windows/d3d11_video_decoder_wrapper.cc`）。
    Native { handle: u64 },
}

impl VideoPlane {
    /// 是否是系统内存里的像素。
    pub fn is_cpu(&self) -> bool {
        matches!(self, VideoPlane::Cpu { .. })
    }

    /// 系统内存数据（不是 CPU 平面则返回 `None`）。
    pub fn cpu_data(&self) -> Option<&[u8]> {
        match self {
            VideoPlane::Cpu { data } => Some(data.as_ref()),
            VideoPlane::Native { .. } => None,
        }
    }

    /// 共享所有权的数据（不是 CPU 平面则返回 `None`）。
    ///
    /// 渲染后端做纹理上传时可以 clone 这个 `Arc`（只加引用计数），
    /// 不必再把平面拷一遍。
    pub fn cpu_arc(&self) -> Option<&Arc<[u8]>> {
        match self {
            VideoPlane::Cpu { data } => Some(data),
            VideoPlane::Native { .. } => None,
        }
    }

    /// 零拷贝的 `Bytes` 出口：把 [`VideoPlane::Cpu`] 的 `Arc<[u8]>` 所有权交给
    /// `Bytes::from_owner`，**只加一次引用计数，平面字节一个都不复制**。
    ///
    /// 下游若用 `Arc<[u8]>` 存平面就必须 memcpy；用 `bytes::Bytes` 存平面的契约
    /// （如主仓 `CpuPlanes`）直接用这个方法即可零拷贝交付。`slice` 同样零拷贝。
    pub fn bytes(&self) -> Option<Bytes> {
        match self {
            VideoPlane::Cpu { data } => Some(Bytes::from_owner(Arc::clone(data))),
            VideoPlane::Native { .. } => None,
        }
    }
}

/// 解码出来的一帧。
#[derive(Clone)]
pub struct VideoFrame {
    format: VideoPixelFormat,
    coded_size: Size,
    visible_rect: Rect,
    natural_size: Size,
    layout: VideoFrameLayout,
    planes: Vec<VideoPlane>,
    timestamp: i64,
    duration: i64,
    /// 原生资源的持有者（CPU 帧没有）。
    native_owner: Option<NativeResourceOwner>,
    /// 帧池的归还观察器。属于"谁在持有这帧"，不属于帧的像素与时间内容，
    /// 因此不参与相等性比较；克隆共享同一个观察器，最后一个克隆析构才触发。
    release_observer: Option<FrameReleaseObserver>,
}

impl PartialEq for VideoFrame {
    fn eq(&self, other: &Self) -> bool {
        self.format == other.format
            && self.coded_size == other.coded_size
            && self.visible_rect == other.visible_rect
            && self.natural_size == other.natural_size
            && self.layout == other.layout
            && self.planes == other.planes
            && self.timestamp == other.timestamp
            && self.duration == other.duration
            && self.native_owner == other.native_owner
    }
}

impl Eq for VideoFrame {}

impl std::fmt::Debug for VideoFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VideoFrame")
            .field("format", &self.format)
            .field("coded_size", &self.coded_size)
            .field("visible_rect", &self.visible_rect)
            .field("natural_size", &self.natural_size)
            .field("planes", &self.planes)
            .field("timestamp", &self.timestamp)
            .field("duration", &self.duration)
            .field("native_owner", &self.native_owner)
            .field("has_release_observer", &self.release_observer.is_some())
            .finish()
    }
}

impl VideoFrame {
    /// 用**系统内存**里的像素造一帧。
    ///
    /// `planes` 接受 `Vec<u8>` 或 `Arc<[u8]>`：`Arc` 输入零拷贝（只动引用计数）；
    /// `Vec` 输入会在 `Into` 那一步被**复制**进 `Arc` 的存储 —— `Arc` 的头必须与
    /// 数据在同一块分配里，无法接管 `Vec` 的分配（1080p I420 一帧实测约 3.7 ms，
    /// 见 `tests/probes.rs`）。热路径应传 `Arc`（解码器正是这么做的）。
    ///
    /// `planes` 的长度必须等于格式的平面数；每个平面的数据长度必须至少
    /// 满足该平面的 `stride × 行数`。不满足就返回 `None` —— 宁可造不出帧，
    /// 也不要造一帧「看起来能显示、实际越界」的东西。
    pub fn from_cpu<T: Into<Arc<[u8]>> + AsRef<[u8]>>(
        format: VideoPixelFormat,
        coded_size: Size,
        visible_rect: Rect,
        natural_size: Size,
        planes: Vec<T>,
        timestamp: i64,
        duration: i64,
    ) -> Option<Self> {
        let layout = VideoFrameLayout::create(format, coded_size)?;
        if planes.len() != layout.num_planes() {
            return None;
        }
        for (i, plane) in planes.iter().enumerate() {
            let geom = layout.planes()[i];
            let rows = layout.plane_rows(i);
            if plane.as_ref().len() < geom.stride * rows {
                return None;
            }
        }
        Some(Self {
            format,
            coded_size,
            visible_rect,
            natural_size,
            layout,
            planes: planes
                .into_iter()
                .map(|data| VideoPlane::Cpu { data: data.into() })
                .collect(),
            timestamp,
            duration,
            native_owner: None,
            release_observer: None,
        })
    }

    /// 用**平台原生资源**造一帧，并**持有**那些资源。
    ///
    /// 与 [`Self::from_native`] 的区别：后者只给句柄，资源的生命周期由
    /// 调用方自己保证；这一版把所有权放进帧里 —— 帧活着，资源就活着。
    ///
    /// `owner` 是**所有平面共享**的一个持有者（DXVA2 的 NV12 输出是
    /// 一张纹理，两个平面只是它的两个通道）。
    #[allow(clippy::too_many_arguments)]
    pub fn from_native_owned(
        format: VideoPixelFormat,
        coded_size: Size,
        visible_rect: Rect,
        natural_size: Size,
        handles: Vec<u64>,
        owner: NativeResourceOwner,
        timestamp: i64,
        duration: i64,
    ) -> Option<Self> {
        let mut frame = Self::from_native(
            format,
            coded_size,
            visible_rect,
            natural_size,
            handles,
            timestamp,
            duration,
        )?;
        frame.native_owner = Some(owner);
        Some(frame)
    }

    /// 用**平台原生资源**造一帧。
    ///
    /// `handles` 的长度必须等于平面数；每个句柄的含义由后端约定。
    pub fn from_native(
        format: VideoPixelFormat,
        coded_size: Size,
        visible_rect: Rect,
        natural_size: Size,
        handles: Vec<u64>,
        timestamp: i64,
        duration: i64,
    ) -> Option<Self> {
        let layout = VideoFrameLayout::create(format, coded_size)?;
        if handles.len() != layout.num_planes() {
            return None;
        }
        Some(Self {
            format,
            coded_size,
            visible_rect,
            natural_size,
            layout,
            planes: handles
                .into_iter()
                .map(|handle| VideoPlane::Native { handle })
                .collect(),
            timestamp,
            duration,
            native_owner: None,
            release_observer: None,
        })
    }

    pub fn format(&self) -> VideoPixelFormat {
        self.format
    }
    pub fn coded_size(&self) -> Size {
        self.coded_size
    }
    pub fn visible_rect(&self) -> Rect {
        self.visible_rect
    }
    pub fn natural_size(&self) -> Size {
        self.natural_size
    }
    pub fn layout(&self) -> &VideoFrameLayout {
        &self.layout
    }
    pub fn planes(&self) -> &[VideoPlane] {
        &self.planes
    }
    pub fn num_planes(&self) -> usize {
        self.planes.len()
    }
    /// 呈现时间戳（微秒）。
    pub fn timestamp(&self) -> i64 {
        self.timestamp
    }
    pub fn duration(&self) -> i64 {
        self.duration
    }

    // ---- 池友好接口（WP3，对齐 Chromium `VideoFramePool` 的复用契约） ----

    /// 本帧的分配是否与给定参数"同一块"（对应 Chromium `IsSameAllocation`）。
    ///
    /// 命中即可复用：只换时间戳、清元数据，不重新分配平面。Chromium 会先把
    /// coded_size 按格式对齐再比（对齐是分配的一部分）；本 crate 的
    /// [`VideoFrameLayout::create`] 不引入对齐，因此直接比传入的 coded_size。
    /// 同时比较 visible/natural 尺寸 —— 它们属于分配身份，不是可变元数据。
    pub fn is_same_allocation(
        &self,
        format: VideoPixelFormat,
        coded_size: Size,
        visible_rect: Rect,
        natural_size: Size,
    ) -> bool {
        self.format == format
            && self.coded_size == coded_size
            && self.visible_rect == visible_rect
            && self.natural_size == natural_size
    }

    /// 只改呈现时间戳，不动平面、布局、资源持有者（对齐
    /// `video_frame_pool.cc:100` 的 `set_timestamp()`）。
    pub fn set_timestamp(&mut self, timestamp: i64) {
        self.timestamp = timestamp;
    }

    /// 设置时长。池复用会先 `clear_metadata()` 把时长清零，
    /// 调用方若要保留时长必须显式重设。
    pub fn set_duration(&mut self, duration: i64) {
        self.duration = duration;
    }

    /// 清帧级元数据（对齐 `video_frame_pool.cc:101` 的 `clear_metadata()`）。
    ///
    /// 本 crate 的帧模型里只有 `duration` 属于"用完就该清掉"的元数据：
    /// 没有色彩空间 / HDR / 旋转字段（那些在 `VideoDecoderConfig` 上）。
    /// `native_owner` 属于**分配身份**而不是元数据，绝不能清 —— 否则平面里的
    /// 裸句柄会在帧还活着时失去持有者，变成一个不会立刻崩的悬空资源。
    pub fn clear_metadata(&mut self) {
        self.duration = 0;
    }

    /// 第一个 CPU 平面的分配地址（仅作身份/零拷贝断言用）。
    ///
    /// 对应池测试里"同一块分配"的判据：复用前后地址相同即未重新分配。
    /// 原生帧返回 `None`。地址只在帧活着时有意义，不要跨帧保存。
    pub fn cpu_allocation_address(&self) -> Option<usize> {
        self.planes
            .first()
            .and_then(VideoPlane::cpu_arc)
            .map(|arc| Arc::as_ptr(arc) as *const u8 as usize)
    }

    /// 给帧装上归还观察器，返回 `self` 方便链式构造。
    ///
    /// 池的包装帧用它在"最后一个克隆被丢弃"时把真实分配还回池；
    /// 观察者闭包通常只持有池的 `Weak`，不会让池无法析构。
    pub fn with_release_observer(mut self, observer: FrameReleaseObserver) -> Self {
        self.release_observer = Some(observer);
        self
    }

    /// 是否带归还观察器（供池与测试查询，不改变任何行为）。
    pub fn has_release_observer(&self) -> bool {
        self.release_observer.is_some()
    }

    /// 该帧是否完全在系统内存里。
    pub fn is_cpu(&self) -> bool {
        self.planes.iter().all(VideoPlane::is_cpu)
    }

    /// 原生资源的持有者（CPU 帧没有）。
    pub fn native_owner(&self) -> Option<&NativeResourceOwner> {
        self.native_owner.as_ref()
    }
}

#[cfg(test)]
#[path = "../tests/unit/frame_tests.rs"]
mod tests;

#[cfg(test)]
mod pool_api_tests {
    //! WP3：池复用所需的最小帧接口。这里只测帧自身，不依赖任何池。

    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn sample_frame(format: VideoPixelFormat, size: Size, timestamp: i64) -> VideoFrame {
        let width = size.width as usize;
        let height = size.height as usize;
        let chroma_width = width.div_ceil(2);
        let chroma_height = height.div_ceil(2);
        let planes: Vec<Vec<u8>> = match format {
            VideoPixelFormat::I420 => vec![
                vec![1u8; width * height],
                vec![2u8; chroma_width * chroma_height],
                vec![3u8; chroma_width * chroma_height],
            ],
            VideoPixelFormat::NV12 => vec![
                vec![1u8; width * height],
                // 交错 UV：一行两个字节，行数是亮度的一半。
                vec![2u8; chroma_width * 2 * chroma_height],
            ],
            _ => panic!("sample_frame only builds I420 / NV12"),
        };
        VideoFrame::from_cpu(
            format,
            size,
            Rect::new(0, 0, size.width, size.height),
            size,
            planes,
            timestamp,
            33,
        )
        .expect("sample frame")
    }

    #[test]
    fn is_same_allocation_compares_allocation_geometry() {
        let frame = sample_frame(VideoPixelFormat::NV12, Size::new(16, 8), 0);
        let rect = Rect::new(0, 0, 16, 8);
        assert!(frame.is_same_allocation(
            VideoPixelFormat::NV12,
            Size::new(16, 8),
            rect,
            Size::new(16, 8)
        ));
        assert!(!frame.is_same_allocation(
            VideoPixelFormat::I420,
            Size::new(16, 8),
            rect,
            Size::new(16, 8)
        ));
        assert!(!frame.is_same_allocation(
            VideoPixelFormat::NV12,
            Size::new(32, 8),
            rect,
            Size::new(16, 8)
        ));
        assert!(!frame.is_same_allocation(
            VideoPixelFormat::NV12,
            Size::new(16, 8),
            Rect::new(1, 0, 16, 8),
            Size::new(16, 8)
        ));
        assert!(!frame.is_same_allocation(
            VideoPixelFormat::NV12,
            Size::new(16, 8),
            rect,
            Size::new(8, 8)
        ));
    }

    #[test]
    fn timestamp_and_metadata_edits_leave_the_allocation_untouched() {
        let mut frame = sample_frame(VideoPixelFormat::NV12, Size::new(16, 8), 7);
        let address = frame.cpu_allocation_address();
        let planes = frame.planes().to_vec();
        assert_eq!(frame.timestamp(), 7);
        assert_eq!(frame.duration(), 33);

        frame.set_timestamp(99);
        frame.clear_metadata();
        assert_eq!(frame.timestamp(), 99);
        assert_eq!(frame.duration(), 0);
        frame.set_duration(41);
        assert_eq!(frame.duration(), 41);
        // 平面与地址都没动：池命中的"改时间戳、清元数据"不会复制一个字节。
        assert_eq!(frame.cpu_allocation_address(), address);
        assert_eq!(frame.planes(), &planes[..]);
    }

    #[test]
    fn release_observer_fires_once_after_the_last_frame_clone_drops() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let observer = FrameReleaseObserver::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        let frame = sample_frame(VideoPixelFormat::NV12, Size::new(16, 8), 0)
            .with_release_observer(observer);
        assert!(frame.has_release_observer());

        let clone = frame.clone();
        drop(frame);
        assert_eq!(calls.load(Ordering::SeqCst), 0, "one clone is still alive");
        drop(clone);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "last clone fires exactly once"
        );
    }

    #[test]
    fn frame_equality_ignores_the_release_observer() {
        let plain = sample_frame(VideoPixelFormat::NV12, Size::new(16, 8), 0);
        let observed = plain
            .clone()
            .with_release_observer(FrameReleaseObserver::new(|| {}));
        assert_eq!(plain, observed);
    }
}

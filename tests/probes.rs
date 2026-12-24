//! 性能探针（永久保留）：把每个候选热点的真实耗时打印成表格。
//!
//! 运行方式（release 才有意义）：
//!
//! ```text
//! cargo test --release --offline --test probes -- --nocapture
//! cargo test --release --offline --features vp9,h264 --test probes -- --nocapture
//! ```
//!
//! 这些测试**不断言时间**（机器不同会抖），只断言被测路径仍然正确；输出
//! 是人类可读的 `probe <name>: ...` 行，可重定向到文件做前后对比。
//! 默认构建覆盖纯 Rust 路径（NAL 切分 / AVCC→Annex-B / 解析器 / 帧构造 /
//! 缓冲队列 / 管线泵）；codec feature 打开时额外覆盖整帧解码。

use std::hint::black_box;
use std::time::{Duration, Instant};

use zephyra_video::h264::{AvcDecoderConfigurationRecord, H264Parser, H264ToAnnexBConverter};
use zephyra_video::{
    DecodePipeline, DecoderBuffer, Size, VideoDecoderConfig, VideoFrame, VideoFrameLayout,
    VideoPixelFormat,
};

fn fixture(path: &str) -> Vec<u8> {
    std::fs::read(format!(
        "{}/tests/data/{}",
        env!("CARGO_MANIFEST_DIR"),
        path
    ))
    .unwrap_or_else(|e| panic!("read fixture {path}: {e}"))
}

/// 跑 `iters` 次取中位数（微秒）；先预热再采样。
fn measure(samples: usize, iters: u32, mut f: impl FnMut()) -> Duration {
    for _ in 0..iters {
        f();
    }
    let mut runs = Vec::with_capacity(samples);
    for _ in 0..samples {
        let start = Instant::now();
        for _ in 0..iters {
            f();
        }
        runs.push(start.elapsed() / iters);
    }
    runs.sort_unstable();
    runs[runs.len() / 2]
}

fn report(name: &str, per_op: Duration, note: &str) {
    println!(
        "probe {name}: {:>10} ns/op  {:>8.3} us/op  [{note}]",
        per_op.as_nanos(),
        per_op.as_secs_f64() * 1e6
    );
}

fn h264_stream() -> Vec<u8> {
    fixture("h264_8.h264")
}

/// 把 Annex-B 流按 NAL 重新包成 AVCC 包（4 字节长度前缀），供转换器探针使用。
fn avcc_packet(stream: &[u8]) -> (Vec<u8>, AvcDecoderConfigurationRecord) {
    let (sps, pps) = zephyra_video::h264::converter::extract_parameter_sets(stream);
    let nalus = zephyra_video::h264::nal::parse_nalus(stream);
    let mut packet = Vec::new();
    for nal in &nalus {
        packet.extend_from_slice(&(nal.data.len() as u32).to_be_bytes());
        packet.extend_from_slice(&nal.data);
    }
    let config = AvcDecoderConfigurationRecord {
        profile_indication: 0,
        profile_compatibility: 0,
        level_indication: 0,
        nal_unit_length_size: 4,
        sps_list: sps,
        pps_list: pps,
    };
    (packet, config)
}

#[test]
fn probe_h264_nal_split() {
    let stream = h264_stream();
    let mb = stream.len() as f64 / (1024.0 * 1024.0);
    let per_op = measure(7, 2000, || {
        black_box(zephyra_video::h264::nal::parse_nalus(black_box(&stream)));
    });
    report(
        "h264_nal_split",
        per_op,
        &format!(
            "{:.1} KB stream, {:.1} MB/s",
            mb * 1024.0,
            mb / per_op.as_secs_f64()
        ),
    );
}

#[test]
fn probe_h264_avcc_to_annex_b() {
    let stream = h264_stream();
    let (packet, config) = avcc_packet(&stream);
    let mut converter = H264ToAnnexBConverter::new(config);
    let mb = packet.len() as f64 / (1024.0 * 1024.0);
    let per_op = measure(7, 2000, || {
        black_box(converter.convert(black_box(&packet)));
    });
    report(
        "h264_avcc_to_annex_b",
        per_op,
        &format!(
            "{:.1} KB packet, {:.1} MB/s",
            mb * 1024.0,
            mb / per_op.as_secs_f64()
        ),
    );
}

#[test]
fn probe_h264_parser_stream() {
    let stream = h264_stream();
    let per_op = measure(7, 1000, || {
        let mut parser = H264Parser::new();
        black_box(parser.parse_stream(black_box(&stream)).ok());
    });
    report("h264_parser_stream", per_op, "SPS+PPS+slice headers");
}

#[test]
fn probe_frame_construction() {
    // 1920x1080 I420：与真实 1080p 帧同几何。
    let (w, h) = (1920usize, 1080usize);
    let y = vec![1u8; w * h];
    let u = vec![2u8; (w / 2) * (h / 2)];
    let v = vec![3u8; (w / 2) * (h / 2)];
    let size = Size::new(w as u32, h as u32);
    let rect = zephyra_video::Rect::new(0, 0, w as u32, h as u32);
    let per_op = measure(7, 40, || {
        let frame = VideoFrame::from_cpu(
            VideoPixelFormat::I420,
            size,
            rect,
            size,
            vec![y.clone(), u.clone(), v.clone()],
            0,
            0,
        );
        black_box(frame);
    });
    report(
        "frame_construction_vec",
        per_op,
        "from_cpu 1920x1080 I420 with Vec planes (includes Vec->Arc conversion)",
    );

    // 解码器实际交出的是 Arc 平面：这里只测帧本身的记账开销。
    let arc_planes: Vec<std::sync::Arc<[u8]>> = vec![
        std::sync::Arc::from(y),
        std::sync::Arc::from(u),
        std::sync::Arc::from(v),
    ];
    let per_op = measure(7, 200, || {
        let frame = VideoFrame::from_cpu(
            VideoPixelFormat::I420,
            size,
            rect,
            size,
            arc_planes.clone(),
            0,
            0,
        );
        black_box(frame);
    });
    report(
        "frame_construction_arc",
        per_op,
        "from_cpu 1920x1080 I420 with pre-built Arc planes",
    );
}

#[test]
fn probe_layout_derivation() {
    let size = Size::new(1920, 1080);
    let per_op = measure(7, 20000, || {
        black_box(VideoFrameLayout::create(
            VideoPixelFormat::I420,
            black_box(size),
        ));
    });
    report("layout_derivation", per_op, "VideoFrameLayout::create");
}

#[test]
fn probe_buffer_queue_push_pop() {
    use zephyra_video::DecoderBufferQueue;
    let per_op = measure(7, 2000, || {
        let mut queue = DecoderBufferQueue::new();
        for i in 0..8 {
            queue
                .push(DecoderBuffer::new(vec![0u8; 4096], i * 1000, 1000))
                .unwrap();
        }
        for _ in 0..8 {
            black_box(queue.pop());
        }
    });
    report(
        "buffer_queue_push_pop",
        per_op,
        "8 push + 8 pop of 4 KB buffers",
    );
}

#[test]
fn probe_pipeline_pump() {
    use zephyra_video::VideoDecoder;
    // 最小解码器：每个缓冲产出 1 帧原生帧（不分配像素）。
    struct OneFrame;
    impl VideoDecoder for OneFrame {
        fn initialize(
            &mut self,
            _config: &VideoDecoderConfig,
            _low_delay: bool,
        ) -> zephyra_video::DecoderStatus {
            zephyra_video::DecoderStatus::default()
        }
        fn decode(
            &mut self,
            buffer: &DecoderBuffer,
        ) -> Result<Vec<VideoFrame>, zephyra_video::DecoderStatus> {
            Ok(vec![VideoFrame::from_native(
                VideoPixelFormat::NV12,
                Size::new(16, 16),
                zephyra_video::Rect::new(0, 0, 16, 16),
                Size::new(16, 16),
                vec![0, 0],
                buffer.timestamp(),
                0,
            )
            .unwrap()])
        }
        fn reset(&mut self) {}
        fn decoder_type(&self) -> zephyra_video::VideoDecoderType {
            zephyra_video::VideoDecoderType::Software
        }
    }
    let mut decoder = OneFrame;
    let per_op = measure(7, 200, || {
        let mut pipeline = DecodePipeline::new().with_prepare_budget(4);
        for i in 0..8i64 {
            pipeline
                .enqueue(DecoderBuffer::new(vec![0u8; 1024], i * 1000, 1000))
                .unwrap();
        }
        pipeline.decode_some(&mut decoder).unwrap();
        black_box(pipeline.take_all_ready_frames());
    });
    report("pipeline_pump", per_op, "8 buffers through DecodePipeline");
}

// ---------------------------------------------------------------------------
// 真实解码探针（codec feature 打开时才编译）
// ---------------------------------------------------------------------------

#[cfg(feature = "vp9")]
fn ivf_frames(bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 32usize;
    while pos + 12 <= bytes.len() {
        let size = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 12;
        if size == 0 || pos + size > bytes.len() {
            break;
        }
        out.push(bytes[pos..pos + size].to_vec());
        pos += size;
    }
    out
}

#[cfg(any(feature = "vp9", feature = "h264"))]
fn decode_frames<D: zephyra_video::VideoDecoder>(
    decoder: &mut D,
    config: &VideoDecoderConfig,
    packets: &[Vec<u8>],
) -> usize {
    assert!(decoder.initialize(config, false).is_ok());
    let mut frames = 0;
    for (i, packet) in packets.iter().enumerate() {
        let buffer = DecoderBuffer::new(packet.clone(), i as i64 * 1000, 1000);
        frames += decoder.decode(&buffer).expect("decode").len();
    }
    frames
        + decoder
            .decode(&DecoderBuffer::end_of_stream(packets.len() as i64 * 1000))
            .expect("flush")
            .len()
}

#[cfg(feature = "vp9")]
#[test]
fn probe_vp9_decode() {
    use zephyra_video::{
        bt709_color_space, level_8bit_420, AlphaMode, Rect, VideoCodec, VideoCodecProfile,
        VideoDecoderConfig, VideoTransformation, Vpx9Decoder,
    };
    let stream = fixture("playback/vp98.ivf");
    let packets = ivf_frames(&stream);
    let config = VideoDecoderConfig::new(
        VideoCodec::VP9,
        VideoCodecProfile::Unknown,
        level_8bit_420(),
        AlphaMode::IsOpaque,
        bt709_color_space(),
        VideoTransformation::None,
        Size::new(64, 64),
        Rect::new(0, 0, 64, 64),
        Size::new(64, 64),
        Vec::new(),
    );
    let per_op = measure(5, 20, || {
        let mut decoder = Vpx9Decoder::new();
        black_box(decode_frames(&mut decoder, &config, &packets));
    });
    report(
        "vp9_decode_8_frames",
        per_op,
        "8 frames 64x64 + EOS, decode+copy",
    );
}

/// 正确性探针：把所有解码帧的**每个平面字节**做 FNV-1a 哈希并打印。
/// 优化前后必须得到同一个哈希（字节级一致），比只比 Y 平面的回放测试更严。
#[cfg(feature = "vp9")]
#[test]
fn probe_vp9_decode_plane_hash() {
    use zephyra_video::{
        bt709_color_space, level_8bit_420, AlphaMode, Rect, VideoCodec, VideoCodecProfile,
        VideoDecoder, VideoDecoderConfig, VideoTransformation, Vpx9Decoder,
    };
    let stream = fixture("playback/vp98.ivf");
    let packets = ivf_frames(&stream);
    let config = VideoDecoderConfig::new(
        VideoCodec::VP9,
        VideoCodecProfile::Unknown,
        level_8bit_420(),
        AlphaMode::IsOpaque,
        bt709_color_space(),
        VideoTransformation::None,
        Size::new(64, 64),
        Rect::new(0, 0, 64, 64),
        Size::new(64, 64),
        Vec::new(),
    );
    let mut decoder = Vpx9Decoder::new();
    assert!(decoder.initialize(&config, false).is_ok());
    let mut frames = Vec::new();
    for (i, packet) in packets.iter().enumerate() {
        let buffer = DecoderBuffer::new(packet.clone(), i as i64 * 1000, 1000);
        frames.extend(decoder.decode(&buffer).expect("decode"));
    }
    frames.extend(
        decoder
            .decode(&DecoderBuffer::end_of_stream(packets.len() as i64 * 1000))
            .expect("flush"),
    );
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut bytes = 0usize;
    for frame in &frames {
        for plane in frame.planes() {
            for &byte in plane.cpu_data().expect("cpu plane") {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
                bytes += 1;
            }
        }
    }
    println!(
        "probe vp9_plane_hash: {hash:016x} frames={} bytes={bytes}",
        frames.len()
    );
}

#[cfg(feature = "h264")]
#[test]
fn probe_h264_decode() {
    use zephyra_video::{
        bt709_color_space, level_8bit_420, AlphaMode, OpenH264Decoder, Rect, VideoCodec,
        VideoCodecProfile, VideoDecoderConfig, VideoTransformation,
    };
    let stream = fixture("playback/h264.h264");
    // 与 playback 测试相同的 AU 切分：VCL NAL（1/5）结束一个访问单元。
    let mut packets = Vec::new();
    let mut starts = Vec::new();
    let mut i = 0usize;
    while i + 2 < stream.len() {
        if stream[i] == 0 && stream[i + 1] == 0 && stream[i + 2] == 1 {
            starts.push(i);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut au = Vec::new();
    for (k, &start) in starts.iter().enumerate() {
        let end = starts.get(k + 1).copied().unwrap_or(stream.len());
        let nal = &stream[start..end];
        let nal_type = nal.get(3).map(|b| b & 0x1f).unwrap_or(0);
        if nal_type == 9 {
            continue;
        }
        au.extend_from_slice(nal);
        if nal_type == 1 || nal_type == 5 {
            packets.push(std::mem::take(&mut au));
        }
    }
    if !au.is_empty() {
        packets.push(au);
    }
    let config = VideoDecoderConfig::new(
        VideoCodec::H264,
        VideoCodecProfile::Unknown,
        level_8bit_420(),
        AlphaMode::IsOpaque,
        bt709_color_space(),
        VideoTransformation::None,
        Size::new(64, 64),
        Rect::new(0, 0, 64, 64),
        Size::new(64, 64),
        Vec::new(),
    );
    let per_op = measure(5, 20, || {
        let mut decoder = OpenH264Decoder::new();
        black_box(decode_frames(&mut decoder, &config, &packets));
    });
    report(
        "h264_decode_8_frames",
        per_op,
        "8 frames 64x64 + EOS, decode+copy",
    );
}

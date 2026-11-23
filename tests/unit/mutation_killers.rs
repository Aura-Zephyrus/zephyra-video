//! Targeted exact-value tests for pure logic. Each assertion is intentionally
//! specific so that small mutations (swapped constants, off-by-one bounds,
//! inverted comparisons, reordered match arms) are caught rather than just
//! "no panic". These tests need no GPU and run under default features.
#![allow(clippy::field_reassign_with_default)]

use std::sync::Arc;

use zephyra_video::{
    bt601_color_space, bt709_color_space, level_8bit_420, ok, select_decoder_priority, AlphaMode,
    BitstreamFormat, ColorPlaneLayout, DecoderBuffer, DecoderPriority, DecoderSelector,
    DecoderStatus, DecoderStatusCode, NativeResourceOwner, Rect, Size, VideoAspectRatio,
    VideoChromaSampling, VideoCodec, VideoCodecLevel, VideoCodecProfile, VideoColorSpace,
    VideoDecoder, VideoDecoderConfig, VideoFrame, VideoFrameLayout, VideoPixelFormat, VideoPlane,
    VideoTransformation,
};

// ---------------------------------------------------------------------------
// codec.rs — discriminant values, every match arm, every predicate
// ---------------------------------------------------------------------------

#[test]
fn codec_discriminants_and_names_are_pinned() {
    let cases = [
        (VideoCodec::Unknown, 0, "unknown"),
        (VideoCodec::H264, 1, "H264"),
        (VideoCodec::VC1, 2, "VC1"),
        (VideoCodec::MPEG2, 3, "MPEG2"),
        (VideoCodec::MPEG4, 4, "MPEG4"),
        (VideoCodec::Theora, 5, "Theora"),
        (VideoCodec::VP8, 6, "VP8"),
        (VideoCodec::VP9, 7, "VP9"),
        (VideoCodec::HEVC, 8, "HEVC"),
        (VideoCodec::DolbyVision, 9, "DolbyVision"),
        (VideoCodec::AV1, 10, "AV1"),
        (VideoCodec::Av3, 11, "AVS3"),
        (VideoCodec::Vvc, 13, "VVC"),
        (VideoCodec::Evc, 14, "EVC"),
        (VideoCodec::Mjpeg, 15, "MJPEG"),
    ];
    for (codec, value, name) in cases {
        assert_eq!(codec as i32, value, "{codec:?}");
        assert_eq!(codec.as_str(), name, "{codec:?}");
    }
    assert!(VideoCodec::H264.is_h264_family());
    for other in [
        VideoCodec::Unknown,
        VideoCodec::VC1,
        VideoCodec::MPEG2,
        VideoCodec::MPEG4,
        VideoCodec::Theora,
        VideoCodec::VP8,
        VideoCodec::VP9,
        VideoCodec::HEVC,
        VideoCodec::DolbyVision,
        VideoCodec::AV1,
        VideoCodec::Av3,
        VideoCodec::Vvc,
        VideoCodec::Evc,
        VideoCodec::Mjpeg,
    ] {
        assert!(!other.is_h264_family(), "{other:?}");
    }
}

#[test]
fn profile_codec_mapping_is_complete() {
    let h264 = [
        VideoCodecProfile::H264Baseline,
        VideoCodecProfile::H264Main,
        VideoCodecProfile::H264Extended,
        VideoCodecProfile::H264High,
        VideoCodecProfile::H264High10,
        VideoCodecProfile::H264High422,
        VideoCodecProfile::H264High444Predictive,
        VideoCodecProfile::H264ScalableBaseline,
        VideoCodecProfile::H264ScalableHigh,
        VideoCodecProfile::H264StereoHigh,
        VideoCodecProfile::H264MultiviewHigh,
    ];
    for p in h264 {
        assert_eq!(p.codec(), VideoCodec::H264, "{p:?}");
    }
    assert_eq!(VideoCodecProfile::VP8Any.codec(), VideoCodec::VP8);
    for p in [
        VideoCodecProfile::VP9Profile0,
        VideoCodecProfile::VP9Profile1,
        VideoCodecProfile::VP9Profile2,
        VideoCodecProfile::VP9Profile3,
    ] {
        assert_eq!(p.codec(), VideoCodec::VP9, "{p:?}");
    }
    for p in [
        VideoCodecProfile::HEVCMain,
        VideoCodecProfile::HEVCMain10,
        VideoCodecProfile::HEVCMainStillPicture,
        VideoCodecProfile::HEVCRext,
        VideoCodecProfile::HEVCHighThroughput,
        VideoCodecProfile::HEVCMultiviewMain,
        VideoCodecProfile::HEVCScalableMain,
        VideoCodecProfile::HEVC3DMain,
        VideoCodecProfile::HEVCScreenExtended,
        VideoCodecProfile::HEVCScalableRext,
        VideoCodecProfile::HEVCHighThroughputScreenExtended,
    ] {
        assert_eq!(p.codec(), VideoCodec::HEVC, "{p:?}");
    }
    for p in [
        VideoCodecProfile::AV1ProfileMain,
        VideoCodecProfile::AV1ProfileHigh,
        VideoCodecProfile::AV1ProfilePro,
    ] {
        assert_eq!(p.codec(), VideoCodec::AV1, "{p:?}");
    }
    assert_eq!(VideoCodecProfile::TheoraAny.codec(), VideoCodec::Theora);
    for p in [
        VideoCodecProfile::DolbyVisionProfile0,
        VideoCodecProfile::DolbyVisionProfile5,
        VideoCodecProfile::DolbyVisionProfile7,
        VideoCodecProfile::DolbyVisionProfile8,
        VideoCodecProfile::DolbyVisionProfile9,
        VideoCodecProfile::DolbyVisionProfile10,
        VideoCodecProfile::DolbyVisionProfile20,
    ] {
        assert_eq!(p.codec(), VideoCodec::DolbyVision, "{p:?}");
    }
    assert_eq!(VideoCodecProfile::VvcProfileMain10.codec(), VideoCodec::Vvc);
    assert_eq!(VideoCodecProfile::EvcProfileMain.codec(), VideoCodec::Evc);
    assert_eq!(VideoCodecProfile::MjpegAny.codec(), VideoCodec::Mjpeg);
    assert_eq!(VideoCodecProfile::Unknown.codec(), VideoCodec::Unknown);

    // as_str for every variant: compare with the enum spelling except the
    // couple of deliberate aliases.
    let all = [
        (VideoCodecProfile::Unknown, "unknown"),
        (VideoCodecProfile::H264Baseline, "H264Baseline"),
        (VideoCodecProfile::H264Main, "H264Main"),
        (VideoCodecProfile::H264Extended, "H264Extended"),
        (VideoCodecProfile::H264High, "H264High"),
        (VideoCodecProfile::H264High10, "H264High10"),
        (VideoCodecProfile::H264High422, "H264High422"),
        (
            VideoCodecProfile::H264High444Predictive,
            "H264High444Predictive",
        ),
        (
            VideoCodecProfile::H264ScalableBaseline,
            "H264ScalableBaseline",
        ),
        (VideoCodecProfile::H264ScalableHigh, "H264ScalableHigh"),
        (VideoCodecProfile::H264StereoHigh, "H264StereoHigh"),
        (VideoCodecProfile::H264MultiviewHigh, "H264MultiviewHigh"),
        (VideoCodecProfile::VP8Any, "VP8Any"),
        (VideoCodecProfile::VP9Profile0, "VP9Profile0"),
        (VideoCodecProfile::VP9Profile1, "VP9Profile1"),
        (VideoCodecProfile::VP9Profile2, "VP9Profile2"),
        (VideoCodecProfile::VP9Profile3, "VP9Profile3"),
        (VideoCodecProfile::HEVCMain, "HEVCMain"),
        (VideoCodecProfile::HEVCMain10, "HEVCMain10"),
        (
            VideoCodecProfile::HEVCMainStillPicture,
            "HEVCMainStillPicture",
        ),
        (VideoCodecProfile::HEVCRext, "HEVCRext"),
        (VideoCodecProfile::HEVCHighThroughput, "HEVCHighThroughput"),
        (VideoCodecProfile::HEVCMultiviewMain, "HEVCMultiviewMain"),
        (VideoCodecProfile::HEVCScalableMain, "HEVCScalableMain"),
        (VideoCodecProfile::HEVC3DMain, "HEVC3DMain"),
        (VideoCodecProfile::HEVCScreenExtended, "HEVCScreenExtended"),
        (VideoCodecProfile::HEVCScalableRext, "HEVCScalableRext"),
        (
            VideoCodecProfile::HEVCHighThroughputScreenExtended,
            "HEVCHighThroughputScreenExtended",
        ),
        (VideoCodecProfile::AV1ProfileMain, "AV1ProfileMain"),
        (VideoCodecProfile::AV1ProfileHigh, "AV1ProfileHigh"),
        (VideoCodecProfile::AV1ProfilePro, "AV1ProfilePro"),
        (
            VideoCodecProfile::DolbyVisionProfile0,
            "DolbyVisionProfile0",
        ),
        (
            VideoCodecProfile::DolbyVisionProfile5,
            "DolbyVisionProfile5",
        ),
        (
            VideoCodecProfile::DolbyVisionProfile7,
            "DolbyVisionProfile7",
        ),
        (
            VideoCodecProfile::DolbyVisionProfile8,
            "DolbyVisionProfile8",
        ),
        (
            VideoCodecProfile::DolbyVisionProfile9,
            "DolbyVisionProfile9",
        ),
        (
            VideoCodecProfile::DolbyVisionProfile10,
            "DolbyVisionProfile10",
        ),
        (
            VideoCodecProfile::DolbyVisionProfile20,
            "DolbyVisionProfile20",
        ),
        (VideoCodecProfile::TheoraAny, "TheoraAny"),
        (VideoCodecProfile::VvcProfileMain10, "VvcProfileMain10"),
        (VideoCodecProfile::EvcProfileMain, "EvcProfileMain"),
        (VideoCodecProfile::MjpegAny, "MjpegAny"),
    ];
    for (profile, name) in all {
        assert_eq!(profile.as_str(), name, "{profile:?}");
    }
}

#[test]
fn profile_and_chroma_discriminants_are_pinned() {
    assert_eq!(VideoCodecProfile::Unknown as i32, -1);
    assert_eq!(VideoCodecProfile::H264Baseline as i32, 0);
    assert_eq!(VideoCodecProfile::H264High as i32, 3);
    assert_eq!(VideoCodecProfile::VP8Any as i32, 11);
    assert_eq!(VideoCodecProfile::AV1ProfileMain as i32, 24);
    assert_eq!(VideoCodecProfile::VvcProfileMain10 as i32, 40);
    assert_eq!(VideoCodecProfile::EvcProfileMain as i32, 41);
    assert_eq!(VideoCodecProfile::MjpegAny as i32, 42);

    assert_eq!(VideoChromaSampling::Unknown as u8, 0);
    assert_eq!(VideoChromaSampling::K420 as u8, 1);
    assert_eq!(VideoChromaSampling::K422 as u8, 2);
    assert_eq!(VideoChromaSampling::K444 as u8, 3);
    assert_eq!(VideoChromaSampling::K400 as u8, 4);

    let level = VideoCodecLevel::new(31, 10, VideoChromaSampling::K422);
    assert_eq!(level.level, 31);
    assert_eq!(level.bit_depth, 10);
    assert_eq!(level.chroma_sampling, VideoChromaSampling::K422);
    let default = VideoCodecLevel::default();
    assert_eq!(default.level, 0);
    assert_eq!(default.bit_depth, 8);
    assert_eq!(default.chroma_sampling, VideoChromaSampling::K420);
    assert_eq!(level_8bit_420(), default);
}

// ---------------------------------------------------------------------------
// geometry.rs
// ---------------------------------------------------------------------------

#[test]
fn size_and_rect_exact_values() {
    let s = Size::new(7, 9);
    assert_eq!(s.width, 7);
    assert_eq!(s.height, 9);
    assert!(!s.is_empty());
    assert!(Size::new(0, 9).is_empty());
    assert!(Size::new(7, 0).is_empty());
    assert!(Size::default().is_empty());

    let r = Rect::new(-3, -4, 10, 20);
    assert_eq!(r.x, -3);
    assert_eq!(r.y, -4);
    assert_eq!(r.right(), 7);
    assert_eq!(r.bottom(), 16);
    assert_eq!(r.width(), 10);
    assert_eq!(r.height(), 20);
    assert_eq!(r.size(), Size::new(10, 20));
    assert!(!r.is_empty());
    assert!(Rect::new(0, 0, 0, 5).is_empty());
    assert!(Rect::new(0, 0, 5, 0).is_empty());
}

#[test]
fn contains_and_is_inside_edge_cases() {
    let outer = Rect::new(0, 0, 10, 10);
    // far edge is inclusive
    assert!(outer.contains(&Rect::new(0, 0, 10, 10)));
    assert!(outer.contains(&Rect::new(9, 9, 1, 1)));
    assert!(!outer.contains(&Rect::new(10, 0, 1, 1)));
    assert!(!outer.contains(&Rect::new(0, 10, 1, 1)));
    assert!(!outer.contains(&Rect::new(-1, 0, 2, 2)));
    // empty rect is contained but does not contain
    assert!(outer.contains(&Rect::default()));

    let inner = Rect::new(2, 2, 3, 3);
    assert!(inner.is_inside(&outer));
    assert!(!outer.is_inside(&inner));
    let touching = Rect::new(7, 7, 3, 3);
    assert!(touching.is_inside(&outer));
    let overflow = Rect::new(8, 8, 3, 3);
    assert!(!overflow.is_inside(&outer));
    let shifted = Rect::new(-1, 0, 2, 2);
    assert!(!shifted.is_inside(&outer));
    let negative = Rect::new(-2, -2, 1, 1);
    assert!(!outer.contains(&negative));
    assert!(!negative.is_inside(&outer));
}

// ---------------------------------------------------------------------------
// status.rs
// ---------------------------------------------------------------------------

#[test]
fn status_codes_keep_every_constant() {
    let codes = [
        (DecoderStatusCode::Ok, 0),
        (DecoderStatusCode::Failed, 1),
        (DecoderStatusCode::Aborted, 2),
        (DecoderStatusCode::InvalidArgument, 3),
        (DecoderStatusCode::Interrupted, 4),
        (DecoderStatusCode::Disconnected, 5),
        (DecoderStatusCode::OutOfMemory, 6),
        (DecoderStatusCode::NotInitialized, 100),
        (DecoderStatusCode::MissingCdm, 101),
        (DecoderStatusCode::FailedToGetVideoFrame, 102),
        (DecoderStatusCode::PlatformDecodeFailure, 103),
        (DecoderStatusCode::MalformedBitstream, 104),
        (DecoderStatusCode::FailedToGetDecoderBuffer, 107),
        (DecoderStatusCode::DecoderStreamInErrorState, 108),
        (DecoderStatusCode::DecoderStreamDemuxerError, 110),
        (DecoderStatusCode::KeyFrameRequired, 111),
        (DecoderStatusCode::MissingTimestamp, 112),
        (DecoderStatusCode::UnsupportedProfile, 200),
        (DecoderStatusCode::UnsupportedCodec, 201),
        (DecoderStatusCode::UnsupportedConfig, 202),
        (DecoderStatusCode::UnsupportedEncryptionMode, 203),
        (DecoderStatusCode::CantChangeCodec, 204),
        (DecoderStatusCode::FailedToCreateDecoder, 205),
        (DecoderStatusCode::TooManyDecoders, 206),
        (DecoderStatusCode::MediaFoundationNotAvailable, 207),
        (DecoderStatusCode::ElidedEndOfStreamForConfigChange, 300),
    ];
    for (code, value) in codes {
        assert_eq!(code as i32, value, "{code:?}");
    }
}

#[test]
fn status_requires_reset_is_exact() {
    let resets = [
        DecoderStatusCode::Failed,
        DecoderStatusCode::PlatformDecodeFailure,
        DecoderStatusCode::MalformedBitstream,
        DecoderStatusCode::DecoderStreamInErrorState,
        DecoderStatusCode::FailedToGetDecoderBuffer,
    ];
    for code in resets {
        assert!(DecoderStatus::new(code).requires_reset(), "{code:?}");
    }
    let no_reset = [
        DecoderStatusCode::Ok,
        DecoderStatusCode::Aborted,
        DecoderStatusCode::InvalidArgument,
        DecoderStatusCode::Interrupted,
        DecoderStatusCode::Disconnected,
        DecoderStatusCode::OutOfMemory,
        DecoderStatusCode::NotInitialized,
        DecoderStatusCode::MissingCdm,
        DecoderStatusCode::FailedToGetVideoFrame,
        DecoderStatusCode::DecoderStreamDemuxerError,
        DecoderStatusCode::KeyFrameRequired,
        DecoderStatusCode::MissingTimestamp,
        DecoderStatusCode::UnsupportedProfile,
        DecoderStatusCode::UnsupportedCodec,
        DecoderStatusCode::UnsupportedConfig,
        DecoderStatusCode::UnsupportedEncryptionMode,
        DecoderStatusCode::CantChangeCodec,
        DecoderStatusCode::FailedToCreateDecoder,
        DecoderStatusCode::TooManyDecoders,
        DecoderStatusCode::MediaFoundationNotAvailable,
        DecoderStatusCode::ElidedEndOfStreamForConfigChange,
    ];
    for code in no_reset {
        assert!(!DecoderStatus::new(code).requires_reset(), "{code:?}");
    }
}

#[test]
fn status_display_exact_and_flags() {
    let s = DecoderStatus::with_message(DecoderStatusCode::MalformedBitstream, "bad header");
    assert_eq!(s.code(), DecoderStatusCode::MalformedBitstream);
    assert_eq!(s.message(), "bad header");
    assert!(s.is_error());
    assert!(!s.is_ok());
    assert_eq!(format!("{s}"), "MalformedBitstream (bad header)");

    let empty = DecoderStatus::new(DecoderStatusCode::Ok);
    assert_eq!(empty.message(), "");
    assert!(empty.is_ok());
    assert!(!empty.is_error());
    assert_eq!(format!("{empty}"), "Ok");
    assert_eq!(ok(), empty);
    assert_eq!(DecoderStatus::default(), empty);
    // message participates in derived equality (it is just not used by is_ok)
    assert_ne!(
        DecoderStatus::with_message(DecoderStatusCode::Ok, "note"),
        empty
    );
}

// ---------------------------------------------------------------------------
// buffer.rs / frame.rs
// ---------------------------------------------------------------------------

#[test]
fn decoder_buffer_constructors_and_setters() {
    let mut b = DecoderBuffer::new(vec![1, 2], 100, 33);
    assert_eq!(b.data(), &[1, 2]);
    assert_eq!(b.timestamp(), 100);
    assert_eq!(b.duration(), 33);
    assert!(!b.is_key_frame());
    assert!(!b.is_end_of_stream());
    assert!(!b.discontinuity());
    assert_eq!(b.offset(), 0);
    assert!(!b.is_empty());

    b.set_timestamp(-1);
    b.set_duration(0);
    b.set_is_key_frame(true);
    b.set_discontinuity(true);
    b.set_offset(4096);
    assert_eq!(b.timestamp(), -1);
    assert_eq!(b.duration(), 0);
    assert!(b.is_key_frame());
    assert!(b.discontinuity());
    assert_eq!(b.offset(), 4096);
    assert_eq!(b.clone().into_data(), vec![1, 2]);
    assert!(DecoderBuffer::new(vec![], 0, 0).is_empty());

    let key = DecoderBuffer::key_frame(vec![9], 5, 6);
    assert!(key.is_key_frame());
    assert!(!key.is_end_of_stream());
    assert_eq!(key.data(), &[9]);

    let eos = DecoderBuffer::end_of_stream(77);
    assert!(eos.is_end_of_stream());
    assert!(eos.data().is_empty());
    assert!(eos.is_empty());
    assert_eq!(eos.timestamp(), 77);
    assert_eq!(eos.duration(), 0);
    assert!(!eos.is_key_frame());
}

#[test]
fn pixel_format_properties_are_complete() {
    let planes = [
        (VideoPixelFormat::Unknown, 0),
        (VideoPixelFormat::UYVY, 1),
        (VideoPixelFormat::YUY2, 1),
        (VideoPixelFormat::ARGB, 1),
        (VideoPixelFormat::BGRA, 1),
        (VideoPixelFormat::XRGB, 1),
        (VideoPixelFormat::RGB24, 1),
        (VideoPixelFormat::MJPEG, 1),
        (VideoPixelFormat::Y16, 1),
        (VideoPixelFormat::ABGR, 1),
        (VideoPixelFormat::XBGR, 1),
        (VideoPixelFormat::XR30, 1),
        (VideoPixelFormat::XB30, 1),
        (VideoPixelFormat::RGBAF16, 1),
        (VideoPixelFormat::NV12, 2),
        (VideoPixelFormat::NV16, 2),
        (VideoPixelFormat::NV21, 2),
        (VideoPixelFormat::NV24, 2),
        (VideoPixelFormat::P010LE, 2),
        (VideoPixelFormat::P210LE, 2),
        (VideoPixelFormat::P410LE, 2),
        (VideoPixelFormat::I420, 3),
        (VideoPixelFormat::YV12, 3),
        (VideoPixelFormat::I422, 3),
        (VideoPixelFormat::I444, 3),
        (VideoPixelFormat::NV12A, 3),
        (VideoPixelFormat::YUV420P10, 3),
        (VideoPixelFormat::YUV422P10, 3),
        (VideoPixelFormat::YUV444P10, 3),
        (VideoPixelFormat::YUV420P12, 3),
        (VideoPixelFormat::YUV422P12, 3),
        (VideoPixelFormat::YUV444P12, 3),
        (VideoPixelFormat::I420A, 4),
        (VideoPixelFormat::I422A, 4),
        (VideoPixelFormat::I444A, 4),
        (VideoPixelFormat::YUV420AP10, 4),
        (VideoPixelFormat::YUV422AP10, 4),
        (VideoPixelFormat::YUV444AP10, 4),
    ];
    for (format, count) in planes {
        assert_eq!(format.num_planes(), count, "{format:?}");
    }

    for format in [
        VideoPixelFormat::I420,
        VideoPixelFormat::YV12,
        VideoPixelFormat::NV12,
        VideoPixelFormat::NV21,
        VideoPixelFormat::NV12A,
    ] {
        assert!(format.is_420(), "{format:?}");
    }
    for format in [
        VideoPixelFormat::Unknown,
        VideoPixelFormat::I422,
        VideoPixelFormat::I444,
        VideoPixelFormat::NV16,
        VideoPixelFormat::NV24,
        VideoPixelFormat::YUV420P10,
        VideoPixelFormat::P010LE,
        VideoPixelFormat::ARGB,
    ] {
        assert!(!format.is_420(), "{format:?}");
    }

    let bpp = [
        (VideoPixelFormat::I420, 1.5),
        (VideoPixelFormat::YV12, 1.5),
        (VideoPixelFormat::NV12, 1.5),
        (VideoPixelFormat::NV21, 1.5),
        (VideoPixelFormat::I422, 2.0),
        (VideoPixelFormat::NV16, 2.0),
        (VideoPixelFormat::I444, 3.0),
        (VideoPixelFormat::NV24, 3.0),
        (VideoPixelFormat::ARGB, 4.0),
        (VideoPixelFormat::BGRA, 4.0),
        (VideoPixelFormat::ABGR, 4.0),
        (VideoPixelFormat::XRGB, 4.0),
        (VideoPixelFormat::XBGR, 4.0),
        (VideoPixelFormat::XR30, 4.0),
        (VideoPixelFormat::XB30, 4.0),
        (VideoPixelFormat::RGB24, 3.0),
        (VideoPixelFormat::YUV420P10, 3.0),
        (VideoPixelFormat::YUV420P12, 3.0),
        (VideoPixelFormat::P010LE, 3.0),
        (VideoPixelFormat::YUV420AP10, 3.0),
        (VideoPixelFormat::YUV422P10, 4.0),
        (VideoPixelFormat::YUV422P12, 4.0),
        (VideoPixelFormat::YUV422AP10, 4.0),
        (VideoPixelFormat::P210LE, 4.0),
        (VideoPixelFormat::YUV444P10, 6.0),
        (VideoPixelFormat::YUV444P12, 6.0),
        (VideoPixelFormat::YUV444AP10, 6.0),
        (VideoPixelFormat::P410LE, 6.0),
        (VideoPixelFormat::Unknown, 0.0),
        (VideoPixelFormat::MJPEG, 0.0),
        (VideoPixelFormat::Y16, 0.0),
        (VideoPixelFormat::RGBAF16, 0.0),
    ];
    for (format, expected) in bpp {
        assert_eq!(format.bytes_per_pixel(), expected, "{format:?}");
    }
}

#[test]
fn frame_layouts_have_exact_planes() {
    let l = VideoFrameLayout::create(VideoPixelFormat::I420, Size::new(8, 6)).unwrap();
    assert_eq!(l.format(), VideoPixelFormat::I420);
    assert_eq!(l.coded_size(), Size::new(8, 6));
    assert_eq!(l.num_planes(), 3);
    assert_eq!(
        l.planes(),
        &[
            ColorPlaneLayout {
                offset: 0,
                stride: 8
            },
            ColorPlaneLayout {
                offset: 48,
                stride: 4
            },
            ColorPlaneLayout {
                offset: 60,
                stride: 4
            },
        ]
    );
    assert_eq!(l.plane_rows(0), 6);
    assert_eq!(l.plane_rows(1), 3);
    assert_eq!(l.plane_rows(2), 3);
    assert_eq!(l.required_buffer_size(), 72);

    // odd dimensions use ceil for chroma
    let odd = VideoFrameLayout::create(VideoPixelFormat::I420, Size::new(5, 3)).unwrap();
    assert_eq!(
        odd.planes(),
        &[
            ColorPlaneLayout {
                offset: 0,
                stride: 5
            },
            ColorPlaneLayout {
                offset: 15,
                stride: 3
            },
            ColorPlaneLayout {
                offset: 21,
                stride: 3
            },
        ]
    );
    assert_eq!(odd.plane_rows(1), 2);
    assert_eq!(odd.required_buffer_size(), 27);

    let nv12 = VideoFrameLayout::create(VideoPixelFormat::NV12, Size::new(8, 6)).unwrap();
    assert_eq!(
        nv12.planes(),
        &[
            ColorPlaneLayout {
                offset: 0,
                stride: 8
            },
            ColorPlaneLayout {
                offset: 48,
                stride: 8
            },
        ]
    );
    assert_eq!(nv12.required_buffer_size(), 48 + 8 * 3);

    let yv12 = VideoFrameLayout::create(VideoPixelFormat::YV12, Size::new(8, 6)).unwrap();
    assert_eq!(yv12.planes(), l.planes());

    let i444 = VideoFrameLayout::create(VideoPixelFormat::I444, Size::new(4, 2)).unwrap();
    assert_eq!(
        i444.planes(),
        &[
            ColorPlaneLayout {
                offset: 0,
                stride: 4
            },
            ColorPlaneLayout {
                offset: 8,
                stride: 4
            },
            ColorPlaneLayout {
                offset: 16,
                stride: 4
            },
        ]
    );

    let p10 = VideoFrameLayout::create(VideoPixelFormat::YUV420P10, Size::new(8, 6)).unwrap();
    assert_eq!(
        p10.planes(),
        &[
            ColorPlaneLayout {
                offset: 0,
                stride: 16
            },
            ColorPlaneLayout {
                offset: 96,
                stride: 8
            },
            ColorPlaneLayout {
                offset: 120,
                stride: 8
            },
        ]
    );
    assert_eq!(p10.required_buffer_size(), 144);

    let nv21 = VideoFrameLayout::create(VideoPixelFormat::NV21, Size::new(8, 6)).unwrap();
    assert_eq!(nv21.planes(), nv12.planes());

    let p010 = VideoFrameLayout::create(VideoPixelFormat::P010LE, Size::new(8, 6)).unwrap();
    assert_eq!(
        p010.planes(),
        &[
            ColorPlaneLayout {
                offset: 0,
                stride: 16
            },
            ColorPlaneLayout {
                offset: 96,
                stride: 16
            },
        ]
    );
    assert_eq!(p010.plane_rows(1), 3);

    // Unsupported formats and empty sizes have no layout.
    assert!(VideoFrameLayout::create(VideoPixelFormat::Unknown, Size::new(8, 6)).is_none());
    assert!(VideoFrameLayout::create(VideoPixelFormat::I420, Size::new(0, 6)).is_none());
    assert!(VideoFrameLayout::create(VideoPixelFormat::I420, Size::new(8, 0)).is_none());
    assert!(VideoFrameLayout::create(VideoPixelFormat::ARGB, Size::new(8, 6)).is_none());
    assert!(VideoFrameLayout::create(VideoPixelFormat::YUV422P10, Size::new(8, 6)).is_none());
    assert_eq!(
        VideoFrameLayout::create(VideoPixelFormat::I420, Size::new(2, 2))
            .unwrap()
            .required_buffer_size(),
        6
    );
}

#[test]
fn video_frame_and_plane_helpers() {
    let y: Arc<[u8]> = vec![1u8; 48].into();
    let u: Arc<[u8]> = vec![2u8; 12].into();
    let v: Arc<[u8]> = vec![3u8; 12].into();
    let frame = VideoFrame::from_cpu(
        VideoPixelFormat::I420,
        Size::new(8, 6),
        Rect::new(0, 0, 8, 6),
        Size::new(8, 6),
        vec![y.clone(), u, v],
        123,
        456,
    )
    .unwrap();
    assert_eq!(frame.format(), VideoPixelFormat::I420);
    assert_eq!(frame.coded_size(), Size::new(8, 6));
    assert_eq!(frame.visible_rect(), Rect::new(0, 0, 8, 6));
    assert_eq!(frame.natural_size(), Size::new(8, 6));
    assert_eq!(frame.num_planes(), 3);
    assert_eq!(frame.timestamp(), 123);
    assert_eq!(frame.duration(), 456);
    assert!(frame.is_cpu());
    assert!(frame.native_owner().is_none());
    assert_eq!(frame.planes()[0].cpu_data().map(|d| d[0]), Some(1));
    assert!(frame.planes()[1].cpu_arc().is_some());
    let bytes = frame.planes()[0].bytes().expect("cpu plane");
    assert_eq!(&bytes[..], &[1u8; 48]);

    // exact-length boundaries: too short by one byte is rejected
    assert!(VideoFrame::from_cpu(
        VideoPixelFormat::I420,
        Size::new(8, 6),
        Rect::new(0, 0, 8, 6),
        Size::new(8, 6),
        vec![vec![0u8; 48], vec![0u8; 12], vec![0u8; 11]],
        0,
        0,
    )
    .is_none());
    assert!(VideoFrame::from_cpu(
        VideoPixelFormat::I420,
        Size::new(8, 6),
        Rect::new(0, 0, 8, 6),
        Size::new(8, 6),
        vec![vec![0u8; 48], vec![0u8; 12]],
        0,
        0,
    )
    .is_none());

    let native = VideoFrame::from_native(
        VideoPixelFormat::NV12,
        Size::new(4, 4),
        Rect::new(0, 0, 4, 4),
        Size::new(4, 4),
        vec![0xAA, 0xBB],
        7,
        8,
    )
    .unwrap();
    assert!(!native.is_cpu());
    assert_eq!(native.planes()[0].cpu_data(), None);
    assert_eq!(native.planes()[0].cpu_arc(), None);
    assert_eq!(native.planes()[0].bytes(), None);
    assert_eq!(native.num_planes(), 2);
    assert!(VideoFrame::from_native(
        VideoPixelFormat::NV12,
        Size::new(4, 4),
        Rect::new(0, 0, 4, 4),
        Size::new(4, 4),
        vec![0xAA],
        0,
        0,
    )
    .is_none());

    let owner = NativeResourceOwner::new(Arc::new(5u32));
    assert_eq!(owner.strong_count(), 1);
    let owner2 = owner.clone();
    assert_eq!(owner.strong_count(), 2);
    assert_eq!(owner.downcast_ref::<u32>(), Some(&5));
    assert!(owner.downcast_ref::<i32>().is_none());
    assert_eq!(*owner.downcast_arc::<u32>().unwrap(), 5);
    assert!(owner.downcast_arc::<i32>().is_none());
    assert_eq!(owner, owner2);
    assert!(format!("{owner:?}").contains("strong_count=2"));

    let owned = VideoFrame::from_native_owned(
        VideoPixelFormat::NV12,
        Size::new(4, 4),
        Rect::new(0, 0, 4, 4),
        Size::new(4, 4),
        vec![1, 2],
        owner,
        0,
        0,
    )
    .unwrap();
    assert_eq!(owned.native_owner().map(|o| o.strong_count()), Some(2));
    assert!(!VideoPlane::Native { handle: 1 }.is_cpu());
}

// ---------------------------------------------------------------------------
// config.rs
// ---------------------------------------------------------------------------

fn base_config() -> VideoDecoderConfig {
    VideoDecoderConfig::new(
        VideoCodec::H264,
        VideoCodecProfile::H264Baseline,
        level_8bit_420(),
        AlphaMode::IsOpaque,
        bt601_color_space(),
        VideoTransformation::None,
        Size::new(640, 360),
        Rect::new(0, 0, 640, 360),
        Size::new(640, 360),
        Vec::new(),
    )
}

#[test]
fn aspect_ratio_natural_size_exact() {
    let ar = VideoAspectRatio::new(16, 9);
    assert!(ar.is_valid());
    assert_eq!(ar.natural_size(Size::new(640, 360)), Size::new(640, 360));
    // wider ratio => grow width
    assert_eq!(ar.natural_size(Size::new(640, 480)), Size::new(853, 480));
    // narrower ratio => grow height
    assert_eq!(ar.natural_size(Size::new(640, 360)), Size::new(640, 360));
    assert_eq!(
        VideoAspectRatio::new(4, 3).natural_size(Size::new(640, 360)),
        Size::new(640, 480)
    );
    // rounding: 1:1 on 3x4 grows width to 4
    assert_eq!(
        VideoAspectRatio::new(1, 1).natural_size(Size::new(3, 4)),
        Size::new(4, 4)
    );
    // invalid ratios are pass-through
    for ar in [
        VideoAspectRatio::new(0, 9),
        VideoAspectRatio::new(9, 0),
        VideoAspectRatio::new(-1, 9),
        VideoAspectRatio::new(9, -1),
    ] {
        assert!(!ar.is_valid());
        assert_eq!(ar.natural_size(Size::new(3, 4)), Size::new(3, 4));
    }
    // empty visible is pass-through even with valid ratio
    assert_eq!(ar.natural_size(Size::new(0, 4)), Size::new(0, 4));
    assert_eq!(ar.natural_size(Size::new(3, 0)), Size::new(3, 0));
    assert_eq!(VideoAspectRatio::default(), VideoAspectRatio::new(0, 0));
}

#[test]
fn color_space_helpers_and_srgb() {
    let bt709 = bt709_color_space();
    assert_eq!(bt709.matrix_coefficients, 6);
    assert_eq!(bt709.transfer_characteristics, 1);
    assert_eq!(bt709.color_primaries, 1);
    assert!(!bt709.full_range);
    assert!(bt709.is_srgb());
    assert_eq!(bt709, VideoColorSpace::default());
    assert_eq!(bt601_color_space(), bt709);
    assert_eq!(
        bt601_color_space(),
        VideoColorSpace {
            matrix_coefficients: 6,
            transfer_characteristics: 1,
            color_primaries: 1,
            full_range: false,
        }
    );
    let mut cs = bt709;
    cs.matrix_coefficients = 5;
    assert!(!cs.is_srgb());
    cs = bt709;
    cs.transfer_characteristics = 16;
    assert!(!cs.is_srgb());
    cs = bt709;
    cs.color_primaries = 5;
    assert!(!cs.is_srgb());
    cs = bt709;
    cs.full_range = true;
    // full_range is explicitly NOT part of is_srgb
    assert!(cs.is_srgb());
}

#[test]
fn config_getters_setters_and_matches() {
    let mut c = base_config();
    assert_eq!(c.codec(), VideoCodec::H264);
    assert_eq!(c.profile(), VideoCodecProfile::H264Baseline);
    assert_eq!(c.level(), level_8bit_420());
    assert_eq!(c.alpha_mode(), AlphaMode::IsOpaque);
    assert_eq!(c.color_space(), bt601_color_space());
    assert_eq!(c.transformation(), VideoTransformation::None);
    assert_eq!(c.coded_size(), Size::new(640, 360));
    assert_eq!(c.visible_rect(), Rect::new(0, 0, 640, 360));
    assert_eq!(c.natural_size(), Size::new(640, 360));
    assert_eq!(c.aspect_ratio(), VideoAspectRatio::default());
    assert!(c.extra_data().is_empty());
    assert!(!c.is_encrypted());

    c.set_profile(VideoCodecProfile::H264High);
    c.set_level(VideoCodecLevel::new(41, 8, VideoChromaSampling::K420));
    c.set_color_space(bt709_color_space());
    c.set_transformation(VideoTransformation::Rotate90);
    c.set_coded_size(Size::new(320, 240));
    c.set_visible_rect(Rect::new(1, 2, 300, 200));
    c.set_natural_size(Size::new(300, 200));
    c.set_aspect_ratio(VideoAspectRatio::new(4, 3));
    c.set_extra_data(vec![1, 2, 3]);
    c.set_is_encrypted(true);
    assert_eq!(c.profile(), VideoCodecProfile::H264High);
    assert_eq!(
        c.level(),
        VideoCodecLevel::new(41, 8, VideoChromaSampling::K420)
    );
    assert_eq!(c.color_space(), bt709_color_space());
    assert_eq!(c.transformation(), VideoTransformation::Rotate90);
    assert_eq!(c.coded_size(), Size::new(320, 240));
    assert_eq!(c.visible_rect(), Rect::new(1, 2, 300, 200));
    assert_eq!(c.natural_size(), Size::new(300, 200));
    assert_eq!(c.aspect_ratio(), VideoAspectRatio::new(4, 3));
    assert_eq!(c.extra_data(), &[1, 2, 3]);
    assert!(c.is_encrypted());

    // matches compares *every* field
    let mut other = c.clone();
    assert!(c.matches(&other));
    other.set_level(VideoCodecLevel::new(42, 8, VideoChromaSampling::K420));
    assert!(!c.matches(&other));
    other = c.clone();
    other.set_color_space(VideoColorSpace {
        full_range: true,
        ..bt709_color_space()
    });
    assert!(!c.matches(&other));
    other = c.clone();
    other.set_is_encrypted(false);
    assert!(!c.matches(&other));
    other = c.clone();
    other.set_aspect_ratio(VideoAspectRatio::new(1, 1));
    assert!(!c.matches(&other));
    other = c.clone();
    other.set_transformation(VideoTransformation::FlipVertical);
    assert!(!c.matches(&other));

    // display_size uses visible + DAR when valid, natural otherwise
    let mut d = base_config();
    d.set_aspect_ratio(VideoAspectRatio::new(1, 1));
    assert_eq!(d.display_size(), Size::new(640, 640));
    d.set_aspect_ratio(VideoAspectRatio::new(0, 0));
    assert_eq!(d.display_size(), Size::new(640, 360));

    // bitstream format
    assert_eq!(base_config().bitstream_format(), BitstreamFormat::AnnexB);
    let mut avcc = base_config();
    avcc.set_extra_data(vec![1]);
    assert_eq!(avcc.bitstream_format(), BitstreamFormat::Avcc);
    let vp9 = VideoDecoderConfig::new(
        VideoCodec::VP9,
        VideoCodecProfile::VP9Profile0,
        level_8bit_420(),
        AlphaMode::IsOpaque,
        bt709_color_space(),
        VideoTransformation::None,
        Size::new(2, 2),
        Rect::new(0, 0, 2, 2),
        Size::new(2, 2),
        vec![9],
    );
    assert_eq!(vp9.bitstream_format(), BitstreamFormat::Unknown);
}

#[test]
fn config_human_readable_is_exact() {
    let c = base_config();
    assert_eq!(
        c.as_human_readable_string(),
        "codec=H264 profile=H264Baseline level=0 coded=640x360 visible=0,0,640x360 natural=640x360 extra_data=0B"
    );
    let mut d = base_config();
    d.set_extra_data(vec![1, 2, 3]);
    assert!(d.as_human_readable_string().ends_with("extra_data=3B"));
}

// ---------------------------------------------------------------------------
// decoder.rs / selector.rs
// ---------------------------------------------------------------------------

#[test]
fn decoder_type_names_are_pinned() {
    use zephyra_video::VideoDecoderType;
    let cases = [
        (VideoDecoderType::Unknown, "unknown"),
        (VideoDecoderType::Software, "software"),
        (VideoDecoderType::D3D11, "d3d11"),
        (VideoDecoderType::D3D12, "d3d12"),
        (VideoDecoderType::Ffmpeg, "ffmpeg"),
        (VideoDecoderType::Vpx, "vpx"),
        (VideoDecoderType::Dav1d, "dav1d"),
        (VideoDecoderType::Uavs3d, "uavs3d"),
        (VideoDecoderType::Hevc, "hevc"),
        (VideoDecoderType::Xevd, "xevd"),
        (VideoDecoderType::OpenH264, "openh264"),
        (VideoDecoderType::Vvdec, "vvdec"),
        (VideoDecoderType::Theora, "theora"),
        (VideoDecoderType::Mjpeg, "mjpeg"),
    ];
    for (t, name) in cases {
        assert_eq!(t.as_str(), name, "{t:?}");
    }
}

#[derive(Debug)]
struct MockDecoder {
    platform: bool,
    init_ok: bool,
    needs_conversion: bool,
    can_read: bool,
    max_requests: usize,
    external: bool,
}

impl VideoDecoder for MockDecoder {
    fn initialize(&mut self, _: &VideoDecoderConfig, _: bool) -> DecoderStatus {
        if self.init_ok {
            ok()
        } else {
            DecoderStatus::new(DecoderStatusCode::UnsupportedConfig)
        }
    }
    fn decode(&mut self, _: &DecoderBuffer) -> Result<Vec<VideoFrame>, DecoderStatus> {
        Ok(Vec::new())
    }
    fn reset(&mut self) {}
    fn needs_bitstream_conversion(&self) -> bool {
        self.needs_conversion
    }
    fn can_read_without_stalling(&self) -> bool {
        self.can_read
    }
    fn max_decode_requests(&self) -> usize {
        self.max_requests
    }
    fn frames_hold_external_resources(&self) -> bool {
        self.external
    }
    fn decoder_type(&self) -> zephyra_video::VideoDecoderType {
        zephyra_video::VideoDecoderType::Software
    }
    fn is_platform_decoder(&self) -> bool {
        self.platform
    }
}

#[test]
fn decoder_default_capabilities_are_pinned() {
    struct Bare;
    impl VideoDecoder for Bare {
        fn initialize(&mut self, _: &VideoDecoderConfig, _: bool) -> DecoderStatus {
            ok()
        }
        fn decode(&mut self, _: &DecoderBuffer) -> Result<Vec<VideoFrame>, DecoderStatus> {
            Ok(Vec::new())
        }
        fn reset(&mut self) {}
        fn decoder_type(&self) -> zephyra_video::VideoDecoderType {
            zephyra_video::VideoDecoderType::Software
        }
    }
    let d = Bare;
    assert!(!d.needs_bitstream_conversion());
    assert!(d.can_read_without_stalling());
    assert_eq!(d.max_decode_requests(), 1);
    assert!(!d.frames_hold_external_resources());
    assert!(!d.is_platform_decoder());
}

#[test]
fn selector_priority_boundary_is_exact() {
    let mut c = base_config();
    for height in [0u32, 1, 358, 359] {
        c.set_visible_rect(Rect::new(0, 0, 640, height));
        assert_eq!(
            select_decoder_priority(&c, false),
            DecoderPriority::Normal,
            "h={height}"
        );
        assert_eq!(
            select_decoder_priority(&c, true),
            DecoderPriority::Deprioritized,
            "h={height}"
        );
    }
    for height in [360u32, 361, 720, 1080] {
        c.set_visible_rect(Rect::new(0, 0, 640, height));
        assert_eq!(
            select_decoder_priority(&c, true),
            DecoderPriority::Normal,
            "h={height}"
        );
        assert_eq!(
            select_decoder_priority(&c, false),
            DecoderPriority::Deprioritized,
            "h={height}"
        );
    }
}

#[test]
fn selector_filter_sort_and_select_exact() {
    let big = {
        let mut c = base_config();
        c.set_visible_rect(Rect::new(0, 0, 640, 720));
        c
    };
    let small = {
        let mut c = base_config();
        c.set_visible_rect(Rect::new(0, 0, 640, 240));
        c
    };

    // small frame: software candidates stay first, hardware go last
    let mut selector = DecoderSelector::new(vec![
        Box::new(MockDecoder {
            platform: true,
            init_ok: true,
            needs_conversion: false,
            can_read: true,
            max_requests: 1,
            external: false,
        }),
        Box::new(MockDecoder {
            platform: false,
            init_ok: true,
            needs_conversion: false,
            can_read: true,
            max_requests: 1,
            external: false,
        }),
    ]);
    assert_eq!(selector.len(), 2);
    assert!(!selector.is_empty());
    selector.filter_and_sort(&small);
    let selected = selector.select(&small, false).unwrap();
    assert!(!selected.is_platform_decoder());

    // big frame: hardware first; if it fails, software fallback is still there
    let mut selector = DecoderSelector::new(vec![
        Box::new(MockDecoder {
            platform: false,
            init_ok: true,
            needs_conversion: false,
            can_read: true,
            max_requests: 1,
            external: false,
        }),
        Box::new(MockDecoder {
            platform: true,
            init_ok: true,
            needs_conversion: false,
            can_read: true,
            max_requests: 1,
            external: false,
        }),
    ]);
    selector.filter_and_sort(&big);
    let selected = selector.select(&big, true).unwrap();
    assert!(selected.is_platform_decoder());

    // all fail: last failure is reported
    let mut selector = DecoderSelector::new(vec![
        Box::new(MockDecoder {
            platform: false,
            init_ok: false,
            needs_conversion: false,
            can_read: true,
            max_requests: 1,
            external: false,
        }),
        Box::new(MockDecoder {
            platform: true,
            init_ok: false,
            needs_conversion: false,
            can_read: true,
            max_requests: 1,
            external: false,
        }),
    ]);
    let err = selector
        .select(&big, false)
        .err()
        .expect("all decoders fail");
    assert_eq!(err.code(), DecoderStatusCode::UnsupportedConfig);
    assert_eq!(selector.failures().len(), 2);

    // empty selector
    let mut empty = DecoderSelector::new(Vec::new());
    assert!(empty.is_empty());
    let err = empty.select(&big, false).err().expect("no candidates");
    assert_eq!(err.code(), DecoderStatusCode::UnsupportedConfig);
    assert_eq!(err.message(), "no decoder candidates");

    // capabilities are forwarded by the trait object
    let d = MockDecoder {
        platform: true,
        init_ok: true,
        needs_conversion: true,
        can_read: false,
        max_requests: 4,
        external: true,
    };
    assert!(d.needs_bitstream_conversion());
    assert!(!d.can_read_without_stalling());
    assert_eq!(d.max_decode_requests(), 4);
    assert!(d.frames_hold_external_resources());
    assert!(d.is_platform_decoder());
}

//! Part 2: H.264 bitstream layer, DXVA2 pure logic, uavs3d NAL splitting,
//! and audio vocabulary/PCM. Exact values only.
#![allow(clippy::field_reassign_with_default)]

use std::sync::Arc;

use zephyra_video::dxva2::dpb::{mmco_summary, DecodedPicture, DecodedPictureBuffer, MAX_PICTURES};
use zephyra_video::dxva2::pic_params::{
    build_pic_params, build_qmatrix, DxvaPicEntryH264, DxvaPicParamsError, DxvaSliceH264Short,
    H264BitFields, PicParamsContext, MAX_REF_FRAMES,
};
use zephyra_video::h264::bit_reader::H264BitReader;
use zephyra_video::h264::bit_writer::H264BitstreamWriter;
use zephyra_video::h264::converter::{
    annex_b_to_avcc, extract_parameter_sets, is_access_unit_boundary_nal, H264ToAnnexBConverter,
    START_CODE_PREFIX,
};
use zephyra_video::h264::nal::{
    find_start_code, parse_nalus, split_access_units, AvcDecoderConfigurationRecord, H264Nalu,
    NalUnitType,
};
use zephyra_video::h264::parser::{
    parse_pps_payload, parse_sps_payload, DecRefPicMarking, H264ParseError, H264Parser, H264Pps,
    H264SliceHeader, H264Sps, SliceType,
};
use zephyra_video::uavs3d::split_annex_b_nals;
use zephyra_video::{
    AudioBuffer, AudioCodec, AudioDecoder, AudioDecoderConfig, AudioDecoderType, AudioFrame,
    AudioSampleFormat, DecoderStatusCode, PcmDecoder,
};

// ---------------------------------------------------------------------------
// H264 bit reader / writer
// ---------------------------------------------------------------------------

#[test]
fn bit_reader_exact_bits_and_bounds() {
    assert!(H264BitReader::new(&[]).is_none());
    let mut r = H264BitReader::new(&[0xAB, 0xCD]).unwrap();
    assert_eq!(r.num_bits_left(), 16);
    assert_eq!(r.read_bits(0), None);
    assert_eq!(r.read_bits(32), None);
    assert_eq!(r.read_bits(8), Some(0xAB));
    assert_eq!(r.num_bits_left(), 8);
    assert_eq!(r.read_bits(8), Some(0xCD));
    assert_eq!(r.num_bits_left(), 0);
    assert_eq!(r.read_bit(), None);

    // MSB first, across a byte boundary
    let mut r = H264BitReader::new(&[0b0000_1111, 0b1010_0000]).unwrap();
    assert_eq!(r.read_bits(4), Some(0));
    assert_eq!(r.read_bits(12), Some(0b1111_1010_0000));
    assert_eq!(r.read_bit(), None);

    // single-bit reads recover the exact bits of a byte
    let mut r = H264BitReader::new(&[0b1010_0101]).unwrap();
    let bits: Vec<u32> = (0..8).map(|_| r.read_bit().unwrap()).collect();
    assert_eq!(bits, vec![1, 0, 1, 0, 0, 1, 0, 1]);

    // 31-bit read (the maximum)
    let data = [0xFFu8; 4];
    let mut r = H264BitReader::new(&data).unwrap();
    assert_eq!(r.read_bits(31), Some(0x7FFF_FFFF));
    assert_eq!(r.num_bits_left(), 1);
}

#[test]
fn bit_reader_exp_golomb_exact() {
    // ue(v): 1=>0, 010=>1, 011=>2, 00100=>3, 00101=>4
    let cases: [(&[u8], u32); 5] = [
        (&[0b1000_0000], 0),
        (&[0b0100_0000], 1),
        (&[0b0110_0000], 2),
        (&[0b0010_0100], 3),
        (&[0b0010_1000], 4),
    ];
    for (data, expected) in cases {
        let mut r = H264BitReader::new(data).unwrap();
        assert_eq!(r.read_ue(), Some(expected), "{data:02X?}");
    }
    // se(v): k=0=>0, 1=>1, 2=>-1, 3=>2, 4=>-2, 5=>3
    let cases: [(&[u8], i32); 6] = [
        (&[0b1000_0000], 0),
        (&[0b0100_0000], 1),
        (&[0b0110_0000], -1),
        (&[0b0010_0000], 2),
        (&[0b0010_1000], -2),
        (&[0b0011_0000], 3),
    ];
    for (data, expected) in cases {
        let mut r = H264BitReader::new(data).unwrap();
        assert_eq!(r.read_se(), Some(expected), "{data:02X?}");
    }
    // all zeroes never terminate
    assert_eq!(H264BitReader::new(&[0, 0]).unwrap().read_ue(), None);
    // too many leading zeroes
    assert_eq!(
        H264BitReader::new(&[0, 0, 0, 0, 0]).unwrap().read_ue(),
        None
    );
}

#[test]
fn bit_reader_emulation_prevention_and_rbsp_tail() {
    // 00 00 03 01 => the 03 is skipped, yielding 00 00 01
    let mut r = H264BitReader::new(&[0, 0, 3, 1]).unwrap();
    assert_eq!(r.read_bits(8), Some(0));
    assert_eq!(r.read_bits(8), Some(0));
    assert_eq!(r.read_bits(8), Some(1));
    assert_eq!(r.num_emulation_prevention_bytes_read(), 1);
    assert_eq!(r.read_bits(8), None);

    // a lone 03 after only one zero byte is data, not an escape
    let mut r = H264BitReader::new(&[0, 3, 9]).unwrap();
    assert_eq!(r.read_bits(8), Some(0));
    assert_eq!(r.read_bits(8), Some(3));
    assert_eq!(r.num_emulation_prevention_bytes_read(), 0);

    // rbsp tail detection: after the stop bit, only zeroes remain
    let mut r = H264BitReader::new(&[0b1010_0000]).unwrap();
    assert_eq!(r.read_bit(), Some(1));
    assert!(r.has_more_rbsp_data()); // bit 2 is still a 1
    let mut r = H264BitReader::new(&[0b1000_0000]).unwrap();
    assert_eq!(r.read_bit(), Some(1));
    assert!(!r.has_more_rbsp_data()); // only the zero tail remains
                                      // all-zero final byte is treated as empty
    let mut r = H264BitReader::new(&[0x80, 0x00]).unwrap();
    assert_eq!(r.read_bit(), Some(1));
    assert!(!r.has_more_rbsp_data());
    // a non-zero tail bit is data even without consuming any bits
    assert!(H264BitReader::new(&[1]).unwrap().has_more_rbsp_data());
}

#[test]
fn bit_writer_exact_bytes() {
    let mut w = H264BitstreamWriter::new();
    assert_eq!(w.num_bytes_written(), 0);
    w.write_bit(true);
    assert_eq!(w.num_bytes_written(), 0);
    w.write_bits(0b101, 3);
    assert_eq!(w.finish(), vec![0b1101_0000]);

    let mut w = H264BitstreamWriter::new();
    w.write_bits(0xFFFF_FFFF, 32);
    assert_eq!(w.num_bytes_written(), 4);
    assert_eq!(w.finish(), vec![0xFF, 0xFF, 0xFF, 0xFF]);

    // ue(v) encodings
    let ue = [
        (0u32, vec![0b1000_0000u8]),
        (1, vec![0b0100_0000]),
        (2, vec![0b0110_0000]),
        (3, vec![0b0010_0000]),
        (4, vec![0b0010_1000]),
    ];
    for (value, bytes) in ue {
        let mut w = H264BitstreamWriter::new();
        w.write_ue(value);
        assert_eq!(w.finish(), bytes, "ue({value})");
    }
    // se(v)
    let se = [
        (0i32, vec![0b1000_0000u8]),
        (1, vec![0b0100_0000]),
        (-1, vec![0b0110_0000]),
        (2, vec![0b0010_0000]),
        (-2, vec![0b0010_1000]),
    ];
    for (value, bytes) in se {
        let mut w = H264BitstreamWriter::new();
        w.write_se(value);
        assert_eq!(w.finish(), bytes, "se({value})");
    }

    // trailing bits: 1 then zeros to byte boundary
    let mut w = H264BitstreamWriter::new();
    w.write_bits(0b101, 3);
    w.write_rbsp_trailing_bits();
    assert_eq!(w.finish(), vec![0b1011_0000]);

    // writer -> reader round trips
    for value in [0u32, 1, 2, 3, 7, 15, 16, 255, 65535, 1_000_000] {
        let mut w = H264BitstreamWriter::new();
        w.write_ue(value);
        let bytes = w.finish();
        let mut r = H264BitReader::new(&bytes).unwrap();
        assert_eq!(r.read_ue(), Some(value), "ue {value}");
    }
    for value in [0i32, 1, -1, 2, -2, 100, -100, 1_000_000, -1_000_000] {
        let mut w = H264BitstreamWriter::new();
        w.write_se(value);
        let bytes = w.finish();
        let mut r = H264BitReader::new(&bytes).unwrap();
        assert_eq!(r.read_se(), Some(value), "se {value}");
    }
}

// ---------------------------------------------------------------------------
// H264 NAL layer
// ---------------------------------------------------------------------------

#[test]
fn nal_type_parsing_and_classification() {
    let all = [
        (0u8, NalUnitType::Unspecified),
        (1, NalUnitType::NonIdrSlice),
        (2, NalUnitType::SliceDataA),
        (3, NalUnitType::SliceDataB),
        (4, NalUnitType::SliceDataC),
        (5, NalUnitType::IdrSlice),
        (6, NalUnitType::SeiMessage),
        (7, NalUnitType::Sps),
        (8, NalUnitType::Pps),
        (9, NalUnitType::Aud),
        (10, NalUnitType::EoSequence),
        (11, NalUnitType::EoStream),
        (12, NalUnitType::Filler),
        (13, NalUnitType::SpsExt),
        (14, NalUnitType::Prefix),
        (15, NalUnitType::SubsetSps),
        (16, NalUnitType::Dps),
        (19, NalUnitType::CodedSliceAux),
        (20, NalUnitType::CodedSliceExtension),
        (24, NalUnitType::Unspecified24),
        (25, NalUnitType::Unspecified25),
        (26, NalUnitType::Unspecified26),
        (27, NalUnitType::Unspecified27),
        (28, NalUnitType::Unspecified28),
        (29, NalUnitType::Unspecified29),
        (30, NalUnitType::Unspecified30),
        (31, NalUnitType::Unspecified31),
    ];
    for (byte, ty) in all {
        assert_eq!(NalUnitType::from_byte(byte), ty, "byte {byte}");
        // high bits (forbidden_zero / nal_ref_idc) are ignored
        assert_eq!(NalUnitType::from_byte(byte | 0xE0), ty, "byte {byte}");
        assert_eq!(ty as u8, byte, "{ty:?}");
    }
    // 17, 18, 21..23 all fold into Unspecified31
    for byte in [17u8, 18, 21, 22, 23] {
        assert_eq!(NalUnitType::from_byte(byte), NalUnitType::Unspecified31);
    }

    for ty in [
        NalUnitType::NonIdrSlice,
        NalUnitType::SliceDataA,
        NalUnitType::SliceDataB,
        NalUnitType::SliceDataC,
        NalUnitType::IdrSlice,
    ] {
        assert!(ty.is_vcl(), "{ty:?}");
    }
    for ty in [
        NalUnitType::Unspecified,
        NalUnitType::SeiMessage,
        NalUnitType::Sps,
        NalUnitType::Pps,
        NalUnitType::Aud,
        NalUnitType::CodedSliceAux,
        NalUnitType::CodedSliceExtension,
    ] {
        assert!(!ty.is_vcl(), "{ty:?}");
    }
    assert!(NalUnitType::Sps.is_parameter_set());
    assert!(NalUnitType::Pps.is_parameter_set());
    assert!(!NalUnitType::SpsExt.is_parameter_set());
}

#[test]
fn nal_header_and_start_codes_exact() {
    let nalu = H264Nalu {
        nal_ref_idc: 3,
        nal_unit_type: NalUnitType::Sps,
        data: vec![0x67, 0x42],
    };
    assert_eq!(nalu.header_byte(), 0x67);
    let nalu = H264Nalu {
        nal_ref_idc: 0xFF, // masked to 2 bits
        nal_unit_type: NalUnitType::IdrSlice,
        data: vec![0x65],
    };
    assert_eq!(nalu.header_byte(), 0x65);

    assert_eq!(find_start_code(&[0, 0, 1]), Some((0, 3)));
    assert_eq!(find_start_code(&[0, 0, 0, 1]), Some((0, 4)));
    assert_eq!(find_start_code(&[9, 0, 0, 0, 1]), Some((1, 4)));
    assert_eq!(find_start_code(&[9, 0, 0, 1]), Some((1, 3)));
    assert_eq!(find_start_code(&[0, 1, 0, 0, 1]), Some((2, 3)));
    assert_eq!(find_start_code(&[0, 0]), None);
    assert_eq!(find_start_code(&[]), None);

    let stream = [0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x68, 0xCE, 0xAA];
    let nalus = parse_nalus(&stream);
    assert_eq!(nalus.len(), 2);
    assert_eq!(nalus[0].nal_unit_type, NalUnitType::Sps);
    assert_eq!(nalus[0].data, vec![0x67, 0x42]);
    assert_eq!(nalus[1].nal_unit_type, NalUnitType::Pps);
    assert_eq!(nalus[1].data, vec![0x68, 0xCE, 0xAA]);
    assert!(parse_nalus(&[1, 2, 3]).is_empty());
    // empty NAL (two consecutive start codes) is skipped
    assert!(parse_nalus(&[0, 0, 1, 0, 0, 1, 0x65]).len() == 1);
}

#[test]
fn access_unit_grouping_and_avcc_record_exact() {
    let sps = H264Nalu {
        nal_ref_idc: 3,
        nal_unit_type: NalUnitType::Sps,
        data: vec![0x67],
    };
    let pps = H264Nalu {
        nal_ref_idc: 3,
        nal_unit_type: NalUnitType::Pps,
        data: vec![0x68],
    };
    let idr = H264Nalu {
        nal_ref_idc: 3,
        nal_unit_type: NalUnitType::IdrSlice,
        data: vec![0x65],
    };
    let non_idr = H264Nalu {
        nal_ref_idc: 2,
        nal_unit_type: NalUnitType::NonIdrSlice,
        data: vec![0x41],
    };
    let units = split_access_units(&[sps.clone(), pps.clone(), idr, non_idr]);
    assert_eq!(units.len(), 2);
    assert_eq!(units[0].len(), 3); // SPS + PPS + IDR
    assert_eq!(units[0][0].nal_unit_type, NalUnitType::Sps);
    assert_eq!(units[0][2].nal_unit_type, NalUnitType::IdrSlice);
    assert_eq!(units[1].len(), 1);
    assert_eq!(units[1][0].nal_unit_type, NalUnitType::NonIdrSlice);
    // parameter sets with no VCL NAL are dropped
    assert!(split_access_units(&[sps, pps]).is_empty());

    let record_bytes = [
        1u8, 0x42, 0x00, 0x1E, 0xFF, 0xE1, 0x00, 0x04, 0x67, 0x42, 0x00, 0x1E, 0x01, 0x00, 0x02,
        0x68, 0xCE,
    ];
    let r = AvcDecoderConfigurationRecord::parse(&record_bytes).unwrap();
    assert_eq!(r.profile_indication, 0x42);
    assert_eq!(r.profile_compatibility, 0x00);
    assert_eq!(r.level_indication, 0x1E);
    assert_eq!(r.nal_unit_length_size, 4);
    assert_eq!(r.sps_list, vec![vec![0x67, 0x42, 0x00, 0x1E]]);
    assert_eq!(r.pps_list, vec![vec![0x68, 0xCE]]);

    let mut bad = record_bytes;
    bad[4] = 0x02; // lengthSizeMinusOne = 2 => reserved 3
    assert!(AvcDecoderConfigurationRecord::parse(&bad).is_none());
    assert!(AvcDecoderConfigurationRecord::parse(&record_bytes[..6]).is_none());
    // lengthSizeMinusOne = 0 => 1-byte lengths
    let mut one_byte = record_bytes;
    one_byte[4] = 0xFC;
    one_byte[7] = 0x04; // was the high byte of the u16 SPS length
                        // this makes the layout different; just require a well-formed result or None,
                        // never a panic.
    let _ = AvcDecoderConfigurationRecord::parse(&one_byte);
}

// ---------------------------------------------------------------------------
// H264 converter
// ---------------------------------------------------------------------------

#[test]
fn access_unit_boundary_nals_exact() {
    for ty in [
        NalUnitType::SeiMessage,
        NalUnitType::Pps,
        NalUnitType::Sps,
        NalUnitType::Aud,
        NalUnitType::Prefix,
        NalUnitType::SubsetSps,
        NalUnitType::Dps,
        NalUnitType::Unspecified24,
        NalUnitType::Unspecified25,
        NalUnitType::Unspecified26,
        NalUnitType::Unspecified27,
        NalUnitType::Unspecified28,
    ] {
        assert!(is_access_unit_boundary_nal(ty), "{ty:?}");
    }
    for ty in [
        NalUnitType::Unspecified,
        NalUnitType::NonIdrSlice,
        NalUnitType::SliceDataA,
        NalUnitType::IdrSlice,
        NalUnitType::EoSequence,
        NalUnitType::EoStream,
        NalUnitType::Filler,
        NalUnitType::SpsExt,
        NalUnitType::CodedSliceAux,
        NalUnitType::CodedSliceExtension,
        NalUnitType::Unspecified29,
        NalUnitType::Unspecified30,
        NalUnitType::Unspecified31,
    ] {
        assert!(!is_access_unit_boundary_nal(ty), "{ty:?}");
    }
    assert_eq!(START_CODE_PREFIX, [0, 0, 1]);
}

fn avcc_config() -> AvcDecoderConfigurationRecord {
    AvcDecoderConfigurationRecord {
        profile_indication: 0x42,
        profile_compatibility: 0,
        level_indication: 0x1E,
        nal_unit_length_size: 4,
        sps_list: vec![vec![0x67, 0x42]],
        pps_list: vec![vec![0x68, 0xCE]],
    }
}

#[test]
fn converter_exact_output_and_state() {
    let mut conv = H264ToAnnexBConverter::new(avcc_config());
    let packet = [0, 0, 0, 2, 0x65, 0x88, 0, 0, 0, 2, 0x41, 0x9A];
    assert_eq!(
        conv.convert(&packet).unwrap(),
        vec![
            0, 0, 0, 1, 0x67, 0x42, // SPS, 4-byte
            0, 0, 0, 1, 0x68, 0xCE, // PPS, 4-byte
            0, 0, 0, 1, 0x65, 0x88, // first NAL, 4-byte
            0, 0, 1, 0x41, 0x9A, // second NAL, 3-byte
        ]
    );
    // second packet: parameter sets are not repeated; first NAL keeps the
    // 3-byte start code because the previous NAL was not an AU boundary.
    assert_eq!(
        conv.convert(&[0, 0, 0, 1, 0x41]).unwrap(),
        vec![0, 0, 1, 0x41]
    );
    assert_eq!(conv.convert(&[]), None);
    assert_eq!(conv.convert(&[0, 0, 0]), None); // truncated length prefix

    conv.reset();
    assert_eq!(
        conv.convert(&[0, 0, 0, 1, 0x65]).unwrap(),
        vec![0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x68, 0xCE, 0, 0, 0, 1, 0x65,]
    );

    // A length-1 Unspecified NAL is skipped.
    let mut conv = H264ToAnnexBConverter::new(avcc_config());
    assert_eq!(
        conv.convert(&[0, 0, 0, 1, 0x00]).unwrap(),
        vec![0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x68, 0xCE]
    );
}

#[test]
fn annex_b_to_avcc_and_parameter_set_extraction() {
    let stream = [
        0, 0, 1, 0x67, 0xAA, 0, 0, 1, 0x68, 0xBB, 0, 0, 1, 0x65, 0xCC,
    ];
    assert_eq!(
        annex_b_to_avcc(&stream),
        vec![
            vec![0, 0, 0, 2, 0x67, 0xAA],
            vec![0, 0, 0, 2, 0x68, 0xBB],
            vec![0, 0, 0, 2, 0x65, 0xCC],
        ]
    );
    let (sps, pps) = extract_parameter_sets(&stream);
    assert_eq!(sps, vec![vec![0x67, 0xAA]]);
    assert_eq!(pps, vec![vec![0x68, 0xBB]]);
    assert!(annex_b_to_avcc(&[]).is_empty());
    assert_eq!(extract_parameter_sets(&[]), (vec![], vec![]));
}

// ---------------------------------------------------------------------------
// H264 parser data helpers
// ---------------------------------------------------------------------------

#[test]
fn sps_geometry_helpers_are_exact() {
    let mut sps = H264Sps::default();
    assert_eq!(sps.chroma_array_type(), 1);
    sps.chroma_format_idc = 0;
    assert_eq!(sps.chroma_array_type(), 0);
    sps.chroma_format_idc = 3;
    assert_eq!(sps.chroma_array_type(), 3);
    sps.separate_colour_plane_flag = true;
    assert_eq!(sps.chroma_array_type(), 0);

    let mut sps = H264Sps::default();
    sps.pic_width_in_mbs_minus1 = 1; // 2 MBs => 32 px
    sps.pic_height_in_map_units_minus1 = 2; // 3 MBs => 48 px (frame)
    assert_eq!(sps.coded_size(), (32, 48));
    sps.frame_mbs_only_flag = false;
    assert_eq!(sps.coded_size(), (32, 96));

    // 4:2:0 cropping, frame only: crop units (2,2)
    let mut sps = H264Sps::default();
    sps.pic_width_in_mbs_minus1 = 1;
    sps.pic_height_in_map_units_minus1 = 2;
    sps.frame_cropping_flag = true;
    sps.frame_crop_left_offset = 1;
    sps.frame_crop_right_offset = 2;
    sps.frame_crop_top_offset = 3;
    sps.frame_crop_bottom_offset = 4;
    assert_eq!(sps.visible_rect(), (2, 6, 26, 34));
    // 4:2:2: crop units (2,1)
    sps.chroma_format_idc = 2;
    assert_eq!(sps.visible_rect(), (2, 3, 26, 41));
    // monochrome: crop units (1,1)
    sps.chroma_format_idc = 0;
    assert_eq!(sps.visible_rect(), (1, 3, 29, 41));
    // independent colour plane: horizontal unit becomes 1
    sps.chroma_format_idc = 1;
    sps.separate_colour_plane_flag = true;
    assert_eq!(sps.visible_rect(), (1, 6, 29, 34));
    // field coding doubles vertical crop unit
    let mut sps = H264Sps::default();
    sps.pic_width_in_mbs_minus1 = 1;
    sps.pic_height_in_map_units_minus1 = 2;
    sps.frame_mbs_only_flag = false;
    sps.frame_cropping_flag = true;
    sps.frame_crop_top_offset = 2;
    sps.frame_crop_bottom_offset = 3;
    assert_eq!(sps.visible_rect(), (0, 8, 32, 96 - 20));
    // saturating crop
    let mut sps = H264Sps::default();
    sps.pic_width_in_mbs_minus1 = 0;
    sps.pic_height_in_map_units_minus1 = 0;
    sps.frame_cropping_flag = true;
    sps.frame_crop_left_offset = 20;
    sps.frame_crop_right_offset = 20;
    sps.frame_crop_top_offset = 20;
    sps.frame_crop_bottom_offset = 20;
    let (_, _, w, h) = sps.visible_rect();
    assert_eq!((w, h), (0, 0));

    // no crop => full coded size
    let sps = H264Sps::default();
    assert_eq!(sps.visible_rect(), (0, 0, 16, 16));
}

#[test]
fn slice_type_and_parser_state() {
    let expected = [
        SliceType::P,
        SliceType::B,
        SliceType::I,
        SliceType::Sp,
        SliceType::Si,
        SliceType::P,
        SliceType::B,
        SliceType::I,
        SliceType::Sp,
        SliceType::Si,
    ];
    for (raw, ty) in expected.iter().enumerate() {
        assert_eq!(SliceType::from_raw(raw as u32), Some(*ty), "raw {raw}");
    }
    assert_eq!(SliceType::from_raw(10), None);
    assert_eq!(SliceType::from_raw(u32::MAX), None);
    assert!(SliceType::P.is_p());
    assert!(SliceType::Sp.is_sp());
    assert!(SliceType::B.is_b());
    assert!(SliceType::I.is_i());
    assert!(SliceType::Si.is_si());
    assert!(!SliceType::Sp.is_p());
    assert!(!SliceType::Si.is_i());
    assert_eq!(SliceType::default(), SliceType::P);

    // default struct values used by tests / DPB
    let sps = H264Sps::default();
    assert_eq!(sps.scaling_list4x4[0][0], 16);
    assert_eq!(sps.scaling_list8x8[5][63], 16);
    assert!(sps.frame_mbs_only_flag);
    assert!(sps.direct_8x8_inference_flag);
    assert_eq!(sps.colour_primaries, 2);
    let pps = H264Pps::default();
    assert_eq!(pps.scaling_list4x4[0][0], 16);
    assert_eq!(pps.second_chroma_qp_index_offset, 0);

    // parser state
    let mut parser = H264Parser::new();
    assert!(parser.get_sps(0).is_none());
    assert!(parser.get_pps(0).is_none());
    parser.reset();
    assert!(parser.get_sps(0).is_none());

    // truncated payloads
    assert_eq!(parse_sps_payload(&[]), Err(H264ParseError::InvalidStream));
    assert_eq!(
        parse_sps_payload(&[0x67]),
        Err(H264ParseError::InvalidStream)
    );
    let sps = H264Sps::default();
    assert_eq!(
        parse_pps_payload(&[], &sps),
        Err(H264ParseError::InvalidStream)
    );
    assert_eq!(
        parse_pps_payload(&[0x68, 0x00], &sps),
        Err(H264ParseError::InvalidStream)
    );
}

// ---------------------------------------------------------------------------
// DXVA2 DPB / pic params (pure logic, no GPU)
// ---------------------------------------------------------------------------

#[test]
fn decoded_picture_helpers_exact() {
    let p = DecodedPicture::non_existing(7);
    assert_eq!(p.picture_index, 0);
    assert_eq!(p.frame_num, 7);
    assert_eq!(p.long_term_frame_idx, None);
    assert_eq!(p.top_field_order_cnt, 0);
    assert_eq!(p.bottom_field_order_cnt, 0);
    assert!(!p.is_reference);
    assert!(p.non_existing);
    assert!(!p.is_long_term());
    assert_eq!(p.long_term_pic_num(), 0);

    let mut p = p;
    p.long_term_frame_idx = Some(3);
    assert!(p.is_long_term());
    assert_eq!(p.long_term_pic_num(), 3);

    let poc = zephyra_video::dxva2::dpb::PictureOrderCnt::default();
    assert_eq!(poc.top_field_order_cnt, 0);
    assert_eq!(poc.bottom_field_order_cnt, 0);
    assert_eq!(poc.pic_order_cnt_msb, 0);
    assert_eq!(poc.pic_order_cnt_lsb, 0);
    assert_eq!(poc.frame_num_offset, 0);
    assert_eq!(MAX_PICTURES, 16);
    assert_eq!(MAX_REF_FRAMES, 16);
    assert_eq!(
        mmco_summary(&DecRefPicMarking {
            memory_management_control_operation: 3,
            difference_of_pic_nums_minus1: 2,
            long_term_pic_num: 4,
            long_term_frame_idx: 5,
            max_long_term_frame_idx_plus1: 6,
        }),
        "op=3 diff=2 lt_pic_num=4 lt_idx=5 max_lt_idx_plus1=6"
    );
}

#[test]
fn dpb_index_allocation_and_reset() {
    let mut dpb = DecodedPictureBuffer::new();
    assert!(dpb.pictures().is_empty());
    assert_eq!(dpb.allocate_picture_index(), 0);
    assert_eq!(dpb.allocate_picture_index(), 1);
    assert_eq!(dpb.allocate_picture_index(), 2);
    // inserting a picture reserves its index for future allocations
    let sps = H264Sps::default();
    let slice = H264SliceHeader::default();
    let poc = zephyra_video::dxva2::dpb::PictureOrderCnt::default();
    dpb.commit_picture(&sps, &slice, 1, &poc);
    assert_eq!(dpb.pictures()[0].picture_index, 1);
    assert_eq!(dpb.allocate_picture_index(), 3);
    dpb.reset();
    assert!(dpb.pictures().is_empty());
    assert_eq!(dpb.allocate_picture_index(), 0);
}

#[test]
fn dpb_pic_order_cnt_type_two_exact() {
    let dpb = DecodedPictureBuffer::new();
    let mut sps = H264Sps::default();
    sps.pic_order_cnt_type = 2;
    let mut slice = H264SliceHeader::default();
    slice.frame_num = 5;
    slice.nal_ref_idc = 1;
    let cnt = dpb.compute_picture_order_cnt(&sps, &slice).unwrap();
    assert_eq!(cnt.top_field_order_cnt, 10);
    assert_eq!(cnt.bottom_field_order_cnt, 10);
    assert_eq!(cnt.pic_order_cnt_msb, 10);
    assert_eq!(cnt.pic_order_cnt_lsb, 0);
    assert_eq!(cnt.frame_num_offset, 0);

    slice.nal_ref_idc = 0;
    let cnt = dpb.compute_picture_order_cnt(&sps, &slice).unwrap();
    assert_eq!(cnt.top_field_order_cnt, 9);
    assert_eq!(cnt.bottom_field_order_cnt, 9);

    slice.idr_pic_flag = true;
    let cnt = dpb.compute_picture_order_cnt(&sps, &slice).unwrap();
    assert_eq!(cnt.top_field_order_cnt, 0);

    // unsupported POC type
    sps.pic_order_cnt_type = 3;
    assert_eq!(
        dpb.compute_picture_order_cnt(&sps, &slice),
        Err(H264ParseError::UnsupportedStream)
    );
}

#[test]
fn dpb_pic_order_cnt_type_zero_wrap_exact() {
    let mut dpb = DecodedPictureBuffer::new();
    let mut sps = H264Sps::default();
    sps.pic_order_cnt_type = 0;
    sps.log2_max_pic_order_cnt_lsb_minus4 = 0; // MaxPicOrderCntLsb = 16
    let mut slice = H264SliceHeader::default();
    slice.idr_pic_flag = true;
    slice.pic_order_cnt_lsb = 6;
    slice.nal_ref_idc = 1;
    slice.delta_pic_order_cnt_bottom = 2;
    let cnt = dpb.compute_picture_order_cnt(&sps, &slice).unwrap();
    assert_eq!(
        (cnt.top_field_order_cnt, cnt.bottom_field_order_cnt),
        (6, 8)
    );
    assert_eq!(cnt.pic_order_cnt_msb, 0);
    assert_eq!(cnt.pic_order_cnt_lsb, 6);

    // commit two reference pictures (lsb 6 then 14) to seed prev state,
    // then wrap forward from 14 to 2.
    dpb.commit_picture(&sps, &slice, 0, &cnt);
    slice.idr_pic_flag = false;
    slice.pic_order_cnt_lsb = 14;
    let mid = dpb.compute_picture_order_cnt(&sps, &slice).unwrap();
    assert_eq!(mid.pic_order_cnt_msb, 0);
    assert_eq!(mid.top_field_order_cnt, 14);
    dpb.commit_picture(&sps, &slice, 1, &mid);
    slice.pic_order_cnt_lsb = 2; // wrapped forward
    let cnt2 = dpb.compute_picture_order_cnt(&sps, &slice).unwrap();
    assert_eq!(cnt2.pic_order_cnt_msb, 16);
    assert_eq!(cnt2.top_field_order_cnt, 18);

    // wrapping backward
    let mut dpb = DecodedPictureBuffer::new();
    let mut slice2 = H264SliceHeader::default();
    slice2.idr_pic_flag = true;
    slice2.pic_order_cnt_lsb = 2;
    slice2.nal_ref_idc = 1;
    let c1 = dpb.compute_picture_order_cnt(&sps, &slice2).unwrap();
    dpb.commit_picture(&sps, &slice2, 0, &c1);
    slice2.idr_pic_flag = false;
    slice2.pic_order_cnt_lsb = 14;
    let c2 = dpb.compute_picture_order_cnt(&sps, &slice2).unwrap();
    assert_eq!(c2.pic_order_cnt_msb, -16);
    assert_eq!(c2.top_field_order_cnt, -2);
}

#[test]
fn dxva_pic_entry_and_bit_fields_exact() {
    assert_eq!(DxvaPicEntryH264::INVALID.raw(), 0xFF);
    assert_eq!(DxvaPicEntryH264::default().raw(), 0xFF);
    let e = DxvaPicEntryH264::new(5, true);
    assert_eq!(e.raw(), 0x85);
    assert_eq!(e.index7_bits(), 5);
    assert!(e.associated_flag());
    let e = DxvaPicEntryH264::new(0xFF, false);
    assert_eq!(e.index7_bits(), 0x7F);
    assert!(!e.associated_flag());

    let mut bits = H264BitFields::default();
    assert_eq!(bits.raw(), 0);
    bits.set_field_pic_flag(true);
    assert_eq!(bits.raw(), 1 << 0);
    bits.set_mbaff_frame_flag(true);
    bits.set_residual_colour_transform_flag(true);
    bits.set_sp_for_switch_flag(true);
    assert_eq!(bits.raw(), 0x0F);
    bits.set_chroma_format_idc(3);
    assert_eq!(bits.chroma_format_idc(), 3);
    bits.set_chroma_format_idc(0x1F);
    assert_eq!(bits.chroma_format_idc(), 3); // only 2 bits kept
    bits.set_ref_pic_flag(true);
    bits.set_constrained_intra_pred_flag(true);
    bits.set_weighted_pred_flag(true);
    bits.set_weighted_bipred_idc(2);
    assert_eq!(bits.weighted_bipred_idc(), 2);
    bits.set_weighted_bipred_idc(0xFF);
    assert_eq!(bits.weighted_bipred_idc(), 3);
    bits.set_mbs_consecutive_flag(true);
    bits.set_frame_mbs_only_flag(true);
    bits.set_transform_8x8_mode_flag(true);
    bits.set_min_luma_bipred_size_8x8_flag(true);
    bits.set_intra_pic_flag(true);
    assert!(bits.field_pic_flag());
    assert!(bits.mbaff_frame_flag());
    assert!(bits.residual_colour_transform_flag());
    assert!(bits.sp_for_switch_flag());
    assert!(bits.ref_pic_flag());
    assert!(bits.constrained_intra_pred_flag());
    assert!(bits.weighted_pred_flag());
    assert!(bits.mbs_consecutive_flag());
    assert!(bits.frame_mbs_only_flag());
    assert!(bits.transform_8x8_mode_flag());
    assert!(bits.min_luma_bipred_size_8x8_flag());
    assert!(bits.intra_pic_flag());
    assert_eq!(bits.raw(), 0xFFFF);

    // clearing works too
    bits.set_intra_pic_flag(false);
    assert!(!bits.intra_pic_flag());
    assert_eq!(bits.raw(), 0x7FFF);
}

#[test]
fn dxva_slice_control_is_ten_little_endian_bytes() {
    let s = DxvaSliceH264Short::new(0x1234_5678, 0x9ABC_DEF0, 0x1357);
    assert_eq!(DxvaSliceH264Short::SIZE, 10);
    assert_eq!(
        s.as_bytes(),
        &[0x78, 0x56, 0x34, 0x12, 0xF0, 0xDE, 0xBC, 0x9A, 0x57, 0x13]
    );
    assert_eq!(s.bs_nal_unit_data_location(), 0x1234_5678);
    assert_eq!(s.slice_bytes_in_buffer(), 0x9ABC_DEF0);
    assert_eq!(s.w_bad_slice_chopping(), 0x1357);
    assert_eq!(DxvaSliceH264Short::default().as_bytes(), &[0u8; 10]);
}

#[test]
fn build_pic_params_constants_and_errors() {
    let sps = H264Sps::default();
    let pps = H264Pps::default();
    let slice = H264SliceHeader::default();
    let current = DecodedPicture {
        picture_index: 2,
        frame_num: 7,
        long_term_frame_idx: None,
        top_field_order_cnt: 100,
        bottom_field_order_cnt: 102,
        is_reference: true,
        non_existing: false,
    };
    let dpb = [current];
    let ctx = PicParamsContext {
        sps: &sps,
        pps: &pps,
        slice: &slice,
        current: &current,
        dpb: &dpb,
    };
    let p = build_pic_params(&ctx).unwrap();
    assert_eq!(p.reserved16_bits, 3);
    assert_eq!(p.continuation_flag, 1);
    assert_eq!(p.status_report_feedback_number, 1);
    assert_eq!(p.reserved8_bits_a, 0);
    assert_eq!(p.reserved8_bits_b, 0);
    assert!(p.w_bit_fields.mbs_consecutive_flag());
    assert_eq!(p.curr_pic.raw(), 2);
    assert_eq!(p.frame_num, 7);
    assert_eq!(p.curr_field_order_cnt, [100, 102]);
    assert_eq!(p.used_for_reference_flags, 3);
    assert_eq!(p.non_existing_frame_flags, 0);
    assert_eq!(p.ref_frame_list[0].raw(), 2);
    assert_eq!(p.ref_frame_list[1].raw(), 0xFF);
    assert_eq!(p.frame_num_list[0], 7);

    let mut bad_pps = H264Pps::default();
    bad_pps.num_slice_groups_minus1 = 1;
    let ctx = PicParamsContext {
        sps: &sps,
        pps: &bad_pps,
        slice: &slice,
        current: &current,
        dpb: &dpb,
    };
    assert_eq!(
        build_pic_params(&ctx),
        Err(DxvaPicParamsError::UnsupportedSliceGroups)
    );

    // qmatrix: PPS wins when present; only two 8x8 lists are copied
    let mut sps = H264Sps::default();
    sps.scaling_list4x4[0][0] = 11;
    sps.scaling_list8x8[0][0] = 12;
    let mut pps = H264Pps::default();
    pps.pic_scaling_matrix_present_flag = false;
    let q = build_qmatrix(&sps, &pps);
    assert_eq!(q.b_scaling_lists4x4[0][0], 11);
    assert_eq!(q.b_scaling_lists8x8[0][0], 12);
    pps.pic_scaling_matrix_present_flag = true;
    pps.scaling_list4x4[0][0] = 21;
    pps.scaling_list8x8[0][0] = 22;
    let q = build_qmatrix(&sps, &pps);
    assert_eq!(q.b_scaling_lists4x4[0][0], 21);
    assert_eq!(q.b_scaling_lists8x8[0][0], 22);
    assert_eq!(q.b_scaling_lists8x8.len(), 2);
}

// ---------------------------------------------------------------------------
// uavs3d NAL splitting
// ---------------------------------------------------------------------------

#[test]
fn uavs3d_annex_b_splitting_exact() {
    // three-byte start codes with valid NAL type bytes
    let stream = [
        0, 0, 1, 0xB0, 0xAA, 0, 0, 1, 0x00, 0xBB, 0, 0, 1, 0xB3, 0xCC,
    ];
    let nals = split_annex_b_nals(&stream);
    assert_eq!(nals.len(), 3);
    assert_eq!(nals[0], &[0, 0, 1, 0xB0, 0xAA]);
    assert_eq!(nals[1], &[0, 0, 1, 0x00, 0xBB]);
    assert_eq!(nals[2], &[0, 0, 1, 0xB3, 0xCC]);

    // four-byte start code loses the leading zero
    let stream = [0, 0, 0, 1, 0xB6, 0x01];
    assert_eq!(
        split_annex_b_nals(&stream),
        vec![&[0u8, 0, 1, 0xB6, 0x01][..]]
    );

    // invalid NAL type byte after the start code is not a boundary
    let stream = [0, 0, 1, 0xB0, 1, 0, 0, 1, 0xFF, 2];
    assert_eq!(split_annex_b_nals(&stream).len(), 1);

    // boundary at the very end (no payload) still counts
    assert_eq!(
        split_annex_b_nals(&[0, 0, 1, 0x00]),
        vec![&[0u8, 0, 1, 0][..]]
    );
    assert!(split_annex_b_nals(&[]).is_empty());
    assert!(split_annex_b_nals(&[0, 0, 1]).is_empty());
    for byte in [0x8Eu8, 0x8F, 0xB0, 0xB1, 0xB3, 0xB6] {
        let ok = split_annex_b_nals(&[0, 0, 1, byte]).len() == 1;
        assert_eq!(
            ok,
            byte <= 0x8E || matches!(byte, 0xB0 | 0xB1 | 0xB3 | 0xB6)
        );
    }
}

// ---------------------------------------------------------------------------
// audio vocabulary / configuration / frame / PCM
// ---------------------------------------------------------------------------

#[test]
fn audio_vocabulary_is_pinned() {
    let codecs = [
        (AudioCodec::Unknown, 0, "unknown"),
        (AudioCodec::Mp3, 2, "MP3"),
        (AudioCodec::Pcm, 3, "PCM"),
        (AudioCodec::Vorbis, 4, "Vorbis"),
        (AudioCodec::Flac, 5, "FLAC"),
        (AudioCodec::Opus, 12, "Opus"),
    ];
    for (c, v, name) in codecs {
        assert_eq!(c as i32, v, "{c:?}");
        assert_eq!(c.as_str(), name, "{c:?}");
    }
    let formats = [
        (AudioSampleFormat::Unknown, 0, 0, false),
        (AudioSampleFormat::U8, 1, 1, false),
        (AudioSampleFormat::S16, 2, 2, false),
        (AudioSampleFormat::S32, 3, 4, false),
        (AudioSampleFormat::F32, 4, 4, false),
        (AudioSampleFormat::PlanarU8, 5, 1, true),
        (AudioSampleFormat::PlanarS16, 6, 2, true),
        (AudioSampleFormat::PlanarF32, 7, 4, true),
        (AudioSampleFormat::PlanarS32, 12, 4, true),
    ];
    for (f, v, bps, planar) in formats {
        assert_eq!(f as i32, v, "{f:?}");
        assert_eq!(f.bytes_per_sample(), bps, "{f:?}");
        assert_eq!(f.is_planar(), planar, "{f:?}");
    }
    let types = [
        (AudioDecoderType::Pcm, "pcm"),
        (AudioDecoderType::Minimimp3, "minimp3"),
        (AudioDecoderType::LibOpus, "libopus"),
        (AudioDecoderType::LibVorbis, "libvorbis"),
        (AudioDecoderType::LibFlac, "libflac"),
    ];
    for (t, name) in types {
        assert_eq!(t.as_str(), name, "{t:?}");
    }
}

#[test]
fn audio_config_and_buffer_exact() {
    let c = AudioDecoderConfig::pcm(2, 48000, AudioSampleFormat::S16);
    assert_eq!(c.codec(), AudioCodec::Pcm);
    assert_eq!(c.sample_format(), AudioSampleFormat::S16);
    assert_eq!(c.channels(), 2);
    assert_eq!(c.sample_rate(), 48000);
    assert!(c.extra_data().is_empty());
    assert!(!c.is_encrypted());
    assert!(c.is_valid_config());
    assert_eq!(
        c.as_human_readable_string(),
        "codec=PCM format=S16 channels=2 sample_rate=48000 extra_data=0B"
    );
    let mut c = c;
    c.set_is_encrypted(true);
    assert!(c.is_encrypted());

    for channels in [0u16, 1, 2, 8] {
        for rate in [-1i32, 0, 1, 48000] {
            let valid = channels > 0 && rate > 0;
            assert_eq!(
                AudioDecoderConfig::pcm(channels, rate, AudioSampleFormat::S16).is_valid_config(),
                valid
            );
        }
    }
    assert!(!AudioDecoderConfig::pcm(2, 48000, AudioSampleFormat::Unknown).is_valid_config());
    assert!(!AudioDecoderConfig::pcm(2, 48000, AudioSampleFormat::PlanarS16).is_valid_config());
    for format in [
        AudioSampleFormat::S16,
        AudioSampleFormat::F32,
        AudioSampleFormat::S32,
        AudioSampleFormat::U8,
    ] {
        assert!(AudioDecoderConfig::pcm(1, 44100, format).is_valid_config());
    }
    let unknown = AudioDecoderConfig::new(
        AudioCodec::Unknown,
        AudioSampleFormat::Unknown,
        2,
        48000,
        Vec::new(),
    );
    assert!(!unknown.is_valid_config());

    let b = AudioBuffer::new(vec![1, 2], 10, 20);
    assert_eq!(b.data(), &[1, 2]);
    assert_eq!(b.timestamp(), 10);
    assert_eq!(b.duration(), 20);
    assert!(!b.is_end_of_stream());
    let eos = AudioBuffer::end_of_stream(99);
    assert!(eos.is_end_of_stream());
    assert!(eos.data().is_empty());
    assert_eq!(eos.timestamp(), 99);
    assert_eq!(eos.duration(), 0);
}

#[test]
fn audio_frame_validation_and_sampling_exact() {
    let planes = vec![vec![0u8; 16], vec![0u8; 16]];
    let f = AudioFrame::from_planar(
        AudioSampleFormat::PlanarS16,
        2,
        48000,
        planes.clone(),
        8,
        100,
        200,
    )
    .unwrap();
    assert_eq!(f.format(), AudioSampleFormat::PlanarS16);
    assert_eq!(f.channels(), 2);
    assert_eq!(f.sample_rate(), 48000);
    assert_eq!(f.frames(), 8);
    assert_eq!(f.timestamp(), 100);
    assert_eq!(f.duration(), 200);
    assert_eq!(f.planes().len(), 2);
    assert!(f.plane_arc(1).is_some());
    assert!(f.plane_arc(2).is_none());
    assert_eq!(f.s16_sample(0, 0), Some(0));
    assert_eq!(f.s16_sample(1, 8), None); // out of range

    let mut signed = vec![0u8; 4];
    signed[0..2].copy_from_slice(&(-2i16).to_le_bytes());
    let f = AudioFrame::from_planar(AudioSampleFormat::PlanarS16, 1, 8000, vec![signed], 2, 0, 0)
        .unwrap();
    assert_eq!(f.s16_sample(0, 0), Some(-2));
    assert_eq!(f.s16_sample(1, 0), None);
    let f32frame = AudioFrame::from_planar(
        AudioSampleFormat::PlanarF32,
        1,
        8000,
        vec![vec![0u8; 8]],
        2,
        0,
        0,
    )
    .unwrap();
    assert_eq!(f32frame.s16_sample(0, 0), None); // not a 2-byte format

    let arc: Arc<[u8]> = vec![7u8; 16].into();
    let ptr = arc.as_ptr();
    let f = AudioFrame::from_planar(
        AudioSampleFormat::PlanarS16,
        2,
        48000,
        vec![arc.clone(), vec![0u8; 16].into()],
        8,
        0,
        0,
    )
    .unwrap();
    assert!(Arc::ptr_eq(&arc, f.plane_arc(0).unwrap()));
    assert_eq!(f.plane_arc(0).unwrap().as_ptr(), ptr);

    // invalid configurations
    assert!(AudioFrame::from_planar(
        AudioSampleFormat::PlanarS16,
        0,
        48000,
        vec![vec![0u8; 8]],
        4,
        0,
        0
    )
    .is_none());
    assert!(AudioFrame::from_planar(
        AudioSampleFormat::PlanarS16,
        1,
        0,
        vec![vec![0u8; 8]],
        4,
        0,
        0
    )
    .is_none());
    assert!(AudioFrame::from_planar(
        AudioSampleFormat::PlanarS16,
        1,
        48000,
        vec![vec![0u8; 8]],
        0,
        0,
        0
    )
    .is_none());
    assert!(AudioFrame::from_planar(
        AudioSampleFormat::Unknown,
        1,
        48000,
        vec![vec![0u8; 8]],
        4,
        0,
        0
    )
    .is_none());
    assert!(AudioFrame::from_planar(
        AudioSampleFormat::PlanarS16,
        2,
        48000,
        vec![vec![0u8; 8]],
        4,
        0,
        0
    )
    .is_none());
    assert!(AudioFrame::from_planar(
        AudioSampleFormat::PlanarS16,
        1,
        48000,
        vec![vec![0u8; 7]],
        4,
        0,
        0
    )
    .is_none());
    // interleaved format expects exactly one plane
    assert!(AudioFrame::from_planar(
        AudioSampleFormat::S16,
        1,
        48000,
        vec![vec![0u8; 8]],
        4,
        0,
        0
    )
    .is_some());
    assert!(AudioFrame::from_planar(
        AudioSampleFormat::S16,
        2,
        48000,
        vec![vec![0u8; 16], vec![0u8; 16]],
        4,
        0,
        0
    )
    .is_none());
}

#[test]
fn pcm_decoder_all_formats_and_errors() {
    let mut d = PcmDecoder::new();
    assert_eq!(d.decoder_type(), AudioDecoderType::Pcm);
    // not initialized
    assert_eq!(
        d.decode(&AudioBuffer::new(vec![0; 4], 0, 0))
            .unwrap_err()
            .code(),
        DecoderStatusCode::NotInitialized
    );
    // invalid config
    assert_eq!(
        d.initialize(&AudioDecoderConfig::pcm(0, 48000, AudioSampleFormat::S16))
            .code(),
        DecoderStatusCode::UnsupportedConfig
    );
    assert!(d
        .initialize(&AudioDecoderConfig::pcm(2, 48000, AudioSampleFormat::S16))
        .is_ok());

    // EOS and empty data produce no frames
    assert!(d.decode(&AudioBuffer::end_of_stream(0)).unwrap().is_empty());
    assert!(d
        .decode(&AudioBuffer::new(vec![], 0, 0))
        .unwrap()
        .is_empty());

    // S16 deinterleave: L=0x0102, R=0x0304, L=0x0506, R=0x0708
    let data = [0x02, 0x01, 0x04, 0x03, 0x06, 0x05, 0x08, 0x07];
    let frames = d.decode(&AudioBuffer::new(data.to_vec(), 10, 20)).unwrap();
    assert_eq!(frames.len(), 1);
    let f = &frames[0];
    assert_eq!(f.format(), AudioSampleFormat::PlanarS16);
    assert_eq!(f.frames(), 2);
    assert_eq!(f.timestamp(), 10);
    assert_eq!(f.duration(), 20);
    assert_eq!(f.s16_sample(0, 0), Some(0x0102));
    assert_eq!(f.s16_sample(1, 0), Some(0x0304));
    assert_eq!(f.s16_sample(0, 1), Some(0x0506));
    assert_eq!(f.s16_sample(1, 1), Some(0x0708));

    // misaligned data is malformed
    assert_eq!(
        d.decode(&AudioBuffer::new(vec![0; 3], 0, 0))
            .unwrap_err()
            .code(),
        DecoderStatusCode::MalformedBitstream
    );

    // U8 deinterleave
    let mut d = PcmDecoder::new();
    assert!(d
        .initialize(&AudioDecoderConfig::pcm(2, 8000, AudioSampleFormat::U8))
        .is_ok());
    let f = &d.decode(&AudioBuffer::new(vec![1, 2, 3, 4], 0, 0)).unwrap()[0];
    assert_eq!(f.format(), AudioSampleFormat::PlanarU8);
    assert_eq!(f.frames(), 2);
    assert_eq!(f.planes()[0].as_ref(), &[1, 3]);
    assert_eq!(f.planes()[1].as_ref(), &[2, 4]);

    // F32 deinterleave (4 bytes per sample)
    let mut d = PcmDecoder::new();
    assert!(d
        .initialize(&AudioDecoderConfig::pcm(1, 48000, AudioSampleFormat::F32))
        .is_ok());
    let f = &d
        .decode(&AudioBuffer::new(vec![0, 0, 0x80, 0x3F], 0, 0))
        .unwrap()[0];
    assert_eq!(f.format(), AudioSampleFormat::PlanarF32);
    assert_eq!(f.frames(), 1);
    assert_eq!(f.planes()[0].as_ref(), &[0, 0, 0x80, 0x3F]);

    // S32 maps to itself, not PlanarS32
    let mut d = PcmDecoder::new();
    assert!(d
        .initialize(&AudioDecoderConfig::pcm(1, 48000, AudioSampleFormat::S32))
        .is_ok());
    let f = &d.decode(&AudioBuffer::new(vec![1, 2, 3, 4], 0, 0)).unwrap()[0];
    assert_eq!(f.format(), AudioSampleFormat::S32);

    // a planar input format is rejected at config validation time
    let mut d = PcmDecoder::new();
    assert_eq!(
        d.initialize(&AudioDecoderConfig::pcm(
            1,
            48000,
            AudioSampleFormat::PlanarS16
        ))
        .code(),
        DecoderStatusCode::UnsupportedConfig
    );
    d.reset();
    assert_eq!(d.decoder_type(), AudioDecoderType::Pcm);
}

use std::fs;
use std::io::Cursor;
use std::path::Path;

use super::{
    parse_raf_metadata, parse_raf_metadata_from, parse_raf_multi_raw, parse_raf_multi_raw_from,
    ActiveOrigin, CopyRangeKind, DecodeGeometryOrientation, ImageSize, MultiRawFrameFingerprint,
    RAF_HEADER_SIZE,
};

const PRIMARY_METADATA_OFFSET: usize = 512;
const PRIMARY_RAW_OFFSET: usize = 1_024;
const AUXILIARY_METADATA_OFFSET: usize = RAF_HEADER_SIZE as usize;
const AUXILIARY_RAW_OFFSET: usize = 512;

fn push_tag(directory: &mut Vec<u8>, tag: u16, payload: &[u8]) {
    directory.extend_from_slice(&tag.to_be_bytes());
    directory.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    directory.extend_from_slice(payload);
}

fn metadata_directory(bias_numerator: i16, crop_left: u16) -> Vec<u8> {
    let mut entries = Vec::new();
    let tags: [(u16, Vec<u8>); 16] = [
        (
            0x0100,
            [5_196_u16.to_be_bytes(), 7_872_u16.to_be_bytes()].concat(),
        ),
        (
            0x0110,
            [21_u16.to_be_bytes(), crop_left.to_be_bytes()].concat(),
        ),
        (
            0x0111,
            [5_152_u16.to_be_bytes(), 7_728_u16.to_be_bytes()].concat(),
        ),
        (
            0x0112,
            [7_728_u16.to_be_bytes(), 5_152_u16.to_be_bytes()].concat(),
        ),
        (
            0x0113,
            [5_152_u16.to_be_bytes(), 7_728_u16.to_be_bytes()].concat(),
        ),
        (0x0115, [2_u16.to_be_bytes(), 3_u16.to_be_bytes()].concat()),
        (0x0117, 0_u32.to_be_bytes().to_vec()),
        (0x0118, [0_u16.to_be_bytes(), 0_u16.to_be_bytes()].concat()),
        (
            0x0119,
            [5_152_u16.to_be_bytes(), 7_728_u16.to_be_bytes()].concat(),
        ),
        (0x0130, vec![12, 12, 12, 12]),
        (0x0131, (0_u8..36).collect()),
        (
            0x0141,
            [14_u16.to_be_bytes(), 42_u16.to_be_bytes()].concat(),
        ),
        (
            0x9650,
            [bias_numerator.to_be_bytes(), 100_i16.to_be_bytes()].concat(),
        ),
        (
            0x9651,
            [bias_numerator.to_be_bytes(), 100_i16.to_be_bytes()].concat(),
        ),
        (0xc000, vec![0x11; 32]),
        (0xca00, vec![0x22; 16]),
    ];
    entries.extend_from_slice(&(tags.len() as u32).to_be_bytes());
    for (tag, payload) in tags {
        push_tag(&mut entries, tag, &payload);
    }
    entries
}

struct BlockSpec {
    metadata_offset: usize,
    raw_offset: usize,
    raw_length: usize,
    jpeg_offset: usize,
    jpeg_length: usize,
    bias_numerator: i16,
    crop_left: u16,
    raw_byte: u8,
}

fn build_block(spec: BlockSpec) -> Vec<u8> {
    let directory = metadata_directory(spec.bias_numerator, spec.crop_left);
    assert!(spec.metadata_offset + directory.len() <= spec.raw_offset);
    let block_length = spec.raw_offset + spec.raw_length;
    let mut block = vec![0_u8; block_length];
    block[0..16].copy_from_slice(b"FUJIFILMCCD-RAW ");
    block[16..20].copy_from_slice(b"0201");
    block[20..28].copy_from_slice(b"FF179502");
    block[28..32].copy_from_slice(b"X-T5");
    block[60..64].copy_from_slice(b"0301");
    block[84..88].copy_from_slice(&(spec.jpeg_offset as u32).to_be_bytes());
    block[88..92].copy_from_slice(&(spec.jpeg_length as u32).to_be_bytes());
    block[92..96].copy_from_slice(&(spec.metadata_offset as u32).to_be_bytes());
    block[96..100].copy_from_slice(&(directory.len() as u32).to_be_bytes());
    block[100..104].copy_from_slice(&(spec.raw_offset as u32).to_be_bytes());
    block[104..108].copy_from_slice(&(spec.raw_length as u32).to_be_bytes());
    if spec.jpeg_length > 0 {
        block[spec.jpeg_offset] = 0xff;
        block[spec.jpeg_offset + 1] = 0xd8;
        block[spec.jpeg_offset + spec.jpeg_length - 2] = 0xff;
        block[spec.jpeg_offset + spec.jpeg_length - 1] = 0xd9;
    }
    block[spec.metadata_offset..spec.metadata_offset + directory.len()].copy_from_slice(&directory);
    block[spec.raw_offset..].fill(spec.raw_byte);
    block
}

fn push_record_tag(record: &mut Vec<u8>, tag: u16, payload: &[u8]) {
    record.extend_from_slice(&tag.to_be_bytes());
    record.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    record.extend_from_slice(payload);
}

fn mraw_record(
    frame_index: u32,
    block_offset: u64,
    block_length: u64,
    exposure_ev: i16,
    exposure_denominator: u32,
) -> [u8; 80] {
    let mut record = Vec::with_capacity(80);
    record.extend_from_slice(&block_offset.to_be_bytes());
    record.extend_from_slice(&block_length.to_be_bytes());
    push_record_tag(&mut record, 0x2001, &frame_index.to_be_bytes());
    let ev = [exposure_ev.to_be_bytes(), 1_i16.to_be_bytes()].concat();
    push_record_tag(&mut record, 0x2003, &ev);
    push_record_tag(&mut record, 0x2004, &ev);
    let exposure = [1_u32.to_be_bytes(), exposure_denominator.to_be_bytes()].concat();
    push_record_tag(&mut record, 0x2005, &exposure);
    let f_number = [2_u32.to_be_bytes(), 1_u32.to_be_bytes()].concat();
    push_record_tag(&mut record, 0x2006, &f_number);
    push_record_tag(&mut record, 0x2007, &100_u32.to_be_bytes());
    push_record_tag(&mut record, 0x2008, &0_u32.to_be_bytes());
    record.try_into().expect("fixed M-RAW record")
}

fn synthetic_mraw() -> Vec<u8> {
    let mut primary = build_block(BlockSpec {
        metadata_offset: PRIMARY_METADATA_OFFSET,
        raw_offset: PRIMARY_RAW_OFFSET,
        raw_length: 64,
        jpeg_offset: 352,
        jpeg_length: 32,
        bias_numerator: -72,
        crop_left: 12,
        raw_byte: 0x44,
    });
    let auxiliary = build_block(BlockSpec {
        metadata_offset: AUXILIARY_METADATA_OFFSET,
        raw_offset: AUXILIARY_RAW_OFFSET,
        raw_length: 48,
        jpeg_offset: 0,
        jpeg_length: 0,
        bias_numerator: -172,
        crop_left: 12,
        raw_byte: 0x88,
    });
    let primary_length = primary.len() as u64;
    let auxiliary_length = auxiliary.len() as u64;
    primary[0x94..0xa4].copy_from_slice(b"FUJIFILMM-RAW   ");
    primary[0xa4..0xa8].copy_from_slice(b"1.00");
    primary[0xa8..0xac].copy_from_slice(&2_u32.to_be_bytes());
    primary[0xac..0xb0].copy_from_slice(&2_u32.to_be_bytes());
    primary[0xb0..0xb4].copy_from_slice(b"1.00");
    primary[0xbc..0xbe].copy_from_slice(&64_u16.to_be_bytes());
    primary[0xbe..0xc0].copy_from_slice(&7_u16.to_be_bytes());
    let first = mraw_record(0, 0, primary_length, 0, 100);
    let second = mraw_record(1, primary_length, auxiliary_length, -1, 200);
    primary[0xc0..0x110].copy_from_slice(&first);
    primary[0x110..0x160].copy_from_slice(&second);
    primary.extend_from_slice(&auxiliary);
    primary
}

fn tag_payload_offset(data: &[u8], block_offset: usize, metadata_offset: usize, tag: u16) -> usize {
    let start = block_offset + metadata_offset;
    let count = u32::from_be_bytes(data[start..start + 4].try_into().expect("count"));
    let mut cursor = start + 4;
    for _ in 0..count {
        let observed = u16::from_be_bytes(data[cursor..cursor + 2].try_into().expect("tag"));
        let length = usize::from(u16::from_be_bytes(
            data[cursor + 2..cursor + 4].try_into().expect("length"),
        ));
        cursor += 4;
        if observed == tag {
            return cursor;
        }
        cursor += length;
    }
    panic!("tag not found");
}

fn record_tag_payload_offset(data: &[u8], record_offset: usize, tag: u16) -> usize {
    let mut cursor = record_offset + 16;
    for _ in 0..7 {
        let observed = u16::from_be_bytes(data[cursor..cursor + 2].try_into().expect("tag"));
        let length = usize::from(u16::from_be_bytes(
            data[cursor + 2..cursor + 4].try_into().expect("length"),
        ));
        cursor += 4;
        if observed == tag {
            return cursor;
        }
        cursor += length;
    }
    panic!("record tag not found");
}

#[test]
fn metadata_parser_matches_geometry_and_exposes_opaque_payloads() {
    let data = synthetic_mraw();
    let mut source = Cursor::new(&data);
    let metadata = parse_raf_metadata_from(&mut source, data.len() as u64).expect("metadata");
    assert_eq!(metadata.camera_model, "X-T5");
    assert_eq!(
        metadata.raw_image_full_size,
        Some(ImageSize {
            width: 7_872,
            height: 5_196,
        })
    );
    assert_eq!(
        metadata.raw_image_crop_top_left,
        Some(ActiveOrigin { left: 12, top: 21 })
    );
    assert_eq!(
        metadata.raw_image_cropped_size().expect("crop").width,
        7_728
    );
    assert_eq!(metadata.raw_bit_depth, Some(14));
    assert_eq!(metadata.raw_exposure_bias_ev, Some(-0.72));
    assert_eq!(metadata.sensor_level_payload(), Some(&[12, 12, 12, 12][..]));
    assert_eq!(metadata.white_balance_payload().map(<[u8]>::len), Some(36));
    assert_eq!(metadata.raw_parameters_payload().map(<[u8]>::len), Some(32));
    assert_eq!(metadata.camera_info_payload().map(<[u8]>::len), Some(16));
    assert!(
        (metadata
            .raw_exposure_correction_ev()
            .expect("exposure correction")
            - 0.22)
            .abs()
            < 1.0e-12
    );
}

#[test]
fn active_crop_plan_detects_native_and_rotated_decodes() {
    let data = synthetic_mraw();
    let mut source = Cursor::new(&data);
    let metadata = parse_raf_metadata_from(&mut source, data.len() as u64).expect("metadata");
    let native = metadata
        .active_crop_plan(
            ImageSize {
                width: 3_900,
                height: 2_580,
            },
            2,
        )
        .expect("crop")
        .expect("active geometry");
    assert_eq!(
        native.orientation,
        DecodeGeometryOrientation::MetadataNative
    );
    assert_eq!(native.target_size.width, 3_864);
    assert_eq!((native.borders.left, native.borders.right), (18, 18));
    assert_eq!((native.borders.top, native.borders.bottom), (2, 2));

    let rotated = metadata
        .active_crop_plan(
            ImageSize {
                width: 2_580,
                height: 3_900,
            },
            2,
        )
        .expect("crop")
        .expect("active geometry");
    assert_eq!(
        rotated.orientation,
        DecodeGeometryOrientation::Rotated90Or270
    );
}

#[test]
fn mraw_accepts_variable_compressed_lengths_and_builds_fingerprint() {
    let data = synthetic_mraw();
    let mut source = Cursor::new(&data);
    let container = parse_raf_multi_raw_from(&mut source, data.len() as u64)
        .expect("M-RAW")
        .expect("container");
    assert_eq!(container.frames.len(), 2);
    assert_eq!(container.frames[0].raw.length, 64);
    assert_eq!(container.frames[1].raw.length, 48);
    assert_eq!(container.frames[1].exposure_ev, -1.0);
    assert_eq!(container.frames[1].iso, 100);

    let first = super::parse_metadata_block(
        &mut Cursor::new(&data),
        data.len() as u64,
        container.frames[0].block.offset,
        container.frames[0].block.length,
    )
    .expect("first");
    let second = super::parse_metadata_block(
        &mut Cursor::new(&data),
        data.len() as u64,
        container.frames[1].block.offset,
        container.frames[1].block.length,
    )
    .expect("second");
    assert_eq!(
        MultiRawFrameFingerprint::from_metadata(&first),
        MultiRawFrameFingerprint::from_metadata(&second)
    );
}

#[test]
fn materialization_plan_streams_selected_metadata_and_raw() {
    let data = synthetic_mraw();
    let container = parse_raf_multi_raw_from(&mut Cursor::new(&data), data.len() as u64)
        .expect("M-RAW")
        .expect("container");
    let plan = container.materialization_plan(1).expect("plan");
    assert_eq!(plan.ranges.len(), 6);
    assert_eq!(plan.ranges[1].kind, CopyRangeKind::SelectedRawLength);
    assert_eq!(plan.ranges[5].kind, CopyRangeKind::SelectedRaw);
    let mut source = Cursor::new(&data);
    let mut output = Cursor::new(Vec::new());
    let mut scratch = [0_u8; 13];
    assert_eq!(
        plan.execute(&mut source, &mut output, &mut scratch)
            .expect("materialize"),
        plan.output_size
    );
    let output = output.into_inner();
    let materialized = parse_raf_metadata_from(&mut Cursor::new(&output), output.len() as u64)
        .expect("materialized metadata");
    assert_eq!(materialized.raw.offset, PRIMARY_RAW_OFFSET as u64);
    assert_eq!(materialized.raw.length, 48);
    assert_eq!(materialized.raw_exposure_bias_ev, Some(-1.72));
    assert!(output[PRIMARY_RAW_OFFSET..]
        .iter()
        .all(|byte| *byte == 0x88));
}

#[test]
fn malformed_and_truncated_metadata_is_rejected() {
    let mut data = synthetic_mraw();
    assert!(parse_raf_metadata_from(&mut Cursor::new(&data[..50]), 50).is_err());

    data[96..100].copy_from_slice(&(16_u32 * 1024 * 1024 + 1).to_be_bytes());
    let error = parse_raf_metadata_from(&mut Cursor::new(&data), data.len() as u64)
        .expect_err("oversized metadata");
    assert!(error.to_string().contains("safety limit"));

    let mut bad_jpeg = synthetic_mraw();
    bad_jpeg[352] = 0;
    assert!(parse_raf_metadata_from(&mut Cursor::new(&bad_jpeg), bad_jpeg.len() as u64).is_err());
}

#[test]
fn duplicate_and_malformed_known_tags_are_rejected() {
    let mut duplicate = synthetic_mraw();
    let metadata_start = PRIMARY_METADATA_OFFSET;
    let count = u32::from_be_bytes(
        duplicate[metadata_start..metadata_start + 4]
            .try_into()
            .expect("count"),
    );
    duplicate[metadata_start..metadata_start + 4].copy_from_slice(&(count + 1).to_be_bytes());
    let directory_length = u32::from_be_bytes(duplicate[96..100].try_into().expect("length"));
    let extra = metadata_start + directory_length as usize;
    duplicate[extra..extra + 4].copy_from_slice(&[0x01, 0x00, 0x00, 0x00]);
    duplicate[96..100].copy_from_slice(&(directory_length + 4).to_be_bytes());
    assert!(parse_raf_metadata_from(&mut Cursor::new(&duplicate), duplicate.len() as u64).is_err());

    let mut malformed = synthetic_mraw();
    let full_size = tag_payload_offset(&malformed, 0, PRIMARY_METADATA_OFFSET, 0x0100);
    malformed[full_size - 2..full_size].copy_from_slice(&2_u16.to_be_bytes());
    assert!(parse_raf_metadata_from(&mut Cursor::new(&malformed), malformed.len() as u64).is_err());
}

#[test]
fn corrupt_mraw_records_and_frame_geometry_are_rejected() {
    let mut wrong_sequence = synthetic_mraw();
    wrong_sequence[0xc0 + 16..0xc0 + 18].copy_from_slice(&0x2002_u16.to_be_bytes());
    assert!(parse_raf_multi_raw_from(
        &mut Cursor::new(&wrong_sequence),
        wrong_sequence.len() as u64
    )
    .is_err());

    let mut noncontiguous = synthetic_mraw();
    let second_record = 0x110;
    noncontiguous[second_record..second_record + 8].copy_from_slice(&1_u64.to_be_bytes());
    assert!(
        parse_raf_multi_raw_from(&mut Cursor::new(&noncontiguous), noncontiguous.len() as u64)
            .is_err()
    );

    let mut shifted = synthetic_mraw();
    let primary_length = PRIMARY_RAW_OFFSET + 64;
    let left = tag_payload_offset(&shifted, primary_length, AUXILIARY_METADATA_OFFSET, 0x0110) + 2;
    shifted[left..left + 2].copy_from_slice(&13_u16.to_be_bytes());
    let error = parse_raf_multi_raw_from(&mut Cursor::new(&shifted), shifted.len() as u64)
        .expect_err("geometry mismatch");
    assert!(error.to_string().contains("does not match frame zero"));

    let mut inconsistent_exposure = synthetic_mraw();
    let exposure = record_tag_payload_offset(&inconsistent_exposure, second_record, 0x2005);
    inconsistent_exposure[exposure..exposure + 8]
        .copy_from_slice(&[1_u32.to_be_bytes(), 100_u32.to_be_bytes()].concat());
    let error = parse_raf_multi_raw_from(
        &mut Cursor::new(&inconsistent_exposure),
        inconsistent_exposure.len() as u64,
    )
    .expect_err("exposure mismatch");
    assert!(error.to_string().contains("exposure settings disagree"));
}

#[test]
fn single_frame_raf_has_no_mraw_container() {
    let data = build_block(BlockSpec {
        metadata_offset: 256,
        raw_offset: 768,
        raw_length: 64,
        jpeg_offset: 128,
        jpeg_length: 32,
        bias_numerator: -72,
        crop_left: 12,
        raw_byte: 0x44,
    });
    assert!(
        parse_raf_multi_raw_from(&mut Cursor::new(&data), data.len() as u64)
            .expect("single RAF")
            .is_none()
    );
}

#[test]
fn optional_real_raf_metadata_matches_trusted_python_fixtures() {
    let Some(root) = std::env::var_os("FUJI_TEST_RAF_ROOT") else {
        return;
    };
    let root = Path::new(&root);
    let standard = root.join("DXT51792.RAF");
    if !standard.is_file() {
        return;
    }
    let metadata = parse_raf_metadata(&standard).expect("real X-T5 metadata");
    assert_eq!(metadata.file_size, 87_542_272);
    assert_eq!(metadata.camera_id, "FF179502");
    assert_eq!(metadata.camera_model, "X-T5");
    assert_eq!(metadata.jpeg.offset, 148);
    assert_eq!(metadata.jpeg.length, 5_711_707);
    assert_eq!(metadata.metadata.offset, 5_712_140);
    assert_eq!(metadata.raw.offset, 5_734_400);
    assert_eq!(metadata.raw.length, 81_807_872);
    assert_eq!(metadata.raw_exposure_bias_ev, Some(-2.72));
    assert!(parse_raf_multi_raw(&standard)
        .expect("standard multi check")
        .is_none());

    for (
        name,
        size,
        jpeg_length,
        metadata_offset,
        raw_offset,
        primary_bias,
        first_block,
        second_offset,
        second_bias,
        frame_zero_seconds,
        frame_zero_f_number,
        frame_zero_iso,
        frame_one_seconds,
        frame_one_iso,
        frame_two_seconds,
    ) in [
        (
            "DXT50894.RAF",
            250_982_912,
            5_491_381,
            5_491_980,
            5_514_240,
            -0.72,
            87_322_112,
            87_322_112,
            -0.72,
            0.0025,
            1.4,
            125,
            0.000625,
            125,
            0.01,
        ),
        (
            "DXT51946.RAF",
            250_996_736,
            5_505_262,
            5_505_804,
            5_528_064,
            -0.83,
            87_335_936,
            87_335_936,
            -0.72,
            1.0 / 15.0,
            2.5,
            12_800,
            1.0 / 15.0,
            3_200,
            0.25,
        ),
    ] {
        let path = root.join(name);
        if !path.is_file() {
            continue;
        }
        assert_eq!(fs::metadata(&path).expect("stat").len(), size);
        let metadata = parse_raf_metadata(&path).expect("real primary metadata");
        assert_eq!(metadata.jpeg.offset, 432);
        assert_eq!(metadata.jpeg.length, jpeg_length);
        assert_eq!(metadata.metadata.offset, metadata_offset);
        assert_eq!(metadata.metadata.length, 22_260);
        assert_eq!(metadata.raw.offset, raw_offset);
        assert_eq!(metadata.raw.length, 81_807_872);
        assert_eq!(metadata.raw_exposure_bias_ev, Some(primary_bias));
        let container = parse_raf_multi_raw(&path)
            .expect("real M-RAW parse")
            .expect("M-RAW container");
        assert_eq!(container.frames.len(), 3);
        assert_eq!(container.frames[0].block.length, first_block);
        assert_eq!(container.frames[1].block.offset, second_offset);
        assert_eq!(container.frames[1].raw.length, 81_807_872);
        assert_eq!(container.frames[1].raw_exposure_bias_ev, Some(second_bias));
        assert_eq!(container.frames[0].raw_exposure_bias_ev, Some(primary_bias));
        assert!((container.frames[0].exposure_seconds - frame_zero_seconds).abs() < 1.0e-12);
        assert!((container.frames[0].f_number - frame_zero_f_number).abs() < 1.0e-12);
        assert_eq!(container.frames[0].iso, frame_zero_iso);
        assert!((container.frames[1].exposure_seconds - frame_one_seconds).abs() < 1.0e-12);
        assert_eq!(container.frames[1].iso, frame_one_iso);
        assert!((container.frames[2].exposure_seconds - frame_two_seconds).abs() < 1.0e-12);
        assert_eq!(container.frames[1].exposure_ev, -2.0);
        assert_eq!(container.frames[2].exposure_ev, 2.0);
    }
}

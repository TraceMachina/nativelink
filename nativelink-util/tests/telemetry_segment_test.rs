// Copyright 2026 Trace Machina, Inc. All rights reserved.
//
// Licensed under the Functional Source License, Version 1.1, Apache 2.0 Future License (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//    See LICENSE file for details
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use nativelink_error::Code;
use nativelink_proto::com::github::trace_machina::nativelink::events::{
    BepEvent, OriginEvent, OriginEvents, SegmentRecord, Truncated, segment_record,
};
use nativelink_util::telemetry_segment::{
    SEGMENT_VERSION, SegmentInfo, crc32c, decode_segment, encode_segment,
};
use pretty_assertions::assert_eq;
use prost::Message;

const MAX_RECORDS_LEN: usize = 1 << 20;
const MAX_RECORDS: u64 = 1 << 10;

/// 2026-11-24T23:59:59Z.
const LAST_SECOND_OF_THE_DAY_NANOS: u64 = 1_795_564_799 * 1_000_000_000;

fn records() -> Vec<SegmentRecord> {
    vec![
        SegmentRecord {
            body: Some(segment_record::Body::Bep(BepEvent {
                version: 0,
                identity: "dev@example.com".to_string(),
                event: None,
            })),
            received_unix_nanos: 1,
        },
        SegmentRecord {
            body: Some(segment_record::Body::Origin(OriginEvents {
                events: vec![OriginEvent {
                    event_id: "e1".to_string(),
                    ..Default::default()
                }],
            })),
            received_unix_nanos: 2,
        },
        SegmentRecord {
            body: Some(segment_record::Body::Truncated(Truncated {
                invocation_id: "invocation".to_string(),
                first_sequence: 5,
                last_sequence: 9,
                events: 4,
                bytes: 4096,
                build_id: "build".to_string(),
                lifecycle: false,
                overflow: false,
            })),
            received_unix_nanos: 3,
        },
    ]
}

fn info(records: u64) -> SegmentInfo {
    SegmentInfo {
        pod: "telemetry-gateway-6d5f-abcde".to_string(),
        boot_id: 0x0123_4567_89ab_cdef,
        number: 42,
        records,
        first_received_unix_nanos: 1,
        last_received_unix_nanos: LAST_SECOND_OF_THE_DAY_NANOS,
    }
}

fn encoded(records: &[SegmentRecord]) -> Vec<u8> {
    let mut raw = Vec::new();
    for record in records {
        record.encode_length_delimited(&mut raw).unwrap();
    }
    encode_segment(&info(records.len() as u64), &raw)
        .unwrap()
        .to_vec()
}

/// Rewrites the checksum after a test changed the bytes before it, as a
/// writer of another version would have.
fn reseal(file: &mut [u8]) {
    let at = file.len() - 4;
    let checksum = crc32c(&file[..at]);
    file[at..].copy_from_slice(&checksum.to_le_bytes());
}

#[test]
fn crc32c_matches_the_reference_vector() {
    assert_eq!(crc32c(b"123456789"), 0xE306_9283);
    assert_eq!(crc32c(b""), 0);
}

#[test]
fn a_segment_round_trips() {
    let records = records();
    let file = encoded(&records);
    assert_eq!(&file[..4], b"NLTS");
    let (read_info, read_records) = decode_segment(&file, MAX_RECORDS_LEN, MAX_RECORDS).unwrap();
    assert_eq!(read_info, info(3));
    assert_eq!(read_records, records);
}

#[test]
fn a_segment_with_no_records_round_trips() {
    let file = encoded(&[]);
    let (read_info, read_records) = decode_segment(&file, MAX_RECORDS_LEN, MAX_RECORDS).unwrap();
    assert_eq!(read_info, info(0));
    assert!(read_records.is_empty());
}

#[test]
fn the_key_names_the_utc_day_of_the_last_record() {
    let mut info = info(3);
    assert_eq!(
        info.key(),
        "telemetry/v1/2026-11-24/telemetry-gateway-6d5f-abcde-0123456789abcdef-0000000042.seg"
    );
    // One second later is the next day.
    info.last_received_unix_nanos += 1_000_000_000;
    info.number = 0;
    assert_eq!(
        info.key(),
        "telemetry/v1/2026-11-25/telemetry-gateway-6d5f-abcde-0123456789abcdef-0000000000.seg"
    );
}

// A partial upload that a store reported as stored: every shorter file is
// refused, wherever it was cut.
#[test]
fn a_cut_segment_is_refused() {
    let file = encoded(&records());
    for len in 0..file.len() {
        let err = decode_segment(&file[..len], MAX_RECORDS_LEN, MAX_RECORDS)
            .expect_err("a cut segment was read as whole");
        assert_eq!(err.code, Code::DataLoss, "cut at {len} of {}", file.len());
    }
}

#[test]
fn a_changed_byte_is_refused() {
    let file = encoded(&records());
    for at in 0..file.len() {
        let mut changed = file.clone();
        changed[at] ^= 0x01;
        let err = decode_segment(&changed, MAX_RECORDS_LEN, MAX_RECORDS)
            .expect_err("a changed segment was read as written");
        // A change in the version field reads as another version; anywhere
        // else it is a damaged file.
        let expected = if (4..8).contains(&at) {
            Code::Unimplemented
        } else {
            Code::DataLoss
        };
        assert_eq!(err.code, expected, "changed at {at}");
    }
}

// A reader older than a later format must refuse it as a version it does
// not support, not misread it and not call it damaged: with its checksum
// where this version has it, or with the rest of the file laid out some
// other way.
#[test]
fn a_later_version_is_refused_as_unsupported() {
    let mut file = encoded(&records());
    file[4..8].copy_from_slice(&(SEGMENT_VERSION + 1).to_le_bytes());
    let unchecked = file.clone();
    reseal(&mut file);
    for (what, file) in [("checksum kept", &file), ("checksum not kept", &unchecked)] {
        let err = decode_segment(file, MAX_RECORDS_LEN, MAX_RECORDS)
            .expect_err("a later version was read");
        assert_eq!(err.code, Code::Unimplemented, "{what}");
        assert!(
            err.to_string().contains("version 2 is not supported"),
            "{err}"
        );
    }
    // As short as a later version might be.
    let err = decode_segment(&file[..8], MAX_RECORDS_LEN, MAX_RECORDS).unwrap_err();
    assert_eq!(err.code, Code::Unimplemented);
}

/// The same file with `extra` bytes added to its header after the name, as
/// a later writer of this version might add a field.
fn with_a_longer_header(file: &[u8], extra: &[u8]) -> Vec<u8> {
    let header_len = u32::from_le_bytes(file[8..12].try_into().unwrap()) as usize;
    let mut longer = file[..header_len].to_vec();
    longer.extend_from_slice(extra);
    longer.extend_from_slice(&file[header_len..]);
    let new_len = u32::try_from(header_len + extra.len()).unwrap();
    longer[8..12].copy_from_slice(&new_len.to_le_bytes());
    reseal(&mut longer);
    longer
}

// A header field this reader does not know is skipped, so one can be added
// without every reader in the field refusing the file.
#[test]
fn header_bytes_a_reader_does_not_know_are_skipped() {
    let records = records();
    let file = encoded(&records);
    assert_eq!(
        u32::from_le_bytes(file[8..12].try_into().unwrap()) as usize,
        30 + info(3).pod.len(),
        "this version writes nothing after the name"
    );
    let longer = with_a_longer_header(&file, b"a field from later");
    let (read_info, read_records) = decode_segment(&longer, MAX_RECORDS_LEN, MAX_RECORDS).unwrap();
    assert_eq!(read_info, info(3));
    assert_eq!(read_records, records);
}

// A header length that points before the end of the name or past the frame
// is a damaged file whatever its checksum says.
#[test]
fn a_header_length_out_of_range_is_refused() {
    let file = encoded(&records());
    let name_end = 30 + info(3).pod.len();
    for header_len in [
        0,
        29,
        name_end - 1,
        file.len() - 27,
        file.len(),
        usize::MAX >> 33,
    ] {
        let mut changed = file.clone();
        changed[8..12].copy_from_slice(&u32::try_from(header_len).unwrap().to_le_bytes());
        reseal(&mut changed);
        let err = decode_segment(&changed, MAX_RECORDS_LEN, MAX_RECORDS)
            .expect_err("a header length out of range was followed");
        assert_eq!(err.code, Code::DataLoss, "header length {header_len}");
    }
}

#[test]
fn a_count_that_does_not_match_the_records_is_refused() {
    let mut file = encoded(&records());
    let count_at = file.len() - 28;
    file[count_at..count_at + 8].copy_from_slice(&2u64.to_le_bytes());
    reseal(&mut file);
    let err = decode_segment(&file, MAX_RECORDS_LEN, MAX_RECORDS)
        .expect_err("a wrong count was accepted");
    assert_eq!(err.code, Code::DataLoss);
}

#[test]
fn a_frame_that_expands_past_the_bound_is_refused() {
    let big = SegmentRecord {
        body: Some(segment_record::Body::Bep(BepEvent {
            version: 0,
            identity: "a".repeat(64 * 1024),
            event: None,
        })),
        received_unix_nanos: 1,
    };
    let file = encoded(&[big]);
    // The repeated byte compresses far below the bound it expands past.
    assert!(file.len() < 1024);
    let err =
        decode_segment(&file, 1024, MAX_RECORDS).expect_err("an oversized frame was expanded");
    assert_eq!(err.code, Code::ResourceExhausted);
    decode_segment(&file, 128 * 1024, MAX_RECORDS).unwrap();
}

/// A valid file of `records` empty records that says it holds `says`. An
/// empty record is one zero byte, so millions of them compress to nothing
/// and would each become a whole record in a reader's memory.
fn empty_records(records: usize, says: u64) -> Vec<u8> {
    let mut info = info(says);
    info.records = says;
    encode_segment(&info, &vec![0u8; records]).unwrap().to_vec()
}

// A few hundred bytes that claim four million records are refused on the
// claim, before the frame is expanded or one record is made.
#[test]
fn a_count_past_the_readers_bound_is_refused() {
    // At the bound a file is read; one past it is not.
    let file = empty_records(1024, 1024);
    assert_eq!(
        decode_segment(&file, MAX_RECORDS_LEN, 1024)
            .unwrap()
            .1
            .len(),
        1024
    );
    let err = decode_segment(&file, MAX_RECORDS_LEN, 1023).unwrap_err();
    assert_eq!(err.code, Code::ResourceExhausted);

    let file = empty_records(4 * 1024 * 1024, 4 * 1024 * 1024);
    assert!(file.len() < 1024, "{} bytes", file.len());
    // The size bound alone would let it through.
    let err = decode_segment(&file, 8 * 1024 * 1024, MAX_RECORDS)
        .expect_err("four million records were taken from a small file");
    assert_eq!(err.code, Code::ResourceExhausted);
    assert!(
        err.to_string().contains("says it holds 4194304 records"),
        "{err}"
    );
}

// A file that holds far more records than it says cannot use the lie to get
// past the bound: the reader stops at the count it was told.
#[test]
fn more_records_than_the_count_says_are_not_read() {
    let file = empty_records(64 * 1024, 3);
    let err = decode_segment(&file, 8 * 1024 * 1024, MAX_RECORDS)
        .expect_err("records past the count were read");
    assert_eq!(err.code, Code::DataLoss);
    assert!(
        err.to_string().contains("more records than the 3 it says"),
        "{err}"
    );
}

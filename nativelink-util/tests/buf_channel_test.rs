// Copyright 2024 Trace Machina, Inc. All rights reserved.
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

use core::task::Poll;

use bytes::{Bytes, BytesMut};
use futures::poll;
use nativelink_error::{Code, Error, ResultExt, make_err};
use nativelink_macro::nativelink_test;
use nativelink_util::buf_channel::make_buf_channel_pair;
use nativelink_util::common::PackedHash;
use nativelink_util::digest_hasher::{DigestHasher, DigestHasherFunc};
use pretty_assertions::assert_eq;
use tokio::try_join;

const DATA1: &str = "foo";
const DATA2: &str = "bar";
const DATA3: &str = "foobar1234";

#[nativelink_test]
async fn smoke_test() -> Result<(), Error> {
    let (mut tx, mut rx) = make_buf_channel_pair();
    tx.send(DATA1.into()).await?;
    tx.send(DATA2.into()).await?;
    assert_eq!(rx.recv().await?, DATA1);
    assert_eq!(rx.recv().await?, DATA2);
    Ok(())
}

#[nativelink_test]
async fn bytes_written_test() -> Result<(), Error> {
    let (mut tx, _rx) = make_buf_channel_pair();
    tx.send(DATA1.into()).await?;
    assert_eq!(tx.get_bytes_written(), DATA1.len() as u64);
    tx.send(DATA2.into()).await?;
    assert_eq!(tx.get_bytes_written(), (DATA1.len() + DATA2.len()) as u64);
    Ok(())
}

#[nativelink_test]
async fn sending_eof_sets_pipe_broken_test() -> Result<(), Error> {
    let (mut tx, mut rx) = make_buf_channel_pair();
    let tx_fut = async move {
        tx.send(DATA1.into()).await?;
        assert_eq!(tx.is_pipe_broken(), false);
        tx.send_eof()?;
        assert_eq!(tx.is_pipe_broken(), true);
        Result::<(), Error>::Ok(())
    };
    let rx_fut = async move {
        assert_eq!(rx.recv().await?, Bytes::from(DATA1));
        assert_eq!(rx.recv().await?, Bytes::new());
        Result::<(), Error>::Ok(())
    };
    try_join!(tx_fut, rx_fut)?;
    Ok(())
}

#[nativelink_test]
async fn consume_all_test() -> Result<(), Error> {
    let (mut tx, mut rx) = make_buf_channel_pair();
    let tx_fut = async move {
        tx.send(DATA1.into()).await?;
        tx.send(DATA2.into()).await?;
        tx.send(DATA1.into()).await?;
        tx.send(DATA2.into()).await?;
        tx.send_eof()?;
        Result::<(), Error>::Ok(())
    };
    let rx_fut = async move {
        assert_eq!(
            rx.consume(None).await?,
            Bytes::from(format!("{DATA1}{DATA2}{DATA1}{DATA2}"))
        );
        Result::<(), Error>::Ok(())
    };
    try_join!(tx_fut, rx_fut)?;
    Ok(())
}

/// Test to ensure data is optimized so that the exact same pointer is received
/// when calling `collect_all_with_size_hint` when a copy is not needed.
#[nativelink_test]
async fn consume_all_is_optimized_test() -> Result<(), Error> {
    let (mut tx, mut rx) = make_buf_channel_pair();
    let sent_data = Bytes::from(DATA1);
    let send_data_ptr = sent_data.as_ptr();
    let tx_fut = async move {
        tx.send(sent_data).await?;
        tx.send_eof()?;
        Result::<(), Error>::Ok(())
    };
    let rx_fut = async move {
        // Because data is 1 chunk and an EOF, we should not need to copy
        // and should get the exact same pointer.
        let received_data = rx.consume(None).await?;
        assert_eq!(received_data.as_ptr(), send_data_ptr);
        Result::<(), Error>::Ok(())
    };
    try_join!(tx_fut, rx_fut)?;
    Ok(())
}

#[nativelink_test]
async fn consume_some_test() -> Result<(), Error> {
    let (mut tx, mut rx) = make_buf_channel_pair();
    let tx_fut = async move {
        tx.send(DATA1.into()).await?;
        tx.send(DATA2.into()).await?;
        tx.send(DATA1.into()).await?;
        tx.send(DATA2.into()).await?;
        tx.send_eof()?;
        Result::<(), Error>::Ok(())
    };
    let rx_fut = async move {
        let all_data = Bytes::from(format!("{DATA1}{DATA2}{DATA1}{DATA2}"));
        assert_eq!(rx.consume(Some(1)).await?, all_data.slice(0..1));
        assert_eq!(rx.consume(Some(3)).await?, all_data.slice(1..4));
        assert_eq!(rx.consume(Some(4)).await?, all_data.slice(4..8));
        // Last chunk take too much data and expect EOF to be hit.
        assert_eq!(rx.consume(Some(100)).await?, all_data.slice(8..12));
        Result::<(), Error>::Ok(())
    };
    try_join!(tx_fut, rx_fut)?;
    Ok(())
}

/// This test ensures that when we are taking just one message in the stream,
/// we don't need to concat the data together and instead return a view to
/// the original data instead of making a copy.
#[nativelink_test]
async fn consume_some_optimized_test() -> Result<(), Error> {
    let (mut tx, mut rx) = make_buf_channel_pair();
    let first_chunk = Bytes::from(DATA1);
    let first_chunk_ptr = first_chunk.as_ptr();
    let tx_fut = async move {
        tx.send(first_chunk).await?;
        tx.send_eof()?;
        Result::<(), Error>::Ok(())
    };
    let rx_fut = async move {
        assert_eq!(rx.consume(Some(1)).await?.as_ptr(), first_chunk_ptr);
        assert_eq!(rx.consume(Some(100)).await?.as_ptr(), unsafe {
            first_chunk_ptr.add(1)
        });
        Result::<(), Error>::Ok(())
    };
    try_join!(tx_fut, rx_fut)?;
    Ok(())
}

#[nativelink_test]
async fn consume_some_reads_eof() -> Result<(), Error> {
    let (mut tx, mut rx) = make_buf_channel_pair();
    tx.send(DATA1.into()).await?;

    let consume_fut = rx.consume(Some(DATA1.len()));
    tokio::pin!(consume_fut);
    assert_eq!(
        poll!(&mut consume_fut),
        Poll::Pending,
        "Consume should not have completed yet"
    );
    tx.send_eof()?;
    assert_eq!(consume_fut.await?, Bytes::from(DATA1));
    Ok(())
}

#[nativelink_test]
async fn simple_stream_test() -> Result<(), Error> {
    use futures::StreamExt;
    let (mut tx, mut rx) = make_buf_channel_pair();
    let tx_fut = async move {
        tx.send(DATA1.into()).await?;
        tx.send(DATA2.into()).await?;
        tx.send(DATA1.into()).await?;
        tx.send(DATA2.into()).await?;
        tx.send_eof()?;
        Result::<(), Error>::Ok(())
    };
    let rx_fut = async move {
        assert_eq!(
            rx.next().await.map(|v| v.err_tip(|| "")),
            Some(Ok(Bytes::from(DATA1)))
        );
        assert_eq!(
            rx.next().await.map(|v| v.err_tip(|| "")),
            Some(Ok(Bytes::from(DATA2)))
        );
        assert_eq!(
            rx.next().await.map(|v| v.err_tip(|| "")),
            Some(Ok(Bytes::from(DATA1)))
        );
        assert_eq!(
            rx.next().await.map(|v| v.err_tip(|| "")),
            Some(Ok(Bytes::from(DATA2)))
        );
        assert_eq!(rx.next().await.map(|v| v.err_tip(|| "")), None);
        Result::<(), Error>::Ok(())
    };
    try_join!(tx_fut, rx_fut)?;
    Ok(())
}

#[nativelink_test]
async fn send_and_take_fuzz_test() -> Result<(), Error> {
    const DATA3_END_POS: usize = DATA3.len() + 1;
    for data_size in 1..DATA3_END_POS {
        let data: Vec<u8> = DATA3.as_bytes()[0..data_size].to_vec();

        for write_size in 1..DATA3_END_POS {
            for read_size in 1..DATA3_END_POS {
                let tx_data = Bytes::from(data.clone());
                let expected_data = Bytes::from(data.clone());

                let (mut tx, mut rx) = make_buf_channel_pair();

                let tx_fut = async move {
                    for i in (0..data_size).step_by(write_size) {
                        tx.send(tx_data.slice(i..core::cmp::min(data_size, i + write_size)))
                            .await?;
                    }
                    tx.send_eof()?;
                    Result::<(), Error>::Ok(())
                };
                let rx_fut = async move {
                    let mut round_trip_data = BytesMut::new();
                    for _ in (0..data_size).step_by(read_size) {
                        round_trip_data.extend(rx.consume(Some(read_size)).await?.iter());
                    }
                    assert_eq!(round_trip_data.freeze(), expected_data);
                    rx.drain().await?;
                    Result::<(), Error>::Ok(())
                };
                try_join!(tx_fut, rx_fut)?;
            }
        }
    }
    Ok(())
}

#[nativelink_test]
async fn rx_gets_error_if_tx_drops_test() -> Result<(), Error> {
    let (mut tx, mut rx) = make_buf_channel_pair();
    let tx_fut = async move {
        tx.send(DATA1.into()).await?;
        Result::<(), Error>::Ok(())
    };
    let rx_fut = async move {
        assert_eq!(rx.recv().await?, Bytes::from(DATA1));
        assert_eq!(
            rx.recv().await,
            Err(make_err!(
                Code::Internal,
                "Sender dropped before sending EOF"
            ))
        );
        Result::<(), Error>::Ok(())
    };
    try_join!(tx_fut, rx_fut)?;
    Ok(())
}

#[nativelink_test]
async fn bind_buffered_test() -> Result<(), Error> {
    let (mut tx_source, mut rx_bind) = make_buf_channel_pair();
    let (mut tx_bind, mut rx_final) = make_buf_channel_pair();
    try_join!(
        async move {
            let result = tx_bind.bind_buffered(&mut rx_bind).await;
            assert!(result.is_err(), "Should be error, got: {result:?}");
            assert!(
                result
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("Sender dropped before sending EOF")
            );
            Ok(())
        },
        async move {
            tx_source.send(DATA1.into()).await.unwrap();
            drop(tx_source);
            assert_eq!(
                rx_final.recv().await,
                Err(make_err!(
                    Code::Internal,
                    "Sender dropped before sending EOF"
                ))
            );
            Result::<_, Error>::Ok(())
        }
    )
    .unwrap();
    Ok(())
}

#[nativelink_test]
async fn eof_can_send_twice() -> Result<(), Error> {
    let (mut tx, _rx) = make_buf_channel_pair();
    tx.send(DATA1.into()).await.unwrap();
    tx.send_eof().unwrap();
    // EOF needs to be able to be sent twice just in case a "retry" is triggered.
    tx.send_eof().unwrap();
    Ok(())
}

#[nativelink_test]
async fn set_max_recent_data_size_no_eof_then_retry_test() -> Result<(), Error> {
    let (mut tx, mut rx) = make_buf_channel_pair();
    {
        rx.set_max_recent_data_size(1024);
        tx.send(DATA1.into()).await.unwrap();
        drop(tx);
        assert_eq!(rx.recv().await.unwrap(), Bytes::from(DATA1));
        assert_eq!(
            rx.recv().await,
            Err(make_err!(
                Code::Internal,
                "Sender dropped before sending EOF"
            ))
        );
    }
    {
        rx.try_reset_stream().unwrap();
        assert_eq!(
            rx.recv().await,
            Err(make_err!(
                Code::Internal,
                "Sender dropped before sending EOF"
            ))
        );
    }
    Ok(())
}

#[nativelink_test]
async fn try_reset_stream_replays_after_every_reset_test() -> Result<(), Error> {
    let (mut tx, mut rx) = make_buf_channel_pair();
    rx.set_max_recent_data_size(1024);
    tx.send(DATA1.into()).await?;
    tx.send(DATA2.into()).await?;
    tx.send_eof()?;
    for attempt in 1..=4 {
        assert_eq!(
            rx.consume(None).await?,
            Bytes::from(format!("{DATA1}{DATA2}")),
            "attempt {attempt}"
        );
        assert_eq!(rx.get_bytes_received(), 6, "attempt {attempt}");
        rx.try_reset_stream()?;
    }
    Ok(())
}

#[nativelink_test]
async fn try_reset_stream_after_peek_does_not_duplicate_test() -> Result<(), Error> {
    let (mut tx, mut rx) = make_buf_channel_pair();
    rx.set_max_recent_data_size(1024);
    tx.send(DATA1.into()).await?;
    tx.send(DATA2.into()).await?;
    tx.send_eof()?;
    assert_eq!(rx.recv().await?, Bytes::from(DATA1));
    assert_eq!(rx.peek().await?, &Bytes::from(DATA2));
    rx.try_reset_stream()?;
    assert_eq!(
        rx.consume(None).await?,
        Bytes::from(format!("{DATA1}{DATA2}"))
    );
    Ok(())
}

#[nativelink_test]
async fn try_reset_stream_mid_replay_test() -> Result<(), Error> {
    let (mut tx, mut rx) = make_buf_channel_pair();
    rx.set_max_recent_data_size(1024);
    tx.send(DATA1.into()).await?;
    tx.send(DATA2.into()).await?;
    tx.send_eof()?;
    assert_eq!(
        rx.consume(None).await?,
        Bytes::from(format!("{DATA1}{DATA2}"))
    );
    rx.try_reset_stream()?;
    assert_eq!(rx.recv().await?, Bytes::from(DATA1));
    rx.try_reset_stream()?;
    assert_eq!(
        rx.consume(None).await?,
        Bytes::from(format!("{DATA1}{DATA2}"))
    );
    assert_eq!(rx.get_bytes_received(), 6);
    Ok(())
}

#[nativelink_test]
async fn an_expected_count_met_exactly_ends_cleanly() -> Result<(), Error> {
    let (mut tx, mut rx) = make_buf_channel_pair();
    assert!(tx.expect_exact(6), "an undecided writer takes the check");
    tx.send(DATA1.into()).await?;
    tx.send(DATA2.into()).await?;
    tx.send_eof()?;
    assert_eq!(tx.finish_read_check(true), Ok(()));
    assert_eq!(rx.consume(None).await?, Bytes::from("foobar"));
    Ok(())
}

#[nativelink_test]
async fn an_eof_before_the_expected_count_reaches_the_reader_as_an_error() -> Result<(), Error> {
    let (mut tx, mut rx) = make_buf_channel_pair();
    assert!(tx.expect_exact(10));
    tx.send(DATA1.into()).await?;
    // The writing store is not told: it would retry a read that cannot succeed.
    assert_eq!(tx.send_eof(), Ok(()));
    assert_eq!(rx.recv().await?, Bytes::from(DATA1));
    assert_eq!(
        rx.recv().await.map_err(|err| err.code),
        Err(Code::Internal),
        "the reader must not see a clean end after a short read"
    );
    let verdict = tx.finish_read_check(true).expect_err("the check failed");
    assert_eq!(verdict.code, Code::DataLoss);
    assert!(
        verdict.message_string().contains("7 bytes short"),
        "{verdict:?}"
    );
    Ok(())
}

#[nativelink_test]
async fn bytes_past_the_expected_count_are_dropped() -> Result<(), Error> {
    let (mut tx, mut rx) = make_buf_channel_pair();
    assert!(tx.expect_exact(4));
    tx.send(DATA1.into()).await?;
    // Takes the read to six of four bytes: dropped whole, like all that follows.
    assert_eq!(tx.send(DATA2.into()).await, Ok(()));
    assert_eq!(tx.send(DATA3.into()).await, Ok(()));
    assert_eq!(tx.send_eof(), Ok(()));
    assert_eq!(rx.recv().await?, Bytes::from(DATA1));
    assert_eq!(rx.recv().await.map_err(|err| err.code), Err(Code::Internal));
    assert_eq!(
        tx.get_bytes_written(),
        16,
        "dropped bytes still count, so a store's own resume arithmetic holds"
    );
    let verdict = tx.finish_read_check(true).expect_err("the check failed");
    assert_eq!(verdict.code, Code::DataLoss);
    assert!(
        verdict.message_string().contains("past the length"),
        "{verdict:?}"
    );
    Ok(())
}

#[nativelink_test]
async fn a_read_that_failed_for_another_reason_is_not_a_short_read() -> Result<(), Error> {
    let (mut tx, _rx) = make_buf_channel_pair();
    assert!(tx.expect_exact(10));
    tx.send(DATA1.into()).await?;
    // No EOF: the store returned its own error after three bytes.
    assert_eq!(tx.finish_read_check(false), Ok(()));
    Ok(())
}

#[nativelink_test]
async fn a_read_reported_ok_without_its_bytes_fails_the_check() -> Result<(), Error> {
    let (mut tx, _rx) = make_buf_channel_pair();
    assert!(tx.expect_exact(10));
    tx.send(DATA1.into()).await?;
    let verdict = tx.finish_read_check(true).expect_err("three of ten bytes");
    assert_eq!(verdict.code, Code::DataLoss);
    Ok(())
}

#[nativelink_test]
async fn the_first_decision_for_a_writer_stands() -> Result<(), Error> {
    // Unverified first: a layer below cannot start checking.
    let (mut tx, mut rx) = make_buf_channel_pair();
    tx.set_unverified();
    assert!(tx.is_unverified());
    assert!(!tx.expect_exact(100));
    tx.send(DATA1.into()).await?;
    tx.send_eof()?;
    assert_eq!(rx.consume(None).await?, Bytes::from(DATA1));

    // A check first: a layer below cannot loosen it.
    let (mut tx, mut rx) = make_buf_channel_pair();
    assert!(tx.expect_exact(100));
    tx.set_unverified();
    assert!(!tx.is_unverified());
    assert!(!tx.expect_exact(3), "the outer check is kept");
    tx.send(DATA1.into()).await?;
    tx.send_eof()?;
    assert_eq!(rx.recv().await?, Bytes::from(DATA1));
    assert!(rx.recv().await.is_err());

    // A finished check leaves the writer undecided again.
    assert!(tx.finish_read_check(true).is_err());
    assert!(tx.expect_exact(0));
    Ok(())
}

fn hash_of(function: DigestHasherFunc, data: &[u8]) -> PackedHash {
    let mut hasher = function.hasher();
    hasher.update(data);
    *hasher.finalize_digest().packed_hash()
}

#[nativelink_test]
async fn a_hashed_read_accepts_its_bytes_under_either_digest_function() -> Result<(), Error> {
    for function in [DigestHasherFunc::Sha256, DigestHasherFunc::Blake3] {
        let (mut tx, mut rx) = make_buf_channel_pair();
        assert!(tx.expect_exact(6));
        tx.expect_hash(hash_of(function, b"foobar"), None);
        tx.send(DATA1.into()).await?;
        tx.send(DATA2.into()).await?;
        tx.send_eof()?;
        assert_eq!(tx.finish_read_check(true), Ok(()), "{function:?}");
        assert_eq!(rx.consume(None).await?, Bytes::from("foobar"));
    }
    Ok(())
}

#[nativelink_test]
async fn wrong_bytes_of_the_right_length_never_reach_an_eof() -> Result<(), Error> {
    let (mut tx, mut rx) = make_buf_channel_pair();
    assert!(tx.expect_exact(6));
    tx.expect_hash(hash_of(DigestHasherFunc::Sha256, b"foobar"), None);
    tx.send(DATA1.into()).await?;
    tx.send("baz".into()).await?;
    assert_eq!(tx.send_eof(), Ok(()));
    assert_eq!(rx.recv().await?, Bytes::from(DATA1));
    assert_eq!(rx.recv().await?, Bytes::from("baz"));
    assert_eq!(rx.recv().await.map_err(|err| err.code), Err(Code::Internal));
    let verdict = tx.finish_read_check(true).expect_err("the hash differs");
    assert_eq!(verdict.code, Code::DataLoss);
    assert!(
        verdict.message_string().contains("does not hash to it"),
        "{verdict:?}"
    );
    Ok(())
}

#[nativelink_test]
async fn a_chunk_larger_than_a_hash_slice_hashes_to_the_same_value() -> Result<(), Error> {
    // Two and a half slices in one chunk, as a memory store sends a blob.
    let blob = Bytes::from(vec![0x5a_u8; 2 * 1024 * 1024 + 512 * 1024]);
    let (mut tx, mut rx) = make_buf_channel_pair();
    assert!(tx.expect_exact(blob.len() as u64));
    tx.expect_hash(hash_of(DigestHasherFunc::Blake3, &blob), None);
    let (sent, received) = tokio::join!(
        async {
            tx.send(blob.clone()).await?;
            tx.send_eof()
        },
        rx.consume(None)
    );
    sent?;
    assert_eq!(received?.len(), blob.len());
    assert_eq!(tx.finish_read_check(true), Ok(()));
    Ok(())
}

#[nativelink_test]
async fn a_hash_is_only_added_to_a_set_check() -> Result<(), Error> {
    let (mut tx, mut rx) = make_buf_channel_pair();
    tx.set_unverified();
    tx.request_hash_check();
    tx.expect_hash(hash_of(DigestHasherFunc::Sha256, b"something else"), None);
    tx.send(DATA1.into()).await?;
    tx.send_eof()?;
    assert_eq!(rx.consume(None).await?, Bytes::from(DATA1));
    assert_eq!(tx.finish_read_check(true), Ok(()));
    assert!(
        !tx.hash_check_requested(),
        "a finished check clears the request"
    );
    Ok(())
}

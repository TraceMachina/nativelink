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

//! Tests for `ConnectionManager`'s permit accounting.
//!
//! The bug these tests exist to prevent: in production we observed
//! `available_connections: 18446744073709551589` (`u64::MAX − 26`) while
//! `waiting_connections` climbed unbounded, ultimately killing the worker
//! process via `OOMKilled` (exit 137). Switching from a manual `usize`
//! counter to `Arc<Semaphore>` with `OwnedSemaphorePermit` makes the leak
//! structurally impossible — these tests pin that property by exercising
//! the full request-acquire-release cycle through the public API many
//! times over a tight permit budget. With a leak, the cycle eventually
//! blocks forever; without one, every iteration completes inside the
//! per-call timeout.

use core::pin::Pin;
use core::time::Duration;
use std::sync::Arc;

use nativelink_config::stores::Retry;
use nativelink_error::{Code, Error};
use nativelink_macro::nativelink_test;
use nativelink_proto::google::bytestream::byte_stream_client::ByteStreamClient;
use nativelink_proto::google::bytestream::byte_stream_server::{ByteStream, ByteStreamServer};
use nativelink_proto::google::bytestream::{
    QueryWriteStatusRequest, QueryWriteStatusResponse, ReadRequest, ReadResponse, WriteRequest,
    WriteResponse,
};
use nativelink_util::background_spawn;
use nativelink_util::connection_manager::ConnectionManager;
use pretty_assertions::assert_eq;
use tokio::time::timeout;
use tokio_stream::Stream;
use tonic::transport::server::TcpIncoming;
use tonic::transport::{Endpoint, Server};
use tonic::{Request, Response, Status, Streaming};

#[derive(Clone)]
struct FakeByteStream;

#[tonic::async_trait]
impl ByteStream for FakeByteStream {
    type ReadStream = Pin<Box<dyn Stream<Item = Result<ReadResponse, Status>> + Send + 'static>>;

    async fn read(
        &self,
        _request: Request<ReadRequest>,
    ) -> Result<Response<Self::ReadStream>, Status> {
        Err(Status::unimplemented("fake"))
    }

    async fn write(
        &self,
        _request: Request<Streaming<WriteRequest>>,
    ) -> Result<Response<WriteResponse>, Status> {
        Err(Status::unimplemented("fake"))
    }

    async fn query_write_status(
        &self,
        _request: Request<QueryWriteStatusRequest>,
    ) -> Result<Response<QueryWriteStatusResponse>, Status> {
        Err(Status::unimplemented("fake"))
    }
}

async fn fake_grpc_server_endpoint() -> Endpoint {
    let listener = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = listener.local_addr().unwrap().port();
    background_spawn!("connection_manager_test_server", async move {
        Server::builder()
            .add_service(ByteStreamServer::new(FakeByteStream))
            .serve_with_incoming(listener)
            .await
            .unwrap();
    });
    Endpoint::from_shared(format!("http://127.0.0.1:{port}")).unwrap()
}

/// Identity jitter so retry timing stays predictable in tests.
fn no_jitter() -> Arc<dyn Fn(Duration) -> Duration + Send + Sync> {
    Arc::new(|d| d)
}

#[nativelink_test]
async fn permits_released_on_drop_no_leak() -> Result<(), Error> {
    const MAX_CONCURRENT: usize = 2;
    const ITERATIONS: usize = 100;

    let endpoint = fake_grpc_server_endpoint().await;
    let cm = ConnectionManager::new(
        vec![endpoint],
        /* connections_per_endpoint = */ MAX_CONCURRENT,
        MAX_CONCURRENT,
        Retry::default(),
        no_jitter(),
    );

    for i in 0..ITERATIONS {
        let c1 = timeout(Duration::from_secs(5), cm.connection(format!("iter-{i}-a")))
            .await
            .unwrap_or_else(|_| panic!("iter {i}: first acquire blocked >5s — permit leak"))?;
        let c2 = timeout(Duration::from_secs(5), cm.connection(format!("iter-{i}-b")))
            .await
            .unwrap_or_else(|_| panic!("iter {i}: second acquire blocked >5s — permit leak"))?;
        drop(c1);
        drop(c2);
    }

    Ok(())
}

#[nativelink_test]
async fn aborted_caller_future_does_not_leak_permits() -> Result<(), Error> {
    const MAX_CONCURRENT: usize = 2;

    let endpoint = fake_grpc_server_endpoint().await;
    let cm = Arc::new(ConnectionManager::new(
        vec![endpoint],
        /* connections_per_endpoint = */ MAX_CONCURRENT,
        MAX_CONCURRENT,
        Retry::default(),
        no_jitter(),
    ));

    let mut handles = Vec::new();
    for i in 0..(MAX_CONCURRENT * 5) {
        let cm = Arc::clone(&cm);
        handles.push(tokio::spawn(async move {
            // Bind to `_conn` (not `_`) so the Connection lives until
            // task abort; bare `let _ = ...` would drop it immediately
            // and defeat the test.
            let _conn = cm.connection(format!("aborted-{i}")).await;
            futures::future::pending::<()>().await;
        }));
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    for h in handles {
        h.abort();
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let c1 = timeout(Duration::from_secs(5), cm.connection("post-abort-a".into()))
        .await
        .expect("post-abort acquire 1 blocked >5s — permit leak")?;
    let c2 = timeout(Duration::from_secs(5), cm.connection("post-abort-b".into()))
        .await
        .expect("post-abort acquire 2 blocked >5s — permit leak")?;
    drop(c1);
    drop(c2);
    Ok(())
}

#[nativelink_test]
async fn extra_request_above_max_blocks_until_a_release() -> Result<(), Error> {
    const MAX_CONCURRENT: usize = 2;

    let endpoint = fake_grpc_server_endpoint().await;
    let cm = Arc::new(ConnectionManager::new(
        vec![endpoint],
        MAX_CONCURRENT + 1,
        MAX_CONCURRENT,
        Retry::default(),
        no_jitter(),
    ));

    let c1 = cm.connection("hold-1".into()).await?;
    let c2 = cm.connection("hold-2".into()).await?;

    // Third request must be queued — racing it against a short timeout
    // proves it doesn't resolve while permits are exhausted.
    let cm_for_third = Arc::clone(&cm);
    let third = tokio::spawn(async move { cm_for_third.connection("queued-3".into()).await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        third.is_finished(),
        false,
        "third connection resolved while permits were exhausted",
    );

    // Drop one held permit; the queued request should now resolve.
    drop(c1);
    let c3 = timeout(Duration::from_secs(5), third)
        .await
        .expect("queued request did not resolve within 5s of permit release")
        .unwrap()?;

    drop(c2);
    drop(c3);
    Ok(())
}

/// With a wait timeout, a request made while no connection can open fails
/// `Unavailable` once the timeout passes; without one it keeps waiting. Once
/// the upstream is listening, both get a connection.
#[nativelink_test]
async fn wait_timeout_bounds_the_wait_while_no_connection_opens() -> Result<(), Error> {
    const WAIT: Duration = Duration::from_secs(1);
    // A port nothing listens on, until the server below takes it.
    let port = std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port();
    let endpoint = Endpoint::from_shared(format!("http://127.0.0.1:{port}")).unwrap();
    let manager = |wait_timeout| {
        Arc::new(
            ConnectionManager::new(vec![endpoint.clone()], 1, 0, Retry::default(), no_jitter())
                .with_wait_timeout(wait_timeout),
        )
    };
    let bounded = manager(WAIT);
    let unbounded = manager(Duration::ZERO);

    let started = std::time::Instant::now();
    let err = timeout(
        Duration::from_secs(10),
        bounded.connection("bounded".into()),
    )
    .await
    .expect("a bounded request waited past its timeout")
    .unwrap_err();
    assert_eq!(err.code, Code::Unavailable, "{err:?}");
    assert!(started.elapsed() >= WAIT, "{:?}", started.elapsed());

    let waiting = {
        let unbounded = unbounded.clone();
        background_spawn!("unbounded_request", async move {
            unbounded.connection("unbounded".into()).await
        })
    };
    tokio::time::sleep(WAIT * 2).await;
    assert!(!waiting.is_finished(), "an unbounded request gave up");

    let listener = TcpIncoming::bind(format!("127.0.0.1:{port}").parse().unwrap()).unwrap();
    background_spawn!("returning_server", async move {
        Server::builder()
            .add_service(ByteStreamServer::new(FakeByteStream))
            .serve_with_incoming(listener)
            .await
            .unwrap();
    });
    timeout(Duration::from_secs(10), waiting)
        .await
        .expect("the waiting request did not get a connection")
        .unwrap()?;
    timeout(Duration::from_secs(10), bounded.connection("after".into()))
        .await
        .expect("a request after the upstream returned did not get a connection")?;
    Ok(())
}

/// A connection whose call failed is not handed to the request made right
/// after: the manager hears of the failure first, drops the connection and
/// opens another. Here the upstream is gone, so that request waits for a
/// connection that cannot open instead of getting the dead one. The order
/// the two messages are read in was a coin toss, so this tries several
/// times.
#[nativelink_test]
async fn a_failed_connection_is_not_handed_to_the_next_request() -> Result<(), Error> {
    for attempt in 0..8 {
        // Takes the connection and never answers, until told to go away.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let (close_tx, close_rx) = tokio::sync::oneshot::channel::<()>();
        background_spawn!("silent_upstream", async move {
            let accepted = listener.accept().await;
            drop(close_rx.await);
            drop((listener, accepted));
        });
        let endpoint = Endpoint::from_shared(format!("http://127.0.0.1:{port}")).unwrap();
        let manager = ConnectionManager::new(vec![endpoint], 1, 0, Retry::default(), no_jitter());

        {
            let mut client = ByteStreamClient::new(manager.connection("first".into()).await?);
            let call = client.query_write_status(QueryWriteStatusRequest::default());
            tokio::pin!(call);
            assert!(
                timeout(Duration::from_millis(100), &mut call)
                    .await
                    .is_err(),
                "attempt {attempt}: the silent upstream answered"
            );
            close_tx.send(()).unwrap();
            assert!(call.await.is_err(), "attempt {attempt}: the call survived");
        }

        // Handed the dead connection, it would return at once.
        let next = timeout(
            Duration::from_millis(300),
            manager.connection("next".into()),
        )
        .await;
        assert!(
            !matches!(next, Ok(Ok(_))),
            "attempt {attempt}: handed the failed connection"
        );
    }
    Ok(())
}

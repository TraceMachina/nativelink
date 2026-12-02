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

//! What tells the scheduler a worker is alive does not wait on the threads
//! that run its actions, or on a file.

use core::pin::Pin;
use core::sync::atomic::Ordering;
use core::time::Duration;
use std::collections::HashMap;
use std::sync::mpsc::{RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::ThreadId;
use std::time::{Instant, SystemTime};

// The harness is shared with the connection tests, which use all of it.
#[allow(dead_code, reason = "this file uses part of the shared harness")]
mod utils {
    pub(crate) mod local_worker_test_utils;
    pub(crate) mod mock_running_actions_manager;
}

use futures::{Stream, StreamExt, stream};
use hyper::body::Frame;
use nativelink_config::cas_server::{EndpointConfig, LocalWorkerConfig};
use nativelink_error::{Code, Error, make_err, make_input_err};
use nativelink_macro::nativelink_test;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::update_for_worker::Update;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::worker_api_server::{
    WorkerApi, WorkerApiServer,
};
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    ConnectionResult, StartExecute, UpdateForScheduler, UpdateForWorker, WorkerLoad,
    update_for_scheduler,
};
use nativelink_util::action_messages::{ActionInfo, ActionUniqueKey, ActionUniqueQualifier};
use nativelink_util::common::DigestInfo;
use nativelink_util::digest_hasher::DigestHasherFunc;
use nativelink_util::common::encode_stream_proto;
use nativelink_util::shutdown_guard::ShutdownGuard;
use nativelink_util::{background_spawn, spawn};
use nativelink_worker::liveness::LivenessRuntime;
use nativelink_worker::local_worker::{LocalWorker, connect_to_scheduler};
use pretty_assertions::assert_eq;
use tonic::transport::Server;
use tonic::transport::server::TcpIncoming;
use tonic::{Request, Response, Status, Streaming};
use utils::local_worker_test_utils::{
    TestContext, setup_grpc_stream, setup_local_worker_customized,
};
use utils::mock_running_actions_manager::{MockRunningAction, MockRunningActionsManager};

/// A worker configuration whose keepalive period is `period`.
fn config_with_keepalive_every(period: Duration) -> LocalWorkerConfig {
    LocalWorkerConfig {
        platform_properties: HashMap::new(),
        worker_api_endpoint: EndpointConfig {
            // A keepalive goes out every half of the endpoint timeout.
            timeout: Some(period.as_secs_f32() * 2.0),
            ..Default::default()
        },
        ..Default::default()
    }
}

/// Answers the worker's registration, after which its keepalives start.
/// Returns the scheduler's end of the stream, which must be kept.
async fn register(
    test_context: &mut TestContext,
) -> Result<tokio::sync::mpsc::Sender<Frame<bytes::Bytes>>, Error> {
    let streaming_response = test_context.maybe_streaming_response.take().unwrap();
    test_context
        .client
        .expect_connect_worker(Ok(streaming_response))
        .await;
    let tx_stream = test_context.maybe_tx_stream.take().unwrap();
    tx_stream
        .send(Frame::data(
            encode_stream_proto(&UpdateForWorker {
                update: Some(Update::ConnectionResult(ConnectionResult {
                    worker_id: "foobar".to_string(),
                    dispatch_ack: false,
                    memory_property: String::new(),
                    adopts: false,
                    adoption_window_s: 0,
                    silence_timeout_s: 0,
                    disk_property: String::new(),
                })),
            })
            .unwrap(),
        ))
        .await
        .map_err(|e| make_input_err!("Could not send : {:?}", e))?;
    Ok(tx_stream)
}

/// The disk the worker's guard would give its next action rides on every
/// keepalive beside its free memory; the scheduler vetoes on that figure.
/// The upload backlog rides with them.
#[nativelink_test(start_paused = true)]
async fn the_keepalive_carries_the_guards_disk_figure() -> Result<(), Error> {
    let mut test_context = setup_local_worker_customized(
        config_with_keepalive_every(Duration::from_secs(1)),
        |worker| worker.with_free_memory_fn(Arc::new(|| Some(4242))),
    )
    .await;
    *test_context.actions_manager.free_disk_kb.lock().unwrap() = Some(1_234_567);
    *test_context
        .actions_manager
        .upload_backlog_bytes
        .lock()
        .unwrap() = Some(7_654_321);
    let client = test_context.client.clone();
    client.keep_alives_succeed.store(true, Ordering::Release);
    let _tx_stream = register(&mut test_context).await?;
    while client.keep_alive_requests.lock().unwrap().is_empty() {
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(
        client.keep_alive_requests.lock().unwrap()[0].load,
        Some(WorkerLoad {
            free_memory_kb: 4242,
            free_disk_kb: Some(1_234_567),
            upload_backlog_bytes: Some(7_654_321),
        })
    );
    Ok(())
}

/// The worker's free memory is several cgroup file reads. Once the worker is
/// built they never run on the thread that polls the keepalive and the run
/// loop, and a keepalive carries the last figure read instead of reading
/// one. The first is read when the worker is built, as startup work.
#[nativelink_test(start_paused = true)]
async fn free_memory_is_read_off_the_runtime() -> Result<(), Error> {
    // This test's runtime has one thread, this one.
    let runtime_thread = std::thread::current().id();
    let read_on: Arc<Mutex<Vec<ThreadId>>> = Arc::default();
    let reads = read_on.clone();
    let mut test_context = setup_local_worker_customized(
        config_with_keepalive_every(Duration::from_secs(1)),
        move |worker| {
            worker.with_free_memory_fn(Arc::new(move || {
                reads.lock().unwrap().push(std::thread::current().id());
                Some(4242)
            }))
        },
    )
    .await;
    let client = test_context.client.clone();
    client.keep_alives_succeed.store(true, Ordering::Release);
    let _tx_stream = register(&mut test_context).await?;

    while client.keep_alive_requests.lock().unwrap().len() < 3 {
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    for request in client.keep_alive_requests.lock().unwrap().iter() {
        assert_eq!(
            request.load,
            Some(WorkerLoad {
                free_memory_kb: 4242,
                free_disk_kb: None,
                upload_backlog_bytes: None,
            })
        );
    }
    let read_on = read_on.lock().unwrap();
    assert!(read_on.len() > 1, "free memory was refreshed");
    assert!(
        read_on[1..].iter().all(|thread| *thread != runtime_thread),
        "free memory was read on the thread that polls the keepalive"
    );
    Ok(())
}

/// A registration reads nothing: the cgroup and the first free memory
/// figure were read when the worker was built. With the only thread of the
/// blocking pool held, the worker still registers, where it used to wait
/// for that thread.
#[expect(
    clippy::disallowed_methods,
    reason = "the test needs a runtime whose blocking pool it can fill"
)]
#[test]
fn registration_does_not_wait_on_the_blocking_pool() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let blocker = nativelink_util::spawn_blocking!("hold_the_blocking_pool", move || {
            entered_tx.send(()).unwrap();
            let _released = release_rx.recv();
        });
        entered_rx.await.unwrap();

        let mut test_context = setup_local_worker_customized(
            config_with_keepalive_every(Duration::from_secs(1)),
            |worker| worker,
        )
        .await;
        let streaming_response = test_context.maybe_streaming_response.take().unwrap();
        let registered = tokio::time::timeout(
            Duration::from_secs(10),
            test_context
                .client
                .expect_connect_worker(Ok(streaming_response)),
        )
        .await;
        release_tx.send(()).unwrap();
        blocker.await.unwrap();
        assert!(
            registered.is_ok(),
            "the registration waited for the blocking pool"
        );
    });
}

/// The keepalive has a runtime of its own. With the one thread of the
/// worker's runtime held, as an action's blocking work or a busy pool
/// would hold it, keepalives still start exactly one period apart: nothing
/// a keepalive needs is done by the runtime that runs the actions.
#[nativelink_test]
async fn the_keepalive_keeps_its_grid_while_the_main_runtime_is_blocked() -> Result<(), Error> {
    const PERIOD: Duration = Duration::from_secs(1);
    const KEEPALIVES: u32 = 12;

    // The keepalive's runtime on its own thread, with a clock that steps
    // from timer to timer, so the grid is exact and the test does not wait.
    #[expect(
        clippy::disallowed_methods,
        reason = "the test builds the paused runtime the keepalive runs on"
    )]
    let paused = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    let liveness = LivenessRuntime::on_its_own_thread(paused)?;
    let mut test_context =
        setup_local_worker_customized(config_with_keepalive_every(PERIOD), move |worker| {
            worker
                .with_liveness_runtime(liveness)
                .with_free_memory_fn(Arc::new(|| None))
        })
        .await;
    let client = test_context.client.clone();
    client.keep_alives_succeed.store(true, Ordering::Release);
    let _tx_stream = register(&mut test_context).await?;

    // Registration is the run loop's work, so this runtime runs until the
    // keepalive has been started.
    let give_up = Instant::now() + Duration::from_secs(30);
    while client.keep_alive_starts.lock().unwrap().is_empty() {
        assert!(Instant::now() < give_up, "no keepalive was ever sent");
        tokio::task::yield_now().await;
    }
    // From here this thread, the only one the worker's runtime has, does
    // not go back to it.
    while client.keep_alive_starts.lock().unwrap().len() < KEEPALIVES as usize {
        assert!(
            Instant::now() < give_up,
            "keepalives stopped while the worker's runtime was blocked"
        );
        std::thread::yield_now();
    }

    let starts = client.keep_alive_starts.lock().unwrap().clone();
    let since_first: Vec<Duration> = starts[..KEEPALIVES as usize]
        .iter()
        .map(|start| *start - starts[0])
        .collect();
    let grid: Vec<Duration> = (0..KEEPALIVES).map(|nth| PERIOD * nth).collect();
    assert_eq!(since_first, grid);
    Ok(())
}

/// A runtime that is stuck, not busy, does not stay registered: with the
/// worker's runtime held past the stall bound, keepalives stop, so the
/// scheduler evicts the worker and requeues what it holds; once the
/// runtime runs again they resume.
#[nativelink_test]
async fn keepalives_stop_while_the_main_runtime_is_stuck_past_the_bound() -> Result<(), Error> {
    const PERIOD: Duration = Duration::from_secs(1);

    #[expect(
        clippy::disallowed_methods,
        reason = "the test builds the paused runtime the keepalive runs on"
    )]
    let paused = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    let liveness = LivenessRuntime::on_its_own_thread(paused)?;
    // The free memory reader runs once a second on the keepalive's clock,
    // which makes it the test's view of that clock.
    let seconds = Arc::new(core::sync::atomic::AtomicU64::new(0));
    let ticks = seconds.clone();
    let mut test_context =
        setup_local_worker_customized(config_with_keepalive_every(PERIOD), move |worker| {
            worker
                .with_liveness_runtime(liveness)
                .with_free_memory_fn(Arc::new(move || {
                    ticks.fetch_add(1, Ordering::Relaxed);
                    None
                }))
        })
        .await;
    let client = test_context.client.clone();
    client.keep_alives_succeed.store(true, Ordering::Release);
    let _tx_stream = register(&mut test_context).await?;

    let give_up = Instant::now() + Duration::from_secs(30);
    while client.keep_alive_starts.lock().unwrap().is_empty() {
        assert!(Instant::now() < give_up, "no keepalive was ever sent");
        tokio::task::yield_now().await;
    }
    // This thread, the only one the worker's runtime has, is held while the
    // keepalive's clock runs well past the bound.
    let bound = nativelink_worker::liveness::MAIN_RUNTIME_STALL_BOUND;
    let held_from = seconds.load(Ordering::Relaxed);
    while seconds.load(Ordering::Relaxed) < held_from + bound.as_secs() + 30 {
        assert!(
            Instant::now() < give_up,
            "the keepalive's clock did not run"
        );
        std::thread::yield_now();
    }
    let starts = client.keep_alive_starts.lock().unwrap().clone();
    let kept_up_for = *starts.last().unwrap() - starts[0];
    assert!(
        kept_up_for <= bound + PERIOD,
        "keepalives went on for {kept_up_for:?} with the runtime stuck"
    );
    assert!(
        kept_up_for + PERIOD * 5 >= bound,
        "keepalives stopped after {kept_up_for:?}, before the bound"
    );

    // Released, the runtime moves its counter and the keepalives resume.
    let stopped_at = starts.len();
    while client.keep_alive_starts.lock().unwrap().len() == stopped_at {
        assert!(Instant::now() < give_up, "keepalives did not resume");
        tokio::task::yield_now().await;
    }
    Ok(())
}

/// A worker whose runtime is stuck keeps nothing for a scheduler to adopt.
/// Past the stall bound it tells the scheduler it is leaving, so what it
/// holds is requeued at once rather than held for an adoption window, and
/// when its runtime runs again it stops what it ran rather than keep it
/// across the loss that follows.
#[nativelink_test]
async fn a_stuck_worker_gives_up_what_it_would_have_kept() -> Result<(), Error> {
    #[expect(
        clippy::disallowed_methods,
        reason = "the test builds the paused runtime the keepalive runs on"
    )]
    let paused = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    let liveness = LivenessRuntime::on_its_own_thread(paused)?;
    let seconds = Arc::new(core::sync::atomic::AtomicU64::new(0));
    let ticks = seconds.clone();
    let test_context = setup_local_worker_customized(
        config_with_keepalive_every(Duration::from_secs(1)),
        move |worker| {
            worker
                .with_liveness_runtime(liveness)
                .with_free_memory_fn(Arc::new(move || {
                    ticks.fetch_add(1, Ordering::Relaxed);
                    None
                }))
        },
    )
    .await;
    let client = test_context.client.clone();
    client.keep_alives_succeed.store(true, Ordering::Release);

    // An adopting scheduler, and one action held.
    let request = client.take_connect_worker().await;
    let (tx, response) = setup_grpc_stream();
    client.answer_connect_worker(Ok(response));
    let send = |update: Update| {
        let tx = tx.clone();
        async move {
            tx.send(Frame::data(
                encode_stream_proto(&UpdateForWorker {
                    update: Some(update),
                })
                .unwrap(),
            ))
            .await
            .map_err(|e| make_input_err!("Could not send : {:?}", e))
        }
    };
    send(Update::ConnectionResult(ConnectionResult {
        worker_id: request.worker_id.clone(),
        dispatch_ack: false,
        memory_property: String::new(),
        adopts: true,
        adoption_window_s: 60,
        silence_timeout_s: 0,
        disk_property: String::new(),
    }))
    .await?;
    let action_info = ActionInfo {
        command_digest: DigestInfo::new([1u8; 32], 10),
        input_root_digest: DigestInfo::new([2u8; 32], 10),
        timeout: Duration::from_secs(1),
        platform_properties: HashMap::new(),
        priority: 0,
        load_timestamp: SystemTime::UNIX_EPOCH,
        insert_timestamp: SystemTime::UNIX_EPOCH,
        unique_qualifier: ActionUniqueQualifier::Uncacheable(ActionUniqueKey {
            execution_scope: None,
            instance_name: "foo".to_string(),
            digest_function: DigestHasherFunc::Sha256,
            digest: DigestInfo::new([3u8; 32], 10),
        }),
    };
    send(Update::StartAction(StartExecute {
        execute_request: Some((&action_info).into()),
        operation_id: "held".to_string(),
        ..Default::default()
    }))
    .await?;
    test_context
        .actions_manager
        .expect_create_and_add_action(Ok(Arc::new(MockRunningAction::new())))
        .await;

    let give_up = Instant::now() + Duration::from_secs(30);
    while client.keep_alive_starts.lock().unwrap().is_empty() {
        assert!(Instant::now() < give_up, "no keepalive was ever sent");
        tokio::task::yield_now().await;
    }
    // Held past the bound, counted from now: the keepalive's clock may
    // have run ahead while this runtime was busy registering.
    let bound = nativelink_worker::liveness::MAIN_RUNTIME_STALL_BOUND;
    let held_from = seconds.load(Ordering::Relaxed);
    while seconds.load(Ordering::Relaxed) < held_from + bound.as_secs() + 10 {
        assert!(
            Instant::now() < give_up,
            "the keepalive's clock did not run"
        );
        std::thread::yield_now();
    }
    assert_eq!(client.going_away_count.load(Ordering::Relaxed), 1);
    assert!(
        !client.going_away_drain.load(Ordering::Relaxed),
        "a stuck worker leaves; it does not drain"
    );

    // The scheduler removes it and its stream ends. Running again, the
    // worker stops what it ran and holds nothing on its next connection.
    drop(tx);
    tokio::time::timeout(
        Duration::from_secs(10),
        test_context.actions_manager.expect_kill_all(),
    )
    .await
    .map_err(|_| make_input_err!("What the stuck worker ran was kept"))?;
    let again = client.take_connect_worker().await;
    assert_eq!(
        again.running_operations.map(|held| held.operation_ids),
        Some(Vec::new())
    );
    Ok(())
}

/// A scheduler's worker API that answers a registration and reports every
/// keepalive it receives.
struct CountingScheduler {
    keepalives: std::sync::mpsc::Sender<()>,
}

#[tonic::async_trait]
impl WorkerApi for CountingScheduler {
    type ConnectWorkerStream =
        Pin<Box<dyn Stream<Item = Result<UpdateForWorker, Status>> + Send + 'static>>;

    async fn connect_worker(
        &self,
        request: Request<Streaming<UpdateForScheduler>>,
    ) -> Result<Response<Self::ConnectWorkerStream>, Status> {
        let mut updates = request.into_inner();
        let keepalives = self.keepalives.clone();
        background_spawn!("counting_scheduler_reader", async move {
            while let Some(Ok(update)) = updates.next().await {
                if matches!(
                    update.update,
                    Some(update_for_scheduler::Update::KeepAliveRequest(_))
                ) && keepalives.send(()).is_err()
                {
                    return;
                }
            }
        });
        let registered = UpdateForWorker {
            update: Some(Update::ConnectionResult(ConnectionResult {
                worker_id: "counted".to_string(),
                dispatch_ack: false,
                memory_property: String::new(),
                adopts: false,
                adoption_window_s: 0,
                silence_timeout_s: 0,
                disk_property: String::new(),
            })),
        };
        // The registration's answer, then an open stream.
        Ok(Response::new(Box::pin(
            stream::once(async move { Ok(registered) }).chain(stream::pending()),
        )))
    }
}

/// The same over a real connection: the scheduler's side keeps receiving
/// keepalives while the worker's runtime is held. The tasks that write the
/// connection run with the keepalive, not with the actions, or the message
/// would wait in the worker for a thread that is busy.
#[nativelink_test]
async fn keepalives_reach_the_scheduler_while_the_main_runtime_is_blocked() -> Result<(), Error> {
    // The scheduler, on a thread and runtime of its own.
    let scheduler_runtime = LivenessRuntime::dedicated()?;
    let (keepalive_tx, keepalive_rx) = std::sync::mpsc::channel();
    let (port_tx, port_rx) = tokio::sync::oneshot::channel();
    let _scheduler = scheduler_runtime.spawn("counting_scheduler", async move {
        let listener = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        port_tx.send(listener.local_addr().unwrap().port()).unwrap();
        Server::builder()
            .add_service(WorkerApiServer::new(CountingScheduler {
                keepalives: keepalive_tx,
            }))
            .serve_with_incoming(listener)
            .await
            .unwrap();
    });
    let port = port_rx
        .await
        .map_err(|_| make_input_err!("The scheduler did not start"))?;

    let config = Arc::new(LocalWorkerConfig {
        worker_api_endpoint: EndpointConfig {
            uri: format!("grpc://127.0.0.1:{port}"),
            // A keepalive every 100 ms.
            timeout: Some(0.2),
            ..Default::default()
        },
        ..Default::default()
    });
    let worker = {
        let config = config.clone();
        LocalWorker::new_with_connection_factory_and_actions_manager(
            config.clone(),
            Arc::new(MockRunningActionsManager::new()),
            Box::new(move || {
                let config = config.clone();
                Box::pin(async move { connect_to_scheduler(&config).await })
            }),
            Box::new(|_| Box::pin(tokio::task::yield_now())),
        )
        .with_observed_capacity(None)
        .with_free_memory_fn(Arc::new(|| None))
        .with_liveness_runtime(LivenessRuntime::dedicated()?)
    };
    let (_shutdown_tx, shutdown_rx) = tokio::sync::broadcast::channel::<ShutdownGuard>(1);
    let _worker = spawn!("worker_under_test", worker.run(shutdown_rx));

    // Registration is the run loop's work, so this runtime runs until the
    // first keepalive has arrived.
    let give_up = Instant::now() + Duration::from_secs(30);
    loop {
        match keepalive_rx.try_recv() {
            Ok(()) => break,
            Err(TryRecvError::Empty) => {
                assert!(Instant::now() < give_up, "no keepalive ever arrived");
                tokio::task::yield_now().await;
            }
            Err(TryRecvError::Disconnected) => {
                return Err(make_input_err!("The scheduler went away"));
            }
        }
    }
    // From here this thread, the only one the worker's runtime has, is
    // held; three more keepalives arrive all the same.
    for nth in 1..=3 {
        match keepalive_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(()) => {}
            Err(RecvTimeoutError::Timeout) => {
                return Err(make_err!(
                    Code::DeadlineExceeded,
                    "keepalive {nth} did not arrive while the worker's runtime was blocked"
                ));
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err(make_input_err!("The scheduler went away"));
            }
        }
    }
    Ok(())
}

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

//! An action past `max_action_executing_timeout_s` on a worker that is alive
//! and still runs it: it is not queued again until that worker no longer
//! does, so two copies never run at once.

use core::time::Duration;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use mock_instant::thread_local::MockClock;
use nativelink_config::schedulers::SimpleSpec;
use nativelink_error::{Code, Error, make_err};
use nativelink_macro::nativelink_test;
use nativelink_proto::com::github::trace_machina::nativelink::events::{
    OriginEvent, event, response_event,
};
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    ActionAttemptEnded, AttemptEndReason, UpdateForWorker, update_for_worker,
};
use nativelink_scheduler::api_worker_scheduler::AVOID_FALLBACK_AFTER;
use nativelink_scheduler::liveness::Due;
use nativelink_scheduler::simple_scheduler::SimpleScheduler;
use nativelink_scheduler::worker::Worker;
use nativelink_scheduler::worker_scheduler::WorkerScheduler;
use nativelink_util::action_messages::{
    ActionInfo, ActionResult, ActionStage, OperationId, WorkerId,
};
use nativelink_util::common::DigestInfo;
use nativelink_util::operation_state_manager::{
    ActionStateResult, ClientStateManager, UpdateOperationType,
};
use nativelink_util::platform_properties::PlatformProperties;
use tokio::sync::mpsc;
use utils::scheduler_utils::{
    Backend, BackendScheduler, make_base_action_info, scheduler_on, scheduler_with_events_on,
};

mod utils {
    pub(crate) mod scheduler_utils;
}

const NOW_TIME: u64 = 10_000;
const CEILING_S: u64 = 60;
const WORKER_TIMEOUT_S: u64 = 10;
const UNACKNOWLEDGED_KILL_TIMEOUT_S: u64 = 60;
/// Real time a step may take before the test calls it stuck.
const STUCK: Duration = Duration::from_secs(10);

/// Only the executing sweep, run by hand, retires an action.
fn spec() -> SimpleSpec {
    SimpleSpec {
        max_action_executing_timeout_s: CEILING_S,
        worker_timeout_s: WORKER_TIMEOUT_S,
        unacknowledged_kill_timeout_s: UNACKNOWLEDGED_KILL_TIMEOUT_S,
        client_action_timeout_s: 100_000,
        retain_completed_for_s: 100_000,
        executing_sweep_interval_s: -1,
        fallback_match_interval_s: -1,
        ..SimpleSpec::default()
    }
}

fn now_s() -> u64 {
    MockClock::time().as_secs()
}

async fn add_worker(
    scheduler: &SimpleScheduler,
    name: &str,
    max_inflight_tasks: u64,
) -> Result<(WorkerId, mpsc::Receiver<UpdateForWorker>), Error> {
    let (worker_id, _to_worker, rx) =
        add_worker_with_sender(scheduler, name, max_inflight_tasks).await?;
    Ok((worker_id, rx))
}

/// `add_worker`, with a sender onto the worker's own channel.
async fn add_worker_with_sender(
    scheduler: &SimpleScheduler,
    name: &str,
    max_inflight_tasks: u64,
) -> Result<
    (
        WorkerId,
        mpsc::Sender<UpdateForWorker>,
        mpsc::Receiver<UpdateForWorker>,
    ),
    Error,
> {
    let worker_id = WorkerId(name.to_string());
    let (tx, mut rx) = mpsc::channel(16);
    scheduler
        .add_worker(Worker::new(
            worker_id.clone(),
            PlatformProperties::default(),
            tx.clone(),
            now_s(),
            max_inflight_tasks,
        ))
        .await?;
    assert!(matches!(
        rx.recv().await.and_then(|update| update.update),
        Some(update_for_worker::Update::ConnectionResult(_))
    ));
    Ok((worker_id, tx, rx))
}

/// Lets `seconds` pass with every worker in `workers` heartbeating and the
/// timer wheel firing what comes due.
async fn pass_with_keepalives(
    scheduler: &SimpleScheduler,
    workers: &[&WorkerId],
    seconds: u64,
) -> Result<(), Error> {
    for _ in 0..seconds {
        MockClock::advance(Duration::from_secs(1));
        for worker_id in workers {
            scheduler
                .worker_keep_alive_received(worker_id, now_s(), None)
                .await?;
        }
        scheduler.fire_liveness_for_test().await;
    }
    Ok(())
}

/// What the worker has been sent since it was last asked: the operations
/// it was told to start, and those it was told to kill.
fn sent(rx: &mut mpsc::Receiver<UpdateForWorker>) -> (Vec<String>, Vec<String>) {
    let (mut started, mut killed) = (Vec::new(), Vec::new());
    while let Ok(update) = rx.try_recv() {
        match update.update {
            Some(update_for_worker::Update::StartAction(start)) => {
                started.push(start.operation_id);
            }
            Some(update_for_worker::Update::KillOperationRequest(kill)) => {
                killed.push(kill.operation_id);
            }
            _ => {}
        }
    }
    (started, killed)
}

/// Queues an action and has `worker` take it; returns its listener and
/// operation id.
async fn running_on(
    scheduler: &SimpleScheduler,
    rx: &mut mpsc::Receiver<UpdateForWorker>,
) -> Result<(Box<dyn ActionStateResult>, String), Error> {
    // What an action that states no timeout arrives with.
    running_on_with_timeout(scheduler, rx, Duration::MAX).await
}

/// As `running_on`, for an action that states `timeout`.
async fn running_on_with_timeout(
    scheduler: &SimpleScheduler,
    rx: &mut mpsc::Receiver<UpdateForWorker>,
    timeout: Duration,
) -> Result<(Box<dyn ActionStateResult>, String), Error> {
    let base = make_base_action_info(
        UNIX_EPOCH + MockClock::time(),
        DigestInfo::new([7u8; 32], 512),
    );
    let listener = scheduler
        .add_action(
            OperationId::default(),
            Arc::new(ActionInfo {
                timeout,
                ..(*base).clone()
            }),
        )
        .await?;
    scheduler.do_try_match_for_test().await?;
    // The matcher's own pass may be the one that places it.
    let update = tokio::time::timeout(STUCK, rx.recv())
        .await
        .expect("the action reached the worker")
        .and_then(|update| update.update);
    let Some(update_for_worker::Update::StartAction(start)) = update else {
        panic!("expected a StartAction, got {update:?}");
    };
    Ok((listener, start.operation_id))
}

/// The action outlives the ceiling on a live worker with a slot to spare.
/// The sweep tells the worker to stop it and sends it nowhere; only once
/// the worker has answered the kill does the next sweep queue it again,
/// and the same worker is told to start it once more.
#[nativelink_test]
async fn the_worker_is_told_to_stop_an_action_past_the_ceiling_before_it_runs_again()
-> Result<(), Error> {
    for backend in Backend::ALL {
        let case = format!("{backend:?}");
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let BackendScheduler {
            scheduler,
            fake_redis: _fake_redis,
            ..
        } = scheduler_on(backend, &spec()).await?;
        let (worker_id, mut rx) = add_worker(&scheduler, "worker", 2).await?;
        let (listener, operation_id) = running_on(&scheduler, &mut rx).await?;

        pass_with_keepalives(&scheduler, &[&worker_id], CEILING_S + 1).await?;
        scheduler.sweep_executing_actions_for_test().await;
        scheduler.do_try_match_for_test().await?;
        tokio::task::yield_now().await;
        assert_eq!(
            sent(&mut rx),
            (vec![], vec![operation_id.clone()]),
            "{case}: told to stop it, and not sent it again"
        );

        // The worker answers the kill with the action's error: queued again
        // at once, no sweep needed. A retry prefers a worker it did not fail
        // on, and with none it waits AVOID_FALLBACK_AFTER for this one.
        scheduler
            .update_action(
                &worker_id,
                &OperationId::from(operation_id.as_str()),
                UpdateOperationType::UpdateWithError(make_err!(Code::Aborted, "killed")),
            )
            .await?;
        assert_eq!(
            listener.as_state().await?.0.stage,
            ActionStage::Queued,
            "{case}: queued again once stopped"
        );
        scheduler.do_try_match_for_test().await?;
        tokio::task::yield_now().await;
        assert_eq!(sent(&mut rx), (vec![], vec![]), "{case}");

        pass_with_keepalives(
            &scheduler,
            &[&worker_id],
            AVOID_FALLBACK_AFTER.as_secs() + 1,
        )
        .await?;
        scheduler.do_try_match_for_test().await?;
        tokio::task::yield_now().await;
        assert_eq!(sent(&mut rx), (vec![operation_id], vec![]), "{case}");
    }
    Ok(())
}

/// A result that lands as the kill arrives is the attempt's outcome: the
/// action completes with it and does not run again.
#[nativelink_test]
async fn a_result_racing_the_ceiling_kill_completes_the_action() -> Result<(), Error> {
    for backend in Backend::ALL {
        let case = format!("{backend:?}");
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let BackendScheduler {
            scheduler,
            fake_redis: _fake_redis,
            ..
        } = scheduler_on(backend, &spec()).await?;
        let (worker_id, mut rx) = add_worker(&scheduler, "worker", 2).await?;
        let (listener, operation_id) = running_on(&scheduler, &mut rx).await?;

        pass_with_keepalives(&scheduler, &[&worker_id], CEILING_S + 1).await?;
        scheduler.sweep_executing_actions_for_test().await;
        assert_eq!(
            sent(&mut rx),
            (vec![], vec![operation_id.clone()]),
            "{case}"
        );

        scheduler
            .update_action(
                &worker_id,
                &OperationId::from(operation_id.as_str()),
                UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(
                    ActionResult::default(),
                )),
            )
            .await?;
        assert_eq!(
            listener.as_state().await?.0.stage,
            ActionStage::Completed(ActionResult::default()),
            "{case}: completed with the result"
        );

        pass_with_keepalives(
            &scheduler,
            &[&worker_id],
            AVOID_FALLBACK_AFTER.as_secs() + 1,
        )
        .await?;
        scheduler.sweep_executing_actions_for_test().await;
        scheduler.do_try_match_for_test().await?;
        tokio::task::yield_now().await;
        assert_eq!(sent(&mut rx), (vec![], vec![]), "{case}: not run again");
    }
    Ok(())
}

/// A worker that never answers the kill is removed once the kill has gone
/// unanswered for `unacknowledged_kill_timeout_s`. Only then is the action
/// queued again, here for the other worker, which was free all along.
#[nativelink_test]
async fn an_action_past_the_ceiling_whose_kill_goes_unanswered_runs_elsewhere_once_the_worker_goes()
-> Result<(), Error> {
    for backend in Backend::ALL {
        let case = format!("{backend:?}");
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let BackendScheduler {
            scheduler,
            fake_redis: _fake_redis,
            ..
        } = scheduler_on(backend, &spec()).await?;
        let (wedged, mut wedged_rx) = add_worker(&scheduler, "wedged", 1).await?;
        let (_listener, operation_id) = running_on(&scheduler, &mut wedged_rx).await?;
        let (free, mut free_rx) = add_worker(&scheduler, "free", 1).await?;

        pass_with_keepalives(&scheduler, &[&wedged, &free], CEILING_S + 1).await?;
        scheduler.sweep_executing_actions_for_test().await;
        scheduler.do_try_match_for_test().await?;
        tokio::task::yield_now().await;
        assert_eq!(sent(&mut wedged_rx), (vec![], vec![operation_id.clone()]));
        assert_eq!(sent(&mut free_rx), (vec![], vec![]), "{case}: not yet");

        // Still alive, never answering.
        pass_with_keepalives(&scheduler, &[&wedged, &free], UNACKNOWLEDGED_KILL_TIMEOUT_S).await?;
        scheduler.sweep_executing_actions_for_test().await;
        scheduler.do_try_match_for_test().await?;
        tokio::task::yield_now().await;
        assert_eq!(
            sent(&mut free_rx),
            (vec![], vec![]),
            "{case}: not while it may run"
        );

        pass_with_keepalives(&scheduler, &[&wedged, &free], 1).await?;
        scheduler.remove_timedout_workers(now_s()).await?;
        scheduler.do_try_match_for_test().await?;
        tokio::task::yield_now().await;
        assert_eq!(
            sent(&mut free_rx),
            (vec![operation_id], vec![]),
            "{case}: queued again once the worker is gone"
        );
    }
    Ok(())
}

/// Lets `seconds` pass second by second, with the worker heartbeating, the
/// timer wheel firing what came due, and a pass after each.
async fn wait_with_wheel(
    scheduler: &SimpleScheduler,
    worker_id: &WorkerId,
    seconds: u64,
) -> Result<(), Error> {
    for _ in 0..seconds {
        pass_with_keepalives(scheduler, &[worker_id], 1).await?;
        scheduler.fire_liveness_for_test().await;
        scheduler.do_try_match_for_test().await?;
        tokio::task::yield_now().await;
    }
    Ok(())
}

/// With the executing sweep off and no client waiting on the action, the
/// timer wheel does what the sweep would: past the ceiling it tells the live
/// worker to stop the action and sends it nowhere, and once the worker has
/// stopped it, queues it again.
#[nativelink_test]
async fn with_the_sweep_off_and_no_client_waiting_the_wheel_stops_the_worker_before_the_action_runs_again()
-> Result<(), Error> {
    for backend in Backend::ALL {
        let case = format!("{backend:?}");
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let BackendScheduler {
            scheduler,
            fake_redis: _fake_redis,
            ..
        } = scheduler_on(backend, &spec()).await?;
        let (worker_id, mut rx) = add_worker(&scheduler, "worker", 2).await?;
        // Kept, so the action stays; nothing waits on it.
        let (_listener, operation_id) = running_on(&scheduler, &mut rx).await?;

        wait_with_wheel(&scheduler, &worker_id, 2 * CEILING_S).await?;
        assert_eq!(
            sent(&mut rx),
            (vec![], vec![operation_id.clone()]),
            "{case}: told to stop it, once, and not sent it again"
        );

        scheduler
            .update_action(
                &worker_id,
                &OperationId::from(operation_id.as_str()),
                UpdateOperationType::UpdateWithError(make_err!(Code::Aborted, "killed")),
            )
            .await?;
        wait_with_wheel(&scheduler, &worker_id, AVOID_FALLBACK_AFTER.as_secs() + 1).await?;
        assert_eq!(
            sent(&mut rx),
            (vec![operation_id], vec![]),
            "{case}: queued again once stopped"
        );
    }
    Ok(())
}

/// An action that states a timeout longer than the ceiling is held to that
/// timeout and its grace, not cut at the ceiling.
#[nativelink_test]
async fn the_ceiling_never_cuts_an_actions_own_timeout() -> Result<(), Error> {
    for backend in Backend::ALL {
        let case = format!("{backend:?}");
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let BackendScheduler {
            scheduler,
            fake_redis: _fake_redis,
            ..
        } = scheduler_on(backend, &spec()).await?;
        let (worker_id, mut rx) = add_worker(&scheduler, "worker", 2).await?;
        let (_listener, operation_id) =
            running_on_with_timeout(&scheduler, &mut rx, Duration::from_secs(2 * CEILING_S))
                .await?;

        wait_with_wheel(&scheduler, &worker_id, 2 * CEILING_S).await?;
        assert_eq!(
            sent(&mut rx),
            (vec![], vec![]),
            "{case}: within its own timeout"
        );

        wait_with_wheel(&scheduler, &worker_id, WORKER_TIMEOUT_S + 2).await?;
        assert_eq!(
            sent(&mut rx),
            (vec![], vec![operation_id]),
            "{case}: told to stop it past its timeout and grace"
        );
    }
    Ok(())
}

/// The executing sweep counts a judgement as the wheel's miss only when
/// the wheel holds no current turn for it: after the wheel has stopped the
/// action, the sweep finding it again counts nothing; with the wheel's key
/// gone, it counts one.
#[nativelink_test]
async fn the_sweep_counts_only_what_the_wheel_missed() -> Result<(), Error> {
    for backend in Backend::ALL {
        let case = format!("{backend:?}");
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let BackendScheduler {
            scheduler,
            fake_redis: _fake_redis,
            ..
        } = scheduler_on(backend, &spec()).await?;
        let (worker_id, mut rx) = add_worker(&scheduler, "worker", 2).await?;
        let (_listener, operation_id) = running_on(&scheduler, &mut rx).await?;
        let wheel = scheduler.liveness_for_test();

        wait_with_wheel(&scheduler, &worker_id, CEILING_S + 3).await?;
        scheduler.sweep_executing_actions_for_test().await;
        assert_eq!(wheel.backstops(), 0, "{case}: the wheel had it");

        wheel.disarm(&Due::Ceiling(OperationId::from(operation_id.as_str())));
        scheduler.sweep_executing_actions_for_test().await;
        assert_eq!(wheel.backstops(), 1, "{case}: the wheel had lost it");
    }
    Ok(())
}

/// The attempts the scheduler has published as ended since last asked.
fn attempts_ended(rx: &mut mpsc::Receiver<OriginEvent>) -> Vec<ActionAttemptEnded> {
    let mut ended = Vec::new();
    while let Ok(origin_event) = rx.try_recv() {
        if let Some(event::Event::Response(response)) =
            origin_event.event.and_then(|event| event.event)
            && let Some(response_event::Event::ActionAttemptEnded(attempt)) = response.event
        {
            ended.push(attempt);
        }
    }
    ended
}

fn assert_ceiling_timeout(case: &str, ended: &[ActionAttemptEnded]) {
    let [attempt] = ended else {
        panic!("{case}: one attempt ended, got {ended:?}");
    };
    assert_eq!(
        attempt.reason,
        i32::from(AttemptEndReason::Timeout),
        "{case}"
    );
    assert!(
        attempt.detail.starts_with("Operation timed out"),
        "{case}: {}",
        attempt.detail
    );
}

/// An attempt the worker stops past the ceiling ends as a timeout, as the
/// requeue it stands for did. Once the action has no attempts left, the
/// client's error names the ceiling, not only the worker's kill.
#[nativelink_test]
async fn an_answered_ceiling_kill_ends_its_attempt_as_a_timeout() -> Result<(), Error> {
    for backend in Backend::ALL {
        let case = format!("{backend:?}");
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let (events_tx, mut events) = mpsc::channel(64);
        let BackendScheduler {
            scheduler,
            fake_redis: _fake_redis,
            ..
        } = scheduler_with_events_on(
            backend,
            &SimpleSpec {
                max_job_retries: 1,
                ..spec()
            },
            Some(events_tx),
        )
        .await?;
        let (worker_id, mut rx) = add_worker(&scheduler, "worker", 2).await?;
        let (listener, operation_id) = running_on(&scheduler, &mut rx).await?;
        for round in 1..=2 {
            pass_with_keepalives(&scheduler, &[&worker_id], CEILING_S + 1).await?;
            scheduler.sweep_executing_actions_for_test().await;
            assert_eq!(
                sent(&mut rx),
                (vec![], vec![operation_id.clone()]),
                "{case}"
            );
            drop(attempts_ended(&mut events));
            scheduler
                .update_action(
                    &worker_id,
                    &OperationId::from(operation_id.as_str()),
                    UpdateOperationType::UpdateWithError(make_err!(Code::Aborted, "killed")),
                )
                .await?;
            assert_ceiling_timeout(&case, &attempts_ended(&mut events));
            if round == 1 {
                pass_with_keepalives(
                    &scheduler,
                    &[&worker_id],
                    AVOID_FALLBACK_AFTER.as_secs() + 1,
                )
                .await?;
                scheduler.do_try_match_for_test().await?;
                tokio::task::yield_now().await;
                assert_eq!(
                    sent(&mut rx),
                    (vec![operation_id.clone()], vec![]),
                    "{case}"
                );
            }
        }
        let stage = listener.as_state().await?.0.stage.clone();
        let ActionStage::Completed(result) = &stage else {
            panic!("{case}: not failed: {stage:?}");
        };
        let message = result
            .error
            .as_ref()
            .map(Error::message_string)
            .unwrap_or_default();
        assert!(
            message.contains("timed out after 60 seconds"),
            "{case}: {message}"
        );
    }
    Ok(())
}

/// An attempt whose kill goes unanswered ends as a timeout too, when the
/// worker is removed for it.
#[nativelink_test]
async fn an_unanswered_ceiling_kill_ends_its_attempt_as_a_timeout() -> Result<(), Error> {
    for backend in Backend::ALL {
        let case = format!("{backend:?}");
        MockClock::set_time(Duration::from_secs(NOW_TIME));
        let (events_tx, mut events) = mpsc::channel(64);
        let BackendScheduler {
            scheduler,
            fake_redis: _fake_redis,
            ..
        } = scheduler_with_events_on(backend, &spec(), Some(events_tx)).await?;
        let (wedged, mut rx) = add_worker(&scheduler, "wedged", 1).await?;
        let (_listener, operation_id) = running_on(&scheduler, &mut rx).await?;
        pass_with_keepalives(&scheduler, &[&wedged], CEILING_S + 1).await?;
        scheduler.sweep_executing_actions_for_test().await;
        assert_eq!(sent(&mut rx), (vec![], vec![operation_id]), "{case}");
        drop(attempts_ended(&mut events));

        pass_with_keepalives(&scheduler, &[&wedged], UNACKNOWLEDGED_KILL_TIMEOUT_S + 1).await?;
        scheduler.remove_timedout_workers(now_s()).await?;
        assert_ceiling_timeout(&case, &attempts_ended(&mut events));
    }
    Ok(())
}

/// A ceiling kill the worker's full channel deferred is not outstanding:
/// what ends the attempt before the next kill is sent is reported as
/// itself, an error as the worker's error and a loss as a lost worker,
/// not as the ceiling's timeout.
#[nativelink_test]
async fn an_attempt_whose_ceiling_kill_was_deferred_ends_as_what_ended_it() -> Result<(), Error> {
    for backend in Backend::ALL {
        for lost in [false, true] {
            let case = format!("{backend:?}, lost: {lost}");
            MockClock::set_time(Duration::from_secs(NOW_TIME));
            let (events_tx, mut events) = mpsc::channel(64);
            let BackendScheduler {
                scheduler,
                fake_redis: _fake_redis,
                ..
            } = scheduler_with_events_on(backend, &spec(), Some(events_tx)).await?;
            let (worker_id, to_worker, mut rx) =
                add_worker_with_sender(&scheduler, "worker", 1).await?;
            let (_listener, operation_id) = running_on(&scheduler, &mut rx).await?;
            pass_with_keepalives(&scheduler, &[&worker_id], CEILING_S - 1).await?;

            // The worker is behind: its channel takes no kill.
            while to_worker.try_send(UpdateForWorker::default()).is_ok() {}
            pass_with_keepalives(&scheduler, &[&worker_id], 2).await?;
            scheduler.sweep_executing_actions_for_test().await;
            while rx.try_recv().is_ok() {}
            drop(attempts_ended(&mut events));

            let (reason, detail) = if lost {
                MockClock::advance(Duration::from_secs(WORKER_TIMEOUT_S + 1));
                scheduler.remove_timedout_workers(now_s()).await?;
                (
                    AttemptEndReason::WorkerLost,
                    "timed out, removing from pool",
                )
            } else {
                scheduler
                    .update_action(
                        &worker_id,
                        &OperationId::from(operation_id.as_str()),
                        UpdateOperationType::UpdateWithError(make_err!(
                            Code::Internal,
                            "the command failed"
                        )),
                    )
                    .await?;
                (AttemptEndReason::WorkerError, "the command failed")
            };
            let ended = attempts_ended(&mut events);
            let [attempt] = ended.as_slice() else {
                panic!("{case}: one attempt ended, got {ended:?}");
            };
            assert_eq!(attempt.reason, i32::from(reason), "{case}: {attempt:?}");
            assert!(
                attempt.detail.contains(detail),
                "{case}: {}",
                attempt.detail
            );
            assert!(
                !attempt.detail.contains("no update from its worker"),
                "{case}: {}",
                attempt.detail
            );
        }
    }
    Ok(())
}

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

use core::time::Duration;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use mock_instant::thread_local::MockClock;
use nativelink_config::schedulers::{PropertyType, SimpleSpec};
use nativelink_error::{Code, Error, ResultExt, make_err};
use nativelink_macro::nativelink_test;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    ActionResourceUsage, Reservation, ResourceOutcome, UpdateForWorker, WorkerLoad,
    update_for_worker,
};
use nativelink_scheduler::simple_scheduler::SimpleScheduler;
use nativelink_scheduler::worker::Worker;
use nativelink_scheduler::worker_scheduler::WorkerScheduler;
use nativelink_util::action_messages::{ActionResult, ActionStage, OperationId, WorkerId};
use nativelink_util::common::DigestInfo;
use nativelink_util::operation_state_manager::{
    ActionStateResult, ClientStateManager, UpdateOperationType,
};
use nativelink_util::platform_properties::{PlatformProperties, PlatformPropertyValue};
use pretty_assertions::assert_eq;
use tokio::sync::mpsc;
use utils::scheduler_utils::{Backend, BackendScheduler, make_base_action_info, scheduler_on};

mod utils {
    pub(crate) mod scheduler_utils;
}

const NOW_TIME: u64 = 10000;
const GIB: u64 = 1 << 20;
/// Each worker advertises this much disk.
const WORKER_KB: u64 = 100 * GIB;

/// The client listeners of the queued actions, kept so that dropping one
/// does not drop its action.
type Listeners = Vec<Box<dyn ActionStateResult>>;

async fn make_scheduler_on(backend: Backend) -> Result<BackendScheduler, Error> {
    make_scheduler_with(backend, |_| {}).await
}

async fn make_scheduler_with(
    backend: Backend,
    edit: impl FnOnce(&mut SimpleSpec),
) -> Result<BackendScheduler, Error> {
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let mut spec = SimpleSpec {
        supported_platform_properties: Some(HashMap::from([(
            "disk_kb".to_string(),
            PropertyType::Minimum,
        )])),
        live_disk_veto: Some("disk_kb".to_string()),
        client_action_timeout_s: 100_000,
        retain_completed_for_s: 100_000,
        ..SimpleSpec::default()
    };
    edit(&mut spec);
    scheduler_on(backend, &spec).await
}

async fn add_worker(
    scheduler: &SimpleScheduler,
    name: &str,
) -> Result<mpsc::Receiver<UpdateForWorker>, Error> {
    add_worker_with(
        scheduler,
        name,
        HashMap::from([(
            "disk_kb".to_string(),
            PlatformPropertyValue::Minimum(WORKER_KB),
        )]),
    )
    .await
}

async fn add_worker_with(
    scheduler: &SimpleScheduler,
    name: &str,
    properties: HashMap<String, PlatformPropertyValue>,
) -> Result<mpsc::Receiver<UpdateForWorker>, Error> {
    let (tx, mut rx) = mpsc::channel(64);
    let worker = Worker::new(
        WorkerId(name.to_string()),
        PlatformProperties::new(properties),
        tx,
        NOW_TIME,
        /* max_inflight_tasks */ 8,
    );
    scheduler
        .add_worker(worker)
        .await
        .err_tip(|| "Failed to add worker")?;
    tokio::task::yield_now().await;
    let first = rx.try_recv().expect("worker got no connection result");
    let Some(update_for_worker::Update::ConnectionResult(connection_result)) = first.update else {
        panic!("the first message is the connection result");
    };
    assert_eq!(connection_result.disk_property, "disk_kb");
    Ok(rx)
}

async fn report_disk(scheduler: &SimpleScheduler, worker: &str, free_kb: u64) -> Result<(), Error> {
    scheduler
        .worker_keep_alive_received(
            &WorkerId(worker.to_string()),
            NOW_TIME + 1,
            Some(WorkerLoad {
                free_memory_kb: 1 << 30,
                free_disk_kb: Some(free_kb),
                upload_backlog_bytes: None,
            }),
        )
        .await?;
    tokio::task::yield_now().await;
    Ok(())
}

async fn add_action(
    scheduler: &SimpleScheduler,
    listeners: &mut Listeners,
    digest_byte: u8,
    disk_kb: Option<u64>,
) -> Result<(), Error> {
    let mut action_info = make_base_action_info(
        UNIX_EPOCH + MockClock::time(),
        DigestInfo::new([digest_byte; 32], 512),
    );
    Arc::make_mut(&mut action_info).platform_properties = disk_kb
        .map(|kb| HashMap::from([("disk_kb".to_string(), kb.to_string())]))
        .unwrap_or_default();
    listeners.push(
        scheduler
            .add_action(OperationId::default(), action_info)
            .await?,
    );
    settle(scheduler).await
}

/// Lets matching run to the end on either backend.
async fn settle(scheduler: &SimpleScheduler) -> Result<(), Error> {
    for _ in 0..10 {
        scheduler.do_try_match_for_test().await?;
        tokio::task::yield_now().await;
    }
    Ok(())
}

/// The dispatches a worker received since last asked: operation id and the
/// disk each reserved.
fn dispatches(rx: &mut mpsc::Receiver<UpdateForWorker>) -> Vec<(String, Option<u64>)> {
    let mut seen = Vec::new();
    while let Ok(msg) = rx.try_recv() {
        seen.extend(started(msg));
    }
    seen
}

/// The operation id and the disk reserved, of a message that starts one.
fn started(msg: UpdateForWorker) -> Option<(String, Option<u64>)> {
    let Some(update_for_worker::Update::StartAction(start)) = msg.update else {
        return None;
    };
    let disk_kb = start.platform.as_ref().and_then(|platform| {
        platform
            .properties
            .iter()
            .find(|p| p.name == "disk_kb")
            .and_then(|p| p.value.parse().ok())
    });
    Some((start.operation_id, disk_kb))
}

/// The dispatches a worker receives, waiting for the first: on the journaled
/// backend a pass, a background one too, tells its worker only once its
/// batch has landed.
async fn next_dispatches(rx: &mut mpsc::Receiver<UpdateForWorker>) -> Vec<(String, Option<u64>)> {
    let mut seen = dispatches(rx);
    let wait = tokio::time::timeout(Duration::from_secs(5), async {
        while seen.is_empty() {
            let Some(msg) = rx.recv().await else {
                return;
            };
            seen.extend(started(msg));
        }
    });
    drop(wait.await);
    seen.extend(dispatches(rx));
    seen
}

/// Two busy workers with the same advertisement; one reports little disk
/// free. An action reserving more than that goes to the other.
#[nativelink_test]
async fn a_worker_short_of_disk_is_skipped() -> Result<(), Error> {
    for backend in Backend::ALL {
        let on = make_scheduler_on(backend).await?;
        let scheduler = on.scheduler.as_ref();
        let mut listeners = Listeners::new();
        let mut full = add_worker(scheduler, "full").await?;
        let mut roomy = add_worker(scheduler, "roomy").await?;
        add_action(scheduler, &mut listeners, 1, Some(GIB)).await?;
        add_action(scheduler, &mut listeners, 2, Some(GIB)).await?;
        assert_eq!(
            (dispatches(&mut full).len(), dispatches(&mut roomy).len()),
            (1, 1),
            "{backend:?}: one each, so both are busy"
        );
        report_disk(scheduler, "full", 2 * GIB).await?;
        report_disk(scheduler, "roomy", 50 * GIB).await?;
        add_action(scheduler, &mut listeners, 3, Some(5 * GIB)).await?;
        assert_eq!(
            (dispatches(&mut full).len(), dispatches(&mut roomy).len()),
            (0, 1),
            "{backend:?}: the worker reporting 2 GiB free must not get 5"
        );
    }
    Ok(())
}

/// A burst between keepalives is not all sent on one figure: what was sent
/// since the report counts against it until the next report.
#[nativelink_test]
async fn dispatches_between_keepalives_are_subtracted() -> Result<(), Error> {
    for backend in Backend::ALL {
        let on = make_scheduler_on(backend).await?;
        let scheduler = on.scheduler.as_ref();
        let mut listeners = Listeners::new();
        let mut worker = add_worker(scheduler, "worker").await?;
        add_action(scheduler, &mut listeners, 1, Some(GIB)).await?;
        report_disk(scheduler, "worker", 10 * GIB).await?;
        add_action(scheduler, &mut listeners, 2, Some(6 * GIB)).await?;
        add_action(scheduler, &mut listeners, 3, Some(6 * GIB)).await?;
        assert_eq!(
            dispatches(&mut worker).len(),
            2,
            "{backend:?}: the first and one 6 GiB action; the second would be 12 of 10"
        );
        // The next report counts what was sent; the space is still there.
        report_disk(scheduler, "worker", 10 * GIB).await?;
        settle(scheduler).await?;
        assert_eq!(dispatches(&mut worker).len(), 1, "{backend:?}");
    }
    Ok(())
}

/// Below the floor no action goes to a worker, idle or not, reserved or
/// not.
#[nativelink_test]
async fn a_full_worker_gets_no_unreserved_action() -> Result<(), Error> {
    for backend in Backend::ALL {
        let on = make_scheduler_on(backend).await?;
        let scheduler = on.scheduler.as_ref();
        let mut listeners = Listeners::new();
        let mut full = add_worker(scheduler, "full").await?;
        let mut roomy = add_worker(scheduler, "roomy").await?;
        report_disk(scheduler, "full", GIB / 2).await?;
        report_disk(scheduler, "roomy", 50 * GIB).await?;
        add_action(scheduler, &mut listeners, 1, None).await?;
        add_action(scheduler, &mut listeners, 2, None).await?;
        assert_eq!(
            (dispatches(&mut full).len(), dispatches(&mut roomy).len()),
            (0, 2),
            "{backend:?}"
        );
    }
    Ok(())
}

/// An action reserving more than a worker reports free still reaches it
/// while it is idle, since an idle worker admits alone and its report may
/// never reach the reservation; a busy one is skipped.
#[nativelink_test]
async fn a_large_action_reaches_an_idle_worker() -> Result<(), Error> {
    for backend in Backend::ALL {
        let on = make_scheduler_on(backend).await?;
        let scheduler = on.scheduler.as_ref();
        let mut listeners = Listeners::new();
        let mut worker = add_worker(scheduler, "worker").await?;
        report_disk(scheduler, "worker", 60 * GIB).await?;
        add_action(scheduler, &mut listeners, 1, Some(90 * GIB)).await?;
        assert_eq!(dispatches(&mut worker).len(), 1, "{backend:?}: idle");
        report_disk(scheduler, "worker", 5 * GIB).await?;
        add_action(scheduler, &mut listeners, 2, Some(9 * GIB)).await?;
        assert_eq!(dispatches(&mut worker).len(), 0, "{backend:?}: busy");
    }
    Ok(())
}

/// A result the worker says it ended for disk pressure goes back to the
/// queue reserving what the action wrote, not to the client.
#[nativelink_test]
async fn a_disk_pressure_kill_is_requeued_reserving_what_it_wrote() -> Result<(), Error> {
    for backend in Backend::ALL {
        let on = make_scheduler_on(backend).await?;
        let scheduler = on.scheduler.as_ref();
        let mut listeners = Listeners::new();
        let mut worker = add_worker(scheduler, "worker").await?;
        report_disk(scheduler, "worker", 50 * GIB).await?;
        add_action(scheduler, &mut listeners, 1, Some(GIB)).await?;
        let sent = dispatches(&mut worker);
        assert_eq!(sent.len(), 1, "{backend:?}");
        let (operation_id, reserved_kb) = sent[0].clone();
        assert_eq!(reserved_kb, Some(GIB));
        let worker_id = WorkerId("worker".to_string());
        let operation_id = OperationId::from(operation_id.as_str());
        on.worker_scheduler
            .record_action_resource_usage(
                &worker_id,
                &operation_id,
                ActionResourceUsage {
                    peak_disk_kb: 3 * GIB,
                    sampled: true,
                    outcome: ResourceOutcome::KilledDiskPressure.into(),
                    enforced: true,
                    reserved: Some(Reservation {
                        disk_kb: GIB,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await?;
        on.worker_scheduler
            .update_action(
                &worker_id,
                &operation_id,
                UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(ActionResult {
                    exit_code: 9,
                    error: Some(make_err!(
                        Code::ResourceExhausted,
                        "Action was killed to keep the worker within its disk limit"
                    )),
                    ..ActionResult::default()
                })),
            )
            .await?;
        tokio::task::yield_now().await;
        report_disk(scheduler, "worker", 50 * GIB).await?;
        settle(scheduler).await?;
        let again = next_dispatches(&mut worker).await;
        assert_eq!(again.len(), 1, "{backend:?}: requeued and sent again");
        assert_eq!(
            again[0].1,
            Some(3 * GIB),
            "{backend:?}: reserving what it wrote"
        );
    }
    Ok(())
}

/// What a worker sends when its disk account ended the action for disk
/// pressure: the usage report naming it, then the result.
async fn report_disk_pressure_kill(
    on: &BackendScheduler,
    operation_id: &str,
    reserved_kb: u64,
    peak_kb: u64,
) -> Result<(), Error> {
    let worker_id = WorkerId("worker".to_string());
    let operation_id = OperationId::from(operation_id);
    on.worker_scheduler
        .record_action_resource_usage(
            &worker_id,
            &operation_id,
            ActionResourceUsage {
                peak_disk_kb: peak_kb,
                sampled: true,
                outcome: ResourceOutcome::KilledDiskPressure.into(),
                enforced: true,
                reserved: Some(Reservation {
                    disk_kb: reserved_kb,
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await?;
    on.worker_scheduler
        .update_action(
            &worker_id,
            &operation_id,
            UpdateOperationType::UpdateWithActionStage(ActionStage::Completed(ActionResult {
                exit_code: 9,
                error: Some(make_err!(
                    Code::ResourceExhausted,
                    "Action was killed to keep the worker within its disk limit"
                )),
                ..ActionResult::default()
            })),
        )
        .await?;
    tokio::task::yield_now().await;
    Ok(())
}

/// The action's result, which must come without waiting on a worker.
async fn completion(listener: &mut Box<dyn ActionStateResult>) -> ActionResult {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (state, _) = listener.changed().await.expect("state stream open");
            if let ActionStage::Completed(result) = &state.stage {
                return result.clone();
            }
        }
    })
    .await
    .expect("the action completed")
}

/// No worker advertises disk, so a reservation would match none: the
/// action goes back as it was rather than becoming unsatisfiable.
#[nativelink_test]
async fn a_disk_pressure_kill_with_no_disk_advertised_goes_back_untried() -> Result<(), Error> {
    for backend in Backend::ALL {
        let on = make_scheduler_on(backend).await?;
        let scheduler = on.scheduler.as_ref();
        let mut listeners = Listeners::new();
        let mut worker = add_worker_with(scheduler, "worker", HashMap::new()).await?;
        report_disk(scheduler, "worker", 50 * GIB).await?;
        add_action(scheduler, &mut listeners, 1, None).await?;
        let sent = dispatches(&mut worker);
        assert_eq!(sent.len(), 1, "{backend:?}");
        report_disk_pressure_kill(&on, &sent[0].0, 0, 3 * GIB).await?;
        report_disk(scheduler, "worker", 50 * GIB).await?;
        settle(scheduler).await?;
        let again = next_dispatches(&mut worker).await;
        assert_eq!(again.len(), 1, "{backend:?}: requeued and sent again");
        assert_eq!(again[0].1, None, "{backend:?}: with no reservation added");
    }
    Ok(())
}

/// An action that wrote more than the largest worker advertises first runs
/// alone there, reserving that worker's whole advertisement: alone it may
/// use what the caches give up as well. Ended again at that size, it fails
/// at once, naming disk, rather than waiting for a worker that never comes.
#[nativelink_test]
async fn a_disk_pressure_kill_past_the_largest_worker_runs_alone_then_fails_naming_disk()
-> Result<(), Error> {
    let on = make_scheduler_on(Backend::Memory).await?;
    let scheduler = on.scheduler.as_ref();
    let mut listeners = Listeners::new();
    let mut worker = add_worker(scheduler, "worker").await?;
    report_disk(scheduler, "worker", 50 * GIB).await?;
    add_action(scheduler, &mut listeners, 1, Some(GIB)).await?;
    let sent = dispatches(&mut worker);
    report_disk_pressure_kill(&on, &sent[0].0, GIB, 150 * GIB).await?;
    report_disk(scheduler, "worker", 50 * GIB).await?;
    settle(scheduler).await?;
    let alone = dispatches(&mut worker);
    assert_eq!(alone.len(), 1, "requeued once more");
    assert_eq!(
        alone[0].1,
        Some(WORKER_KB),
        "reserving the whole advertisement"
    );
    report_disk_pressure_kill(&on, &alone[0].0, WORKER_KB, 150 * GIB).await?;
    let result = completion(&mut listeners[0]).await;
    let error = result.error.expect("failed");
    assert!(
        error.to_string().contains("whole disk for actions"),
        "{error}"
    );
    Ok(())
}

/// Disk pressure requeues have a budget of their own, whatever memory's
/// is (none here): an action ended for disk pressure every time fails after
/// three requeues, saying so.
#[nativelink_test]
async fn disk_pressure_requeues_have_a_budget_of_their_own() -> Result<(), Error> {
    let on = make_scheduler_on(Backend::Memory).await?;
    let scheduler = on.scheduler.as_ref();
    let mut listeners = Listeners::new();
    let mut worker = add_worker(scheduler, "worker").await?;
    report_disk(scheduler, "worker", 50 * GIB).await?;
    add_action(scheduler, &mut listeners, 1, Some(GIB)).await?;
    let mut reserved_kb = GIB;
    for _ in 0..3 {
        let sent = dispatches(&mut worker);
        assert_eq!(sent.len(), 1);
        report_disk_pressure_kill(&on, &sent[0].0, reserved_kb, reserved_kb + GIB).await?;
        reserved_kb += GIB;
        report_disk(scheduler, "worker", 50 * GIB).await?;
        settle(scheduler).await?;
    }
    let sent = dispatches(&mut worker);
    assert_eq!(sent.len(), 1);
    report_disk_pressure_kill(&on, &sent[0].0, reserved_kb, reserved_kb + GIB).await?;
    let result = completion(&mut listeners[0]).await;
    let error = result.error.expect("failed");
    assert!(
        error
            .to_string()
            .contains("ended for disk pressure 4 times"),
        "{error}"
    );
    Ok(())
}

/// An action reserving the worker's whole advertised disk is not held to
/// the worker's report, which an idle worker's room may never reach; the
/// ledger keeps it alone there.
#[nativelink_test]
async fn an_action_asking_the_whole_advertisement_is_not_held_to_the_report() -> Result<(), Error> {
    for backend in Backend::ALL {
        let on = make_scheduler_on(backend).await?;
        let scheduler = on.scheduler.as_ref();
        let mut listeners = Listeners::new();
        let mut worker = add_worker(scheduler, "worker").await?;
        // Busy with an action that reserved no disk, so the ledger still has
        // the whole advertisement.
        add_action(scheduler, &mut listeners, 1, None).await?;
        assert_eq!(dispatches(&mut worker).len(), 1, "{backend:?}");
        report_disk(scheduler, "worker", 5 * GIB).await?;
        add_action(scheduler, &mut listeners, 2, Some(WORKER_KB)).await?;
        assert_eq!(dispatches(&mut worker).len(), 1, "{backend:?}");
    }
    Ok(())
}

/// A worker that reported too little disk and then reports room again has
/// to wake the matcher itself: with the fallback pass off nothing else
/// would, and the vetoed action would wait for an unrelated event.
#[nativelink_test]
async fn a_disk_report_with_room_again_wakes_the_matcher() -> Result<(), Error> {
    for backend in Backend::ALL {
        let on = make_scheduler_with(backend, |spec| spec.fallback_match_interval_s = 0).await?;
        let scheduler = on.scheduler.as_ref();
        let mut listeners = Listeners::new();
        let mut worker = add_worker(scheduler, "worker").await?;
        add_action(scheduler, &mut listeners, 1, None).await?;
        assert_eq!(dispatches(&mut worker).len(), 1, "{backend:?}");
        report_disk(scheduler, "worker", 2 * GIB).await?;
        add_action(scheduler, &mut listeners, 2, Some(5 * GIB)).await?;
        assert_eq!(dispatches(&mut worker).len(), 0, "{backend:?}: vetoed");
        // The next keepalive has room; nothing else asks for a match.
        report_disk(scheduler, "worker", 50 * GIB).await?;
        let mut sent = Vec::new();
        for _ in 0..50 {
            tokio::task::yield_now().await;
            sent.extend(dispatches(&mut worker));
            if !sent.is_empty() {
                break;
            }
        }
        assert_eq!(sent.len(), 1, "{backend:?}: the report woke the matcher");
    }
    Ok(())
}

/// Where no worker advertises disk the action goes back as it was, but
/// those requeues spend the disk budget too, so an action every worker
/// ends for disk pressure fails rather than running for ever.
#[nativelink_test]
async fn requeues_with_no_disk_advertised_spend_the_disk_budget() -> Result<(), Error> {
    let on = make_scheduler_on(Backend::Memory).await?;
    let scheduler = on.scheduler.as_ref();
    let mut listeners = Listeners::new();
    let mut worker = add_worker_with(scheduler, "worker", HashMap::new()).await?;
    report_disk(scheduler, "worker", 50 * GIB).await?;
    add_action(scheduler, &mut listeners, 1, None).await?;
    for _ in 0..3 {
        let sent = dispatches(&mut worker);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].1, None, "no reservation is added");
        report_disk_pressure_kill(&on, &sent[0].0, 0, 3 * GIB).await?;
        report_disk(scheduler, "worker", 50 * GIB).await?;
        settle(scheduler).await?;
    }
    let sent = dispatches(&mut worker);
    assert_eq!(sent.len(), 1);
    report_disk_pressure_kill(&on, &sent[0].0, 0, 3 * GIB).await?;
    let result = completion(&mut listeners[0]).await;
    let error = result.error.expect("failed");
    assert!(
        error
            .to_string()
            .contains("ended for disk pressure 4 times"),
        "{error}"
    );
    Ok(())
}

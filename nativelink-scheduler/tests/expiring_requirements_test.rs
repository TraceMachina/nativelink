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
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use mock_instant::thread_local::MockClock;
use nativelink_config::schedulers::{ExpiringRequirement, SimpleSpec};
use nativelink_error::{Code, Error, ResultExt};
use nativelink_macro::nativelink_test;
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    StartExecute, UpdateForWorker, update_for_worker,
};
use nativelink_scheduler::admin::queued_demand;
use nativelink_scheduler::default_scheduler_factory::memory_awaited_action_db_factory;
use nativelink_scheduler::simple_scheduler::SimpleScheduler;
use nativelink_scheduler::worker::Worker;
use nativelink_scheduler::worker_scheduler::WorkerScheduler;
use nativelink_util::action_messages::{ActionStage, OperationId, WorkerId};
use nativelink_util::common::DigestInfo;
use nativelink_util::instant_wrapper::MockInstantWrapped;
use nativelink_util::operation_state_manager::{ActionStateResult, ClientStateManager};
use nativelink_util::platform_properties::{PlatformProperties, PlatformPropertyValue};
use pretty_assertions::assert_eq;
use tokio::sync::{Notify, mpsc};
use utils::scheduler_utils::make_base_action_info;

mod utils {
    pub(crate) mod scheduler_utils;
}

const NOW_TIME: u64 = 10_000;
const AFTER_S: u64 = 180;
const ROLE: &str = "pool-role";
const DEDICATED: &str = "persistent-workers";
const GENERAL: &str = "general";

fn spec(value: Option<&str>) -> SimpleSpec {
    SimpleSpec {
        expiring_requirements: vec![ExpiringRequirement {
            name: ROLE.to_string(),
            value: value.map(str::to_string),
            after_s: AFTER_S,
        }],
        // The mock clock moves past the defaults while nothing polls the
        // client, which would otherwise retire the action first.
        client_action_timeout_s: 1_000_000,
        ..SimpleSpec::default()
    }
}

fn make_scheduler(spec: &SimpleSpec) -> Arc<SimpleScheduler> {
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let task_change_notify = Arc::new(Notify::new());
    let (scheduler, _worker_scheduler) = SimpleScheduler::new_with_callback(
        spec,
        memory_awaited_action_db_factory(100_000, &task_change_notify, MockInstantWrapped::default),
        || async move {},
        task_change_notify,
        MockInstantWrapped::default,
        None,
    );
    scheduler
}

async fn add_worker(
    scheduler: &SimpleScheduler,
    name: &str,
    role: &str,
) -> Result<mpsc::Receiver<UpdateForWorker>, Error> {
    add_worker_with(scheduler, name, &[(ROLE, role)]).await
}

async fn add_worker_with(
    scheduler: &SimpleScheduler,
    name: &str,
    properties: &[(&str, &str)],
) -> Result<mpsc::Receiver<UpdateForWorker>, Error> {
    let (tx, mut rx) = mpsc::channel(64);
    let properties = PlatformProperties::new(
        properties
            .iter()
            .map(|(name, value)| {
                (
                    (*name).to_string(),
                    PlatformPropertyValue::Unknown((*value).to_string()),
                )
            })
            .collect(),
    );
    let worker = Worker::new(WorkerId(name.to_string()), properties, tx, NOW_TIME, 1);
    scheduler
        .add_worker(worker)
        .await
        .err_tip(|| "Failed to add worker")?;
    tokio::task::yield_now().await;
    // The connection result.
    rx.recv().await.unwrap();
    Ok(rx)
}

async fn add_action(
    scheduler: &SimpleScheduler,
    seed: u32,
    role: &str,
) -> Result<Box<dyn ActionStateResult>, Error> {
    add_action_with(scheduler, seed, &[(ROLE, role)]).await
}

async fn add_action_with(
    scheduler: &SimpleScheduler,
    seed: u32,
    properties: &[(&str, &str)],
) -> Result<Box<dyn ActionStateResult>, Error> {
    let insert_timestamp = UNIX_EPOCH + MockClock::time();
    let mut hash = [0u8; 32];
    hash[..4].copy_from_slice(&seed.to_le_bytes());
    let mut action_info = make_base_action_info(insert_timestamp, DigestInfo::new(hash, 512));
    Arc::make_mut(&mut action_info).platform_properties = properties
        .iter()
        .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
        .collect();
    let result = scheduler
        .add_action(OperationId::default(), action_info)
        .await;
    tokio::task::yield_now().await;
    result
}

async fn stage_of(action: &dyn ActionStateResult) -> Result<ActionStage, Error> {
    Ok(action.as_state().await?.0.stage.clone())
}

fn started(rx: &mut mpsc::Receiver<UpdateForWorker>) -> Vec<StartExecute> {
    let mut seen = Vec::new();
    while let Ok(msg) = rx.try_recv() {
        if let Some(update_for_worker::Update::StartAction(start)) = msg.update {
            seen.push(start);
        }
    }
    seen
}

#[nativelink_test]
async fn expiry_drops_pair_after_wait() -> Result<(), Error> {
    let scheduler = make_scheduler(&spec(Some(DEDICATED)));
    let mut general = add_worker(&scheduler, "general", GENERAL).await?;
    let action = add_action(&scheduler, 1, DEDICATED).await?;

    scheduler.do_try_match_for_test().await?;
    MockClock::advance(Duration::from_secs(AFTER_S - 1));
    scheduler.do_try_match_for_test().await?;
    assert_eq!(stage_of(action.as_ref()).await?, ActionStage::Queued);
    assert!(started(&mut general).is_empty());

    MockClock::advance(Duration::from_secs(1));
    scheduler.do_try_match_for_test().await?;
    assert_eq!(stage_of(action.as_ref()).await?, ActionStage::Executing);
    assert_eq!(started(&mut general).len(), 1);
    Ok(())
}

/// Only the configured value lapses, so work stamped for the general pool
/// never moves onto the dedicated one, however long it waits.
#[nativelink_test]
async fn general_work_never_on_dedicated_pool() -> Result<(), Error> {
    let scheduler = make_scheduler(&spec(Some(DEDICATED)));
    let mut dedicated = add_worker(&scheduler, "dedicated", DEDICATED).await?;
    let action = add_action(&scheduler, 1, GENERAL).await?;

    scheduler.do_try_match_for_test().await?;
    MockClock::advance(Duration::from_secs(AFTER_S * 10));
    scheduler.do_try_match_for_test().await?;
    assert_eq!(stage_of(action.as_ref()).await?, ActionStage::Queued);
    assert!(started(&mut dedicated).is_empty());
    Ok(())
}

/// Without a value, any value of the property lapses.
#[nativelink_test]
async fn expiry_value_filter() -> Result<(), Error> {
    let scheduler = make_scheduler(&spec(None));
    let mut dedicated = add_worker(&scheduler, "dedicated", DEDICATED).await?;
    let action = add_action(&scheduler, 1, GENERAL).await?;

    scheduler.do_try_match_for_test().await?;
    assert!(started(&mut dedicated).is_empty());
    MockClock::advance(Duration::from_secs(AFTER_S));
    scheduler.do_try_match_for_test().await?;
    assert_eq!(stage_of(action.as_ref()).await?, ActionStage::Executing);
    assert_eq!(started(&mut dedicated).len(), 1);
    Ok(())
}

/// The stored action keeps the property after it lapsed, and so does the
/// demand listing the provisioner reads.
#[nativelink_test]
async fn expiry_does_not_write() -> Result<(), Error> {
    let scheduler = make_scheduler(&spec(Some(DEDICATED)));
    let action = add_action(&scheduler, 1, DEDICATED).await?;
    MockClock::advance(Duration::from_secs(AFTER_S));
    scheduler.do_try_match_for_test().await?;

    let demand = queued_demand(scheduler.as_ref()).await?;
    assert_eq!(demand.len(), 1);
    assert_eq!(
        demand[0].platform_properties.get(ROLE).map(String::as_str),
        Some(DEDICATED)
    );

    let mut general = add_worker(&scheduler, "general", GENERAL).await?;
    scheduler.do_try_match_for_test().await?;
    assert_eq!(started(&mut general).len(), 1);
    let (stored, _) = action.as_action_info().await?;
    assert_eq!(
        stored.platform_properties.get(ROLE).map(String::as_str),
        Some(DEDICATED)
    );
    Ok(())
}

/// One action past its wait and one not, with the same stored properties,
/// in one pass, after a pass that found the strict form waiting for a busy
/// worker: neither the typed-properties cache nor the shape caches may hand
/// one form's verdict to the other.
#[nativelink_test]
async fn expiry_keeps_strict_and_expired_forms_apart() -> Result<(), Error> {
    let scheduler = make_scheduler(&spec(Some(DEDICATED)));
    let mut dedicated = add_worker(&scheduler, "dedicated", DEDICATED).await?;
    let _running = add_action(&scheduler, 1, DEDICATED).await?;
    scheduler.do_try_match_for_test().await?;
    assert_eq!(started(&mut dedicated).len(), 1);

    let mut general = add_worker(&scheduler, "general", GENERAL).await?;
    let older = add_action(&scheduler, 2, DEDICATED).await?;
    scheduler.do_try_match_for_test().await?;
    assert_eq!(stage_of(older.as_ref()).await?, ActionStage::Queued);

    MockClock::advance(Duration::from_secs(AFTER_S));
    let newer = add_action(&scheduler, 3, DEDICATED).await?;
    scheduler.do_try_match_for_test().await?;
    assert_eq!(stage_of(older.as_ref()).await?, ActionStage::Executing);
    assert_eq!(stage_of(newer.as_ref()).await?, ActionStage::Queued);
    assert_eq!(started(&mut general).len(), 1);
    assert!(started(&mut dedicated).is_empty());
    Ok(())
}

/// What the clock reads can step either way. Forward, the requirement
/// lapses early, which only lets the work run sooner. Back, it lapses that
/// much later.
#[nativelink_test]
async fn expiry_follows_clock_steps() -> Result<(), Error> {
    let scheduler = make_scheduler(&spec(Some(DEDICATED)));
    let mut general = add_worker(&scheduler, "general", GENERAL).await?;
    let stepped_back = add_action(&scheduler, 1, DEDICATED).await?;

    MockClock::set_time(Duration::from_secs(NOW_TIME - 600));
    scheduler.do_try_match_for_test().await?;
    MockClock::set_time(Duration::from_secs(NOW_TIME + AFTER_S - 1));
    scheduler.do_try_match_for_test().await?;
    assert_eq!(stage_of(stepped_back.as_ref()).await?, ActionStage::Queued);
    MockClock::set_time(Duration::from_secs(NOW_TIME + AFTER_S));
    scheduler.do_try_match_for_test().await?;
    assert_eq!(
        stage_of(stepped_back.as_ref()).await?,
        ActionStage::Executing
    );
    assert_eq!(started(&mut general).len(), 1);

    let mut second = add_worker(&scheduler, "general-2", GENERAL).await?;
    let stepped_forward = add_action(&scheduler, 2, DEDICATED).await?;
    MockClock::advance(Duration::from_hours(1));
    scheduler.do_try_match_for_test().await?;
    assert_eq!(
        stage_of(stepped_forward.as_ref()).await?,
        ActionStage::Executing
    );
    assert_eq!(started(&mut second).len(), 1);
    Ok(())
}

/// With no dedicated worker, the strict form has no worker that could ever
/// run it, but the action is not failed for that: once the requirement
/// lapses a general worker runs it, even when the unsatisfiable timeout is
/// the shorter of the two.
#[nativelink_test]
async fn no_unsatisfiable_from_stamp() -> Result<(), Error> {
    let scheduler = make_scheduler(&SimpleSpec {
        unsatisfiable_action_timeout_s: 60,
        ..spec(Some(DEDICATED))
    });
    let mut general = add_worker(&scheduler, "general", GENERAL).await?;
    let action = add_action(&scheduler, 1, DEDICATED).await?;

    for _ in 0..(AFTER_S / 30 - 1) {
        scheduler.do_try_match_for_test().await?;
        MockClock::advance(Duration::from_secs(30));
    }
    scheduler.do_try_match_for_test().await?;
    assert_eq!(stage_of(action.as_ref()).await?, ActionStage::Queued);

    MockClock::advance(Duration::from_secs(30));
    scheduler.do_try_match_for_test().await?;
    assert_eq!(stage_of(action.as_ref()).await?, ActionStage::Executing);
    assert_eq!(started(&mut general).len(), 1);
    Ok(())
}

/// The matching task wakes when a requirement lapses rather than waiting
/// for some other event to start a pass.
#[nativelink_test]
async fn matcher_wakes_when_a_requirement_lapses() -> Result<(), Error> {
    let scheduler = make_scheduler(&spec(Some(DEDICATED)));
    let _general = add_worker(&scheduler, "general", GENERAL).await?;
    let _action = add_action(&scheduler, 1, DEDICATED).await?;
    MockClock::advance(Duration::from_secs(30));
    scheduler.do_try_match_for_test().await?;
    assert_eq!(
        scheduler.next_wake_for_test(),
        Some(Duration::from_secs(AFTER_S - 30))
    );
    Ok(())
}

/// A burst queued over a minute against busy pools lapses over a minute
/// too. The matcher wakes for those lapses at most once a second, not once
/// for each action.
#[nativelink_test]
async fn lapse_wakes_are_coalesced() -> Result<(), Error> {
    const ACTIONS: u32 = 5_000;
    const EVERY: Duration = Duration::from_millis(12);
    let scheduler = make_scheduler(&spec(Some(DEDICATED)));
    let _dedicated = add_worker(&scheduler, "dedicated", DEDICATED).await?;
    let _general = add_worker(&scheduler, "general", GENERAL).await?;
    let mut listeners = vec![
        add_action(&scheduler, 1, DEDICATED).await?,
        add_action(&scheduler, 2, GENERAL).await?,
    ];
    scheduler.do_try_match_quietly_for_test().await?;
    let first = MockClock::time();
    for seed in 0..ACTIONS {
        MockClock::advance(EVERY);
        listeners.push(add_action(&scheduler, 10 + seed, DEDICATED).await?);
    }
    let last_lapse = MockClock::time() + Duration::from_secs(AFTER_S);

    MockClock::set_time(first + Duration::from_secs(AFTER_S));
    scheduler.do_try_match_quietly_for_test().await?;
    let mut passes = 0;
    while MockClock::time() < last_lapse && passes <= 200 {
        let wait = scheduler
            .next_wake_for_test()
            .expect("a lapse is still to come");
        MockClock::advance(wait);
        scheduler.do_try_match_quietly_for_test().await?;
        passes += 1;
    }
    assert!(MockClock::time() >= last_lapse);
    assert!(passes <= 61, "{passes} passes for the lapses of one minute");
    assert_eq!(listeners.len(), ACTIONS as usize + 2);
    Ok(())
}

/// With no worker connected a lapse could place nothing, so it sets no
/// wake; a worker connecting starts a pass of its own.
#[nativelink_test]
async fn no_lapse_wake_without_workers() -> Result<(), Error> {
    let scheduler = make_scheduler(&spec(Some(DEDICATED)));
    let _action = add_action(&scheduler, 1, DEDICATED).await?;
    scheduler.do_try_match_for_test().await?;
    assert_eq!(scheduler.next_wake_for_test(), None);
    Ok(())
}

/// An action no worker could run even without the stamp, here for its OS,
/// is judged as if it had no expiring requirement: it fails at the
/// unsatisfiable timeout, and the client hears about the OS, not the stamp.
#[nativelink_test]
async fn unsatisfiable_without_the_stamp_fails_at_once() -> Result<(), Error> {
    let scheduler = make_scheduler(&SimpleSpec {
        unsatisfiable_action_timeout_s: 60,
        ..spec(Some(DEDICATED))
    });
    let _general = add_worker_with(
        &scheduler,
        "general",
        &[(ROLE, GENERAL), ("OSFamily", "Linux")],
    )
    .await?;
    let action =
        add_action_with(&scheduler, 1, &[(ROLE, DEDICATED), ("OSFamily", "Windows")]).await?;

    scheduler.do_try_match_for_test().await?;
    MockClock::advance(Duration::from_mins(1));
    scheduler.do_try_match_for_test().await?;
    let ActionStage::Completed(result) = stage_of(action.as_ref()).await? else {
        panic!("the action should have failed before its stamp lapsed");
    };
    let err = result.error.expect("the action carries an error");
    assert_eq!(err.code, Code::FailedPrecondition);
    let message = err.message_string();
    assert!(
        message.contains("OSFamily") && !message.contains(ROLE),
        "{message}"
    );
    Ok(())
}

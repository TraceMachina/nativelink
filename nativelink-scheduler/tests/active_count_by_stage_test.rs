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

//! The active count of each stage is the number of actions in that stage,
//! and stays so when an action goes because its last client did: whatever
//! stage it was in, and only when the last of its clients has gone.

use core::ops::Bound;
use core::time::Duration;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use futures::StreamExt;
use mock_instant::thread_local::MockClock;
use nativelink_error::Error;
use nativelink_macro::nativelink_test;
use nativelink_scheduler::awaited_action_db::{
    AwaitedActionDb, AwaitedActionSubscriber, SortedAwaitedActionState,
};
use nativelink_scheduler::default_scheduler_factory::memory_awaited_action_db_factory;
use nativelink_util::action_messages::{ActionResult, ActionStage, OperationId};
use nativelink_util::common::DigestInfo;
use nativelink_util::instant_wrapper::MockInstantWrapped;
use opentelemetry::metrics::{
    InstrumentBuilder, InstrumentProvider, Meter, MeterProvider, SyncInstrument, UpDownCounter,
};
use opentelemetry::{InstrumentationScope, KeyValue, global};
use parking_lot::Mutex;
use tokio::sync::Notify;
use utils::scheduler_utils::make_base_action_info;

mod utils {
    pub(crate) mod scheduler_utils;
}

const NOW_TIME: u64 = 10_000;
/// How long a client's entry is kept after it was last heard from.
const RETAIN_S: u64 = 60;

/// The active count by the stage it was recorded for.
type Counts = Arc<Mutex<HashMap<String, i64>>>;

#[derive(Clone)]
struct CountingMeterProvider(Counts);

impl MeterProvider for CountingMeterProvider {
    fn meter_with_scope(&self, _scope: InstrumentationScope) -> Meter {
        Meter::new(Arc::new(self.clone()))
    }
}

impl InstrumentProvider for CountingMeterProvider {
    fn i64_up_down_counter(
        &self,
        builder: InstrumentBuilder<'_, UpDownCounter<i64>>,
    ) -> UpDownCounter<i64> {
        UpDownCounter::new(Arc::new(CountingInstrument {
            counts: self.0.clone(),
            enabled: builder.name == "execution.active.count",
        }))
    }
}

struct CountingInstrument {
    counts: Counts,
    enabled: bool,
}

impl SyncInstrument<i64> for CountingInstrument {
    fn measure(&self, change: i64, attributes: &[KeyValue]) {
        if !self.enabled {
            return;
        }
        for attribute in attributes {
            if attribute.key.as_str() == "execution.stage" {
                *self
                    .counts
                    .lock()
                    .entry(attribute.value.to_string())
                    .or_default() += change;
            }
        }
    }
}

const STAGES: [(&str, SortedAwaitedActionState); 3] = [
    ("queued", SortedAwaitedActionState::Queued),
    ("executing", SortedAwaitedActionState::Executing),
    ("completed", SortedAwaitedActionState::Completed),
];

async fn assert_counts_match(
    case: &str,
    db: &impl AwaitedActionDb,
    counts: &Counts,
) -> Result<(), Error> {
    for (name, state) in STAGES {
        let listed = db
            .get_range_of_actions(state, Bound::Unbounded, Bound::Unbounded, false)
            .await?
            .count()
            .await;
        let counted = counts.lock().get(name).copied().unwrap_or(0);
        assert_eq!(
            counted,
            i64::try_from(listed).unwrap(),
            "{case}: the {name} count against the {name} actions listed"
        );
    }
    Ok(())
}

/// A new client's arrival is what makes the backend drop the entries of
/// clients not heard from for the retention time.
async fn let_stale_clients_go(db: &impl AwaitedActionDb, seed: u8) -> Result<(), Error> {
    drop(
        db.add_action(
            OperationId::default(),
            make_base_action_info(UNIX_EPOCH, DigestInfo::new([seed; 32], 1)),
            Duration::from_mins(1),
        )
        .await?,
    );
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    Ok(())
}

#[nativelink_test]
async fn the_active_count_of_each_stage_follows_the_actions_in_it() -> Result<(), Error> {
    MockClock::set_time(Duration::from_secs(NOW_TIME));
    let counts = Counts::default();
    global::set_meter_provider(CountingMeterProvider(counts.clone()));
    let db =
        memory_awaited_action_db_factory(0, &Arc::new(Notify::new()), MockInstantWrapped::default);

    let mut seed = 0u8;
    for stage in [
        ActionStage::Queued,
        ActionStage::Executing,
        ActionStage::Completed(ActionResult::default()),
    ] {
        for clients in [1, 2] {
            let case = format!("{} with {clients} clients", stage.name());
            seed += 10;
            let action_info = make_base_action_info(UNIX_EPOCH, DigestInfo::new([seed; 32], 512));
            let first = db
                .add_action(
                    OperationId::default(),
                    action_info.clone(),
                    Duration::from_mins(1),
                )
                .await?;
            let mut action = first.borrow().await?;
            let operation_id = action.operation_id().clone();
            // The second client joins half a retention time after the first.
            let second = if clients == 2 {
                MockClock::advance(Duration::from_secs(RETAIN_S / 2));
                Some(
                    db.add_action(OperationId::default(), action_info, Duration::from_mins(1))
                        .await?,
                )
            } else {
                None
            };
            if stage != ActionStage::Queued {
                let mut state = action.state().as_ref().clone();
                state.stage = stage.clone();
                action.worker_set_state(Arc::new(state), UNIX_EPOCH);
                db.update_awaited_action(action).await?;
            }
            assert_counts_match(&case, &db, &counts).await?;

            // Both clients go. The first is forgotten a retention time
            // after it came, which leaves the second.
            drop(first);
            if second.is_some() {
                drop(second);
                MockClock::advance(Duration::from_secs(RETAIN_S / 2 + 1));
                let_stale_clients_go(&db, seed + 1).await?;
                assert!(
                    db.get_by_operation_id(&operation_id).await?.is_some(),
                    "{case}: the action went with a client still on it"
                );
                assert_counts_match(&format!("{case}, one gone"), &db, &counts).await?;
            }
            // The last client is forgotten, and the action goes with it.
            MockClock::advance(Duration::from_secs(RETAIN_S + 1));
            let_stale_clients_go(&db, seed + 2).await?;
            assert!(
                db.get_by_operation_id(&operation_id).await?.is_none(),
                "{case}: the action outlived its last client"
            );
            assert_counts_match(&format!("{case}, all gone"), &db, &counts).await?;
        }
    }
    Ok(())
}

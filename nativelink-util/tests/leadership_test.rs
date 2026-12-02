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

use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;
use std::sync::Arc;

use nativelink_error::{Code, Error, make_err};
use nativelink_macro::nativelink_test;
use nativelink_util::background_spawn;
use nativelink_util::leadership::{
    Leadership, Role, admin_redirect, is_not_leader, not_leader, probe_answer,
};
use pretty_assertions::assert_eq;
use tokio::sync::oneshot;
use tokio::time::Instant;

const GATE: Duration = Duration::from_secs(12);

fn value() -> Arc<str> {
    Arc::from("pod-a-0193 7 10.0.0.5:9090")
}

/// The gate falls on the clock alone: nothing renews it here, and once it
/// has passed no write carries the lease value.
#[nativelink_test(start_paused = true)]
async fn the_gate_closes_at_g_without_the_lease_task_running() -> Result<(), Error> {
    let leadership = Leadership::shared();
    assert_eq!(leadership.token(), None, "closed until the lease is taken");
    let seen = leadership.gate();
    assert!(leadership.extend(&value(), seen, Instant::now() + GATE));
    assert_eq!(leadership.token(), Some(value()));

    tokio::time::advance(GATE.saturating_sub(Duration::from_millis(1))).await;
    assert_eq!(leadership.token(), Some(value()));
    tokio::time::advance(Duration::from_millis(1)).await;
    assert_eq!(leadership.token(), None);
    assert!(!leadership.is_open());
    Ok(())
}

/// A refusal that lands while a renewal is being confirmed closes the gate,
/// and the renewal that read the gate before it cannot open it again.
#[nativelink_test(start_paused = true)]
async fn a_refusal_beats_a_confirming_renewal() -> Result<(), Error> {
    let leadership = Leadership::shared();
    assert!(leadership.extend(&value(), leadership.gate(), Instant::now() + GATE));

    let seen = leadership.gate();
    leadership.refuse();
    assert!(!leadership.extend(&value(), seen, Instant::now() + GATE));
    assert_eq!(leadership.token(), None);
    Ok(())
}

/// A process with no peers leads alone: never closed, and no lease value
/// to carry.
#[nativelink_test(start_paused = true)]
async fn a_process_alone_always_leads() -> Result<(), Error> {
    let leadership = Leadership::alone();
    tokio::time::advance(Duration::from_hours(24)).await;
    assert!(leadership.is_open());
    assert!(leadership.is_leading());
    assert_eq!(leadership.token(), None);
    leadership.refuse();
    assert!(leadership.is_open());
    Ok(())
}

#[nativelink_test]
async fn a_standby_starts_neither_leading_nor_standing_by() -> Result<(), Error> {
    let leadership = Leadership::shared();
    assert_eq!(leadership.role(), Role::Starting);
    let mut roles = leadership.watch_role();
    leadership.set_role(Role::Standby);
    roles
        .changed()
        .await
        .map_err(|err| make_err!(Code::Internal, "{err}"))?;
    assert_eq!(*roles.borrow(), Role::Standby);
    Ok(())
}

#[nativelink_test]
async fn a_not_leader_answer_is_recognised() -> Result<(), Error> {
    let answer = not_leader().append("In ConnectWorker");
    assert_eq!(answer.code, Code::Unavailable);
    assert!(is_not_leader(&answer));
    assert!(!is_not_leader(&make_err!(
        Code::Unavailable,
        "Connection refused"
    )));
    Ok(())
}

/// The probe answers from the roles alone: 503 while starting or stepping
/// down, `standby` when one scheduler stands by, and `leader` otherwise,
/// including for a process whose schedulers share no state.
#[nativelink_test]
async fn the_probe_answers_from_the_roles() -> Result<(), Error> {
    assert_eq!(probe_answer(&[]), (200, "leader"));
    assert_eq!(probe_answer(&[Leadership::alone()]), (200, "leader"));
    let leasing = Leadership::shared();
    assert_eq!(
        probe_answer(core::slice::from_ref(&leasing)),
        (503, "starting")
    );
    leasing.set_role(Role::Standby);
    assert_eq!(
        probe_answer(&[Leadership::alone(), leasing.clone()]),
        (200, "standby")
    );
    leasing.set_role(Role::Leader);
    assert_eq!(probe_answer(&[leasing]), (200, "leader"));
    Ok(())
}

/// A standby sends admin requests to the admin address in the leader's
/// lease value; a leader, a process still starting, or a standby that has
/// not seen an address keeps them.
#[nativelink_test]
async fn a_standby_redirects_admin_requests_to_the_leaders_address() -> Result<(), Error> {
    let standby = Leadership::shared();
    standby.set_role(Role::Standby);
    assert_eq!(admin_redirect(&[Leadership::alone()]), None);
    assert_eq!(admin_redirect(core::slice::from_ref(&standby)), None);
    standby.observe(Some(Arc::from("pod-b/1 3 ")));
    assert_eq!(admin_redirect(core::slice::from_ref(&standby)), None);
    standby.observe(Some(Arc::from("pod-b/1 3 http://10.0.0.7:9091")));
    assert_eq!(
        admin_redirect(core::slice::from_ref(&standby)),
        Some("http://10.0.0.7:9091".to_string())
    );
    standby.set_role(Role::Leader);
    assert_eq!(admin_redirect(core::slice::from_ref(&standby)), None);
    standby.set_role(Role::Starting);
    assert_eq!(admin_redirect(&[standby]), None);
    Ok(())
}

/// Work run while leading starts only on a leader, and a step-down drops it
/// at its next await: what follows that await never runs. A process alone
/// always leads, so its work always finishes.
#[nativelink_test]
async fn work_while_leading_ends_at_a_step_down() -> Result<(), Error> {
    let leadership = Leadership::shared();
    let ran = Arc::new(AtomicUsize::new(0));
    let step = |ran: Arc<AtomicUsize>, go: oneshot::Receiver<()>| async move {
        ran.fetch_add(1, Ordering::AcqRel);
        drop(go.await);
        ran.fetch_add(1, Ordering::AcqRel);
    };

    let (_go, wait) = oneshot::channel();
    assert_eq!(
        leadership.while_leading(step(ran.clone(), wait)).await,
        None
    );
    assert_eq!(
        ran.load(Ordering::Acquire),
        0,
        "a standby ran a leader's work"
    );

    leadership.set_role(Role::Leader);
    let (go, wait) = oneshot::channel();
    let pass = {
        let leadership = leadership.clone();
        let step = step(ran.clone(), wait);
        background_spawn!("pass", async move { leadership.while_leading(step).await })
    };
    while ran.load(Ordering::Acquire) == 0 {
        tokio::task::yield_now().await;
    }
    leadership.set_role(Role::Starting);
    go.send(()).unwrap_or_default();
    assert_eq!(
        pass.await
            .map_err(|err| make_err!(Code::Internal, "{err}"))?,
        None
    );
    assert_eq!(
        ran.load(Ordering::Acquire),
        1,
        "the pass went on after the step-down"
    );

    let (go, wait) = oneshot::channel();
    go.send(()).unwrap_or_default();
    assert_eq!(
        Leadership::alone()
            .while_leading(step(ran.clone(), wait))
            .await,
        Some(())
    );
    assert_eq!(ran.load(Ordering::Acquire), 3);
    Ok(())
}

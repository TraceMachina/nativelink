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

//! A sentinel-mode store through a network cut on a real sentinel set.
//! Skipped unless `NATIVELINK_TEST_REDIS_SENTINEL` names a sentinel URL
//! (with `sentinelServiceName`) and `NATIVELINK_TEST_REDIS_CUT` the cut
//! command of `tests/redis_sentinel/cut.sh`, which says what each cut
//! drops. `tests/redis_sentinel/run.sh` sets both up on Docker. The
//! failovers take real time, so these wait on the clock.

use core::time::Duration;
use std::process::Command;

use bytes::Bytes;
use nativelink_config::stores::{RedisMode, RedisSpec};
use nativelink_error::{Code, Error, make_err};
use nativelink_macro::nativelink_test;
use nativelink_store::redis_store::RedisStore;
use nativelink_util::store_trait::StoreLike;
use tokio::time::{Instant, sleep, timeout};

/// How long a caller waits for one write before giving up on it, shorter
/// than the store's command timeout, as the scheduler's lease is.
const CALLER_TIMEOUT: Duration = Duration::from_secs(2);

struct Bed {
    url: String,
    cut: String,
    sentinel: redis::Client,
    master_name: String,
}

fn bed() -> Option<Bed> {
    let (Ok(url), Ok(cut)) = (
        std::env::var("NATIVELINK_TEST_REDIS_SENTINEL"),
        std::env::var("NATIVELINK_TEST_REDIS_CUT"),
    ) else {
        eprintln!(
            "NATIVELINK_TEST_REDIS_SENTINEL or NATIVELINK_TEST_REDIS_CUT is not set; skipping"
        );
        return None;
    };
    let parsed = url::Url::parse(&url).expect("a sentinel URL");
    let master_name = parsed
        .query_pairs()
        .find(|(key, _)| key == "sentinelServiceName")
        .map_or_else(|| "master".into(), |(_, value)| value.to_string());
    let sentinel = redis::Client::open(format!(
        "redis://{}:{}/",
        parsed.host_str().expect("a sentinel host"),
        parsed.port().expect("a sentinel port")
    ))
    .expect("a sentinel client");
    Some(Bed {
        url,
        cut,
        sentinel,
        master_name,
    })
}

impl Bed {
    fn spec(&self) -> RedisSpec {
        RedisSpec {
            addresses: vec![self.url.clone()],
            mode: RedisMode::Sentinel,
            ..Default::default()
        }
    }

    /// The master's port as the sentinel names it.
    async fn master_port(&self) -> Result<u16, Error> {
        let mut connection = self
            .sentinel
            .get_multiplexed_async_connection()
            .await
            .map_err(Error::from)?;
        let (_, port): (String, u16) = redis::cmd("SENTINEL")
            .arg("GET-MASTER-ADDR-BY-NAME")
            .arg(&self.master_name)
            .query_async(&mut connection)
            .await
            .map_err(Error::from)?;
        Ok(port)
    }

    fn cut(&self, args: &str) {
        let status = Command::new("sh")
            .arg("-c")
            .arg(format!("{} {args}", self.cut))
            .status()
            .expect("the cut command runs");
        assert!(status.success(), "{} {args} failed", self.cut);
    }

    /// What the cut command prints for `args`, run inside the cut, where
    /// every server and sentinel is still in reach.
    fn output(&self, args: &str) -> String {
        let output = Command::new("sh")
            .arg("-c")
            .arg(format!("{} {args}", self.cut))
            .output()
            .expect("the cut command runs");
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    /// The master port the sentinel on `port` names.
    fn ask(&self, port: u16) -> Option<u16> {
        self.output(&format!("ask {port}")).parse().ok()
    }

    /// Fails over through the sentinels, retried until they take it, and
    /// waits for the old master to serve as a replica again.
    async fn fail_over(&self) -> Result<u16, Error> {
        let old = self.master_port().await?;
        let deadline = Instant::now() + Duration::from_mins(1);
        loop {
            let answer = self.output("failover");
            if answer == "OK" {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the sentinels refused a failover: {answer}"
            );
            sleep(Duration::from_millis(500)).await;
        }
        let new = self.wait_for_another_master(old).await?;
        self.wait_for_replica(old).await?;
        Ok(new)
    }

    async fn wait_for_another_master(&self, old: u16) -> Result<u16, Error> {
        let deadline = Instant::now() + Duration::from_mins(1);
        while Instant::now() < deadline {
            if let Ok(port) = self.master_port().await
                && port != old
            {
                return Ok(port);
            }
            sleep(Duration::from_millis(200)).await;
        }
        Err(make_err!(Code::DeadlineExceeded, "no failover from {old}"))
    }

    /// Waits for the healed old master to serve as a replica again.
    async fn wait_for_replica(&self, port: u16) -> Result<(), Error> {
        let deadline = Instant::now() + Duration::from_secs(90);
        while Instant::now() < deadline {
            if let Ok(info) = direct_info(port).await
                && info.contains("role:slave")
                && info.contains("master_link_status:up")
            {
                return Ok(());
            }
            sleep(Duration::from_millis(500)).await;
        }
        Err(make_err!(
            Code::DeadlineExceeded,
            "{port} did not rejoin as a replica"
        ))
    }
}

async fn direct(port: u16) -> Result<redis::aio::MultiplexedConnection, Error> {
    timeout(
        Duration::from_secs(2),
        redis::Client::open(format!("redis://127.0.0.1:{port}/"))
            .map_err(Error::from)?
            .get_multiplexed_async_connection(),
    )
    .await
    .map_err(|_| make_err!(Code::DeadlineExceeded, "connecting to {port}"))?
    .map_err(Error::from)
}

async fn direct_get(port: u16, key: &str) -> Result<Option<String>, Error> {
    let mut connection = direct(port).await?;
    timeout(
        Duration::from_secs(2),
        redis::cmd("GET").arg(key).query_async(&mut connection),
    )
    .await
    .map_err(|_| make_err!(Code::DeadlineExceeded, "GET on {port}"))?
    .map_err(Error::from)
}

async fn direct_info(port: u16) -> Result<String, Error> {
    let mut connection = direct(port).await?;
    timeout(
        Duration::from_secs(2),
        redis::cmd("INFO")
            .arg("replication")
            .query_async(&mut connection),
    )
    .await
    .map_err(|_| make_err!(Code::DeadlineExceeded, "INFO on {port}"))?
    .map_err(Error::from)
}

/// The master is cut off from everyone with no reset, as a node isolated by
/// a partition is. Every write's caller gives up before the store's command
/// timeout, so no write ever fails inside the store: only the store's own
/// check can notice. Writes land on the promoted master once it has.
#[nativelink_test]
async fn a_silently_dropped_master_is_resolved_again() -> Result<(), Error> {
    let Some(bed) = bed() else {
        return Ok(());
    };
    let store = RedisStore::new_standard(bed.spec()).await?;
    store
        .update_oneshot("before-cut", Bytes::from_static(b"1"))
        .await?;
    let old = bed.master_port().await?;

    bed.cut(&format!("all {old}"));
    let cut_at = Instant::now();
    let mut attempts = 0;
    let written = loop {
        attempts += 1;
        if matches!(
            timeout(
                CALLER_TIMEOUT,
                store.update_oneshot("after-cut", Bytes::from(attempts.to_string())),
            )
            .await,
            Ok(Ok(()))
        ) {
            break attempts;
        }
        if cut_at.elapsed() > Duration::from_mins(1) {
            bed.cut("heal");
            panic!("no write landed in 60 s after the master was cut off");
        }
    };
    let landed_after = cut_at.elapsed();
    let new = bed.master_port().await?;
    eprintln!(
        "cut {old}; write {written} landed on {new} after {} ms",
        landed_after.as_millis()
    );
    assert_ne!(new, old);
    assert_eq!(
        direct_get(new, "after-cut").await?,
        Some(written.to_string())
    );

    bed.cut("heal");
    bed.wait_for_replica(old).await?;
    assert_eq!(
        direct_get(new, "after-cut").await?,
        Some(written.to_string())
    );
    Ok(())
}

/// The master is cut off from the other server and the sentinels but still
/// answers this client, and so goes on taking writes nobody will keep. Once
/// the sentinels have promoted another, the store's writes go there.
#[nativelink_test]
async fn writes_leave_a_master_the_sentinels_replaced() -> Result<(), Error> {
    let Some(bed) = bed() else {
        return Ok(());
    };
    let store = RedisStore::new_standard(bed.spec()).await?;
    store
        .update_oneshot("before-split", Bytes::from_static(b"1"))
        .await?;
    let old = bed.master_port().await?;

    bed.cut(&format!("peers {old}"));
    let new = bed.wait_for_another_master(old).await?;
    let promoted_at = Instant::now();
    let mut attempts = 0u32;
    let moved = loop {
        attempts += 1;
        let value = attempts.to_string();
        if matches!(
            timeout(
                CALLER_TIMEOUT,
                store.update_oneshot("after-split", Bytes::from(value.clone())),
            )
            .await,
            Ok(Ok(()))
        ) && direct_get(new, "after-split").await? == Some(value)
        {
            break attempts;
        }
        if promoted_at.elapsed() > Duration::from_secs(15) {
            bed.cut("heal");
            panic!("the store still writes to {old} 15 s after the sentinels promoted {new}");
        }
        sleep(Duration::from_millis(100)).await;
    };
    let moved_after = promoted_at.elapsed();
    eprintln!(
        "split {old}; promoted {new}; write {moved} landed there {} ms after",
        moved_after.as_millis()
    );

    bed.cut("heal");
    bed.wait_for_replica(old).await?;
    assert_eq!(
        direct_get(new, "after-split").await?,
        Some(moved.to_string())
    );
    Ok(())
}

/// The client reaches only the minority side: the old master and the one
/// sentinel cut off with it, which still names it. Nothing it can reach
/// says otherwise, so the store stays, and its writes there are taken while
/// the majority side promotes another master: two masters take writes until
/// the cut heals, and what the old one took is lost when it rejoins as a
/// replica. After the heal the store follows the sentinels.
#[nativelink_test]
async fn a_client_on_the_minority_side_stays_until_the_cut_heals() -> Result<(), Error> {
    let Some(bed) = bed() else {
        return Ok(());
    };
    let store = RedisStore::new_standard(bed.spec()).await?;
    store
        .update_oneshot("before-minority", Bytes::from_static(b"1"))
        .await?;
    let old = bed.master_port().await?;

    bed.cut(&format!("minority {old}"));
    let deadline = Instant::now() + Duration::from_mins(1);
    let promoted = loop {
        if let Some(port) = bed.ask(27302)
            && port != old
        {
            break port;
        }
        if Instant::now() > deadline {
            bed.cut("heal");
            panic!("the majority side did not promote another master");
        }
        sleep(Duration::from_millis(200)).await;
    };
    for _ in 0..3 {
        assert!(
            !store.check_master().await?,
            "no evidence reaches the minority side"
        );
    }
    store
        .update_oneshot("during-minority", Bytes::from_static(b"2"))
        .await?;
    assert_eq!(
        direct_get(old, "during-minority").await?,
        Some("2".to_string())
    );

    bed.cut("heal");
    let healed_at = Instant::now();
    let mut attempts = 0u32;
    let moved = loop {
        attempts += 1;
        let value = attempts.to_string();
        if matches!(
            timeout(
                CALLER_TIMEOUT,
                store.update_oneshot("after-minority", Bytes::from(value.clone())),
            )
            .await,
            Ok(Ok(()))
        ) && direct_get(promoted, "after-minority").await? == Some(value)
        {
            break attempts;
        }
        assert!(
            healed_at.elapsed() < Duration::from_secs(20),
            "the store still writes to {old} 20 s after the heal"
        );
        sleep(Duration::from_millis(100)).await;
    };
    eprintln!(
        "minority {old}; majority promoted {promoted}; write {moved} landed there {} ms after the heal",
        healed_at.elapsed().as_millis()
    );
    bed.wait_for_replica(old).await?;
    assert_eq!(direct_get(promoted, "during-minority").await?, None);
    Ok(())
}

/// Sentinels restarted without their saved state count configuration
/// epochs from zero again, below the epoch the store remembers. After a
/// failover among them the store follows them once and settles, rather than
/// re-resolving on every check.
#[nativelink_test]
async fn a_store_follows_sentinels_restarted_without_their_state() -> Result<(), Error> {
    let Some(bed) = bed() else {
        return Ok(());
    };
    // The store must remember an epoch above the one the restarted
    // sentinels reach with one failover.
    while bed.output("epoch").parse::<u64>().unwrap_or(0) < 2 {
        bed.fail_over().await?;
    }
    let store = RedisStore::new_standard(bed.spec()).await?;
    assert!(!store.check_master().await?);
    let old = bed.master_port().await?;

    bed.cut(&format!("sentinels {old}"));
    let new = bed.fail_over().await?;
    assert_eq!(bed.output("epoch"), "1");

    let mut quiet = 0;
    for _ in 0..20 {
        if store.check_master().await? {
            quiet = 0;
        } else {
            quiet += 1;
            if quiet == 3 {
                break;
            }
        }
    }
    assert_eq!(quiet, 3, "the store never settled on {new}");
    store
        .update_oneshot("after-restart", Bytes::from_static(b"1"))
        .await?;
    assert_eq!(
        direct_get(new, "after-restart").await?,
        Some("1".to_string())
    );
    Ok(())
}

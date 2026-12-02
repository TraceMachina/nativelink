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

//! What one process lets in at once: requests to each object store provider,
//! and bytes held in memory for transfers at the CAS service. The budgets are
//! derived once at startup from what the pod has.

use core::time::Duration;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, OnceLock};

use nativelink_error::{Code, Error, make_err};
use parking_lot::Mutex;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::adaptive_permits::{AdaptivePermit, AdaptivePermits};
use crate::metrics::{
    record_object_store_read_wait, record_object_store_request_wait, record_transfer_wait,
};

/// How long a transfer waits for its share of the budget before it is told
/// to retry. The same as the per-blob bound on a batch read.
pub const CHARGE_WAIT: Duration = Duration::from_secs(30);

/// `net.ipv4.ip_local_port_range` on a Linux host nobody tuned.
const LINUX_DEFAULT_LOCAL_PORTS: usize = 60_999 - 32_768 + 1;
const MIN_OBJECT_STORE_REQUESTS: usize = 16;
const MIN_TRANSFER_BYTES: u64 = 64 * 1024 * 1024;
const UNKNOWN_MEMORY_TRANSFER_BYTES: u64 = 1024 * 1024 * 1024;
/// Clean reads in a row before an adaptive read limit grows by one.
const READ_LIMIT_GROW_AFTER: usize = 16;

/// The process's budgets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budgets {
    /// Requests in flight to one object store provider.
    pub object_store_requests: usize,
    /// Bytes the CAS service holds for transfers at once.
    pub transfer_bytes: u64,
}

impl Budgets {
    /// A third of the local port range for requests, so that a stall, which
    /// leaves a pool's worth of ports in `TIME_WAIT` while the retries open
    /// as many again, still leaves ports for idle connections and other
    /// peers; a quarter of memory for transfers. A non-zero `requests` or
    /// `transfer_bytes` is taken as configured.
    pub fn derive(
        port_range: Option<&str>,
        memory_bytes: Option<u64>,
        requests: usize,
        transfer_bytes: u64,
    ) -> Self {
        let ports = port_range
            .and_then(local_ports)
            .unwrap_or(LINUX_DEFAULT_LOCAL_PORTS);
        Self {
            object_store_requests: if requests > 0 {
                requests
            } else {
                (ports / 3).max(MIN_OBJECT_STORE_REQUESTS)
            },
            transfer_bytes: if transfer_bytes > 0 {
                transfer_bytes
            } else {
                memory_bytes.map_or(UNKNOWN_MEMORY_TRANSFER_BYTES, |memory| {
                    (memory / 4).max(MIN_TRANSFER_BYTES)
                })
            },
        }
    }

    /// Downloads in flight to one provider: a third of the requests, so a
    /// `HEAD`, an upload or a fill into another store of the provider always
    /// finds a request permit while downloads hold all of theirs.
    pub const fn object_store_downloads(&self) -> usize {
        let downloads = self.object_store_requests / 3;
        if downloads == 0 { 1 } else { downloads }
    }

    /// Digests one `FindMissingBlobs` keeps in flight.
    pub const fn find_missing_in_flight(&self) -> usize {
        let in_flight = self.object_store_requests / 4;
        if in_flight == 0 { 1 } else { in_flight }
    }
}

/// The number of ports in an `ip_local_port_range` value ("32768\t60999").
pub fn local_ports(range: &str) -> Option<usize> {
    let mut ends = range.split_whitespace().map(str::parse::<usize>);
    let (Some(Ok(low)), Some(Ok(high))) = (ends.next(), ends.next()) else {
        return None;
    };
    (high >= low).then(|| high - low + 1)
}

/// The memory the process may use, in bytes: the cgroup v2 limit when one
/// was read, else the smaller of the cgroup v1 `memory.limit_in_bytes` and
/// the host's memory, since a v1 limit above the host (or the kernel's
/// "unlimited", a page short of `i64::MAX`) does not bound anything.
pub fn pod_memory_bytes(
    cgroup_v2_kb: Option<u64>,
    cgroup_v1_limit: Option<&str>,
    host_kb: Option<u64>,
) -> Option<u64> {
    const V1_UNLIMITED: u64 = 1 << 60;
    cgroup_v2_kb.map(|kb| kb.saturating_mul(1024)).or_else(|| {
        cgroup_v1_limit
            .and_then(|text| text.trim().parse::<u64>().ok())
            .filter(|&bytes| bytes > 0 && bytes < V1_UNLIMITED)
            .into_iter()
            .chain(host_kb.map(|kb| kb.saturating_mul(1024)))
            .min()
    })
}

static BUDGETS: OnceLock<Budgets> = OnceLock::new();

/// Sets the process's budgets before any store or service is built. Later
/// calls are ignored. Returns whether this call set them.
pub fn set_budgets(budgets: Budgets) -> bool {
    BUDGETS.set(budgets).is_ok()
}

/// The process's budgets, or the defaults derived without the pod's facts
/// when nothing set them (tests, tools).
pub fn budgets() -> Budgets {
    *BUDGETS.get_or_init(|| Budgets::derive(None, None, 0, 0))
}

type ProviderPools = (Arc<Semaphore>, Arc<Semaphore>);
type ReadLimits = HashMap<(&'static str, String), Arc<AdaptivePermits>>;

static PROVIDER_POOLS: LazyLock<Mutex<HashMap<&'static str, ProviderPools>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static READ_LIMITS: LazyLock<Mutex<ReadLimits>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// The pools one object store takes from: the request pool and the download
/// cap of its provider, shared by every store of the provider in the
/// process, and, when the store asked to adapt, the read limit of its
/// throttle domain (the account or bucket a provider throttles as one).
#[derive(Debug, Clone)]
pub struct ObjectStorePools {
    provider: &'static str,
    requests: Arc<Semaphore>,
    downloads: Arc<Semaphore>,
    read_limit: Option<Arc<AdaptivePermits>>,
}

/// Held for a download, body included.
#[derive(Debug)]
pub struct DownloadPermit {
    _read_limit: Option<AdaptivePermit>,
    _download: OwnedSemaphorePermit,
}

impl ObjectStorePools {
    /// The process's pools for `provider`, and the read limit of `domain`
    /// when `adaptive`.
    pub fn shared(provider: &'static str, domain: &str, adaptive: bool) -> Self {
        let budgets = budgets();
        let (requests, downloads) = PROVIDER_POOLS
            .lock()
            .entry(provider)
            .or_insert_with(|| {
                (
                    Arc::new(Semaphore::new(budgets.object_store_requests)),
                    Arc::new(Semaphore::new(budgets.object_store_downloads())),
                )
            })
            .clone();
        let read_limit = adaptive.then(|| {
            READ_LIMITS
                .lock()
                .entry((provider, domain.to_string()))
                .or_insert_with(|| read_limit(provider, budgets.object_store_downloads()))
                .clone()
        });
        Self {
            provider,
            requests,
            downloads,
            read_limit,
        }
    }

    /// Pools of their own, sized as given.
    pub fn new(provider: &'static str, requests: usize, downloads: usize, adaptive: bool) -> Self {
        Self {
            provider,
            requests: Arc::new(Semaphore::new(requests)),
            downloads: Arc::new(Semaphore::new(downloads)),
            read_limit: adaptive.then(|| read_limit(provider, downloads)),
        }
    }

    /// A permit from the provider's request pool, for one request.
    pub async fn request(&self) -> OwnedSemaphorePermit {
        if self.requests.available_permits() == 0 {
            record_object_store_request_wait(self.provider);
        }
        Arc::clone(&self.requests)
            .acquire_owned()
            .await
            .expect("The object store request pool is never closed")
    }

    /// The read limit's permit, when there is one, then the download cap's.
    pub async fn download(&self) -> DownloadPermit {
        let read_limit = match &self.read_limit {
            Some(limit) => Some(limit.acquire().await),
            None => None,
        };
        if self.downloads.available_permits() == 0 {
            record_object_store_read_wait(self.provider);
        }
        let download = Arc::clone(&self.downloads)
            .acquire_owned()
            .await
            .expect("The object store download cap is never closed");
        DownloadPermit {
            _read_limit: read_limit,
            _download: download,
        }
    }

    /// A download was answered: one toward growing the read limit.
    pub fn record_read_ok(&self) {
        if let Some(limit) = &self.read_limit {
            limit.record_success();
        }
    }

    /// A download was throttled: the read limit is cut.
    pub fn record_read_throttled(&self) {
        if let Some(limit) = &self.read_limit {
            limit.record_throttle();
        }
    }

    /// Request permits free right now.
    pub fn requests_available(&self) -> usize {
        self.requests.available_permits()
    }

    /// Download permits free right now.
    pub fn downloads_available(&self) -> usize {
        self.downloads.available_permits()
    }

    /// The read limit as it stands, when the pools adapt.
    pub fn read_limit(&self) -> Option<usize> {
        self.read_limit.as_ref().map(|limit| limit.limit())
    }
}

/// A throttle storm halves the limit once per cut window; the floor of a
/// quarter keeps one storm from taking reads to a handful.
fn read_limit(provider: &'static str, max: usize) -> Arc<AdaptivePermits> {
    AdaptivePermits::new(provider, max, (max / 4).max(1), max, READ_LIMIT_GROW_AFTER)
}

/// Bytes the CAS service holds in memory for transfers, counted in KiB so a
/// charge fits the `u32` a semaphore acquisition takes.
#[derive(Debug)]
pub struct TransferBudget {
    semaphore: Arc<Semaphore>,
    kib: u32,
}

/// A transfer's share of the budget, returned on drop.
#[derive(Debug)]
pub struct TransferCharge {
    _permit: Option<OwnedSemaphorePermit>,
}

impl TransferBudget {
    pub fn new(bytes: u64) -> Arc<Self> {
        let kib = u32::try_from(bytes.div_ceil(1024))
            .unwrap_or(u32::MAX)
            .max(1);
        Arc::new(Self {
            semaphore: Arc::new(Semaphore::new(kib as usize)),
            kib,
        })
    }

    /// The process's budget.
    pub fn shared() -> Arc<Self> {
        static SHARED: LazyLock<Arc<TransferBudget>> =
            LazyLock::new(|| TransferBudget::new(budgets().transfer_bytes));
        Arc::clone(&SHARED)
    }

    pub fn bytes(&self) -> u64 {
        u64::from(self.kib) * 1024
    }

    /// Bytes free right now.
    pub fn available_bytes(&self) -> u64 {
        self.semaphore.available_permits() as u64 * 1024
    }

    /// Takes `bytes` of the budget, waiting at most [`CHARGE_WAIT`] before
    /// answering `Unavailable`. A charge larger than the whole budget is
    /// refused `InvalidArgument`: waiting would never serve it.
    pub async fn charge(&self, bytes: u64) -> Result<TransferCharge, Error> {
        let kib = bytes.div_ceil(1024);
        if kib == 0 {
            return Ok(TransferCharge { _permit: None });
        }
        if kib > u64::from(self.kib) {
            record_transfer_wait("refused");
            return Err(make_err!(
                Code::InvalidArgument,
                "The request needs {bytes} bytes of this server's transfer budget, which is {} bytes in all; send it in smaller requests",
                self.bytes()
            ));
        }
        let kib = u32::try_from(kib).expect("kib is at most the budget, a u32");
        if let Ok(permit) = Arc::clone(&self.semaphore).try_acquire_many_owned(kib) {
            return Ok(TransferCharge {
                _permit: Some(permit),
            });
        }
        let acquire = Arc::clone(&self.semaphore).acquire_many_owned(kib);
        if let Ok(permit) = tokio::time::timeout(CHARGE_WAIT, acquire).await {
            record_transfer_wait("served");
            return Ok(TransferCharge {
                _permit: Some(permit.expect("The transfer budget is never closed")),
            });
        }
        record_transfer_wait("timed_out");
        Err(make_err!(
            Code::Unavailable,
            "Waited {} s for {bytes} bytes of this server's transfer budget ({} bytes) while other transfers held it; retry",
            CHARGE_WAIT.as_secs(),
            self.bytes()
        ))
    }

    /// As [`Self::charge`], for a transfer whose memory is bounded per
    /// request: never more than the whole budget, so never refused.
    pub async fn charge_at_most_all(&self, bytes: u64) -> Result<TransferCharge, Error> {
        self.charge(bytes.min(self.bytes())).await
    }
}

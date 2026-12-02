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

//! The shapes of worker the scheduler has had. A pool scaled to zero, a
//! worker drained and replaced, a worker on its way back: each brings a
//! shape the fleet had, so an action one of them could run waits for it
//! rather than being failed as unsatisfiable. A shape stays until an
//! operator removes it, or until no worker of it has been seen for
//! [`CENSUS_SHAPE_EXPIRY`].
//!
//! Journaled as `fact census <key> <json>`, the key a digest of the shape
//! and the body `{"last_seen_ms":..,"properties":{..}}`, or `null` for a
//! shape removed: when a shape enters, when its last worker leaves and when
//! it is removed. A new leader starts from the census it replays.

use core::sync::atomic::{AtomicU64, Ordering};
use core::time::Duration;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, OnceLock};

use nativelink_error::Error;
use nativelink_util::action_messages::WorkerId;
use nativelink_util::digest_hasher::{DigestHasher, DigestHasherFunc};
use nativelink_util::platform_properties::{PlatformProperties, PlatformPropertyValue};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::api_worker_scheduler::NODE_NAME_PROPERTY;
use crate::journal::JournalSink;
use crate::match_outcome::{PropertyShape, UnsatisfiableReason, explain_unsatisfiable};
use crate::platform_property_manager::PlatformPropertyManager;

/// The kind of the census's journal records.
pub const CENSUS_FACT: &str = "census";

/// The most shapes the census keeps; past it the least recently seen goes.
/// A fleet with this many has a property of each worker's own in them.
pub const MAX_CENSUS_SHAPES: usize = 4096;

/// How long a shape no worker has is remembered after one was last seen:
/// past any pool's scale-down and return, so that a retired pool's actions
/// fail as unsatisfiable again under a configured timeout.
pub const CENSUS_SHAPE_EXPIRY: Duration = Duration::from_hours(30 * 24);

#[derive(Debug)]
struct Entry {
    /// What the first worker of the shape registered with, less its node.
    properties: PlatformProperties,
    /// Its workers connected or held.
    workers: usize,
    /// When one of them was last heard from, in milliseconds since the epoch.
    last_seen_ms: u64,
}

#[derive(Debug, Default)]
struct State {
    shapes: HashMap<PropertyShape, Entry>,
    /// The shape each connected or held worker is counted under.
    members: HashMap<WorkerId, PropertyShape>,
}

impl State {
    /// One worker of `shape` left; the shape's record when it was the last.
    fn depart(&mut self, shape: &PropertyShape, seen_ms: u64) -> Option<String> {
        let entry = self.shapes.get_mut(shape)?;
        entry.workers = entry.workers.saturating_sub(1);
        entry.last_seen_ms = entry.last_seen_ms.max(seen_ms);
        (entry.workers == 0).then(|| fact_line(shape, entry))
    }
}

/// The body of a census record.
#[derive(Serialize, Deserialize)]
struct Fact {
    last_seen_ms: u64,
    properties: BTreeMap<String, PlatformPropertyValue>,
}

/// The record key of `shape`: a digest, as a property value can hold the
/// spaces a record is split at.
fn key_of(shape: &PropertyShape) -> String {
    let mut hasher = DigestHasherFunc::Sha256.hasher();
    hasher.update(&serde_json::to_vec(shape).unwrap_or_default());
    hasher.finalize_digest().packed_hash().to_string()
}

fn fact_line(shape: &PropertyShape, entry: &Entry) -> String {
    let body = serde_json::to_string(&Fact {
        last_seen_ms: entry.last_seen_ms,
        properties: entry.properties.properties.clone().into_iter().collect(),
    })
    .unwrap_or_else(|_| "null".to_string());
    format!("fact {CENSUS_FACT} {} {body}", key_of(shape))
}

fn removal_line(shape: &PropertyShape) -> String {
    format!("fact {CENSUS_FACT} {} null", key_of(shape))
}

/// The census of a leader's worker shapes. Its lock is a leaf: nothing is
/// awaited or locked under it.
#[derive(Debug)]
pub struct FleetCensus {
    state: RwLock<State>,
    /// Moves whenever a shape enters or goes, so what was judged against
    /// the census is judged again.
    generation: AtomicU64,
    /// Types what a client sent as the scheduler types it.
    property_manager: Arc<PlatformPropertyManager>,
    /// Where the census is journaled, when the scheduler's state is.
    journal: OnceLock<Arc<dyn JournalSink>>,
}

/// `properties` less the node, which makes every node a shape and is never
/// what an action needs.
fn without_node(properties: &PlatformProperties) -> PlatformProperties {
    let mut properties = properties.clone();
    properties.properties.remove(NODE_NAME_PROPERTY);
    properties
}

impl FleetCensus {
    #[must_use]
    pub fn new(property_manager: Arc<PlatformPropertyManager>) -> Self {
        Self {
            state: RwLock::default(),
            generation: AtomicU64::new(0),
            property_manager,
            journal: OnceLock::new(),
        }
    }

    /// Journals every change from here on to `journal`.
    pub fn set_journal(&self, journal: Arc<dyn JournalSink>) {
        drop(self.journal.set(journal));
    }

    /// Sends `lines` to the journal, under the state's lock so their order
    /// is the order of the changes. Nothing waits for them.
    fn record(&self, lines: Vec<String>) {
        if !lines.is_empty()
            && let Some(journal) = self.journal.get()
        {
            journal.push(lines);
        }
    }

    /// A worker registered with `properties`, last heard from at `seen_ms`.
    pub fn join(&self, worker_id: &WorkerId, properties: &PlatformProperties, seen_ms: u64) {
        let properties = without_node(properties);
        let shape = PropertyShape::from(&properties);
        let mut state = self.state.write();
        let mut lines = Vec::new();
        match state.members.insert(worker_id.clone(), shape.clone()) {
            Some(previous) if previous == shape => return,
            Some(previous) => lines.extend(state.depart(&previous, seen_ms)),
            None => {}
        }
        if let Some(entry) = state.shapes.get_mut(&shape) {
            entry.workers += 1;
            entry.last_seen_ms = entry.last_seen_ms.max(seen_ms);
            self.record(lines);
            return;
        }
        if state.shapes.len() >= MAX_CENSUS_SHAPES
            && let Some(oldest) = state
                .shapes
                .iter()
                .min_by_key(|(_, entry)| (entry.workers > 0, entry.last_seen_ms))
                .map(|(shape, _)| shape.clone())
        {
            warn!(
                max_shapes = MAX_CENSUS_SHAPES,
                ?oldest,
                "The fleet census is full; forgetting its least recently seen worker shape"
            );
            state.shapes.remove(&oldest);
            state.members.retain(|_, member| *member != oldest);
            lines.push(removal_line(&oldest));
        }
        let entry = Entry {
            properties,
            workers: 1,
            last_seen_ms: seen_ms,
        };
        lines.push(fact_line(&shape, &entry));
        state.shapes.insert(shape, entry);
        self.generation.fetch_add(1, Ordering::Relaxed);
        self.record(lines);
    }

    /// A connected or held worker left for good, last heard from at
    /// `seen_ms`. Its shape stays.
    pub fn leave(&self, worker_id: &WorkerId, seen_ms: u64) {
        let mut state = self.state.write();
        if let Some(shape) = state.members.remove(worker_id) {
            let line = state.depart(&shape, seen_ms);
            self.record(line.into_iter().collect());
        }
    }

    /// This scheduler no longer leads and has no workers; the shapes stay.
    pub fn forget_workers(&self) {
        let mut state = self.state.write();
        state.members.clear();
        for entry in state.shapes.values_mut() {
            entry.workers = 0;
        }
    }

    /// An operator says the shape `properties` describes is gone for good:
    /// what only it could run is judged again. False when it was not here.
    pub fn remove(&self, properties: &PlatformProperties) -> bool {
        let shape = PropertyShape::from(&without_node(properties));
        let mut state = self.state.write();
        if state.shapes.remove(&shape).is_none() {
            return false;
        }
        state.members.retain(|_, member| *member != shape);
        self.generation.fetch_add(1, Ordering::Relaxed);
        self.record(vec![removal_line(&shape)]);
        true
    }

    /// `remove`, for the properties as an operator writes them, typed as
    /// the scheduler types a worker's.
    pub fn remove_named(&self, properties: HashMap<String, String>) -> Result<bool, Error> {
        Ok(self.remove(&self.property_manager.make_platform_properties(properties)?))
    }

    /// Forgets the shapes with no worker that none has been seen in for
    /// [`CENSUS_SHAPE_EXPIRY`] as of `now_ms`: what only they could run is
    /// judged again.
    pub fn expire(&self, now_ms: u64) {
        let cutoff = now_ms.saturating_sub(CENSUS_SHAPE_EXPIRY.as_secs().saturating_mul(1000));
        let mut state = self.state.write();
        let mut lines = Vec::new();
        state.shapes.retain(|shape, entry| {
            let keep = entry.workers > 0 || entry.last_seen_ms >= cutoff;
            if !keep {
                lines.push(removal_line(shape));
            }
            keep
        });
        if !lines.is_empty() {
            self.generation.fetch_add(1, Ordering::Relaxed);
            self.record(lines);
        }
    }

    /// A record of each shape, for a snapshot.
    pub(crate) fn lines(&self) -> Vec<String> {
        self.state
            .read()
            .shapes
            .iter()
            .map(|(shape, entry)| fact_line(shape, entry))
            .collect()
    }

    /// Replaces the shapes with the bodies of the census records a new
    /// leader replayed, by key.
    pub(crate) fn seed(&self, facts: &BTreeMap<String, String>) {
        let mut state = self.state.write();
        state.members.clear();
        state.shapes.clear();
        for (key, body) in facts {
            let Ok(fact) = serde_json::from_str::<Fact>(body) else {
                warn!(%key, "A census record does not read; its shape is not remembered");
                continue;
            };
            let properties = PlatformProperties::new(fact.properties.into_iter().collect());
            state.shapes.insert(
                PropertyShape::from(&properties),
                Entry {
                    properties,
                    workers: 0,
                    last_seen_ms: fact.last_seen_ms,
                },
            );
        }
        self.generation.fetch_add(1, Ordering::Relaxed);
    }

    /// Moves whenever a shape enters or goes.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    /// The shapes, as the first worker of each registered them.
    pub fn shapes(&self) -> Vec<PlatformProperties> {
        self.state
            .read()
            .shapes
            .values()
            .map(|entry| entry.properties.clone())
            .collect()
    }

    /// Whether some shape here could run an action with the properties its
    /// client sent, `dimension` aside, and none of those declares
    /// `dimension` above zero: a size written there would wait for a worker
    /// that never comes. False when no shape could run it.
    pub fn leaves_undeclared(&self, sent: &HashMap<String, String>, dimension: &str) -> bool {
        let others: HashMap<String, String> = sent
            .iter()
            .filter(|(name, _)| *name != dimension)
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        // One that does not type fails when it is matched, as it would have.
        let Ok(others) = self.property_manager.make_platform_properties(others) else {
            return false;
        };
        let state = self.state.read();
        let mut capable = state
            .shapes
            .values()
            .filter(|entry| others.is_satisfied_by(&entry.properties, false))
            .peekable();
        capable.peek().is_some()
            && capable.all(|entry| {
                !matches!(
                    entry.properties.properties.get(dimension),
                    Some(PlatformPropertyValue::Minimum(declared)) if *declared > 0
                )
            })
    }

    /// Among the shapes that could run an action as its client sent it, the
    /// reservation names in `needs` aside: `None` when one holds every
    /// number in `needs`, or when none could run it at all (nothing to fit
    /// to); otherwise the most of `lowered` declared by a shape holding the
    /// rest, or `None` when no shape holds the rest either.
    pub fn cap_to_fit(
        &self,
        sent: &HashMap<String, String>,
        needs: &[(&str, u64)],
        lowered: &str,
    ) -> Option<u64> {
        let others: HashMap<String, String> = sent
            .iter()
            .filter(|(name, _)| !needs.iter().any(|(need, _)| need == name))
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        let Ok(others) = self.property_manager.make_platform_properties(others) else {
            return None;
        };
        let declared = |entry: &Entry, name: &str| match entry.properties.properties.get(name) {
            Some(PlatformPropertyValue::Minimum(declared)) => *declared,
            _ => 0,
        };
        let holds = |entry: &Entry, skip: Option<&str>| {
            needs.iter().all(|(name, need)| {
                Some(*name) == skip || *need == 0 || declared(entry, name) >= *need
            })
        };
        let state = self.state.read();
        let mut best = None;
        for entry in state
            .shapes
            .values()
            .filter(|entry| others.is_satisfied_by(&entry.properties, false))
        {
            if holds(entry, None) {
                return None;
            }
            let most = declared(entry, lowered);
            if most > 0 && holds(entry, Some(lowered)) {
                best = best.max(Some(most));
            }
        }
        best
    }

    /// The most of `dimension` declared by a shape that could run an action
    /// as its client sent it, the reservation names in `needs` aside, and
    /// that holds the numbers `needs` gives the names in `holding`. `None`
    /// when no shape could run it at all.
    pub fn largest(
        &self,
        sent: &HashMap<String, String>,
        needs: &[(&str, u64)],
        holding: &[&str],
        dimension: &str,
    ) -> Option<u64> {
        let others: HashMap<String, String> = sent
            .iter()
            .filter(|(name, _)| !needs.iter().any(|(need, _)| need == name))
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        let others = self
            .property_manager
            .make_platform_properties(others)
            .ok()?;
        let declared = |entry: &Entry, name: &str| match entry.properties.properties.get(name) {
            Some(PlatformPropertyValue::Minimum(declared)) => *declared,
            _ => 0,
        };
        let state = self.state.read();
        state
            .shapes
            .values()
            .filter(|entry| others.is_satisfied_by(&entry.properties, false))
            .filter(|entry| {
                needs.iter().all(|(name, need)| {
                    !holding.contains(name) || *need == 0 || declared(entry, name) >= *need
                })
            })
            .map(|entry| declared(entry, dimension))
            .max()
    }

    /// Why neither `connected` nor any shape here could run `action` even
    /// idle, or `None` when a shape could: the action waits for one.
    pub(crate) fn unsatisfiable(
        &self,
        action: &PlatformProperties,
        connected: &[&PlatformProperties],
    ) -> Option<UnsatisfiableReason> {
        let state = self.state.read();
        if state
            .shapes
            .values()
            .any(|entry| action.is_satisfied_by(&entry.properties, false))
        {
            return None;
        }
        let fleet: Vec<&PlatformProperties> = connected
            .iter()
            .copied()
            .chain(state.shapes.values().map(|entry| &entry.properties))
            .collect();
        Some(explain_unsatisfiable(action, &fleet))
    }
}

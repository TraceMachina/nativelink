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

//! No lock of this crate is held across an `.await`, except where the
//! table below says why. Clippy's `await_holding_lock` checks `parking_lot`
//! and `std` guards by type; it lets async guards through, and those are the
//! ones a scheduler holds across a store round trip. This reads the sources
//! as text, which is enough for the shapes this crate uses.

use std::collections::BTreeSet;

macro_rules! sources {
    ($($path:literal),* $(,)?) => {
        &[$(($path, include_str!(concat!("../src/", $path)))),*]
    };
}

/// Every source file of the crate.
const SOURCES: &[(&str, &str)] = sources![
    "admin.rs",
    "api_worker_scheduler.rs",
    "awaited_action_db/awaited_action.rs",
    "awaited_action_db/mod.rs",
    "cache_lookup_scheduler.rs",
    "default_scheduler_factory.rs",
    "fleet_census.rs",
    "grpc_scheduler.rs",
    "historical_resource_scheduler.rs",
    "journal.rs",
    "known_platform_property_provider.rs",
    "leader_lease.rs",
    "lib.rs",
    "liveness.rs",
    "match_outcome.rs",
    "memory_awaited_action_db.rs",
    "mock_scheduler.rs",
    "platform_property_manager.rs",
    "pod_facts.rs",
    "property_modifier_scheduler.rs",
    "resource_sketch.rs",
    "simple_scheduler.rs",
    "simple_scheduler_state_manager.rs",
    "unsatisfiable_tracker.rs",
    "worker.rs",
    "worker_capability_index.rs",
    "worker_registry.rs",
    "worker_scheduler.rs",
];

/// Awaits under a lock that are allowed, and why.
#[derive(Clone, Copy, Debug)]
struct Allowed {
    file: &'static str,
    what: What,
    /// The scopes it is allowed in, by the lock they hold (a field, a
    /// locked type for its methods, or the helper for its argument); empty
    /// for any.
    under: &'static [&'static str],
    why: &'static str,
}

#[derive(Clone, Copy, Debug)]
enum What {
    /// Every await in the scopes of the lock held in this field.
    Lock(&'static str),
    /// An await of a call by this name, or on a receiver by this name.
    Callee(&'static str),
    /// An await of an async method of this locked type itself, checked
    /// where that method is defined.
    OwnMethods(&'static str),
}

/// What the helper's argument and the worker lock's own methods may await.
const UNDER_THE_WORKER_LOCK: &[&str] = &[HELPER, "ApiWorkerSchedulerImpl"];

const ALLOWED: &[Allowed] = &[
    Allowed {
        file: "api_worker_scheduler.rs",
        what: What::Callee("decide"),
        under: &["inner"],
        why: "the helper's own call of its argument: the one place the worker lock is held \
              across an await, inside a deferral, so no journal wait happens under it",
    },
    Allowed {
        file: "api_worker_scheduler.rs",
        what: What::OwnMethods("ApiWorkerSchedulerImpl"),
        under: UNDER_THE_WORKER_LOCK,
        why: "checked inside the method",
    },
    Allowed {
        file: "api_worker_scheduler.rs",
        what: What::Callee("worker_state_manager"),
        under: &["ApiWorkerSchedulerImpl"],
        why: "a change to the in-memory state, its journal wait deferred past the worker lock",
    },
    Allowed {
        file: "api_worker_scheduler.rs",
        what: What::Callee("requeue_lost_operations"),
        under: UNDER_THE_WORKER_LOCK,
        why: "changes to the in-memory state, their journal wait deferred past the worker lock",
    },
    Allowed {
        file: "api_worker_scheduler.rs",
        what: What::Callee("worker_registry"),
        under: &[HELPER],
        why: "a memory lock whose holders never await, taken after the worker lock and never \
              before it, so the registry and the worker map change together",
    },
    Allowed {
        file: "api_worker_scheduler.rs",
        what: What::Callee("executing_by_worker"),
        under: &["executing_listing"],
        why: "one listing at a time of the in-memory executing operations, for a burst of \
              reconnects",
    },
    Allowed {
        file: "memory_awaited_action_db.rs",
        what: What::OwnMethods("AwaitedActionDbImpl"),
        under: &["inner", "AwaitedActionDbImpl"],
        why: "checked inside the method",
    },
    Allowed {
        file: "memory_awaited_action_db.rs",
        what: What::Callee("client_operation_to_awaited_action"),
        under: &["AwaitedActionDbImpl"],
        why: "an evicting map with no removal callbacks and entries whose unref is empty; it lets \
              go of its own lock before awaiting either, so its awaits finish without suspending",
    },
    Allowed {
        file: "journal.rs",
        what: What::Lock("snapshotting"),
        under: &[],
        why: "one snapshot at a time across its store writes: two flips in the wrong order would \
              compact away log the current snapshot needs",
    },
    Allowed {
        file: "simple_scheduler_state_manager.rs",
        what: What::Callee("timeout_operation_id_in_turn"),
        under: &["timeout_operation_mux"],
        why: "one timeout at a time across its re-check and in-memory write, inside a deferral; \
              the journal wait is taken after it is let go",
    },
    Allowed {
        file: "mock_scheduler.rs",
        what: What::Lock("rx_call"),
        under: &[],
        why: "a test double serialising its expectations",
    },
    Allowed {
        file: "mock_scheduler.rs",
        what: What::Lock("rx_resp"),
        under: &[],
        why: "a test double serialising its expectations",
    },
];

/// The function that takes the worker lock itself and runs its argument
/// under it.
const HELPER: &str = "decide_under_lock";

/// An await, or a macro that awaits, inside a lock scope.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Finding {
    file: String,
    line: usize,
    /// The field whose lock is held, the locked type, or the helper.
    lock: String,
    /// The call awaited and its receiver, when they can be read.
    callee: String,
    receiver: String,
    /// The locked type whose own async method the callee is, called on
    /// the guard or on `self`.
    own_method: Option<String>,
}

/// `src` with comments, string and char literals blanked, newlines kept.
fn strip(src: &str) -> Vec<u8> {
    let b = src.as_bytes();
    let mut out = b.to_vec();
    let blank = |out: &mut Vec<u8>, from: usize, to: usize| {
        for c in &mut out[from..to.min(b.len())] {
            if *c != b'\n' {
                *c = b' ';
            }
        }
    };
    let mut i = 0;
    while i < b.len() {
        if b[i..].starts_with(b"//") {
            let end = b[i..]
                .iter()
                .position(|&c| c == b'\n')
                .map_or(b.len(), |n| i + n);
            blank(&mut out, i, end);
            i = end;
        } else if b[i..].starts_with(b"/*") {
            let end = find(b, b"*/", i + 2).map_or(b.len(), |n| n + 2);
            blank(&mut out, i, end);
            i = end;
        } else if b[i] == b'r'
            && (i == 0 || !is_ident(b[i - 1]))
            && b[i + 1..].iter().take_while(|&&c| c == b'#').count() + i + 1 < b.len()
            && b[i + 1 + b[i + 1..].iter().take_while(|&&c| c == b'#').count()] == b'"'
        {
            let hashes = b[i + 1..].iter().take_while(|&&c| c == b'#').count();
            let mut close = vec![b'"'];
            close.extend(std::iter::repeat_n(b'#', hashes));
            let end = find(b, &close, i + 2 + hashes).map_or(b.len(), |n| n + close.len());
            blank(&mut out, i, end);
            i = end;
        } else if b[i] == b'"' {
            let mut j = i + 1;
            while j < b.len() && b[j] != b'"' {
                j += if b[j] == b'\\' { 2 } else { 1 };
            }
            blank(&mut out, i, j + 1);
            i = j + 1;
        } else if b[i] == b'\'' {
            // A char literal, not a lifetime: 'x', '\n', '\u{..}'.
            let len = if b.get(i + 1) == Some(&b'\\') {
                b[i + 2..].iter().position(|&c| c == b'\'').map(|n| n + 3)
            } else if b.get(i + 2) == Some(&b'\'') {
                Some(3)
            } else {
                None
            };
            if let Some(len) = len {
                blank(&mut out, i, i + len);
                i += len;
            } else {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    out
}

const fn is_ident(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

fn find(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if from > hay.len() {
        return None;
    }
    hay[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|n| n + from)
}

/// Every position of `word` that is not part of a longer identifier.
fn words(s: &[u8], word: &str) -> Vec<usize> {
    let w = word.as_bytes();
    let mut at = Vec::new();
    let mut from = 0;
    while let Some(i) = find(s, w, from) {
        let before = i == 0 || !is_ident(s[i - 1]);
        let after = s.get(i + w.len()).is_none_or(|&c| !is_ident(c));
        if before && after {
            at.push(i);
        }
        from = i + 1;
    }
    at
}

/// The index of the bracket closing the one at `open`.
fn closing(s: &[u8], open: usize) -> usize {
    let mut depth = 0usize;
    for (i, &c) in s.iter().enumerate().skip(open) {
        match c {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth -= 1;
                if depth == 0 {
                    return i;
                }
            }
            _ => {}
        }
    }
    s.len()
}

/// The end of the block that `at` is in.
fn block_end(s: &[u8], at: usize) -> usize {
    let mut depth = 0usize;
    for (i, &c) in s.iter().enumerate().skip(at) {
        match c {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' if depth == 0 => return i,
            b')' | b']' | b'}' => depth -= 1,
            _ => {}
        }
    }
    s.len()
}

/// Where the statement holding `at` starts.
fn statement_start(s: &[u8], at: usize) -> usize {
    let mut depth = 0usize;
    for i in (0..at).rev() {
        match s[i] {
            b')' | b']' => depth += 1,
            b'(' | b'[' | b'{' | b'}' | b';' | b',' if depth == 0 => return i + 1,
            b'(' | b'[' => depth -= 1,
            _ => {}
        }
    }
    0
}

/// Where the statement holding `at` ends: its `;`, the end of the block it
/// is the tail of, or the end of the block-like expression it is.
fn statement_end(s: &[u8], at: usize) -> usize {
    let mut depth = 0usize;
    let mut i = at;
    while i < s.len() {
        match s[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' | b';' | b',' if depth == 0 => return i,
            b')' | b']' | b'}' => {
                depth -= 1;
                if depth == 0 && s[i] == b'}' {
                    let next = s[i + 1..]
                        .iter()
                        .position(|c| !c.is_ascii_whitespace())
                        .map_or(s.len(), |n| i + 1 + n);
                    let follows = &s[next.min(s.len())..];
                    if !(follows.starts_with(b"else")
                        || matches!(follows.first(), Some(b'.' | b'?' | b')' | b';' | b',')))
                    {
                        return i;
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    s.len()
}

const fn skip_space_back(s: &[u8], mut i: usize) -> usize {
    while i > 0 && s[i - 1].is_ascii_whitespace() {
        i -= 1;
    }
    i
}

/// The identifier that ends at `end`.
fn ident_before(s: &[u8], end: usize) -> (usize, String) {
    let mut start = end;
    while start > 0 && is_ident(s[start - 1]) {
        start -= 1;
    }
    (start, String::from_utf8_lossy(&s[start..end]).into_owned())
}

/// What `.await` at `at` awaits: the call's name and its receiver.
fn awaited(s: &[u8], at: usize) -> (String, String) {
    let mut end = skip_space_back(s, at);
    if end > 0 && s[end - 1] == b')' {
        let mut depth = 0usize;
        let mut i = end;
        while i > 0 {
            i -= 1;
            match s[i] {
                b')' => depth += 1,
                b'(' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
        }
        end = skip_space_back(s, i);
        // A generic call: `name::<T>(..)`.
        if end > 0 && s[end - 1] == b'>' {
            while end > 0 && s[end - 1] != b':' {
                end -= 1;
            }
            end = end.saturating_sub(2);
        }
    }
    let (start, callee) = ident_before(s, end);
    let dot = skip_space_back(s, start);
    let receiver = if dot > 0 && s[dot - 1] == b'.' {
        let mut end = skip_space_back(s, dot - 1);
        if end > 0 && s[end - 1] == b')' {
            // `call(..).method`: name the call.
            let mut depth = 0usize;
            while end > 0 {
                end -= 1;
                match s[end] {
                    b')' => depth += 1,
                    b'(' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            end = skip_space_back(s, end);
        }
        ident_before(s, end).1
    } else {
        String::new()
    };
    (callee, receiver)
}

/// Fields declared as an `RwLock`, and the types held behind a lock.
fn declared_locks(files: &[(&str, Vec<u8>)]) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut rw_fields = BTreeSet::new();
    let mut held = BTreeSet::new();
    let mut structs = BTreeSet::new();
    for (_, s) in files {
        for at in words(s, "struct") {
            let rest = &s[at + 6..];
            let skip = rest.iter().take_while(|c| c.is_ascii_whitespace()).count();
            let len = rest[skip..].iter().take_while(|&&c| is_ident(c)).count();
            structs.insert(String::from_utf8_lossy(&rest[skip..skip + len]).into_owned());
        }
        for kind in ["Mutex", "RwLock"] {
            for at in words(s, kind) {
                if s.get(at + kind.len()) != Some(&b'<') {
                    continue;
                }
                let inner = &s[at + kind.len() + 1..];
                let len = inner.iter().take_while(|&&c| is_ident(c)).count();
                held.insert(String::from_utf8_lossy(&inner[..len]).into_owned());
                if kind == "RwLock" {
                    let line_start = s[..at]
                        .iter()
                        .rposition(|&c| c == b'\n')
                        .map_or(0, |n| n + 1);
                    if let Some(colon) = s[line_start..at].iter().position(|&c| c == b':') {
                        let end = skip_space_back(s, line_start + colon);
                        rw_fields.insert(ident_before(s, end).1);
                    }
                }
            }
        }
    }
    held.retain(|ty| structs.contains(ty));
    (rw_fields, held)
}

/// The type an `impl` header at `at` (up to its `{`) is for.
fn impl_self_type(header: &[u8]) -> String {
    let text = String::from_utf8_lossy(header);
    let after = text.rsplit(" for ").next().unwrap_or_default();
    let after = if after.len() == text.len() {
        // `impl<..> Type<..>`: past the impl's own generics.
        let rest = text.trim_start_matches("impl").trim_start();
        if rest.starts_with('<') {
            let bytes = rest.as_bytes();
            let mut depth = 0usize;
            let mut end = 0;
            for (i, &c) in bytes.iter().enumerate() {
                match c {
                    b'<' => depth += 1,
                    // The arrow of an `Fn() -> T` bound.
                    b'>' if i > 0 && bytes[i - 1] == b'-' => {}
                    b'>' => {
                        depth -= 1;
                        if depth == 0 {
                            end = i + 1;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            rest[end..].to_string()
        } else {
            rest.to_string()
        }
    } else {
        after.to_string()
    };
    let path: String = after
        .trim_start()
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == ':')
        .collect();
    path.rsplit("::").next().unwrap_or_default().to_string()
}

/// A stretch of a file run with a lock held.
struct Scope {
    from: usize,
    to: usize,
    lock: String,
    /// The names the locked state goes by inside the scope.
    holders: Vec<String>,
    /// The locked type, when the scope is one of its methods.
    ty: Option<String>,
}

fn lock_scopes(s: &[u8], rw_fields: &BTreeSet<String>) -> Vec<Scope> {
    let mut scopes = Vec::new();
    for (method, rw) in [("lock", false), ("read", true), ("write", true)] {
        for at in words(s, method) {
            if at == 0 || s[at - 1] != b'.' || !s[at + method.len()..].starts_with(b"()") {
                continue;
            }
            let (_, receiver) = ident_before(s, skip_space_back(s, at - 1));
            if rw && !rw_fields.contains(&receiver) {
                continue;
            }
            let mut from = at + method.len() + 2;
            let rest = &s[from..];
            let space = rest.iter().take_while(|c| c.is_ascii_whitespace()).count();
            if rest[space..].starts_with(b".await") {
                from += space + 6;
            }
            let start = statement_start(s, at);
            let head = String::from_utf8_lossy(&s[start..at]);
            let head = head.trim_start();
            let after = s[from..].iter().position(|c| !c.is_ascii_whitespace());
            let bound = head.starts_with("let ") && after.is_some_and(|n| s[from + n] == b';');
            let scope = if bound {
                let name = head["let ".len()..]
                    .trim_start()
                    .trim_start_matches("mut ")
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_')
                    .collect::<String>();
                let mut to = block_end(s, from);
                let dropped = format!("drop({name})");
                if let Some(at) = find(&s[..to], dropped.as_bytes(), from) {
                    to = at;
                }
                Scope {
                    from,
                    to,
                    lock: receiver,
                    holders: vec![name],
                    ty: None,
                }
            } else {
                let to = if head.starts_with("if ") && !head.starts_with("if let ") {
                    find(s, b"{", from).unwrap_or(s.len())
                } else {
                    statement_end(s, from)
                };
                Scope {
                    from,
                    to,
                    lock: receiver,
                    holders: vec!["await".to_string()],
                    ty: None,
                }
            };
            scopes.push(scope);
        }
    }
    for at in words(s, HELPER) {
        let open = at + HELPER.len();
        if s.get(open) != Some(&b'(') || s[..at].ends_with(b"fn ") {
            continue;
        }
        let to = closing(s, open);
        let arg = String::from_utf8_lossy(&s[open + 1..to]);
        let param = arg
            .split('|')
            .nth(1)
            .unwrap_or_default()
            .trim()
            .trim_start_matches("mut ")
            .to_string();
        scopes.push(Scope {
            from: open,
            to,
            lock: HELPER.to_string(),
            holders: vec![param],
            ty: None,
        });
    }
    scopes
}

/// The methods of each locked type, as scopes, and the names of its async
/// methods.
fn method_scopes(s: &[u8], held: &BTreeSet<String>) -> (Vec<Scope>, BTreeSet<(String, String)>) {
    let mut scopes = Vec::new();
    let mut own_async = BTreeSet::new();
    for at in words(s, "impl") {
        let Some(open) = find(s, b"{", at) else {
            continue;
        };
        if s[at..open].contains(&b';') {
            continue;
        }
        let ty = impl_self_type(&s[at..open]);
        if !held.contains(&ty) {
            continue;
        }
        let close = closing(s, open);
        for fn_at in words(&s[..close], "fn") {
            if fn_at < open {
                continue;
            }
            let is_async = s[..fn_at].trim_ascii_end().ends_with(b"async");
            let name_from = fn_at
                + 2
                + s[fn_at + 2..]
                    .iter()
                    .take_while(|c| c.is_ascii_whitespace())
                    .count();
            let name_len = s[name_from..].iter().take_while(|&&c| is_ident(c)).count();
            let name = String::from_utf8_lossy(&s[name_from..name_from + name_len]).into_owned();
            let Some(body) = find(s, b"{", name_from) else {
                continue;
            };
            if s[name_from..body].contains(&b';') {
                continue;
            }
            if is_async {
                own_async.insert((ty.clone(), name));
            }
            scopes.push(Scope {
                from: body,
                to: closing(s, body),
                lock: ty.clone(),
                holders: vec!["self".to_string()],
                ty: Some(ty.clone()),
            });
        }
    }
    (scopes, own_async)
}

/// Blanks every `#[cfg(test)] mod .. { .. }`.
fn without_test_modules(mut s: Vec<u8>) -> Vec<u8> {
    let mut from = 0;
    while let Some(at) = find(&s, b"#[cfg(test)]", from) {
        from = at + 1;
        let rest = &s[at + 12..];
        let space = rest.iter().take_while(|c| c.is_ascii_whitespace()).count();
        if !rest[space..].starts_with(b"mod ") {
            continue;
        }
        let Some(open) = find(&s, b"{", at) else {
            break;
        };
        let end = closing(&s, open).min(s.len() - 1);
        for c in &mut s[at..=end] {
            if *c != b'\n' {
                *c = b' ';
            }
        }
    }
    s
}

/// Every await, or awaiting macro, inside a lock scope of `files`.
fn scan(files: &[(&str, &str)]) -> Vec<Finding> {
    let stripped: Vec<(&str, Vec<u8>)> = files
        .iter()
        .map(|(name, src)| (*name, without_test_modules(strip(src))))
        .collect();
    let (rw_fields, held) = declared_locks(&stripped);
    let mut findings = Vec::new();
    for (name, s) in &stripped {
        let (methods, own_async) = method_scopes(s, &held);
        let mut scopes = lock_scopes(s, &rw_fields);
        scopes.extend(methods);
        let mut seen = BTreeSet::new();
        for scope in &scopes {
            let body = &s[scope.from..scope.to.min(s.len())];
            let mut at: Vec<usize> = find_all(body, b".await")
                .into_iter()
                .filter(|&i| body.get(i + 6).is_none_or(|&c| !is_ident(c)))
                .collect();
            for mac in ["select!", "join!", "try_join!"] {
                at.extend(
                    find_all(body, mac.as_bytes())
                        .into_iter()
                        .filter(|&i| i == 0 || !is_ident(body[i - 1])),
                );
            }
            for i in at {
                let pos = scope.from + i;
                let (callee, receiver) = if s[pos] == b'.' {
                    awaited(s, pos)
                } else {
                    let (_, mac) = ident_before(
                        s,
                        pos + body[i..].iter().take_while(|&&c| is_ident(c)).count(),
                    );
                    (mac, String::new())
                };
                let own_method = own_async
                    .iter()
                    .find(|(ty, method)| {
                        *method == callee
                            && scope.ty.as_ref().is_none_or(|own| own == ty)
                            && scope.holders.contains(&receiver)
                    })
                    .map(|(ty, _)| ty.clone());
                let line = s[..pos].split(|&c| c == b'\n').count();
                if seen.insert((line, callee.clone(), scope.lock.clone())) {
                    findings.push(Finding {
                        file: (*name).to_string(),
                        line,
                        lock: scope.lock.clone(),
                        callee,
                        receiver,
                        own_method,
                    });
                }
            }
        }
    }
    findings
}

fn find_all(hay: &[u8], needle: &[u8]) -> Vec<usize> {
    let mut at = Vec::new();
    let mut from = 0;
    while let Some(i) = find(hay, needle, from) {
        at.push(i);
        from = i + 1;
    }
    at
}

fn allows(entry: &Allowed, finding: &Finding) -> bool {
    if finding.file != entry.file
        || !(entry.under.is_empty() || entry.under.contains(&finding.lock.as_str()))
    {
        return false;
    }
    match entry.what {
        What::Lock(lock) => finding.lock == lock,
        What::Callee(callee) => finding.callee == callee || finding.receiver == callee,
        What::OwnMethods(ty) => finding.own_method.as_deref() == Some(ty),
    }
}

/// What is wrong with `files` against `allowed`: awaits nothing allows, and
/// entries that allow nothing.
fn problems(files: &[(&str, &str)], allowed: &[Allowed]) -> Vec<String> {
    let findings = scan(files);
    let mut problems: Vec<String> = findings
        .iter()
        .filter(|finding| !allowed.iter().any(|entry| allows(entry, finding)))
        .map(|f| {
            format!(
                "{}:{} awaits `{}` (on `{}`) with `{}` held",
                f.file, f.line, f.callee, f.receiver, f.lock
            )
        })
        .collect();
    for entry in allowed {
        if !findings.iter().any(|finding| allows(entry, finding)) {
            problems.push(format!(
                "{}: {:?} ({}) allows nothing any more; remove it",
                entry.file, entry.what, entry.why
            ));
        }
    }
    problems
}

/// `std::sync` locks in async code block the runtime and are not checked by
/// anything here.
fn std_locks(files: &[(&str, &str)]) -> Vec<String> {
    let mut found = Vec::new();
    for (name, src) in files {
        let s = String::from_utf8_lossy(&strip(src)).into_owned();
        let mut flagged = s.contains("std::sync::Mutex") || s.contains("std::sync::RwLock");
        for (at, _) in s.match_indices("use std::sync::{") {
            let end = s[at..].find('}').map_or(s.len(), |n| at + n);
            let list = &s[at..end];
            flagged |= list
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .any(|word| word == "Mutex" || word == "RwLock");
        }
        if flagged {
            found.push((*name).to_string());
        }
    }
    found
}

#[test]
fn no_lock_is_held_across_an_await_except_as_allowed() {
    let problems = problems(SOURCES, ALLOWED);
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn no_std_lock_in_async_code() {
    assert_eq!(std_locks(SOURCES), Vec::<String>::new());
}

/// The list above is every source file there is. Read from the source
/// tree cargo names when it runs the test, which a sandboxed build has
/// not; the list is checked wherever it is. Read at run time: a path built
/// into the binary would be the sandbox's.
#[test]
fn every_source_file_is_scanned() {
    let Some(manifest_dir) = std::env::var_os("CARGO_MANIFEST_DIR") else {
        return;
    };
    let root = std::path::Path::new(&manifest_dir).join("src");
    let Ok(_) = std::fs::read_dir(&root) else {
        return;
    };
    let mut on_disk = BTreeSet::new();
    let mut dirs = vec![root.clone()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir)
            .expect("a source directory")
            .flatten()
        {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                let relative = path.strip_prefix(&root).expect("under src");
                on_disk.insert(relative.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    let listed: BTreeSet<String> = SOURCES
        .iter()
        .map(|(name, _)| (*name).to_string())
        .collect();
    assert_eq!(
        listed, on_disk,
        "add new source files to SOURCES and to compile_data"
    );
}

fn planted(src: &str) -> Vec<String> {
    problems(&[("planted.rs", src)], &[])
}

#[test]
fn a_guard_held_across_an_await_is_found() {
    let found = planted(
        "struct S { m: async_lock::Mutex<u8> }
         impl S { async fn f(&self) { let g = self.m.lock().await; other().await; } }",
    );
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("awaits `other`"), "{found:?}");
}

#[test]
fn a_guard_let_go_first_is_not() {
    assert_eq!(
        planted(
            "async fn f(m: &M) { let g = m.lock().await; let x = *g; drop(g); other(x).await; }
             async fn h(m: &M) { { let g = m.lock().await; } other().await; }"
        ),
        Vec::<String>::new()
    );
}

#[test]
fn a_temporary_lives_to_the_end_of_its_statement() {
    let found = planted(
        "async fn f(m: &M) {
             m.lock().await.run(other().await);
             let x = m.lock().await.value;
             if m.lock().await.flag { other().await; }
             other().await;
         }",
    );
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].starts_with("planted.rs:2 "), "{found:?}");
}

#[test]
fn a_match_on_a_temporary_holds_it_through_the_arms() {
    let found = planted(
        "async fn f(m: &M) { match m.lock().await.state() { A => other().await, B => {} } }",
    );
    assert_eq!(found.len(), 1, "{found:?}");
}

#[test]
fn a_method_of_a_locked_type_runs_under_the_lock() {
    let found = planted(
        "struct Inner;
         struct S { inner: Mutex<Inner> }
         impl Inner { async fn f(&mut self) { other().await; } fn g(&self) {} }",
    );
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("with `Inner` held"), "{found:?}");
}

#[test]
fn only_a_field_declared_as_an_rwlock_is_read_as_one() {
    let found = planted(
        "struct S { workers: Arc<RwLock<u8>>, journal: Journal }
         impl S {
             async fn f(&self) { let w = self.workers.read().await; other().await; }
             async fn g(&self) { let j = self.journal.read().await; other().await; }
         }",
    );
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("with `workers` held"), "{found:?}");
}

#[test]
fn select_and_join_count_as_awaits() {
    let found = planted(
        "async fn f(m: &M) {
             let g = m.lock().await;
             tokio::select! { _ = a() => {}, _ = b() => {} }
             futures::join!(a(), b());
         }",
    );
    assert_eq!(found.len(), 2, "{found:?}");
}

#[test]
fn comments_strings_and_unit_tests_are_not_code() {
    assert_eq!(
        planted(
            "async fn f(m: &M) {
                 let g = m.lock().await;
                 // other().await
                 let s = \"other().await\";
             }
             #[cfg(test)]
             mod tests { async fn t(m: &M) { let g = m.lock().await; other().await; } }"
        ),
        Vec::<String>::new()
    );
}

#[test]
fn the_helpers_argument_runs_under_the_lock() {
    let found = planted(
        "struct Inner;
         struct S { inner: Mutex<Inner> }
         impl Inner { async fn own(&mut self) {} }
         impl S {
             async fn f(&self) {
                 self.decide_under_lock(async |inner| { inner.own().await; other().await }).await;
             }
         }",
    );
    // The own method is still a finding here: nothing allows it.
    assert_eq!(found.len(), 2, "{found:?}");
    let allowed = [Allowed {
        file: "planted.rs",
        what: What::OwnMethods("Inner"),
        under: &[HELPER],
        why: "",
    }];
    let src = "struct Inner;
         struct S { inner: Mutex<Inner> }
         impl Inner { async fn own(&mut self) {} }
         impl S {
             async fn f(&self) {
                 self.decide_under_lock(async |inner| { inner.own().await; other().await }).await;
             }
         }";
    let found = problems(&[("planted.rs", src)], &allowed);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("awaits `other`"), "{found:?}");
}

/// An await put back under either lock whose entry names one call fails:
/// the entry allows that call and nothing else.
#[test]
fn a_journal_wait_under_a_lock_allowed_one_call_is_found() {
    for (file, taken) in [
        (
            "simple_scheduler_state_manager.rs",
            "let _lock = self.timeout_operation_mux.lock().await;",
        ),
        (
            "api_worker_scheduler.rs",
            "let mut listing = self.executing_listing.lock().await;",
        ),
    ] {
        let sources: Vec<(&str, String)> = SOURCES
            .iter()
            .map(|(name, src)| {
                if *name != file {
                    return (*name, (*src).to_string());
                }
                assert!(src.contains(taken), "{file}: the lock moved");
                let planted = format!("{taken} deferred.durable().await?;");
                (*name, src.replacen(taken, &planted, 1))
            })
            .collect();
        let files: Vec<(&str, &str)> = sources
            .iter()
            .map(|(name, src)| (*name, src.as_str()))
            .collect();
        let found = problems(&files, ALLOWED);
        assert_eq!(found.len(), 1, "{file}: {found:?}");
        assert!(found[0].contains("awaits `durable`"), "{found:?}");
    }
}

#[test]
fn an_entry_that_allows_nothing_fails() {
    let allowed = [Allowed {
        file: "planted.rs",
        what: What::Lock("gone"),
        under: &[],
        why: "",
    }];
    let found = problems(&[("planted.rs", "fn f() {}")], &allowed);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("allows nothing"), "{found:?}");
}

#[test]
fn a_std_lock_is_found() {
    assert_eq!(
        std_locks(&[
            ("a.rs", "use std::sync::{Arc, Mutex};"),
            ("b.rs", "use std::sync::Arc; use parking_lot::Mutex;"),
        ]),
        vec!["a.rs".to_string()]
    );
}

#[test]
fn an_own_method_is_allowed_only_where_its_entry_says() {
    let allowed = [Allowed {
        file: "planted.rs",
        what: What::OwnMethods("Inner"),
        under: &[HELPER],
        why: "",
    }];
    let found = problems(
        &[(
            "planted.rs",
            "struct Inner;
             struct S { inner: Mutex<Inner> }
             impl Inner { async fn own(&mut self) {} }
             impl S { async fn f(&self) { let mut inner = self.inner.lock().await; inner.own().await; } }",
        )],
        &allowed,
    );
    // Under a plain guard, with no deferral, it is a finding.
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found[0].contains("awaits `own`"), "{found:?}");
}

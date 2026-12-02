// Copyright 2024-2025 Trace Machina, Inc. All rights reserved.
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

use core::fmt::Debug;

use futures::Stream;
use redis::aio::ConnectionLike;
use redis::{Arg, ErrorKind, RedisError, Value};
use tracing::error;

use crate::redis_utils::aggregate_types::RedisCursorData;
use crate::redis_utils::ft_cursor_read::ft_cursor_read;

#[derive(Debug)]
pub(crate) struct FtAggregateCursor {
    pub count: u64,
    pub max_idle: u64,
}

#[derive(Debug)]
pub(crate) struct FtAggregateOptions {
    /// Small fields whose values must be captured before sorting.
    pub load: Vec<String>,
    /// Large fields loaded only as each sorted cursor page is consumed.
    pub load_after_sort: Vec<String>,
    /// Optional `FILTER` expression applied before `SORTBY`, used to page
    /// past `RediSearch`'s `MAXAGGREGATERESULTS` cap on sorted listings.
    pub filter: Option<String>,
    pub cursor: FtAggregateCursor,
    pub sort_by: Vec<String>,
    /// Sort direction for every key in `sort_by`.
    pub sort_desc: bool,
}

#[derive(Debug)]
pub(crate) enum FtAggregateItem {
    Row(Value),
    /// Emitted once after the final cursor page of a window is drained.
    /// `total` is `RediSearch`'s pre-filter match count from the first page;
    /// `raw_count` is the total number of raw rows returned across all pages
    /// of the window (including nil/empty rows dropped during parsing);
    /// `dropped_rows` is how many rows were dropped as nil/empty.
    WindowEnd {
        total: i64,
        raw_count: usize,
        dropped_rows: usize,
    },
}

/// Per-query `FT.AGGREGATE` timeout in milliseconds.
///
/// `RediSearch`'s module default (≈500 ms) is far too tight for the
/// scheduler's awaited-action index under any meaningful load: queries
/// time out, `NativeLink` surfaces them as parse errors, and the dedup
/// lookup fails. When dedup fails the scheduler creates a duplicate
/// operation for an action that is already in flight — observed as
/// "two same actions running on different PRs" with each running the
/// full `max_action_executing_timeout_s` window before completing. Pass an
/// explicit value generous enough to absorb 1M+ document scans on a
/// busy `RediSearch` instance.
const FT_AGGREGATE_TIMEOUT_MS: u64 = 10_000;

/// The bound on a sorted aggregate. `RediSearch` sorts only this many rows
/// and returns no more, and without it the bound is ten.
const FT_AGGREGATE_SORT_MAX: u64 = 1_000_000;

/// Calls `FT.AGGREGATE` in redis. redis-rs does not properly support this command
/// so we have to manually handle it.
pub(crate) async fn ft_aggregate<C>(
    mut connection_manager: C,
    index: String,
    query: String,
    options: FtAggregateOptions,
) -> Result<impl Stream<Item = Result<FtAggregateItem, RedisError>> + Send, RedisError>
where
    C: ConnectionLike + Send,
{
    struct State<C: ConnectionLike> {
        connection_manager: C,
        index: String,
        data: RedisCursorData,
        total: i64,
        raw_count: usize,
        dropped_rows: usize,
    }

    let mut cmd = redis::cmd("FT.AGGREGATE");
    let mut ft_aggregate_cmd = cmd
        .arg(&index)
        .arg(&query)
        .arg("TIMEOUT")
        .arg(FT_AGGREGATE_TIMEOUT_MS)
        .arg("LOAD")
        .arg(options.load.len())
        .arg(&options.load)
        .arg("WITHCURSOR")
        .arg("COUNT")
        .arg(options.cursor.count)
        .arg("MAXIDLE")
        .arg(options.cursor.max_idle);
    if let Some(filter) = &options.filter {
        ft_aggregate_cmd = ft_aggregate_cmd.arg("FILTER").arg(filter);
    }
    ft_aggregate_cmd = ft_aggregate_cmd
        .arg("SORTBY")
        .arg(options.sort_by.len() * 2);
    let direction = if options.sort_desc { "DESC" } else { "ASC" };
    for key in &options.sort_by {
        ft_aggregate_cmd = ft_aggregate_cmd.arg(key).arg(direction);
    }
    if !options.sort_by.is_empty() {
        // A SORTBY without MAX makes RediSearch return ten rows, whatever
        // the cursor's COUNT says: with 300 actions queued the scheduler
        // listed 10, the matching pass took 10 per pass, the abandoned
        // sweep retired 10 a minute, and the provisioner read demand as
        // 10. MAX is the sort's bound, so it has to cover the whole set.
        ft_aggregate_cmd = ft_aggregate_cmd.arg("MAX").arg(FT_AGGREGATE_SORT_MAX);
    }
    if !options.load_after_sort.is_empty() {
        ft_aggregate_cmd = ft_aggregate_cmd
            .arg("LOAD")
            .arg(options.load_after_sort.len())
            .arg(&options.load_after_sort);
    }
    let res = ft_aggregate_cmd
        .query_async::<Value>(&mut connection_manager)
        .await;
    let data = match res {
        Ok(d) => d,
        Err(e) => {
            let all_args: Vec<_> = ft_aggregate_cmd
                .args_iter()
                .map(|a| match a {
                    Arg::Simple(bytes) => match str::from_utf8(bytes) {
                        Ok(s) => s.to_string(),
                        Err(_) => format!("{bytes:?}"),
                    },
                    other => {
                        format!("{other:?}")
                    }
                })
                .collect();
            error!(
                ?e,
                index,
                ?query,
                ?options,
                ?all_args,
                "Error calling ft.aggregate"
            );
            return Err(e);
        }
    };

    let first_page: RedisCursorData = data.try_into()?;
    let total = first_page.total;
    let raw_count = first_page.raw_count;
    let dropped_rows = first_page.dropped_rows;
    let state = State {
        connection_manager,
        index,
        data: first_page,
        total,
        raw_count,
        dropped_rows,
    };

    Ok(futures::stream::unfold(
        Some(state),
        move |maybe_state| async move {
            let mut state = maybe_state?;
            loop {
                if let Some(map) = state.data.data.pop_front() {
                    return Some((Ok(FtAggregateItem::Row(map)), Some(state)));
                }
                if state.data.cursor == 0 {
                    return Some((
                        Ok(FtAggregateItem::WindowEnd {
                            total: state.total,
                            raw_count: state.raw_count,
                            dropped_rows: state.dropped_rows,
                        }),
                        None,
                    ));
                }
                let data_res = ft_cursor_read(
                    &mut state.connection_manager,
                    state.index.clone(),
                    state.data.cursor,
                )
                .await;
                state.data = match data_res {
                    Ok(data) => {
                        state.raw_count = state.raw_count.saturating_add(data.raw_count);
                        state.dropped_rows = state.dropped_rows.saturating_add(data.dropped_rows);
                        data
                    }
                    Err(err) => return Some((Err(err), None)),
                };
            }
        },
    ))
}

pub(crate) fn resp2_data_parse(
    output: &mut RedisCursorData,
    results_array: &[Value],
) -> Result<(), RedisError> {
    let mut results_iter = results_array.iter();
    match results_iter.next() {
        Some(Value::Int(t)) => {
            output.total = *t;
        }
        Some(other) => {
            error!(?other, "Non-int for first value in ft.aggregate");
            return Err(RedisError::from((
                ErrorKind::Parse,
                "Non int for aggregate total",
                format!("{other:?}"),
            )));
        }
        None => {
            error!("No items in results array for ft.aggregate!");
            return Err(RedisError::from((
                ErrorKind::Parse,
                "No items in results array for ft.aggregate",
            )));
        }
    }

    for item in results_iter {
        output.raw_count = output.raw_count.saturating_add(1);
        match item {
            // A document deleted, expired, or rewritten between the sort
            // phase and the deferred LOAD phase comes back as an empty array
            // in RESP2 (the counterpart to `extra_attributes: Nil` in RESP3).
            // Drop it instead of failing the whole aggregate.
            Value::Array(items) if items.is_empty() => {
                output.dropped_rows = output.dropped_rows.saturating_add(1);
                continue;
            }
            Value::Array(items) if items.len() % 2 == 0 => {}
            other => {
                error!(
                    ?other,
                    "Expected an array with an even number of items, didn't get it for aggregate value"
                );
                return Err(RedisError::from((
                    ErrorKind::Parse,
                    "Expected an array with an even number of items, didn't get it for aggregate value",
                    format!("{other:?}"),
                )));
            }
        }

        output.data.push_back(item.clone());
    }
    Ok(())
}

pub(crate) fn resp3_data_parse(
    output: &mut RedisCursorData,
    results_map: &Vec<(Value, Value)>,
) -> Result<(), RedisError> {
    for (raw_key, value) in results_map {
        let Value::SimpleString(key) = raw_key else {
            return Err(RedisError::from((
                ErrorKind::Parse,
                "Expected SimpleString keys",
                format!("{raw_key:?}"),
            )));
        };
        match key.as_str() {
            "attributes" => {
                let Value::Array(attributes) = value else {
                    return Err(RedisError::from((
                        ErrorKind::Parse,
                        "Expected array for attributes",
                        format!("{value:?}"),
                    )));
                };
                if !attributes.is_empty() {
                    return Err(RedisError::from((
                        ErrorKind::Parse,
                        "Expected empty attributes",
                        format!("{attributes:?}"),
                    )));
                }
            }
            "format" => {
                let Value::SimpleString(format) = value else {
                    return Err(RedisError::from((
                        ErrorKind::Parse,
                        "Expected SimpleString for format",
                        format!("{value:?}"),
                    )));
                };
                if format.as_str() != "STRING" {
                    return Err(RedisError::from((
                        ErrorKind::Parse,
                        "Expected STRING format",
                        format.clone(),
                    )));
                }
            }
            "results" => {
                let Value::Array(values) = value else {
                    return Err(RedisError::from((
                        ErrorKind::Parse,
                        "Expected Array for results",
                        format!("{value:?}"),
                    )));
                };
                for raw_value in values {
                    output.raw_count = output.raw_count.saturating_add(1);
                    let Value::Map(value) = raw_value else {
                        return Err(RedisError::from((
                            ErrorKind::Parse,
                            "Expected list of maps in result",
                            format!("{raw_value:?}"),
                        )));
                    };
                    for (raw_map_key, raw_map_value) in value {
                        let Value::SimpleString(map_key) = raw_map_key else {
                            return Err(RedisError::from((
                                ErrorKind::Parse,
                                "Expected SimpleString keys for result maps",
                                format!("{raw_key:?}"),
                            )));
                        };
                        match map_key.as_str() {
                            "extra_attributes" => {
                                let extra_attributes_values = match raw_map_value {
                                    Value::Map(extra_attributes_values) => extra_attributes_values,
                                    // A document that expired or was deleted between
                                    // the search phase and the load phase comes back
                                    // as a row with Nil attributes. Under load this is
                                    // routine — completed awaited-action records expire
                                    // constantly — so drop the row instead of failing
                                    // the whole aggregate. Failing here surfaced to
                                    // clients as `INVALID_ARGUMENT`, which Bazel treats
                                    // as permanent, so a single expiry race killed the
                                    // build.
                                    Value::Nil => {
                                        output.dropped_rows = output.dropped_rows.saturating_add(1);
                                        continue;
                                    }
                                    other => {
                                        return Err(RedisError::from((
                                            ErrorKind::Parse,
                                            "Expected Map for extra_attributes",
                                            format!("{other:?}"),
                                        )));
                                    }
                                };
                                let mut output_array = vec![];
                                for (e_key, e_value) in extra_attributes_values {
                                    output_array.push(e_key.clone());
                                    output_array.push(e_value.clone());
                                }
                                output.data.push_back(Value::Array(output_array));
                            }
                            "values" => {
                                let Value::Array(values_values) = raw_map_value else {
                                    return Err(RedisError::from((
                                        ErrorKind::Parse,
                                        "Expected Array for values",
                                        format!("{raw_map_value:?}"),
                                    )));
                                };
                                if !values_values.is_empty() {
                                    return Err(RedisError::from((
                                        ErrorKind::Parse,
                                        "Expected empty values (all in extra_attributes)",
                                        format!("{values_values:?}"),
                                    )));
                                }
                            }
                            _ => {
                                return Err(RedisError::from((
                                    ErrorKind::Parse,
                                    "Unknown result map key",
                                    format!("{map_key:?}"),
                                )));
                            }
                        }
                    }
                }
            }
            "total_results" => {
                let Value::Int(total) = value else {
                    return Err(RedisError::from((
                        ErrorKind::Parse,
                        "Expected int for total_results",
                        format!("{value:?}"),
                    )));
                };
                output.total = *total;
            }
            "warning" => {
                let Value::Array(warnings) = value else {
                    return Err(RedisError::from((
                        ErrorKind::Parse,
                        "Expected Array for warning",
                        format!("{value:?}"),
                    )));
                };
                if !warnings.is_empty() {
                    return Err(RedisError::from((
                        ErrorKind::Parse,
                        "Expected empty warnings",
                        format!("{warnings:?}"),
                    )));
                }
            }
            _ => {
                return Err(RedisError::from((
                    ErrorKind::Parse,
                    "Unexpected key in ft.aggregate",
                    format!("{key} => {value:?}"),
                )));
            }
        }
    }
    Ok(())
}

impl TryFrom<Value> for RedisCursorData {
    type Error = RedisError;
    fn try_from(raw_value: Value) -> Result<Self, RedisError> {
        let Value::Array(value) = raw_value else {
            error!(
                ?raw_value,
                "Bad data in ft.aggregate, expected array at top-level"
            );
            return Err(RedisError::from((ErrorKind::Parse, "Expected array")));
        };
        if value.len() < 2 {
            return Err(RedisError::from((
                ErrorKind::Parse,
                "Expected at least 2 elements",
            )));
        }
        let mut output = Self::default();
        let mut value = value.into_iter();
        match value.next().unwrap() {
            Value::Array(d) => resp2_data_parse(&mut output, &d)?,
            Value::Map(d) => resp3_data_parse(&mut output, &d)?,
            other => {
                error!(
                    ?other,
                    "Bad data in ft.aggregate, expected array for results"
                );
                return Err(RedisError::from((
                    ErrorKind::Parse,
                    "Non map item",
                    format!("{other:?}"),
                )));
            }
        }
        let Value::Int(cursor) = value.next().unwrap() else {
            return Err(RedisError::from((
                ErrorKind::Parse,
                "Expected integer as last element",
            )));
        };
        output.cursor = cursor as u64;
        Ok(output)
    }
}

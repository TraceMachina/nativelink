// Copyright 2025 Trace Machina, Inc. All rights reserved.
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

use std::collections::VecDeque;

use redis::Value;

#[derive(Debug, Default)]
pub(crate) struct RedisCursorData {
    pub total: i64,
    pub cursor: u64,
    /// Number of raw rows returned by `RediSearch` in this page, including
    /// nil/empty rows dropped during parsing.
    pub raw_count: usize,
    /// Number of nil/empty rows dropped during parsing on this page (e.g. a
    /// record deleted or rewritten between the sort phase and deferred `LOAD`).
    pub dropped_rows: usize,
    pub data: VecDeque<Value>,
}

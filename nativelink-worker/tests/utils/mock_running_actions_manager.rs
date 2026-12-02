// Copyright 2024 Trace Machina, Inc. All rights reserved.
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
use std::sync::{Arc, Weak};

use async_lock::Mutex;
use nativelink_error::{Error, make_input_err};
use nativelink_proto::com::github::trace_machina::nativelink::remote_execution::{
    ActionResourceUsage, StartExecute,
};
use nativelink_util::action_messages::{ActionResult, OperationId};
use nativelink_util::common::DigestInfo;
use nativelink_util::digest_hasher::DigestHasherFunc;
use nativelink_worker::running_actions_manager::{Metrics, RunningAction, RunningActionsManager};
use tokio::sync::mpsc;

#[derive(Debug)]
enum RunningActionManagerCalls {
    CreateAndAddAction(Box<(String, StartExecute)>),
    CacheActionResult(Box<(DigestInfo, ActionResult, DigestHasherFunc, bool)>),
}

enum RunningActionManagerReturns {
    CreateAndAddAction(Result<Arc<MockRunningAction>, Error>),
}

pub(crate) struct MockRunningActionsManager {
    rx_call: Mutex<mpsc::UnboundedReceiver<RunningActionManagerCalls>>,
    tx_call: mpsc::UnboundedSender<RunningActionManagerCalls>,

    rx_resp: Mutex<mpsc::UnboundedReceiver<RunningActionManagerReturns>>,
    tx_resp: mpsc::UnboundedSender<RunningActionManagerReturns>,

    rx_kill_all: Mutex<mpsc::UnboundedReceiver<()>>,
    tx_kill_all: mpsc::UnboundedSender<()>,

    rx_kill_operation: Mutex<mpsc::UnboundedReceiver<OperationId>>,
    tx_kill_operation: mpsc::UnboundedSender<OperationId>,
    metrics: Arc<Metrics>,
    /// What `memory_peaks` answers, for the keepalive's memory report.
    pub(crate) memory_peaks: std::sync::Mutex<Vec<(String, u64)>>,
    /// What `free_disk_kb` and `derived_disk_kb` answer.
    pub(crate) free_disk_kb: std::sync::Mutex<Option<u64>>,
    /// What `upload_backlog_bytes` answers.
    pub(crate) upload_backlog_bytes: std::sync::Mutex<Option<u64>>,
    pub(crate) derived_disk_kb: std::sync::Mutex<Option<u64>>,
    /// Each `registered_disk` call: what was advertised, and the
    /// scheduler's disk property.
    pub(crate) registered_disk: std::sync::Mutex<Vec<(Option<u64>, Option<String>)>>,
    /// Each `registered_slots` call.
    pub(crate) registered_slots: std::sync::Mutex<Vec<u64>>,
    /// The actions `create_and_add_action` handed out, in order.
    handed_out: std::sync::Mutex<Vec<Weak<MockRunningAction>>>,
    /// At each `kill_all`, how many owners each handed-out action had.
    owners_at_kill_all: std::sync::Mutex<Vec<Vec<usize>>>,
    /// Set, `kill_all` drains: it waits for `kill_all_release` once it has
    /// been seen, as a real one waits for the processes it killed.
    pub(crate) kill_all_holds: core::sync::atomic::AtomicBool,
    pub(crate) kill_all_release: tokio::sync::Notify,
    /// How `cache_action_result` goes: after this long (tokio time), and
    /// failing having set the result's message to the string, when set.
    pub(crate) cache_save: std::sync::Mutex<(Duration, Option<String>)>,
}

impl Default for MockRunningActionsManager {
    fn default() -> Self {
        Self::new()
    }
}

impl MockRunningActionsManager {
    pub(crate) fn new() -> Self {
        let (tx_call, rx_call) = mpsc::unbounded_channel();
        let (tx_resp, rx_resp) = mpsc::unbounded_channel();
        let (tx_kill_all, rx_kill_all) = mpsc::unbounded_channel();
        let (tx_kill_operation, rx_kill_operation) = mpsc::unbounded_channel();
        Self {
            rx_call: Mutex::new(rx_call),
            tx_call,
            rx_resp: Mutex::new(rx_resp),
            tx_resp,
            rx_kill_all: Mutex::new(rx_kill_all),
            tx_kill_all,
            rx_kill_operation: Mutex::new(rx_kill_operation),
            tx_kill_operation,
            metrics: Arc::new(Metrics::default()),
            memory_peaks: std::sync::Mutex::new(Vec::new()),
            free_disk_kb: std::sync::Mutex::new(None),
            upload_backlog_bytes: std::sync::Mutex::new(None),
            derived_disk_kb: std::sync::Mutex::new(None),
            registered_disk: std::sync::Mutex::new(Vec::new()),
            registered_slots: std::sync::Mutex::new(Vec::new()),
            handed_out: std::sync::Mutex::new(Vec::new()),
            owners_at_kill_all: std::sync::Mutex::new(Vec::new()),
            kill_all_holds: core::sync::atomic::AtomicBool::new(false),
            kill_all_release: tokio::sync::Notify::new(),
            cache_save: std::sync::Mutex::new((Duration::ZERO, None)),
        }
    }
}

impl MockRunningActionsManager {
    pub(crate) async fn expect_create_and_add_action(
        &self,
        result: Result<Arc<MockRunningAction>, Error>,
    ) -> (String, StartExecute) {
        let mut rx_call_lock = self.rx_call.lock().await;
        let RunningActionManagerCalls::CreateAndAddAction(req) = rx_call_lock
            .recv()
            .await
            .expect("Could not receive msg in mpsc")
        else {
            panic!("Got incorrect call waiting for create_and_add_action")
        };
        self.tx_resp
            .send(RunningActionManagerReturns::CreateAndAddAction(result))
            .map_err(|_| make_input_err!("Could not send request to mpsc"))
            .unwrap();
        *req
    }

    /// Waits for `create_and_add_action` to be invoked but never replies, so
    /// the worker-side call stays pending and the action remains in transit.
    pub(crate) async fn expect_create_and_add_action_no_reply(&self) -> (String, StartExecute) {
        let mut rx_call_lock = self.rx_call.lock().await;
        let RunningActionManagerCalls::CreateAndAddAction(req) = rx_call_lock
            .recv()
            .await
            .expect("Could not receive msg in mpsc")
        else {
            panic!("Got incorrect call waiting for create_and_add_action")
        };
        *req
    }

    pub(crate) async fn expect_cache_action_result(
        &self,
    ) -> (DigestInfo, ActionResult, DigestHasherFunc, bool) {
        let mut rx_call_lock = self.rx_call.lock().await;
        match rx_call_lock
            .recv()
            .await
            .expect("Could not receive msg in mpsc")
        {
            RunningActionManagerCalls::CacheActionResult(req) => *req,
            RunningActionManagerCalls::CreateAndAddAction(_) => {
                panic!("Got incorrect call waiting for cache_action_result")
            }
        }
    }

    pub(crate) async fn expect_kill_all(&self) {
        let mut rx_kill_all_lock = self.rx_kill_all.lock().await;
        rx_kill_all_lock
            .recv()
            .await
            .expect("Could not receive msg in mpsc");
    }

    /// How many owners each handed-out action had at the last `kill_all`:
    /// the test's own handle and, while its task still runs, the worker's.
    pub(crate) fn owners_at_last_kill_all(&self) -> Vec<usize> {
        self.owners_at_kill_all
            .lock()
            .unwrap()
            .last()
            .cloned()
            .unwrap_or_default()
    }

    /// How many times `kill_all` was called since the last look, without
    /// waiting for one.
    pub(crate) async fn kill_all_calls(&self) -> usize {
        let mut rx_kill_all_lock = self.rx_kill_all.lock().await;
        let mut calls = 0;
        while rx_kill_all_lock.try_recv().is_ok() {
            calls += 1;
        }
        calls
    }

    pub(crate) async fn expect_kill_operation(&self) -> OperationId {
        let mut rx_kill_operation_lock = self.rx_kill_operation.lock().await;
        rx_kill_operation_lock
            .recv()
            .await
            .expect("Could not receive msg in mpsc")
    }
}

impl RunningActionsManager for MockRunningActionsManager {
    type RunningAction = MockRunningAction;

    async fn create_and_add_action(
        self: &Arc<Self>,
        worker_id: String,
        start_execute: StartExecute,
    ) -> Result<Arc<Self::RunningAction>, Error> {
        self.tx_call
            .send(RunningActionManagerCalls::CreateAndAddAction(Box::new((
                worker_id,
                start_execute,
            ))))
            .expect("Could not send request to mpsc");
        let mut rx_resp_lock = self.rx_resp.lock().await;
        match rx_resp_lock
            .recv()
            .await
            .expect("Could not receive msg in mpsc")
        {
            RunningActionManagerReturns::CreateAndAddAction(result) => {
                if let Ok(action) = &result {
                    self.handed_out.lock().unwrap().push(Arc::downgrade(action));
                }
                result
            }
        }
    }

    async fn cache_action_result(
        &self,
        action_digest: DigestInfo,
        action_result: &mut ActionResult,
        digest_function: DigestHasherFunc,
        do_not_cache: bool,
    ) -> Result<(), Error> {
        self.tx_call
            .send(RunningActionManagerCalls::CacheActionResult(Box::new((
                action_digest,
                action_result.clone(),
                digest_function,
                do_not_cache,
            ))))
            .expect("Could not send request to mpsc");
        let (delay, failure) = self.cache_save.lock().unwrap().clone();
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        if let Some(message) = failure {
            action_result.message = message;
            return Err(make_input_err!("the Action Cache refused the write"));
        }
        Ok(())
    }

    async fn kill_operation(&self, operation_id: &OperationId) -> Result<(), Error> {
        self.tx_kill_operation
            .send(operation_id.clone())
            .expect("Could not send request to mpsc");
        Ok(())
    }

    async fn kill_all(&self) {
        // A real kill waits on the processes, long enough for a task
        // aborted before it to be gone.
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        let owners = self
            .handed_out
            .lock()
            .unwrap()
            .iter()
            .map(Weak::strong_count)
            .collect();
        self.owners_at_kill_all.lock().unwrap().push(owners);
        self.tx_kill_all
            .send(())
            .expect("Could not send request to mpsc");
        if self
            .kill_all_holds
            .load(core::sync::atomic::Ordering::Acquire)
        {
            self.kill_all_release.notified().await;
        }
    }

    fn memory_peaks(&self) -> Vec<(String, u64)> {
        self.memory_peaks.lock().unwrap().clone()
    }

    fn free_disk_kb(&self) -> Option<u64> {
        *self.free_disk_kb.lock().unwrap()
    }

    fn upload_backlog_bytes(&self) -> Option<u64> {
        *self.upload_backlog_bytes.lock().unwrap()
    }

    fn derived_disk_kb(&self) -> Option<u64> {
        *self.derived_disk_kb.lock().unwrap()
    }

    fn registered_disk(&self, advertised_kb: Option<u64>, scheduler_property: Option<&str>) {
        self.registered_disk
            .lock()
            .unwrap()
            .push((advertised_kb, scheduler_property.map(str::to_string)));
    }

    fn registered_slots(&self, max_inflight_tasks: u64) {
        self.registered_slots
            .lock()
            .unwrap()
            .push(max_inflight_tasks);
    }

    fn metrics(&self) -> &Arc<Metrics> {
        &self.metrics
    }
}

#[derive(Debug)]
enum RunningActionCalls {
    PrepareAction,
    Execute,
    UploadResults,
    Cleanup,
    GetFinishedResult,
}

#[derive(Debug)]
enum RunningActionReturns {
    PrepareAction(Result<Arc<MockRunningAction>, Error>),
    Execute(Result<Arc<MockRunningAction>, Error>),
    UploadResults(Result<Arc<MockRunningAction>, Error>),
    Cleanup(Result<Arc<MockRunningAction>, Error>),
    GetFinishedResult(Box<Result<ActionResult, Error>>),
}

#[derive(Debug)]
pub(crate) struct MockRunningAction {
    rx_call: Mutex<mpsc::UnboundedReceiver<RunningActionCalls>>,
    tx_call: mpsc::UnboundedSender<RunningActionCalls>,

    rx_resp: Mutex<mpsc::UnboundedReceiver<RunningActionReturns>>,
    tx_resp: mpsc::UnboundedSender<RunningActionReturns>,

    do_not_cache: bool,
    /// What `processes_ended` answers.
    pub(crate) processes_ended: core::sync::atomic::AtomicBool,
}

impl Default for MockRunningAction {
    fn default() -> Self {
        Self::new()
    }
}

impl MockRunningAction {
    pub(crate) fn new() -> Self {
        Self::with_do_not_cache(false)
    }

    /// A running action whose `do_not_cache()` returns `do_not_cache`.
    pub(crate) fn with_do_not_cache(do_not_cache: bool) -> Self {
        let (tx_call, rx_call) = mpsc::unbounded_channel();
        let (tx_resp, rx_resp) = mpsc::unbounded_channel();
        Self {
            rx_call: Mutex::new(rx_call),
            tx_call,
            rx_resp: Mutex::new(rx_resp),
            tx_resp,
            do_not_cache,
            processes_ended: core::sync::atomic::AtomicBool::new(false),
        }
    }

    pub(crate) async fn simple_expect_get_finished_result(
        self: &Arc<Self>,
        result: Result<ActionResult, Error>,
    ) -> Result<(), Error> {
        self.expect_prepare_action(Ok(())).await?;
        self.expect_execute(Ok(())).await?;
        self.upload_results(Ok(())).await?;
        let result = self.get_finished_result(result).await;
        self.cleanup(Ok(())).await?;
        result
    }

    pub(crate) async fn expect_prepare_action(
        self: &Arc<Self>,
        result: Result<(), Error>,
    ) -> Result<(), Error> {
        let mut rx_call_lock = self.rx_call.lock().await;
        match rx_call_lock
            .recv()
            .await
            .expect("Could not receive msg in mpsc")
        {
            RunningActionCalls::PrepareAction => (),
            req => panic!("expect_prepare_action expected PrepareAction, got : {req:?}"),
        }
        let result = match result {
            Ok(()) => Ok(self.clone()),
            Err(e) => Err(e),
        };
        self.tx_resp
            .send(RunningActionReturns::PrepareAction(result))
            .expect("Could not send request to mpsc");
        Ok(())
    }

    pub(crate) async fn expect_execute(
        self: &Arc<Self>,
        result: Result<(), Error>,
    ) -> Result<(), Error> {
        let mut rx_call_lock = self.rx_call.lock().await;
        match rx_call_lock
            .recv()
            .await
            .expect("Could not receive msg in mpsc")
        {
            RunningActionCalls::Execute => (),
            req => panic!("expect_execute expected Execute, got : {req:?}"),
        }
        let result = match result {
            Ok(()) => Ok(self.clone()),
            Err(e) => Err(e),
        };
        self.tx_resp
            .send(RunningActionReturns::Execute(result))
            .expect("Could not send request to mpsc");
        Ok(())
    }

    pub(crate) async fn upload_results(
        self: &Arc<Self>,
        result: Result<(), Error>,
    ) -> Result<(), Error> {
        let mut rx_call_lock = self.rx_call.lock().await;
        match rx_call_lock
            .recv()
            .await
            .expect("Could not receive msg in mpsc")
        {
            RunningActionCalls::UploadResults => (),
            req => panic!("expect_upload_results expected UploadResults, got : {req:?}"),
        }
        let result = match result {
            Ok(()) => Ok(self.clone()),
            Err(e) => Err(e),
        };
        self.tx_resp
            .send(RunningActionReturns::UploadResults(result))
            .expect("Could not send request to mpsc");
        Ok(())
    }

    pub(crate) async fn cleanup(self: &Arc<Self>, result: Result<(), Error>) -> Result<(), Error> {
        let mut rx_call_lock = self.rx_call.lock().await;
        match rx_call_lock
            .recv()
            .await
            .expect("Could not receive msg in mpsc")
        {
            RunningActionCalls::Cleanup => (),
            req => panic!("expect_cleanup expected Cleanup, got : {req:?}"),
        }
        let result = match result {
            Ok(()) => Ok(self.clone()),
            Err(e) => Err(e),
        };
        self.tx_resp
            .send(RunningActionReturns::Cleanup(result))
            .expect("Could not send request to mpsc");
        Ok(())
    }

    pub(crate) async fn get_finished_result(
        self: &Arc<Self>,
        result: Result<ActionResult, Error>,
    ) -> Result<(), Error> {
        let mut rx_call_lock = self.rx_call.lock().await;
        match rx_call_lock
            .recv()
            .await
            .expect("Could not receive msg in mpsc")
        {
            RunningActionCalls::GetFinishedResult => (),
            req => panic!("expect_get_finished_result expected GetFinishedResult, got : {req:?}"),
        }
        self.tx_resp
            .send(RunningActionReturns::GetFinishedResult(Box::new(result)))
            .expect("Could not send request to mpsc");
        Ok(())
    }
}

impl RunningAction for MockRunningAction {
    fn processes_ended(&self) -> bool {
        self.processes_ended
            .load(core::sync::atomic::Ordering::Relaxed)
    }

    fn get_operation_id(&self) -> &OperationId {
        // For testing purposes we create a static OperationId that's
        // initialized once.
        static OPERATION_ID: std::sync::OnceLock<OperationId> = std::sync::OnceLock::new();
        OPERATION_ID.get_or_init(OperationId::default)
    }

    async fn prepare_action(self: Arc<Self>) -> Result<Arc<Self>, Error> {
        self.tx_call
            .send(RunningActionCalls::PrepareAction)
            .expect("Could not send request to mpsc");
        let mut rx_resp_lock = self.rx_resp.lock().await;
        match rx_resp_lock
            .recv()
            .await
            .expect("Could not receive msg in mpsc")
        {
            RunningActionReturns::PrepareAction(result) => result,
            resp => panic!("execution_response expected PrepareAction response, received {resp:?}"),
        }
    }

    async fn execute(self: Arc<Self>) -> Result<Arc<Self>, Error> {
        self.tx_call
            .send(RunningActionCalls::Execute)
            .expect("Could not send request to mpsc");
        let mut rx_resp_lock = self.rx_resp.lock().await;
        match rx_resp_lock
            .recv()
            .await
            .expect("Could not receive msg in mpsc")
        {
            RunningActionReturns::Execute(result) => result,
            resp => panic!("execution_response expected Execute response, received {resp:?}"),
        }
    }

    async fn upload_results(self: Arc<Self>) -> Result<Arc<Self>, Error> {
        self.tx_call
            .send(RunningActionCalls::UploadResults)
            .expect("Could not send request to mpsc");
        let mut rx_resp_lock = self.rx_resp.lock().await;
        match rx_resp_lock
            .recv()
            .await
            .expect("Could not receive msg in mpsc")
        {
            RunningActionReturns::UploadResults(result) => result,
            resp => panic!("execution_response expected UploadResults response, received {resp:?}"),
        }
    }

    async fn cleanup(self: Arc<Self>) -> Result<Arc<Self>, Error> {
        self.tx_call
            .send(RunningActionCalls::Cleanup)
            .expect("Could not send request to mpsc");
        let mut rx_resp_lock = self.rx_resp.lock().await;
        match rx_resp_lock
            .recv()
            .await
            .expect("Could not receive msg in mpsc")
        {
            RunningActionReturns::Cleanup(result) => result,
            resp => panic!("execution_response expected Cleanup response, received {resp:?}"),
        }
    }

    async fn get_finished_result(self: Arc<Self>) -> Result<ActionResult, Error> {
        self.tx_call
            .send(RunningActionCalls::GetFinishedResult)
            .expect("Could not send request to mpsc");
        let mut rx_resp_lock = self.rx_resp.lock().await;
        match rx_resp_lock
            .recv()
            .await
            .expect("Could not receive msg in mpsc")
        {
            RunningActionReturns::GetFinishedResult(result) => *result,
            resp => {
                panic!("execution_response expected GetFinishedResult response, received {resp:?}")
            }
        }
    }

    fn resource_usage(&self) -> Option<ActionResourceUsage> {
        None
    }

    fn do_not_cache(&self) -> bool {
        self.do_not_cache
    }

    fn get_work_directory(&self) -> &String {
        unreachable!();
    }
}

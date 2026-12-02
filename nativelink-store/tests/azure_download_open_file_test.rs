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

use azure_core::http::headers::Headers;
use azure_core::http::{
    AsyncRawResponse, HttpClient, Request, RetryOptions, StatusCode, Transport, Url,
};
use azure_storage_blob::clients::{BlobContainerClient, BlobContainerClientOptions};
use bytes::Bytes;
use nativelink_config::stores::ExperimentalAzureSpec;
use nativelink_error::{Code, Error, make_err};
use nativelink_macro::nativelink_test;
use nativelink_store::azure_blob_store::AzureBlobStore;
use nativelink_util::buf_channel::make_buf_channel_pair;
use nativelink_util::common::DigestInfo;
use nativelink_util::fs;
use nativelink_util::instant_wrapper::MockInstantWrapped;
use nativelink_util::store_trait::StoreLike;

const CHUNKS: usize = 8;
const CHUNK: usize = 1024;

/// Answers every download with a body of `CHUNKS` chunks, more than the
/// read channel holds, so the store has to wait on its reader.
#[derive(Debug)]
struct StreamingTransport;

#[async_trait::async_trait]
impl HttpClient for StreamingTransport {
    async fn execute_request(&self, _request: &Request) -> azure_core::Result<AsyncRawResponse> {
        let mut headers = Headers::new();
        headers.insert("content-length", (CHUNKS * CHUNK).to_string());
        let chunks = (0..CHUNKS).map(|_| Ok(Bytes::from(vec![7u8; CHUNK])));
        Ok(AsyncRawResponse::new(
            StatusCode::Ok,
            headers,
            Box::pin(futures::stream::iter(chunks)),
        ))
    }
}

/// A download feeding a reader that needs an open-file permit to read on,
/// as a filesystem fill does, must not hold one itself through its body:
/// with one permit left the two would wait on each other for ever.
#[nativelink_test(start_paused = true)]
async fn a_download_does_not_hold_an_open_file_permit_through_its_body() -> Result<(), Error> {
    let mut options = BlobContainerClientOptions::default();
    options.client_options.retry = RetryOptions::none();
    options.client_options.transport = Some(Transport::new(Arc::new(StreamingTransport)));
    let client = BlobContainerClient::new(
        Url::parse("https://account.blob.core.windows.net/container").expect("valid URL"),
        None,
        Some(options),
    )
    .expect("client");
    let spec = ExperimentalAzureSpec {
        account_name: "account".to_string(),
        container: "container".to_string(),
        ..Default::default()
    };
    let store = AzureBlobStore::new_with_client_and_jitter(
        &spec,
        client,
        Arc::new(|_| Duration::ZERO),
        MockInstantWrapped::default,
    )?;

    let all_but_one = fs::OPEN_FILE_SEMAPHORE.available_permits() - 1;
    let _held = fs::OPEN_FILE_SEMAPHORE
        .acquire_many(u32::try_from(all_but_one).expect("fits"))
        .await
        .expect("open");

    let digest = DigestInfo::try_new(&format!("{:064x}", 1), CHUNKS * CHUNK)?;
    let (tx, mut rx) = make_buf_channel_pair();
    let read = store.get_part(digest, tx, 0, None);
    let fill = async {
        let mut total = rx.recv().await?.len();
        let _file = fs::get_permit().await?;
        loop {
            let chunk = rx.recv().await?;
            if chunk.is_empty() {
                return Ok::<_, Error>(total);
            }
            total += chunk.len();
        }
    };
    let (read, filled) =
        tokio::time::timeout(Duration::from_mins(1), async { tokio::join!(read, fill) })
            .await
            .map_err(|_| {
                make_err!(
                    Code::DeadlineExceeded,
                    "the download and its fill waited on each other"
                )
            })?;
    read?;
    assert_eq!(filled?, CHUNKS * CHUNK);
    Ok(())
}

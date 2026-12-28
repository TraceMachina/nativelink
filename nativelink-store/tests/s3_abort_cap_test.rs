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

//! The process's cap on background multipart aborts. A binary of its own:
//! the cap is process-wide, and this test holds all of it.

use core::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use aws_smithy_runtime_api::client::http::{
    HttpClient, HttpConnector, HttpConnectorFuture, HttpConnectorSettings, SharedHttpConnector,
};
use aws_smithy_runtime_api::client::orchestrator::HttpRequest;
use aws_smithy_runtime_api::client::runtime_components::RuntimeComponents;
use aws_smithy_types::body::SdkBody;
use nativelink_config::stores::ExperimentalAwsSpec;
use nativelink_error::Error;
use nativelink_macro::nativelink_test;
use nativelink_store::common_s3_utils::multipart_aborts_left_to_lifecycle;
use nativelink_store::s3_store::S3Store;
use nativelink_util::buf_channel::make_buf_channel_pair;
use nativelink_util::common::DigestInfo;
use nativelink_util::instant_wrapper::MockInstantWrapped;
use nativelink_util::store_trait::{StoreLike, UploadSizeInfo};
use pretty_assertions::assert_eq;

/// Starts every multipart upload and never answers an abort.
#[derive(Clone, Debug, Default)]
struct AbortsHang {
    aborts: Arc<AtomicUsize>,
}

impl HttpConnector for AbortsHang {
    fn call(&self, request: HttpRequest) -> HttpConnectorFuture {
        if request.method() == "DELETE" {
            self.aborts.fetch_add(1, Ordering::SeqCst);
            return HttpConnectorFuture::new(core::future::pending());
        }
        let response = http::Response::builder()
            .status(200)
            .body(SdkBody::from(
                "<InitiateMultipartUploadResult><UploadId>held</UploadId></InitiateMultipartUploadResult>",
            ))
            .unwrap();
        HttpConnectorFuture::ready(Ok(response.try_into().unwrap()))
    }
}

impl HttpClient for AbortsHang {
    fn http_connector(
        &self,
        _settings: &HttpConnectorSettings,
        _components: &RuntimeComponents,
    ) -> SharedHttpConnector {
        SharedHttpConnector::new(self.clone())
    }
}

/// Sixteen aborts that never finish hold the cap; the seventeenth failed
/// upload is left to the bucket's lifecycle rule, and counted.
#[nativelink_test]
async fn aborts_past_the_cap_are_left_to_the_lifecycle_rule() -> Result<(), Error> {
    const SIZE: u64 = 8 * 1024 * 1024;
    let client = AbortsHang::default();
    let now: fn() -> MockInstantWrapped = MockInstantWrapped::default;
    let store = S3Store::new_with_http_clients(
        &ExperimentalAwsSpec {
            region: "testregion".to_string(),
            bucket: "bucket".to_string(),
            endpoint: Some("https://s3.example.com".to_string()),
            force_path_style: true,
            access_key_id: Some("id".to_string()),
            secret_access_key: Some("secret".to_string()),
            ..Default::default()
        },
        client.clone(),
        client.clone(),
        now,
    )
    .await?;
    let left_before = multipart_aborts_left_to_lifecycle();
    for _ in 0..17 {
        let (mut tx, rx) = make_buf_channel_pair();
        tx.send_eof()?;
        let upload = store.update(
            DigestInfo::try_new(&format!("{:064x}", 3), SIZE)?,
            rx,
            UploadSizeInfo::ExactSize(SIZE),
        );
        assert!(upload.await.is_err());
    }
    for _ in 0..1_000 {
        tokio::task::yield_now().await;
    }
    assert_eq!(client.aborts.load(Ordering::SeqCst), 16);
    assert_eq!(multipart_aborts_left_to_lifecycle() - left_before, 1);
    Ok(())
}

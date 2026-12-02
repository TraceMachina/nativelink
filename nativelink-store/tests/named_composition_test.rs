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

//! Named compositions built by the store factory from a configuration.

use std::sync::Arc;

use bytes::Bytes;
use nativelink_config::cas_server::CasConfig;
use nativelink_error::Error;
use nativelink_macro::nativelink_test;
use nativelink_store::default_store_factory::store_factory;
use nativelink_store::store_manager::StoreManager;
use nativelink_util::common::{DigestInfo, make_temp_path};
use nativelink_util::store_trait::StoreLike;
use pretty_assertions::assert_eq;

/// The SHA-256 of `hello`.
const HELLO: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

async fn build(config: &str) -> Result<Arc<StoreManager>, Error> {
    let config = CasConfig::try_from_json5_str(config)?;
    let manager = Arc::new(StoreManager::new());
    for store in config.stores {
        let built = store_factory(&store.spec, &manager, None).await?;
        manager.add_store(&store.name, built)?;
    }
    // As the server does once every store is in: resolves each `ref_store`.
    manager.run_post_init().await?;
    Ok(manager)
}

#[nativelink_test]
async fn a_named_cas_local_serves_a_round_trip() -> Result<(), Error> {
    let path = make_temp_path("named-cas-local");
    let manager = build(&format!(
        r#"{{ servers: [], stores: [], compositions: [{{ name: "CAS", cas_local: {{
             memory: {{ max_bytes: "1mb" }},
             disk: {{ path: "{path}", max_bytes: "10mb" }},
             content: {{ max_bytes: "100mb" }} }} }}] }}"#
    ))
    .await?;
    let cas = manager.get_store("CAS").expect("the composition's entry");
    let digest = DigestInfo::try_new(HELLO, 5)?;
    cas.update_oneshot(digest, Bytes::from_static(b"hello"))
        .await?;
    assert_eq!(cas.has(digest).await?, Some(5));
    assert_eq!(
        cas.get_part_unchunked(digest, 0, None).await?,
        Bytes::from_static(b"hello")
    );
    // The composition verifies what is uploaded against its digest.
    let refused = cas
        .update_oneshot(DigestInfo::try_new(HELLO, 5)?, Bytes::from_static(b"jello"))
        .await;
    assert!(refused.is_err(), "{refused:?}");
    Ok(())
}

#[nativelink_test]
async fn every_named_kind_builds_through_the_factory() -> Result<(), Error> {
    let path = make_temp_path("named-kinds");
    let manager = build(&format!(
        r#"{{ servers: [], stores: [], compositions: [
             {{ name: "CAS", cas_local: {{ disk: {{ path: "{path}/cas", max_bytes: "10mb" }},
                                          content: {{ max_bytes: "100mb" }} }} }},
             {{ name: "AC", ac: {{ cas: "CAS", memory: {{ max_bytes: "1mb" }},
                                  disk: {{ path: "{path}/ac", max_bytes: "10mb" }} }} }},
             {{ name: "WORKER", worker_cache: {{ disk: {{ path: "{path}/worker", max_bytes: "10mb" }},
                                  cas: {{ endpoints: ["grpc://127.0.0.1:1", "grpc://127.0.0.1:2"] }} }} }},
           ] }}"#
    ))
    .await?;
    for name in [
        "CAS",
        "CAS.verified",
        "AC",
        "AC.cached",
        "WORKER",
        "WORKER.cas",
    ] {
        assert!(manager.get_store(name).is_some(), "{name}");
    }
    Ok(())
}

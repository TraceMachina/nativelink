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

use std::collections::HashMap;
use std::sync::Arc;

use futures::join;
use nativelink_config::cas_server::{
    CapabilitiesConfig, CapabilitiesRemoteExecutionConfig, CasChunkingConfig, CasChunkingFunction,
    CasStoreConfig, WithInstanceName,
};
use nativelink_macro::nativelink_test;
use nativelink_proto::build::bazel::remote::execution::v2::capabilities_server::Capabilities;
use nativelink_proto::build::bazel::remote::execution::v2::{
    FastCdc2020Params, GetCapabilitiesRequest, RepMaxCdcParams, ServerCapabilities, compressor,
    digest_function,
};
use nativelink_scheduler::known_platform_property_provider::KnownPlatformPropertyProvider;
use nativelink_scheduler::mock_scheduler::MockActionScheduler;
use nativelink_service::capabilities_server::CapabilitiesServer;
use nativelink_service::wire_compression::RemoteCacheCompressionInstances;
use pretty_assertions::assert_eq;
use tonic::Request;

const COMPRESSION_INSTANCE: &str = "compression";
const EXECUTION_INSTANCE: &str = "execution";
const AC_INSTANCE: &str = "ac";
const SCHEDULER_NAME: &str = "main_scheduler";

const fn update_enabled(response: &ServerCapabilities) -> bool {
    response
        .cache_capabilities
        .as_ref()
        .expect("cache capabilities should be set")
        .action_cache_update_capabilities
        .as_ref()
        .expect("action cache update capabilities should be set")
        .update_enabled
}

fn capabilities_config(
    instance_name: &str,
    remote_cache_compression: bool,
    remote_execution: bool,
) -> WithInstanceName<CapabilitiesConfig> {
    WithInstanceName::new(
        instance_name.to_string(),
        CapabilitiesConfig {
            remote_execution: remote_execution.then(|| CapabilitiesRemoteExecutionConfig {
                scheduler: SCHEDULER_NAME.to_string(),
            }),
            remote_cache_compression,
            max_batch_total_size_bytes: 0,
        },
    )
}

async fn get_capabilities(
    server: &CapabilitiesServer,
    instance_name: &str,
) -> Result<ServerCapabilities, tonic::Status> {
    server
        .get_capabilities(Request::new(GetCapabilitiesRequest {
            instance_name: instance_name.to_string(),
        }))
        .await
        .map(tonic::Response::into_inner)
}

#[nativelink_test]
async fn compression_only_instance_advertises_zstd_cache_capabilities()
-> Result<(), Box<dyn core::error::Error>> {
    let configs = [capabilities_config(COMPRESSION_INSTANCE, true, false)];
    let remote_cache_compression_instances =
        RemoteCacheCompressionInstances::from_capabilities_configs(&configs);
    let server = CapabilitiesServer::new(
        &configs,
        &HashMap::new(),
        &remote_cache_compression_instances,
        &[],
        &HashMap::new(),
    )
    .await?;

    let response = get_capabilities(&server, COMPRESSION_INSTANCE).await?;
    let cache_capabilities = response
        .cache_capabilities
        .expect("cache capabilities should be set");

    assert_eq!(
        cache_capabilities.digest_functions,
        vec![
            digest_function::Value::Sha256 as i32,
            digest_function::Value::Blake3 as i32,
        ],
        "cache clients must be told that both digest functions are supported"
    );
    assert_eq!(
        cache_capabilities.supported_compressors,
        vec![compressor::Value::Zstd as i32]
    );
    assert_eq!(
        cache_capabilities.supported_batch_update_compressors,
        vec![compressor::Value::Zstd as i32]
    );
    Ok(())
}

#[nativelink_test]
async fn compression_only_instance_does_not_advertise_execution_capabilities()
-> Result<(), Box<dyn core::error::Error>> {
    let configs = [capabilities_config(COMPRESSION_INSTANCE, true, false)];
    let remote_cache_compression_instances =
        RemoteCacheCompressionInstances::from_capabilities_configs(&configs);
    let server = CapabilitiesServer::new(
        &configs,
        &HashMap::new(),
        &remote_cache_compression_instances,
        &[],
        &HashMap::new(),
    )
    .await?;

    let response = get_capabilities(&server, COMPRESSION_INSTANCE).await?;

    assert!(
        response.execution_capabilities.is_none(),
        "compression-only instance should not advertise execution capabilities"
    );
    Ok(())
}

#[nativelink_test]
async fn remote_execution_instance_advertises_execution_capabilities_and_node_properties()
-> Result<(), Box<dyn core::error::Error>> {
    let configs = [capabilities_config(EXECUTION_INSTANCE, false, true)];
    let remote_cache_compression_instances =
        RemoteCacheCompressionInstances::from_capabilities_configs(&configs);

    let mock_scheduler = Arc::new(MockActionScheduler::new());
    let mut scheduler_map: HashMap<String, Arc<dyn KnownPlatformPropertyProvider>> = HashMap::new();
    scheduler_map.insert(SCHEDULER_NAME.to_string(), mock_scheduler.clone());

    let expected_properties = vec!["cpu".to_string(), "os".to_string()];
    let ac_read_only_for_instance = HashMap::new();
    let new_server_fut = CapabilitiesServer::new(
        &configs,
        &scheduler_map,
        &remote_cache_compression_instances,
        &[],
        &ac_read_only_for_instance,
    );
    let expected_scheduler_call_fut =
        mock_scheduler.expect_get_known_properties(Ok(expected_properties.clone()));
    let (server, scheduler_instance_name) = join!(new_server_fut, expected_scheduler_call_fut);
    assert_eq!(scheduler_instance_name, EXECUTION_INSTANCE);
    let server = server?;

    let response = get_capabilities(&server, EXECUTION_INSTANCE).await?;
    let execution_capabilities = response
        .execution_capabilities
        .expect("execution capabilities should be set");

    assert!(execution_capabilities.exec_enabled);
    assert_eq!(
        execution_capabilities.digest_function,
        digest_function::Value::Sha256 as i32,
        "the legacy execution digest field should report the server default"
    );
    assert_eq!(
        execution_capabilities.digest_functions,
        vec![
            digest_function::Value::Sha256 as i32,
            digest_function::Value::Blake3 as i32,
        ],
        "execution clients must be told that both digest functions are supported"
    );
    assert_eq!(
        execution_capabilities.supported_node_properties,
        expected_properties
    );
    Ok(())
}

#[nativelink_test]
async fn writable_action_cache_reports_update_enabled_true()
-> Result<(), Box<dyn core::error::Error>> {
    let configs = [capabilities_config(AC_INSTANCE, false, false)];
    let remote_cache_compression_instances =
        RemoteCacheCompressionInstances::from_capabilities_configs(&configs);
    let ac_read_only_for_instance = HashMap::from([(AC_INSTANCE.to_string(), false)]);
    let server = CapabilitiesServer::new(
        &configs,
        &HashMap::new(),
        &remote_cache_compression_instances,
        &[],
        &ac_read_only_for_instance,
    )
    .await?;

    let response = get_capabilities(&server, AC_INSTANCE).await?;

    assert!(
        update_enabled(&response),
        "a writable action cache must advertise update_enabled=true"
    );
    Ok(())
}

#[nativelink_test]
async fn read_only_action_cache_reports_update_enabled_false()
-> Result<(), Box<dyn core::error::Error>> {
    let configs = [capabilities_config(AC_INSTANCE, false, false)];
    let remote_cache_compression_instances =
        RemoteCacheCompressionInstances::from_capabilities_configs(&configs);
    let ac_read_only_for_instance = HashMap::from([(AC_INSTANCE.to_string(), true)]);
    let server = CapabilitiesServer::new(
        &configs,
        &HashMap::new(),
        &remote_cache_compression_instances,
        &[],
        &ac_read_only_for_instance,
    )
    .await?;

    let response = get_capabilities(&server, AC_INSTANCE).await?;

    assert!(
        !update_enabled(&response),
        "a read-only action cache must advertise update_enabled=false"
    );
    Ok(())
}

const fn max_batch_total_size_bytes(response: &ServerCapabilities) -> i64 {
    response
        .cache_capabilities
        .as_ref()
        .expect("cache capabilities should be set")
        .max_batch_total_size_bytes
}

#[nativelink_test]
async fn max_batch_total_size_defaults_to_64_kib() -> Result<(), Box<dyn core::error::Error>> {
    let configs = [capabilities_config(AC_INSTANCE, false, false)];
    let remote_cache_compression_instances =
        RemoteCacheCompressionInstances::from_capabilities_configs(&configs);
    let server = CapabilitiesServer::new(
        &configs,
        &HashMap::new(),
        &remote_cache_compression_instances,
        &[],
        &HashMap::new(),
    )
    .await?;

    let response = get_capabilities(&server, AC_INSTANCE).await?;

    assert_eq!(max_batch_total_size_bytes(&response), 64 * 1024);
    Ok(())
}

#[nativelink_test]
async fn configured_max_batch_total_size_applies_only_to_its_instance()
-> Result<(), Box<dyn core::error::Error>> {
    const OTHER_INSTANCE: &str = "other";
    let big = WithInstanceName::new(
        AC_INSTANCE.to_string(),
        CapabilitiesConfig {
            remote_execution: None,
            remote_cache_compression: false,
            max_batch_total_size_bytes: 3 * 1024 * 1024,
        },
    );
    let configs = [big, capabilities_config(OTHER_INSTANCE, false, false)];
    let remote_cache_compression_instances =
        RemoteCacheCompressionInstances::from_capabilities_configs(&configs);
    let server = CapabilitiesServer::new(
        &configs,
        &HashMap::new(),
        &remote_cache_compression_instances,
        &[],
        &HashMap::new(),
    )
    .await?;

    assert_eq!(
        max_batch_total_size_bytes(&get_capabilities(&server, AC_INSTANCE).await?),
        3 * 1024 * 1024
    );
    assert_eq!(
        max_batch_total_size_bytes(&get_capabilities(&server, OTHER_INSTANCE).await?),
        64 * 1024
    );
    Ok(())
}

fn chunking_cas_config(
    instance_name: &str,
    chunking_function: CasChunkingFunction,
) -> WithInstanceName<CasStoreConfig> {
    WithInstanceName::new(
        instance_name.to_string(),
        CasStoreConfig {
            cas_store: "cas".to_string(),
            experimental_chunking: Some(CasChunkingConfig {
                index_store: Some("index".to_string()),
                chunking_function,
                avg_chunk_size_bytes: 0,
                min_chunk_size_bytes: 0,
                horizon_size_bytes: None,
                max_chunk_count: 0,
            }),
        },
    )
}

#[nativelink_test]
async fn chunking_instances_advertise_their_chunking_function()
-> Result<(), Box<dyn core::error::Error>> {
    const FAST_CDC_INSTANCE: &str = "fast_cdc";
    const REP_MAX_CDC_INSTANCE: &str = "rep_max_cdc";
    let configs = [
        capabilities_config(FAST_CDC_INSTANCE, false, false),
        capabilities_config(REP_MAX_CDC_INSTANCE, false, false),
    ];
    let cas_configs = [
        chunking_cas_config(FAST_CDC_INSTANCE, CasChunkingFunction::FastCdc2020),
        chunking_cas_config(REP_MAX_CDC_INSTANCE, CasChunkingFunction::RepMaxCdc),
    ];
    let server = CapabilitiesServer::new(
        &configs,
        &HashMap::new(),
        &RemoteCacheCompressionInstances::from_capabilities_configs(&configs),
        &cas_configs,
        &HashMap::new(),
    )
    .await?;

    let fast_cdc = get_capabilities(&server, FAST_CDC_INSTANCE)
        .await?
        .cache_capabilities
        .expect("cache capabilities should be set");
    assert!(fast_cdc.split_blob_support && fast_cdc.splice_blob_support);
    assert_eq!(
        fast_cdc.fast_cdc_2020_params,
        Some(FastCdc2020Params {
            avg_chunk_size_bytes: 512 * 1024,
            seed: 0,
        })
    );
    assert_eq!(fast_cdc.rep_max_cdc_params, None);

    let rep_max_cdc = get_capabilities(&server, REP_MAX_CDC_INSTANCE)
        .await?
        .cache_capabilities
        .expect("cache capabilities should be set");
    assert!(rep_max_cdc.split_blob_support && rep_max_cdc.splice_blob_support);
    assert_eq!(rep_max_cdc.fast_cdc_2020_params, None);
    assert_eq!(
        rep_max_cdc.rep_max_cdc_params,
        Some(RepMaxCdcParams {
            min_chunk_size_bytes: 256 * 1024,
            horizon_size_bytes: 8 * 256 * 1024,
        })
    );
    Ok(())
}

#[nativelink_test]
async fn advertises_reapi_v2_12_api_version() -> Result<(), Box<dyn core::error::Error>> {
    let configs = [capabilities_config(COMPRESSION_INSTANCE, true, false)];
    let remote_cache_compression_instances =
        RemoteCacheCompressionInstances::from_capabilities_configs(&configs);
    let server = CapabilitiesServer::new(
        &configs,
        &HashMap::new(),
        &remote_cache_compression_instances,
        &[],
        &HashMap::new(),
    )
    .await?;

    let response = get_capabilities(&server, COMPRESSION_INSTANCE).await?;
    let low = response
        .low_api_version
        .expect("low_api_version must be set");
    let high = response
        .high_api_version
        .expect("high_api_version must be set");
    assert_eq!((low.major, low.minor, low.patch), (2, 0, 0));
    assert_eq!((high.major, high.minor, high.patch), (2, 12, 0));
    Ok(())
}

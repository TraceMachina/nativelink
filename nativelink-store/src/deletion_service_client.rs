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

use nativelink_config::cas_server::EndpointConfig;
use nativelink_config::stores::DeletionService;
use nativelink_proto::com::github::trace_machina::nativelink::caches::DeletionServiceClient as ProtoDeletionServiceClient;

struct DeletionServiceClient {
    client: ProtoDeletionServiceClient,
}

impl DeletionServiceClient {
    async fn new(cfg: &EndpointConfig) -> Result<Self, Error> {
        let transport = connect_endpoint(&cfg).await?;
        Self {
            client: ProtoDeletionServiceClient::new(transport),
        }
    }
}

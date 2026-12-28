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

use core::fmt;
use core::marker::PhantomData;
use std::collections::HashMap;

use serde::de::value::{MapAccessDeserializer, SeqAccessDeserializer};
use serde::de::{MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use tracing::warn;

use crate::cas_server::{ByteStreamConfig, OldByteStreamConfig, WithInstanceName};

enum WithInstanceNameBackCompat<T> {
    Map(HashMap<String, T>),
    Vec(Vec<WithInstanceName<T>>),
}

/// Picks the old map form or the new list form by the first token, instead
/// of `#[serde(untagged)]`. Untagged buffers the value and tries each form
/// in turn, so any mistake inside an entry was reported as "data did not
/// match any variant" with no field name. Streaming keeps the error from the
/// entry itself, with its line and column.
struct MapOrSeq<M, S>(PhantomData<(M, S)>);

impl<'de, M: Deserialize<'de>, S: Deserialize<'de>> Visitor<'de> for MapOrSeq<M, S> {
    type Value = Option<Result<M, S>>;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a list of service entries, or the older map from instance name to entry")
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        M::deserialize(MapAccessDeserializer::new(map)).map(|value| Some(Ok(value)))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        S::deserialize(SeqAccessDeserializer::new(seq)).map(|value| Some(Err(value)))
    }
}

fn deprecated(old_map: &String, new_map: &String) {
    warn!(
        r"WARNING: Using deprecated map format for services. Please migrate to the new array format:
// Old:
{}
// New:
{}
",
        old_map, new_map
    );
}

/// Use `#[serde(default, deserialize_with = "backcompat::opt_vec_with_instance_name")]` for backwards
/// compatibility with map-based access. A deprecation warning will be written to stderr if the
/// old format is used.
pub(crate) fn opt_vec_with_instance_name<'de, D, T>(
    deserializer: D,
) -> Result<Option<Vec<WithInstanceName<T>>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Serialize,
{
    let Some(back_compat) = deserializer
        .deserialize_option(MapOrSeq::<HashMap<String, T>, Vec<WithInstanceName<T>>>(
            PhantomData,
        ))?
        .map(|form| match form {
            Ok(map) => WithInstanceNameBackCompat::Map(map),
            Err(vec) => WithInstanceNameBackCompat::Vec(vec),
        })
    else {
        return Ok(None);
    };

    match back_compat {
        WithInstanceNameBackCompat::Map(map) => {
            // TODO(palfrey): ideally this would be serde_json5::to_string_pretty but that doesn't exist
            // JSON is close enough to be workable for now
            let serde_map = serde_json::to_string_pretty(&map).expect("valid map");
            let vec: Vec<WithInstanceName<T>> = map
                .into_iter()
                .map(|(instance_name, config)| WithInstanceName::new(instance_name, config))
                .collect();
            deprecated(
                &serde_map,
                // TODO(palfrey): ideally this would be serde_json5::to_string_pretty but that doesn't exist
                // JSON is close enough to be workable for now
                &serde_json::to_string_pretty(&vec).expect("valid new map"),
            );
            Ok(Some(vec))
        }
        WithInstanceNameBackCompat::Vec(vec) => Ok(Some(vec)),
    }
}

enum ByteStreamKind {
    New(Vec<WithInstanceName<ByteStreamConfig>>),
    Old(OldByteStreamConfig),
}

/// Use `#[serde(default, deserialize_with = "backcompat::opt_bytestream")]` for backwards
/// compatibility with older bytestream config . A deprecation warning will be written to stderr if the
/// old format is used.
pub(crate) fn opt_bytestream<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<WithInstanceName<ByteStreamConfig>>>, D::Error>
where
    D: Deserializer<'de>,
{
    let Some(back_compat) = deserializer
        .deserialize_option(MapOrSeq::<
            OldByteStreamConfig,
            Vec<WithInstanceName<ByteStreamConfig>>,
        >(PhantomData))?
        .map(|form| match form {
            Ok(old) => ByteStreamKind::Old(old),
            Err(new) => ByteStreamKind::New(new),
        })
    else {
        return Ok(None);
    };

    match back_compat {
        ByteStreamKind::Old(old_config) => {
            if old_config.max_decoding_message_size != 0 {
                warn!(
                    "WARNING: max_decoding_message_size is ignored on Bytestream now. Please set on the HTTP listener instead"
                );
            }
            // TODO(palfrey): ideally this would be serde_json5::to_string_pretty but that doesn't exist
            // JSON is close enough to be workable for now
            let serde_map = serde_json::to_string_pretty(&old_config).expect("valid map");
            let names = old_config.cas_stores;
            let vec: Vec<WithInstanceName<_>> = names
                .iter()
                .map(|(instance_name, cas_store)| {
                    WithInstanceName::new(
                        instance_name.clone(),
                        ByteStreamConfig {
                            cas_store: cas_store.clone(),
                            max_bytes_per_stream: old_config.max_bytes_per_stream,
                            persist_stream_on_disconnect_timeout_s: old_config
                                .persist_stream_on_disconnect_timeout_s,
                            recover_unknown_uuid_resumes: true,
                        },
                    )
                })
                .collect();
            deprecated(
                &serde_map,
                // TODO(palfrey): ideally this would be serde_json5::to_string_pretty but that doesn't exist
                // JSON is close enough to be workable for now
                &serde_json::to_string_pretty(&vec).expect("valid new map"),
            );
            Ok(Some(vec))
        }
        ByteStreamKind::New(vec) => Ok(Some(vec)),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tracing_test::traced_test;

    use super::*;

    #[derive(Debug, Deserialize, Serialize, PartialEq)]
    struct PartialConfig {
        store: String,
    }

    #[derive(Debug, Deserialize, Serialize, PartialEq)]
    struct FullConfig {
        #[serde(default, deserialize_with = "opt_vec_with_instance_name")]
        cas: Option<Vec<WithInstanceName<PartialConfig>>>,
    }

    #[test]
    #[traced_test]
    fn test_configs_deserialization() {
        let old_format = json!({
            "cas": {
                "foo": { "store": "foo_store" },
                "bar": { "store": "bar_store" }
            }
        });

        let new_format = json!({
            "cas": [
                {
                    "instance_name": "foo",
                    "store": "foo_store"
                },
                {
                    "instance_name": "bar",
                    "store": "bar_store"
                }
            ]
        });

        let mut old_format: FullConfig = serde_json::from_value(old_format).unwrap();
        let mut new_format: FullConfig = serde_json::from_value(new_format).unwrap();

        // Ensure deterministic ordering.
        if let Some(vec) = old_format.cas.as_mut() {
            vec.sort_by(|a, b| a.instance_name.cmp(&b.instance_name));
        }
        if let Some(vec) = new_format.cas.as_mut() {
            vec.sort_by(|a, b| a.instance_name.cmp(&b.instance_name));
        }

        assert_eq!(old_format, new_format);

        logs_assert(|lines: &[&str]| {
            if lines.len() != 1 {
                return Err(format!("Expected 1 log line, got: {lines:?}"));
            }
            let line = lines[0];
            // TODO(palfrey): we should be checking the whole thing, but tracing-test is broken with multi-line items
            // See https://github.com/dbrgn/tracing-test/issues/48
            assert!(line.ends_with("WARNING: Using deprecated map format for services. Please migrate to the new array format:"));
            Ok(())
        });
    }

    #[test]
    fn test_deserialize_none() {
        let json = json!({});

        let value: FullConfig = serde_json::from_value(json).unwrap();
        assert_eq!(value.cas, None);
    }

    #[derive(Debug, Deserialize, Serialize, PartialEq)]
    struct FullBytestreamConfig {
        #[serde(default, deserialize_with = "opt_bytestream")]
        pub bytestream: Option<Vec<WithInstanceName<ByteStreamConfig>>>,
    }

    #[test]
    #[traced_test]
    fn test_bytestream_old_config() {
        let old_format = json!({
            "bytestream": {
                "cas_stores": {
                    "": "WORKER_FAST_SLOW_STORE"
            }}
        });

        let new_format = json!({
            "bytestream": [
                {
                    "cas_store": "WORKER_FAST_SLOW_STORE",
                },
            ],
        });

        let old_format: FullBytestreamConfig = serde_json::from_value(old_format).unwrap();
        let new_format: FullBytestreamConfig = serde_json::from_value(new_format).unwrap();

        assert_eq!(old_format, new_format);

        logs_assert(|lines: &[&str]| {
            if lines.len() != 1 {
                return Err(format!("Expected 1 log line, got: {lines:?}"));
            }
            let line = lines[0];
            // TODO(palfrey): we should be checking the whole thing, but tracing-test is broken with multi-line items
            // See https://github.com/dbrgn/tracing-test/issues/48
            assert!(line.ends_with("WARNING: Using deprecated map format for services. Please migrate to the new array format:"));
            Ok(())
        });
    }
}

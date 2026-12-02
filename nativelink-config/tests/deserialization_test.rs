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

use nativelink_config::serde_utils::{
    convert_boolean_with_shellexpand, convert_data_size_with_shellexpand,
    convert_duration_with_shellexpand, convert_numeric_with_shellexpand,
    convert_optional_data_size_with_shellexpand, convert_optional_numeric_with_shellexpand,
    convert_optional_string_with_shellexpand, convert_string_with_shellexpand,
    convert_vec_string_with_shellexpand,
};
use serde::Deserialize;

#[derive(Deserialize, Debug)]
struct DurationEntity {
    #[serde(default, deserialize_with = "convert_duration_with_shellexpand")]
    duration: usize,
}

#[derive(Deserialize, Debug)]
struct DataSizeEntity {
    #[serde(deserialize_with = "convert_data_size_with_shellexpand")]
    data_size: u128,
}

#[derive(Deserialize, Debug)]
struct OptionalDataSizeEntity {
    #[serde(
        default,
        deserialize_with = "convert_optional_data_size_with_shellexpand"
    )]
    data_size: Option<usize>,
}

#[derive(Deserialize, Debug, PartialEq)]
struct OptionalNumericEntity {
    #[serde(
        default,
        deserialize_with = "convert_optional_numeric_with_shellexpand"
    )]
    value: Option<usize>,
}

#[derive(Deserialize, Debug)]
struct OptionalStringEntity {
    #[serde(default, deserialize_with = "convert_optional_string_with_shellexpand")]
    value: Option<String>,
}
#[derive(Deserialize, Debug)]
struct NumericEntity {
    #[serde(deserialize_with = "convert_numeric_with_shellexpand")]
    value: i64,
}
#[derive(Deserialize, Debug)]
struct StringEntity {
    #[serde(deserialize_with = "convert_string_with_shellexpand")]
    value: String,
}

#[derive(Deserialize, Debug)]
struct VecStringEntity {
    #[serde(deserialize_with = "convert_vec_string_with_shellexpand")]
    values: Vec<String>,
}

#[derive(Deserialize, Debug)]
struct BoolEntity {
    #[serde(default, deserialize_with = "convert_boolean_with_shellexpand")]
    value: bool,
}

mod duration_tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn test_duration_parsing() {
        let examples = [
            // Basic duration tests
            (r#"{"duration": "1m 10s"}"#, 70),
            (r#"{"duration": 10}"#, 10),
            (r#"{"duration": "  1m 10s  "}"#, 70),
            // Complex duration formats
            (r#"{"duration": "1y3w4d5h6m7s"}"#, 33_714_367),
            (r#"{"duration": "0s"}"#, 0),
            (r#"{"duration": "1ns"}"#, 0), // Sub-second rounds to 0
            (r#"{"duration": "999h"}"#, 3_596_400),
            // Large numbers
            (r#"{"duration": 0}"#, 0),
            (r#"{"duration": 1000}"#, 1000),
            (r#"{"duration": 4294967295}"#, u32::MAX as usize),
        ];

        for (input, expected) in examples {
            let deserialized: DurationEntity = serde_json5::from_str(input).unwrap();
            assert_eq!(deserialized.duration, expected);
        }
    }

    #[test]
    fn test_duration_negative_rejected() {
        let example = r#"{"duration": -10}"#;
        let result: Result<DurationEntity, _> = serde_json5::from_str(example);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Negative duration is not allowed")
        );
    }

    #[test]
    fn test_duration_errors() {
        let examples = [
            (
                r#"{"duration": true}"#,
                "expected either a number of seconds as an integer, or a string with a duration format (e.g., \"1h2m3s\", \"30m\", \"1d\")",
            ),
            (
                r#"{"duration": "invalid"}"#,
                "expected duration to start with a unit value (a decimal integer) after an optional sign, but no integer was found",
            ),
            (
                r#"{"duration": "999999999999999999999s"}"#,
                "number too big to parse into 64-bit integer",
            ),
        ];

        for (input, expected_error) in examples {
            let error = serde_json5::from_str::<DurationEntity>(input)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(expected_error),
                "{error} != {expected_error}"
            );
        }
    }

    #[test]
    fn test_duration_whitespace_handling() {
        let example = r#"{"duration": "  1m 10s  "}"#;
        let deserialized: DurationEntity = serde_json5::from_str(example).unwrap();
        assert_eq!(deserialized.duration, 70);
    }

    #[test]
    fn test_large_duration_numbers() {
        let examples = [
            (r#"{"duration": 4294967295}"#, u32::MAX as usize),
            // u64::MAX - this will fail to parse as usize on 64-bit systems
            // (r#"{"duration": 18446744073709551615}"#, 18_446_744_073_709_551_615),
        ];

        for (input, expected) in examples {
            let deserialized: DurationEntity = serde_json5::from_str(input).unwrap();
            assert_eq!(deserialized.duration, expected);
        }
    }
}

mod data_size_tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn test_data_size_parsing() {
        let examples = [
            // Basic size tests
            (r#"{"data_size": "1KiB"}"#, 1024),
            (r#"{"data_size": "1MiB"}"#, 0x10_0000),
            (r#"{"data_size": "1MB"}"#, 1_000_000),
            (r#"{"data_size": "1M"}"#, 1_000_000),
            (r#"{"data_size": "1Mi"}"#, 0x10_0000),
            // Large sizes
            (r#"{"data_size": "9EiB"}"#, 10_376_293_541_461_622_784),
            (r#"{"data_size": 10}"#, 10),
            // Edge cases
            (r#"{"data_size": "1B"}"#, 1),
            (r#"{"data_size": "1.5GB"}"#, 1_500_000_000),
            (r#"{"data_size": "1.5GiB"}"#, 1_610_612_736),
            (r#"{"data_size": "0B"}"#, 0),
            // Whitespace handling
            (r#"{"data_size": "  1KiB  "}"#, 1024),
        ];

        for (input, expected) in examples {
            let deserialized: DataSizeEntity = serde_json5::from_str(input).unwrap();
            assert_eq!(deserialized.data_size, expected);
        }
    }

    #[test]
    fn test_data_size_negative_rejected() {
        let example = r#"{"data_size": -1024}"#;
        let result: Result<DataSizeEntity, _> = serde_json5::from_str(example);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Negative data size is not allowed")
        );
    }

    #[test]
    fn test_data_size_case_insensitivity() {
        let examples = [
            r#"{"data_size": "1kb"}"#,
            r#"{"data_size": "1KB"}"#,
            r#"{"data_size": "1Kb"}"#,
            r#"{"data_size": "1kB"}"#,
        ];

        for input in examples {
            let deserialized: DataSizeEntity = serde_json5::from_str(input).unwrap();
            assert_eq!(deserialized.data_size, 1000); // All should be 1 kilobyte
        }
    }

    #[test]
    fn test_data_size_errors() {
        let examples = [
            (
                r#"{"data_size": true}"#,
                "expected either a number of bytes as an integer, or a string with a data size format (e.g., \"1GB\", \"500MB\", \"1.5TB\")",
            ),
            (
                r#"{"data_size": "invalid"}"#,
                "the character 'i' is not a number",
            ),
            (
                r#"{"data_size": "999999999999999999999B"}"#,
                "the value 999999999999999999999 exceeds the valid range",
            ),
            (r#"{"data_size": ""}"#, "Missing value in a size field"),
        ];

        for (input, expected_error) in examples {
            let error = serde_json5::from_str::<DataSizeEntity>(input)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(expected_error),
                "Error: {error} Expected: {expected_error}"
            );
        }
    }
}

mod optional_values_tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn test_optional_numeric_values() {
        let examples = [
            (r#"{"value": null}"#, None),
            (r#"{"value": 42}"#, Some(42)),
            (r"{}", None), // Missing field
        ];

        for (input, expected) in examples {
            let deserialized: OptionalNumericEntity = serde_json5::from_str(input).unwrap();
            assert_eq!(deserialized.value, expected);
        }
    }

    #[test]
    #[allow(clippy::cast_possible_truncation)]
    fn test_optional_numeric_large_numbers() {
        // Test i64::MAX for optional numeric
        let input = r#"{"value": "9223372036854775807"}"#;
        let result: OptionalNumericEntity = serde_json5::from_str(input).unwrap();
        assert_eq!(result.value, Some(i64::MAX as usize));
    }

    #[test]
    fn test_optional_numeric_errors() {
        let examples = [
            (
                r#"{"value": {}}"#,
                "expected an optional integer or a plain number string",
            ),
            (
                r#"{"value": "not_a_number"}"#,
                "invalid digit found in string",
            ),
            (
                r#"{"value": "999999999999999999999"}"#,
                "number too large to fit in target type",
            ),
        ];

        for (input, expected_error) in examples {
            let error = serde_json5::from_str::<OptionalNumericEntity>(input)
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected_error));
        }
    }

    #[test]
    fn test_optional_string_values() {
        let examples = [
            (r#"{"value": ""}"#, Some(String::new())),
            (r#"{"value": null}"#, None),
            (r"{}", None),
            (r#"{"value": "   "}"#, Some("   ".to_string())),
        ];

        for (input, expected) in examples {
            let deserialized: OptionalStringEntity = serde_json5::from_str(input).unwrap();
            assert_eq!(deserialized.value, expected);
        }
    }

    #[test]
    fn test_optional_datasize_values() {
        let examples = [
            (r#"{"data_size": null}"#, None),
            (r#"{"data_size": 42}"#, Some(42)),
            (r"{}", None), // Missing field
            (r#"{"data_size": "20K"}"#, Some(20000)),
        ];

        for (input, expected) in examples {
            let deserialized: OptionalDataSizeEntity = serde_json5::from_str(input).unwrap();
            assert_eq!(deserialized.data_size, expected);
        }
    }

    #[test]
    fn test_mixed_optional_values() {
        #[derive(Deserialize)]
        struct MixedOptionals {
            #[serde(
                default,
                deserialize_with = "convert_optional_numeric_with_shellexpand"
            )]
            number: Option<usize>,
            #[serde(default, deserialize_with = "convert_optional_string_with_shellexpand")]
            string: Option<String>,
        }

        let examples = [
            (
                r#"{"number": null, "string": "hello"}"#,
                None,
                Some("hello".to_string()),
            ),
            (r#"{"number": 42, "string": null}"#, Some(42), None),
            (r#"{"number": null, "string": null}"#, None, None),
            (r"{}", None, None),
            (
                r#"{"number": null, "string": ""}"#,
                None,
                Some(String::new()),
            ),
            (
                r#"{"number": null, "string": "   "}"#,
                None,
                Some("   ".to_string()),
            ),
        ];

        for (input, expected_number, expected_string) in examples {
            let deserialized: MixedOptionals = serde_json5::from_str(input).unwrap();
            assert_eq!(deserialized.number, expected_number);
            assert_eq!(deserialized.string, expected_string);
        }
    }
}

mod boolean_tests {
    use nativelink_config::stores::GrpcSpec;

    use crate::BoolEntity;

    #[test]
    fn test_bool_parsing() {
        let examples = [
            // Standard value
            (r#"{"value": true}"#, true),
            (r#"{"value": false}"#, false),
            // Stringy values
            (r#"{"value": "true"}"#, true),
            (r#"{"value": "false"}"#, false),
            // Stringy values with odd cases
            (r#"{"value": "TRue"}"#, true),
            (r#"{"value": "faLSE"}"#, false),
        ];

        for (input, expected) in examples {
            let deserialized: BoolEntity =
                serde_json5::from_str(input).unwrap_or_else(|_| panic!("Failed on '{input}'"));
            assert_eq!(deserialized.value, expected, "{input}");
        }
    }

    #[test]
    fn grpc_compression_accepts_string_and_environment_boolean() {
        let string_spec: GrpcSpec = serde_json5::from_str(
            r#"{
                endpoints: [{ address: "http://localhost:1234" }],
                store_type: "cas",
                experimental_remote_cache_compression: "true"
            }"#,
        )
        .expect("string boolean should deserialize");
        assert_eq!(
            string_spec.experimental_remote_cache_compression,
            Some(true)
        );

        // Safety: this test uses a unique variable and does not run code that
        // reads mutable environment state concurrently.
        unsafe { std::env::set_var("TEST_GRPC_REMOTE_CACHE_COMPRESSION", "false") };
        let environment_spec: GrpcSpec = serde_json5::from_str(
            r#"{
                endpoints: [{ address: "http://localhost:1234" }],
                store_type: "cas",
                experimental_remote_cache_compression: "${TEST_GRPC_REMOTE_CACHE_COMPRESSION}"
            }"#,
        )
        .expect("environment boolean should deserialize");
        assert_eq!(
            environment_spec.experimental_remote_cache_compression,
            Some(false)
        );
    }
}

mod shellexpand_tests {
    use pretty_assertions::assert_eq;
    use serde_json5::Location;

    use super::*;

    #[test]
    fn test_shellexpand_functionality() {
        // Safety: Neither Cargo nor any other test set any environment variables, so there should
        // not be any code mutating the environment. While not foolproof, the worst case is that
        // this changes in the future, causing the the test suite to fail and needing to be re-run.
        unsafe {
            std::env::set_var("TEST_DURATION", "5m");
            std::env::set_var("TEST_SIZE", "1GB");
            std::env::set_var("TEST_NUMBER", "42");
            std::env::set_var("TEST_VAR", "test_value");
            std::env::set_var("EMPTY_VAR", "");
            std::env::set_var("TEST_GOOD_BOOL", "true");
            std::env::set_var("TEST_BAD_BOOL", "wibble");
        };

        let duration_result =
            serde_json5::from_str::<DurationEntity>(r#"{"duration": "${TEST_DURATION}"}"#).unwrap();
        assert_eq!(duration_result.duration, 300);

        let size_result =
            serde_json5::from_str::<DataSizeEntity>(r#"{"data_size": "${TEST_SIZE}"}"#).unwrap();
        assert_eq!(size_result.data_size, 1_000_000_000);

        let size_result =
            serde_json5::from_str::<OptionalDataSizeEntity>(r#"{"data_size": "${TEST_SIZE}"}"#)
                .unwrap();
        assert_eq!(size_result.data_size, Some(1_000_000_000));

        // Test optional numeric with environment variable
        let numeric_result =
            serde_json5::from_str::<OptionalNumericEntity>(r#"{"value": "${TEST_NUMBER}"}"#)
                .unwrap();
        assert_eq!(numeric_result.value, Some(42));

        let string_result =
            serde_json5::from_str::<OptionalStringEntity>(r#"{"value": "${TEST_VAR}"}"#).unwrap();
        assert_eq!(string_result.value, Some("test_value".to_string()));

        let empty_string_result =
            serde_json5::from_str::<OptionalStringEntity>(r#"{"value": "${EMPTY_VAR}"}"#).unwrap();
        assert_eq!(empty_string_result.value, Some(String::new()));

        let undefined_result =
            serde_json5::from_str::<OptionalNumericEntity>(r#"{"value": "${UNDEFINED_VAR}"}"#);
        assert!(
            undefined_result
                .unwrap_err()
                .to_string()
                .contains("environment variable not found")
        );

        let good_bool_results =
            serde_json5::from_str::<BoolEntity>(r#"{"value": "${TEST_GOOD_BOOL}"}"#).unwrap();
        assert!(good_bool_results.value);

        let bad_bool_results =
            serde_json5::from_str::<BoolEntity>(r#"{"value": "${TEST_BAD_BOOL}"}"#).unwrap_err();
        assert_eq!(
            bad_bool_results,
            serde_json5::Error::Message {
                msg: "provided string was not `true` or `false`".into(),
                location: Some(Location {
                    line: 1,
                    column: 11
                })
            }
        );
    }
}

#[cfg(test)]
mod convert_numeric_with_shellexpand_tests {
    use std::env;

    use serde_assert::de::Error as DeError;
    use serde_assert::{Deserializer, Token};

    use super::*;

    #[test]
    fn test_numeric_parsing() {
        let json = r#"{"value": 42}"#;
        let deserialized: NumericEntity = serde_json5::from_str(json).unwrap();
        assert_eq!(deserialized.value, 42);

        let json_str = r#"{"value": "42"}"#;
        let deserialized_str: NumericEntity = serde_json5::from_str(json_str).unwrap();
        assert_eq!(deserialized_str.value, 42);
    }

    #[test]
    fn test_numeric_parsing_with_env_var() {
        unsafe {
            env::set_var("TEST_NUMERIC", "42");
        }
        let json_env = r#"{"value": "${TEST_NUMERIC}"}"#;
        let deserialized_env: NumericEntity = serde_json5::from_str(json_env).unwrap();
        assert_eq!(deserialized_env.value, 42);
    }

    #[test]
    fn test_numeric_parsing_with_large_values() {
        let large_value = "9223372036854775807"; // i64::MAX
        let json = format!(r#"{{"value": "{large_value}"}}"#);
        let deserialized: NumericEntity = serde_json5::from_str(&json).unwrap();
        assert_eq!(deserialized.value, 9_223_372_036_854_775_807);
    }

    #[test]
    fn test_numeric_invalid_value_error() {
        let invalid_json = r#"{"value": "not_a_number"}"#;
        let result = serde_json5::from_str::<NumericEntity>(invalid_json);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("invalid digit found in string")
        );
    }

    #[test]
    fn test_numeric_invalid_env_var_error() {
        let invalid_json = r#"{"value": "${UNDEFINED_ENV_VAR}"}"#;
        let result = serde_json5::from_str::<NumericEntity>(invalid_json);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("environment variable not found")
        );
    }

    #[test]
    fn test_expectation_error_message() {
        let invalid_json = r#"{"value": true}"#;
        let result = serde_json5::from_str::<NumericEntity>(invalid_json);
        assert!(result.is_err());
        let error_message = result.unwrap_err().to_string();
        assert!(error_message.contains("an integer or a plain number string"));
    }

    #[test]
    fn test_visit_u64_within_i64_range() {
        let json = r#"{"value": 9223372036854775807}"#;
        let deserialized: NumericEntity = serde_json5::from_str(json).unwrap();
        assert_eq!(deserialized.value, 9_223_372_036_854_775_807);
    }

    #[test]
    fn test_visit_u64_exceeds_i64_range() {
        let mut deserializer = Deserializer::builder([
            Token::Struct {
                name: "NumericEntity",
                len: 1,
            },
            Token::Field("value"),
            Token::U64(9_223_372_036_854_775_808),
            Token::StructEnd,
        ])
        .self_describing(true)
        .build();
        let err = NumericEntity::deserialize(&mut deserializer).unwrap_err();
        assert!(
            // Correct message depends on Rust version
            [
                DeError::Custom("out of range integral type conversion attempted".into()),
                DeError::Custom("number too large to fit in target type".into())
            ]
            .contains(&err)
        );
    }
}

#[cfg(test)]
mod shellexpand_string_tests {
    use std::env;

    use super::*;

    #[test]
    fn test_convert_string_with_shellexpand() {
        unsafe {
            env::set_var("TEST_STRING", "expanded_value");
        }

        let json = r#"{"value": "${TEST_STRING}"}"#;

        let deserialized: StringEntity = serde_json5::from_str(json).unwrap();

        assert_eq!(deserialized.value, "expanded_value");
    }

    #[test]
    fn test_convert_vec_string_with_shellexpand() {
        unsafe {
            env::set_var("TEST_VAR1", "value1");
            env::set_var("TEST_VAR2", "value2");
        }

        let json = r#"{"values": ["${TEST_VAR1}", "static_value", "${TEST_VAR2}"]}"#;
        let deserialized: VecStringEntity = serde_json5::from_str(json).unwrap();

        assert_eq!(
            deserialized.values,
            vec!["value1", "static_value", "value2"]
        );
    }
}
#[cfg(test)]
mod fast_slow_spec_tests {
    use nativelink_config::stores::FastSlowSpec;
    use pretty_assertions::assert_eq;

    #[test]
    fn has_slow_write_wait_timeout_accepts_duration_strings() {
        let spec: FastSlowSpec = serde_json5::from_str(
            r#"{
                fast: { memory: {} },
                slow: { memory: {} },
                has_slow_write_wait_timeout_s: "30s",
            }"#,
        )
        .expect("a duration string must deserialize like every other *_timeout_s field");
        assert_eq!(spec.has_slow_write_wait_timeout_s, 30);
    }

    #[test]
    fn leader_inactivity_timeout_accepts_duration_strings() {
        let spec: FastSlowSpec = serde_json5::from_str(
            r#"{
                fast: { memory: {} },
                slow: { memory: {} },
                leader_inactivity_timeout_s: "1m",
            }"#,
        )
        .expect("a duration string must deserialize like every other *_timeout_s field");
        assert_eq!(spec.leader_inactivity_timeout_s, 60);
    }
}

#[cfg(test)]
mod convert_optional_numeric_with_shellexpand_tests {
    use serde_assert::de::Error as DeError;
    use serde_assert::{Deserializer, Token};

    use super::*;

    #[test]
    fn test_visit_unit_returns_none() {
        let mut deserializer = Deserializer::builder([
            Token::Struct {
                name: "OptionalNumericEntity",
                len: 1,
            },
            Token::Field("value"),
            Token::Some,
            Token::Unit,
            Token::StructEnd,
        ])
        .self_describing(true)
        .build();
        assert_eq!(
            OptionalNumericEntity::deserialize(&mut deserializer),
            Ok(OptionalNumericEntity { value: None })
        );
    }

    #[test]
    fn test_visit_u64_within_i64_range() {
        let json = r#"{"value": 9223372036854775807}"#;
        let deserialized: OptionalNumericEntity = serde_json5::from_str(json).unwrap();
        assert_eq!(deserialized.value, Some(9_223_372_036_854_775_807));
    }

    #[test]
    fn test_visit_u64_exceeds_i64_range() {
        let mut deserializer = Deserializer::builder([
            Token::Struct {
                name: "OptionalNumericEntity",
                len: 1,
            },
            Token::Field("value"),
            Token::Some,
            Token::U64(9_223_372_036_854_775_808),
            Token::StructEnd,
        ])
        .self_describing(true)
        .build();
        let err = OptionalNumericEntity::deserialize(&mut deserializer).unwrap_err();
        assert!(
            // Correct message depends on Rust version
            [
                DeError::Custom("out of range integral type conversion attempted".into()),
                DeError::Custom("number too large to fit in target type".into())
            ]
            .contains(&err)
        );
    }

    #[test]
    fn test_visit_some_valid_value() {
        let json = r#"{"value": "42"}"#;
        let deserialized: OptionalNumericEntity = serde_json5::from_str(json).unwrap();
        assert_eq!(deserialized.value, Some(42));
    }

    #[test]
    fn test_visit_str_empty_string_error() {
        let json = r#"{"value": ""}"#;
        let result = serde_json5::from_str::<OptionalNumericEntity>(json);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("empty string is not a valid number")
        );
    }

    #[test]
    fn test_visit_str_whitespace_only() {
        let json = r#"{"value": "   "}"#;
        let deserialized: OptionalNumericEntity = serde_json5::from_str(json).unwrap();
        assert_eq!(deserialized.value, None);
    }
}

#[test]
fn http_listener_tcp_nodelay_defaults_and_overrides() {
    use nativelink_config::cas_server::HttpListener;

    assert!(!HttpListener::default().tcp_nodelay);
    for (input, expected) in [
        ("{socket_address: '127.0.0.1:0'}", false),
        ("{socket_address: '127.0.0.1:0', tcp_nodelay: true}", true),
        ("{socket_address: '127.0.0.1:0', tcp_nodelay: false}", false),
    ] {
        let config: HttpListener = serde_json5::from_str(input).unwrap();
        assert_eq!(config.tcp_nodelay, expected);
        let serialized = serde_json::to_value(&config).unwrap();
        assert_eq!(serialized["tcp_nodelay"], expected);
        let round_trip: HttpListener = serde_json::from_value(serialized).unwrap();
        assert_eq!(round_trip.tcp_nodelay, expected);
    }
    for invalid in ["null", "0", "'false'"] {
        let input = format!("{{socket_address: '127.0.0.1:0', tcp_nodelay: {invalid}}}");
        assert!(serde_json5::from_str::<HttpListener>(&input).is_err());
    }
}

#[test]
fn directory_cache_clone_executables_defaults_and_overrides() {
    use nativelink_config::cas_server::DirectoryCacheConfig;

    for (input, expected) in [
        ("{}", false),
        ("{experimental_clone_executables: true}", true),
        ("{experimental_clone_executables: false}", false),
    ] {
        let config: DirectoryCacheConfig = serde_json5::from_str(input).unwrap();
        assert_eq!(config.experimental_clone_executables, expected);
        let serialized = serde_json::to_value(&config).unwrap();
        assert_eq!(serialized["experimental_clone_executables"], expected);
    }
    for invalid in ["null", "1", "'true'"] {
        let input = format!("{{experimental_clone_executables: {invalid}}}");
        assert!(serde_json5::from_str::<DirectoryCacheConfig>(&input).is_err());
    }
}

#[test]
fn oss_provider_accepts_minimal_config_and_rejects_unrelated_options() {
    use nativelink_config::stores::{ExperimentalCloudObjectSpec, StoreSpec};
    let config = r#"{"experimental_cloud_object_store":{"provider":"oss","region":"cn-hangzhou","bucket":"test-bucket","access_key_id":"OSS_TEST_KEY","secret_access_key":"OSS_TEST_SECRET"}}"#;
    let parsed: StoreSpec = serde_json5::from_str(config).unwrap();
    assert!(matches!(
        parsed,
        StoreSpec::ExperimentalCloudObjectStore(ExperimentalCloudObjectSpec::Oss(_))
    ));
    for field in [
        "consider_expired_after_s",
        "max_retry_buffer_per_request",
        "max_concurrent_uploads",
        "upload_queue_timeout_s",
    ] {
        let config = format!(
            r#"{{"provider":"oss","region":"cn-hangzhou","bucket":"test-bucket","access_key_id":"OSS_TEST_KEY","secret_access_key":"OSS_TEST_SECRET","{field}":1}}"#
        );
        assert!(
            serde_json5::from_str::<ExperimentalCloudObjectSpec>(&config).is_err(),
            "unexpected OSS field accepted: {field}"
        );
    }
}

#[test]
fn oss_credentials_are_required_and_redacted_from_debug() {
    use nativelink_config::stores::ExperimentalOssSpec;
    let missing = r#"{"region":"cn-hangzhou","bucket":"test-bucket"}"#;
    assert!(serde_json5::from_str::<ExperimentalOssSpec>(missing).is_err());
    let spec = ExperimentalOssSpec {
        access_key_id: "PRIVATE_OSS_KEY_ID".into(),
        secret_access_key: "PRIVATE_OSS_SECRET".into(),
        session_token: Some("PRIVATE_OSS_TOKEN".into()),
        ..Default::default()
    };
    let debug = format!("{spec:?}");
    for credential in [
        "PRIVATE_OSS_KEY_ID",
        "PRIVATE_OSS_SECRET",
        "PRIVATE_OSS_TOKEN",
    ] {
        assert!(!debug.contains(credential));
    }
}

#[test]
fn oss_cname_defaults_to_false_and_round_trips() {
    use nativelink_config::stores::ExperimentalOssSpec;

    let config = r#"{"region":"cn-hangzhou","bucket":"test-bucket","access_key_id":"TESTKEY","secret_access_key":"TESTSECRET"}"#;
    let mut spec: ExperimentalOssSpec = serde_json5::from_str(config).unwrap();
    assert!(!spec.cname);
    spec.cname = true;
    spec.endpoint = Some("https://cache.example.com".into());
    let round_trip: ExperimentalOssSpec =
        serde_json::from_value(serde_json::to_value(&spec).unwrap()).unwrap();
    assert!(round_trip.cname);
    assert_eq!(round_trip.endpoint, spec.endpoint);
    for invalid in ["null", "1", "\"true\""] {
        let input = format!("{},\"cname\":{invalid}}}", &config[..config.len() - 1]);
        assert!(serde_json5::from_str::<ExperimentalOssSpec>(&input).is_err());
    }
}

/// `SimpleSpec::from_config_defaults` is what an empty section deserializes
/// to, so a serde default added to the spec cannot be missed there.
#[test]
fn simple_spec_from_config_defaults_matches_an_empty_section() {
    let empty: nativelink_config::schedulers::SimpleSpec = serde_json5::from_str("{}").unwrap();
    assert_eq!(
        format!("{empty:?}"),
        format!(
            "{:?}",
            nativelink_config::schedulers::SimpleSpec::from_config_defaults()
        )
    );
}

/// A build event service configured before `segments` existed loads as it
/// did, and the three shapes of the block load as written.
#[test]
fn bep_config_loads_with_and_without_segments() {
    use nativelink_config::cas_server::{BepConfig, BepSegmentsConfig};

    let keys_only: BepConfig = serde_json5::from_str(r#"{ store: "BEP_STORE" }"#).unwrap();
    assert_eq!(keys_only.store.as_deref(), Some("BEP_STORE"));
    assert_eq!(keys_only.segments, None);

    let segments_only: BepConfig =
        serde_json5::from_str(r#"{ segments: { store: "TELEMETRY_SEGMENTS" } }"#).unwrap();
    assert_eq!(segments_only.store, None);
    assert_eq!(
        segments_only.segments,
        Some(BepSegmentsConfig {
            store: "TELEMETRY_SEGMENTS".to_string(),
            pointers: None,
            spool_directory: None,
        })
    );

    let both: BepConfig = serde_json5::from_str(
        r#"{
            store: "BEP_STORE",
            segments: { store: "TELEMETRY_SEGMENTS", pointers: "TELEMETRY_REDIS" },
        }"#,
    )
    .unwrap();
    assert_eq!(both.store.as_deref(), Some("BEP_STORE"));
    assert_eq!(
        both.segments.unwrap().pointers.as_deref(),
        Some("TELEMETRY_REDIS")
    );

    let spooled: BepConfig = serde_json5::from_str(
        r#"{ segments: { store: "TELEMETRY_SEGMENTS", spool_directory: "/var/spool/nativelink" } }"#,
    )
    .unwrap();
    assert_eq!(
        spooled.segments.unwrap().spool_directory.as_deref(),
        Some("/var/spool/nativelink")
    );

    // A misspelt key in the block is an error, not a silently ignored one.
    assert!(
        serde_json5::from_str::<BepConfig>(r#"{ segments: { store: "S", pointer: "R" } }"#)
            .is_err()
    );
    // The segment store is not optional once the block is there.
    assert!(serde_json5::from_str::<BepConfig>(r#"{ segments: { pointers: "R" } }"#).is_err());
}

/// A misspelt `segments` must stop the process at startup. Read as an
/// unknown key and ignored, it would leave events on the key store, written
/// before every acknowledgement, with nothing to say so.
#[test]
fn bep_config_refuses_a_key_it_does_not_know() {
    use nativelink_config::cas_server::BepConfig;

    let err = serde_json5::from_str::<BepConfig>(
        r#"{ store: "BEP_STORE", segmets: { store: "TELEMETRY_SEGMENTS" } }"#,
    )
    .expect_err("a misspelt segments block was ignored");
    assert!(err.to_string().contains("segmets"), "{err}");
}

/// A segment key has '/' in it, which a filesystem store cannot hold. The
/// config is refused at load wherever one sits beneath the segment store,
/// and a cycle of `ref_store` names ends the search.
#[test]
fn a_filesystem_segment_store_is_refused_at_load_wherever_it_sits() {
    use nativelink_config::cas_server::CasConfig;
    use nativelink_error::Code;

    let load = |segments: &str, others: &str| {
        CasConfig::try_from_json5_str(&format!(
            r#"{{
                stores: [ {{ name: "SEGMENTS", {segments} }}, {others} ],
                servers: [{{
                    name: "bep",
                    listener: {{ http: {{ socket_address: "0.0.0.0:50081" }} }},
                    services: {{ experimental_bep: {{ segments: {{ store: "SEGMENTS" }} }} }},
                }}],
            }}"#
        ))
    };
    let disk = r#"{ filesystem: { content_path: "/tmp/content", temp_path: "/tmp/temp" } }"#;
    let refused = [
        load(&disk[1..disk.len() - 1], ""),
        load(
            &format!("fast_slow: {{ fast: {disk}, slow: {{ memory: {{}} }} }}"),
            "",
        ),
        load(
            r#"ref_store: { name: "WRAPPED" }"#,
            &format!(
                r#"{{ name: "WRAPPED", compression: {{ compression_algorithm: {{ lz4: {{}} }}, backend: {{ ref_store: {{ name: "DISK" }} }} }} }}, {{ name: "DISK", {} }}"#,
                &disk[1..disk.len() - 1]
            ),
        ),
    ];
    for result in refused {
        let err = result.expect_err("a filesystem segment store was accepted");
        assert_eq!(err.code, Code::InvalidArgument);
        assert!(
            err.to_string()
                .contains("'segments.store': 'SEGMENTS' is or is built over a filesystem store"),
            "{err}"
        );
    }

    load(
        "fast_slow: { fast: { memory: {} }, slow: { memory: {} } }",
        "",
    )
    .unwrap();
    load(
        r#"ref_store: { name: "A" }"#,
        r#"{ name: "A", ref_store: { name: "SEGMENTS" } }"#,
    )
    .unwrap();
}

/// Stores that refuse a string key, or move it, cannot hold a segment
/// either: a verify or size partitioning store refuses every one, and an
/// existence cache writes under a digest of it, where no reader looks.
#[test]
fn a_segment_store_that_cannot_hold_a_string_key_is_refused_at_load() {
    use nativelink_config::cas_server::CasConfig;
    use nativelink_error::Code;

    let load = |segments: &str| {
        CasConfig::try_from_json5_str(&format!(
            r#"{{
                stores: [ {{ name: "SEGMENTS", {segments} }} ],
                servers: [{{
                    name: "bep",
                    listener: {{ http: {{ socket_address: "0.0.0.0:50081" }} }},
                    services: {{ experimental_bep: {{ segments: {{ store: "SEGMENTS" }} }} }},
                }}],
            }}"#
        ))
    };
    for (spec, why) in [
        (
            "verify: { backend: { memory: {} }, verify_size: true }",
            "takes digest keys only",
        ),
        (
            "size_partitioning: { size: 1024, lower_store: { memory: {} }, upper_store: { memory: {} } }",
            "takes digest keys only",
        ),
        (
            "fast_slow: { fast: { memory: {} }, slow: { existence_cache: { backend: { memory: {} } } } }",
            "writes under a digest of the key",
        ),
    ] {
        let err = load(spec).expect_err(spec);
        assert_eq!(err.code, Code::InvalidArgument);
        assert!(err.to_string().contains(why), "{spec}: {err}");
    }
}

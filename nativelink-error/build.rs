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

//! Gives AWS-LC's glibc-named libc references a definition on musl targets.
//! See `nativelink-store/aws_lc_musl_shims.c` for the why. This crate is the
//! one that pulls AWS-LC in through `mongodb`'s rustls, so the shim has to be
//! compiled here: coverage builds test crates that link this crate and never
//! link `nativelink-store`. Bazel gets the same objects through the
//! `aws_lc_musl_shims` target, attached to `aws-lc-sys` in `MODULE.bazel`.

fn main() {
    println!("cargo:rerun-if-changed=../nativelink-store/aws_lc_musl_shims.c");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("musl") {
        cc::Build::new()
            .file("../nativelink-store/aws_lc_musl_shims.c")
            .warnings(true)
            .compile("aws_lc_musl_shims");
    }
}

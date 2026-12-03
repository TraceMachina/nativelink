#!/bin/sh
# Bazel credential helper for the Compose image build in integration.sh. The
# key stays in a BuildKit secret, out of rc files and the build events.
set -eu
cat > /dev/null
key=$(cat /run/secrets/nativelink-api-key)
# Characters that would break the JSON below.
case $key in "" | *'"'* | *\\*) echo "Invalid NativeLink API key" >&2 && exit 1 ;; esac
printf '{"headers":{"x-nativelink-api-key":["%s"]}}\n' "$key"

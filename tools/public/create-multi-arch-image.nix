# FIXME: Really this should be using nix2container or skopeo, but they can't do that
# See https://github.com/podman-container-tools/skopeo/issues/1136
# * docker manifest create fails with permission errors (and no logging about _what_)
# * Podman breaks in CI because fun with permissions
# So we're down to regctl, but better options welcomed
{
  writeShellScriptBin,
  regclient,
  cosign,
  syft,
  trivy-report,
}:
writeShellScriptBin "create-multi-arch-image" ''
  set -euo pipefail

  REGISTRY=$1
  shift
  IMAGE_TARGET=$(echo $1 | tr '[:upper:]' '[:lower:]')
  shift
  FULL_IMAGE_TARGET=''${REGISTRY}/''${IMAGE_TARGET}
  echo "Creating multi-arch image for ''${FULL_IMAGE_TARGET} from: $@"
  set -x

  if [ $REGISTRY == "localhost:5000" ]; then
    ${regclient}/bin/regctl registry set --tls disabled localhost:5000
  fi

  IMAGES=

  for image in "$@"
  do
    IMAGE_TAG=$(nix eval .#$image.imageTag --raw)
    IMAGE_DIR=$(mktemp -d)
    nix run .#$image.copyTo oci:''${IMAGE_DIR}:''${IMAGE_TAG}
    IMAGES="$IMAGES --ref ocidir://''${IMAGE_DIR}:''${IMAGE_TAG}"
  done

  ${regclient}/bin/regctl -v info index create ''${FULL_IMAGE_TARGET} ''${IMAGES}

  # Sign and attest CycloneDX SBOM for non-local registries unless skipped.
  if [[ "''${REGISTRY}" != "localhost:5000" && "''${SKIP_SIGNING:-false}" != "true" ]]; then
    echo "$GHCR_PASSWORD" | ${cosign}/bin/cosign \
      login \
      --username="$GHCR_USERNAME" \
      --password-stdin \
      "''${REGISTRY}"

    INDEX_DIGEST=$(${regclient}/bin/regctl image digest "''${FULL_IMAGE_TARGET}")
    IMAGE_REPO=''${FULL_IMAGE_TARGET%:*}
    DIGEST_IMAGE="''${IMAGE_REPO}@''${INDEX_DIGEST}"

    # Retry keyless signing on transient Rekor 409 transparency-log conflicts.
    for attempt in 1 2 3; do
      if ${cosign}/bin/cosign sign --yes "''${DIGEST_IMAGE}"; then
        break
      elif [ "''${attempt}" = 3 ]; then
        echo "Signing failed after ''${attempt} attempts"
        exit 1
      fi
      echo "Signing attempt ''${attempt} failed; retrying"
      sleep 10
    done

    SBOM_FILE=$(mktemp --suffix=.cdx.json)
    trap 'rm -f "''${SBOM_FILE}"' EXIT
    ${syft}/bin/syft scan "registry:''${DIGEST_IMAGE}" -o "cyclonedx-json=''${SBOM_FILE}"
    for attempt in 1 2 3; do
      if ${cosign}/bin/cosign attest --yes --type cyclonedx --predicate "''${SBOM_FILE}" "''${DIGEST_IMAGE}"; then
        break
      elif [ "''${attempt}" = 3 ]; then
        echo "SBOM attestation failed after ''${attempt} attempts"
        exit 1
      fi
      echo "SBOM attestation attempt ''${attempt} failed; retrying"
      sleep 10
    done
  else
    echo "Skipping cosign signing and SBOM attestation (REGISTRY=''${REGISTRY}, SKIP_SIGNING=''${SKIP_SIGNING:-false})"
  fi

  ${trivy-report}/bin/trivy-report ''${FULL_IMAGE_TARGET}
''

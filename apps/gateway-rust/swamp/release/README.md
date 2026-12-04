# Rust Gateway release proof

To rehearse the release from a checkout with stable Rust, musl-tools and the
`x86_64-unknown-linux-musl` target installed, run the same builder as main CI.

```sh
version=$(bin/orbit-cli-release-version HEAD)
CARGO_BUILD_JOBS=2 bin/build-rust-gateway "$version" "/tmp/rust-gateway-$version"
```

On a fresh Linux x86_64 Swamp proof host, stage the workflow in the proof
repository's `workflows/`. Stage `prove.sh` under `/home/orbit/rust-gateway-proof/`
and copy the generated artifact directory there as `$version`. Run from the
proof repository as its owner.

```sh
swamp workflow validate rust-gateway-release --json
swamp workflow run rust-gateway-release --input release="$version" --json
```

The proof checks both SHA-256 digests, runs the installed binary with
`--version`, and starts `serve` in a temporary directory with an empty
environment. It sends a request to the operation route and verifies the
Gateway's JSON response for an invalid operation ID. It stops the server
and removes the temporary directory on exit.

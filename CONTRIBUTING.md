# Contributing to Forge

Install the [build prerequisites](README.md#build-from-source), Docker with its Compose plugin for integration tests, cargo-deny for dependency checks, and Gitleaks 8.30.1 for credential scanning. Ensure Docker is running. Set up the pinned protocol generators and run the contributor checks from the repository root:

```sh
make protocol-setup
RUST_TEST_THREADS=4 make check
```

Change schemas in `proto/cluster/forge/v1/` and regenerate bindings with `make protocol-generate`. Include a regression test for behavior changes. Update [feature coverage](FIDELITY.md) when the supported contract changes. The [system test guide](docs/system-tests.md) covers validation against a configured Forge installation.

First-party contributions are licensed under the repository's [MIT license](LICENSE). Include the original copyright and license notices when bringing in third-party material.

# Forge protocol development

Forge owns `proto/cluster/forge/v1/`. The Rust workspace crate `forge-protocol`,
`apps/forge/src/gen`, and operator descriptor are checked-in
outputs of the same schemas. These first-party contracts are covered by the
root MIT license. External Rust consumers pin this repository and crate.
Schemas, `buf.yaml`, `buf.gen.yaml`, and `.buf-version` live together in `proto/`.

Normal Rust and browser builds consume checked-in artifacts. Developers
changing contracts install the generators once:

```sh
make protocol-setup
make protocol-generate
make check
```

Setup requires Rust (the pinned toolchain), Node/npm and Python. It installs
checksum-verified Buf 1.73.0 and Protobuf-ES 2.14.0 from public sources. The Rust generator uses locked tonic/prost packages.
`make protocol-check` checks formatting, lint, regeneration of every language
and descriptor. It fails without changing local files.
Generation finishes all languages in a temporary directory before copying them.
Never hand-edit generated files. Generated Rust alone is exempt from the
handwritten 800-line limit.

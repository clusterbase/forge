# Live CLI and Git workflows

`make system-repository-create` runs the ignored Rust integration test in
`crates/forge-cli/tests/system.rs`. It uses a separately installed Forge CLI and
ordinary Git against an existing server. Normal `make check` compiles the live
test and runs its offline source-validation regression without contacting a
server.

Build and install the revision to verify with `make install`, then supply:

- `FORGE_BIN`: absolute path to that installed `forge` binary.
- `FORGE_SERVER`: credential-free public HTTP(S) server URL.
- `FORGE_OWNER`: the authenticated actor's existing Forge handle.
- `FORGE_TOKEN`: an access token, supplied through the environment, never a URL.
- `FORGE_MINI_SOURCE`, optionally: a complete local Git checkout to clone into a temporary
  directory. Partial and shallow clones are rejected before remote creation;
  hydrate a disposable copy separately if necessary. When omitted, the test
  creates a small repository fixture, as used by staging deployment verification.
- `SSL_CERT_FILE`, optionally: an absolute PEM trust-root file, also used by Git.

```sh
make system-repository-create
```

The workflow isolates Git configuration, credential helpers and Forge state.
Each command has a one-minute deadline. It verifies the printed and configured
remote, current-directory inference during creation, authenticated clone,
unauthenticated rejection, mixed new-object/existing-object atomic pushes,
ref-only atomic pushes, fetched refs and `git fsck --full`. Source history stays
in the disposable clone; the original checkout and remotes are not changed.
Local temporary files are removed when the test finishes. The uniquely named
`system-<uuid>` repository remains on the server because repository deletion is
not implemented.

`make system-change-merge` still runs the merge shell workflow.
`make system-clean-machine` still runs the interactive device-login workflow.

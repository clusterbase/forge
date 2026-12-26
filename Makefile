.DEFAULT_GOAL := help

.PHONY: help check cargo-check fmt fmt-check clippy test doc deny line-check fidelity-check python-check web-check secret-check shell-check install system-repository-create system-clean-machine system-change-merge storybook

help: ## Show available targets
	@awk 'BEGIN {FS = ":.*## "}; /^[a-zA-Z0-9_.-]+:.*## / {printf "%-16s %s\n", $$1, $$2}' $(MAKEFILE_LIST)

check: protocol-check fmt-check cargo-check clippy test doc deny line-check fidelity-check python-check web-check secret-check shell-check ## Run the complete local quality gate

.PHONY: protocol-check
protocol-check: ## Verify all bindings against Forge-owned schemas and pinned generators
	cd proto && ../.tools/buf lint
	cd proto && ../.tools/buf format --diff --exit-code
	bash scripts/sync-protocol.sh --check

cargo-check: ## Type-check every workspace target
	cargo check --workspace --all-targets --all-features --locked

fmt: ## Format Rust code
	cargo fmt --all

fmt-check: ## Verify Rust formatting
	cargo fmt --all -- --check

clippy: ## Run strict workspace Clippy
	cargo clippy --workspace --all-targets --all-features --locked -- -D warnings

test: ## Test every workspace target
	cargo test --workspace --all-targets --all-features --locked

doc: ## Build workspace documentation with warnings denied
	RUSTDOCFLAGS="-D warnings" cargo doc --workspace --all-features --no-deps --document-private-items --locked

deny: ## Enforce the reviewed dependency policy
	cargo deny check

line-check: ## Reject Rust source files longer than 800 lines
	bash scripts/line-check.sh

fidelity-check: ## Verify the capability matrix has valid statuses and evidence
	python3 scripts/check_fidelity.py

python-check: ## Test the contributor tooling
	python3 -m unittest discover -s scripts -p 'test_*.py'

web-check: ## Test and build the browser client
	cd apps/forge && npm ci && npm run check

storybook: ## Browse the web app's components and pages with stubbed data
	cd apps/forge && { [ -d node_modules ] || npm ci; } && npm run storybook

secret-check: ## Scan contributor files for credentials
	python3 scripts/check_secrets.py

shell-check: ## Parse repository shell entrypoints
	for script in scripts/*.sh tests/system/*.sh deploy/local/*.sh; do bash -n "$$script" || exit; done

system-repository-create: ## Prove CLI creation and ordinary Git against a running Forge
	cargo test --locked -p forge-cli --test system repository_creation_and_atomic_push -- --ignored --exact --nocapture

system-change-merge: ## Prove merge commits, conflicts, and retries with an installed CLI and a disposable mini
	bash tests/system/change-merge.sh

system-clean-machine: ## Prove login and ordinary Git from isolated local state
	bash tests/system/clean-machine.sh

install: ## Build and install the Forge CLI for the local user
	cargo build --release --locked -p forge-cli --bin forge
	mkdir -p "$(HOME)/.local/bin"
	install -m755 target/release/forge "$(HOME)/.local/bin/forge"

.PHONY: gcs-contract
gcs-contract: ## Prove native GCS against FORGE_GCS_TEST_BUCKET
	@: "$${FORGE_GCS_TEST_BUCKET:?Set a disposable test bucket}"
	cargo test -p forge-objects gcs_proves_the_immutable_storage_contract --locked -- --ignored

.PHONY: protocol-setup protocol-generate
protocol-setup: ## Install pinned public protocol generators
	python3 scripts/install_buf.py
	cd apps/forge && npm ci

protocol-generate: ## Regenerate Rust/browser bindings and the descriptor
	bash scripts/sync-protocol.sh

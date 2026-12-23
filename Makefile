# Contracts whose WASM artifacts are consumed by `bindings`.
# - workspace members: built with `-p <name>`
# - excluded crates (not in workspace): built via --manifest-path and --target-dir target
CONTRACTS := remittance_split savings_goals bill_payments insurance
WORKSPACE_CONTRACTS := savings_goals bill_payments
EXCLUDED_CONTRACTS := remittance_split insurance

WASM_DIR := target/wasm32-unknown-unknown/release
BINDINGS_DIR := bindings

.PHONY: wasm bindings build

# Build release WASMs for every contract the bindings loop reads.
# Workspace members use `-p`; excluded crates are built from their manifest and
# pointed at the root target dir so artifacts land in $(WASM_DIR).
wasm:
	@for contract in $(WORKSPACE_CONTRACTS); do \
		echo "Building $$contract (workspace)..."; \
		cargo build --release --target wasm32-unknown-unknown -p $$contract; \
	done
	@for contract in $(EXCLUDED_CONTRACTS); do \
		echo "Building $$contract (excluded crate)..."; \
		cargo build --release --target wasm32-unknown-unknown --manifest-path $$contract/Cargo.toml --target-dir target; \
	done
	@echo "WASM output: $(WASM_DIR)/*.wasm"

# Regenerates TypeScript client bindings for every contract from its
# just-built WASM. Depends on `wasm` so bindings are always regenerated
# from current source rather than read from a stale WASM file left over
# from a previous build.
bindings: wasm
	@for contract in $(CONTRACTS); do \
		wasm="$(WASM_DIR)/$$contract.wasm"; \
		if [ ! -f "$$wasm" ]; then \
			echo "Missing WASM for $$contract: $$wasm" >&2; \
			echo "Build the contract first (make wasm) or remove it from CONTRACTS." >&2; \
			exit 1; \
		fi; \
		echo "Generating bindings for $$contract..."; \
		stellar contract bindings typescript \
			--wasm "$$wasm" \
			--output-dir $(BINDINGS_DIR)/$$contract \
			--overwrite; \
	done

# One-command build: WASM plus its bindings, so bindings/ can't drift out
# of sync with the contracts it was generated from.
build: bindings

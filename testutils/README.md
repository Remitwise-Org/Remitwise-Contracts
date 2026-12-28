# testutils

Shared Soroban test helpers and workspace-level static validation tests (`publish = false`).

This crate is consumed as a path dependency by contract crates (`bill_payments`, `emergency_killswitch`, `reporting`, and `savings_goals`) and also hosts standalone integration tests covering storage key conventions, view-function invariants, lockfile pinning, and dependency policy checks.

## Layout

```text
testutils/
├── Cargo.toml
├── README.md
├── fixtures/
│   ├── gpl_crate/
│   ├── gpl_fixture/
│   └── yanked_fixture/
├── src/
│   └── lib.rs
└── tests/
    ├── README.md
    ├── dependency_policy_test.rs
    ├── lockfile_validation_test.rs
    ├── no_panic_in_view_fn_test.rs
    ├── reserved_storage_keys_test.rs
    ├── storage_key_naming_test.rs
    ├── storage_key_snapshot_test.rs
    ├── storage_key_source_scan_test.rs
    ├── symbol_length_boundary_test.rs
    └── view_fn_readonly_test.rs
```

- **`src/lib.rs`** — `#![no_std]` helper library exporting:
  - `set_ledger_time` — sets ledger `sequence_number` and `timestamp` while preserving protocol version and valid TTL bounds.
  - `generate_test_address` — wraps `Address::generate`.
  - `same_address` — self-documenting address equality helper (with unit tests under `#[cfg(test)]`).
  - `setup_test_env!` — macro that sets up a mock `Env`, mocks all auths, registers a contract, builds its client, and generates an owner address.
- **`fixtures/`** — synthetic crates exercised by `tests/dependency_policy_test.rs`:
  - `gpl_crate/` — minimal crate with `license = "GPL-3.0"`.
  - `gpl_fixture/` — fixture crate with a path dependency on `gpl_crate` to test disallowed-license detection.
  - `yanked_fixture/` — fixture crate pinning `serde = "=1.0.95"` to test dependency policy checks.
- **`tests/`** — workspace-wide validation suites (see [tests/README.md](tests/README.md) for details on the storage-key tests):
  - `dependency_policy_test.rs` — runs `cargo-deny` policy checks against the workspace and `fixtures/`.
  - `lockfile_validation_test.rs` — verifies the pinned `soroban-sdk` version in `Cargo.lock`.
  - `no_panic_in_view_fn_test.rs` — scans view functions (`get_*`, `is_*`) for banned panic patterns (`.unwrap()`, `.expect(`, `panic!(`, `unreachable!(`, `todo!(`, `unimplemented!(`).
  - `reserved_storage_keys_test.rs` — verifies contracts do not use keys listed in `docs/RESERVED_STORAGE_KEYS.md`.
  - `storage_key_naming_test.rs` — validates catalogued storage keys against length (≤ 9 chars) and naming conventions.
  - `storage_key_snapshot_test.rs` — locks in `(key, type, tier)` mappings for contract storage keys.
  - `storage_key_source_scan_test.rs` — scans contract `src/lib.rs` files directly for storage-key literals to catch drift.
  - `symbol_length_boundary_test.rs` — validates Soroban `Symbol` behavior at the 9-byte / 10-byte `symbol_short!` boundary and 32-byte limit.
  - `view_fn_readonly_test.rs` — verifies read-only enforcement checks for view functions.

## Running Tests

Run the full `testutils` test suite from the workspace root:

```bash
cargo test -p testutils
```

Run only unit tests for the shared helpers:

```bash
cargo test -p testutils --lib
```

Run individual integration test targets:

```bash
cargo test -p testutils --test storage_key_naming_test -- --nocapture
cargo test -p testutils --test storage_key_source_scan_test -- --nocapture
cargo test -p testutils --test reserved_storage_keys_test -- --nocapture
cargo test -p testutils --test dependency_policy_test
```

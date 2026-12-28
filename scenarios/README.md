# scenarios

End-to-end multi-contract scenario tests for RemitWise (`publish = false`).

This crate registers the core RemitWise Soroban contracts in a single mock `Env` and exercises realistic cross-contract user flows, including remittance split configuration, savings goals, recurring bill obligations, insurance premium payments, ledger time advancement, and financial health reporting.

## Layout

```text
scenarios/
├── Cargo.toml
├── README.md
├── specs/
│   └── scenarios-recurring-obligations/
│       ├── .config.kiro
│       ├── design.md
│       ├── requirements.md
│       └── tasks.md
├── src/
│   └── lib.rs
└── tests/
    └── flow.rs
```

- **`src/lib.rs`** — `#![no_std]` library containing `tests::setup_env()` (gated by `#[cfg(test)]`), which creates a default Soroban `Env`, calls `mock_all_auths_allowing_non_root_auth()`, and initializes `LedgerInfo` at timestamp `1704067200` (`2024-01-01T00:00:00Z`).
- **`tests/flow.rs`** — integration test suite:
  - `test_end_to_end_flow` — registers all six contracts (`remittance_split`, `savings_goals`, `bill_payments`, `insurance`, `family_wallet`, `reporting`), configures split percentages, creates a savings goal and recurring bill, advances ledger time by 10 days, and checks the financial health report.
  - `test_recurring_obligations_flow` — runs a full remittance window lifecycle: initialization, split configuration and allocation-sum invariant, recurring bill creation, insurance policy creation and premium payment, 31-day ledger advance and overdue detection, bill payment and auto-scheduled next cycles, financial health report checks, and owner isolation.
- **`specs/scenarios-recurring-obligations/`** — requirements, design, and task breakdown documents for the recurring obligations scenario (`requirements.md`, `design.md`, `tasks.md`, and `.config.kiro`).

## Running Tests

Run all scenario tests from the workspace root:

```bash
cargo test -p scenarios
```

Run a specific scenario test with summary output:

```bash
cargo test -p scenarios --test flow test_end_to_end_flow -- --nocapture
cargo test -p scenarios --test flow test_recurring_obligations_flow -- --nocapture
```

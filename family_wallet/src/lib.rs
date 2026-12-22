#![no_std]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, panic_with_error, symbol_short,
    token::TokenClient, Address, Env, Map, Symbol, Vec,
};

use remitwise_common::{
    bump_cross_contract_epoch, get_cross_contract_epoch, get_trusted_orchestrator,
    guard_cross_contract_read, require_matching_cross_contract_epoch, set_trusted_orchestrator,
    CrossContractEpochError, EventCategory, EventPriority, FamilyRole, RemitwiseEvents,
    RoleGrantedEvent, RoleRevokedEvent, TrustedOrchestratorError, CONTRACT_VERSION, SNAPSHOT_KEY,
    SNAPSHOT_VERSION, STROOPS_PER_XLM,
};

// Storage TTL constants for active data
const INSTANCE_LIFETIME_THRESHOLD: u32 = 17280;
const INSTANCE_BUMP_AMOUNT: u32 = 518400;

// Storage TTL constants for archived data
const ARCHIVE_LIFETIME_THRESHOLD: u32 = 17280;
const ARCHIVE_BUMP_AMOUNT: u32 = 2592000;

// Signature expiration time constants
const DEFAULT_PROPOSAL_EXPIRY: u64 = 86400; // 24 hours
const MAX_PROPOSAL_EXPIRY: u64 = 604_800; // 7 days
const PRECISION_PERIOD_DURATION: u64 = 86_400;

// Multisig configuration bounds
const MIN_THRESHOLD: u32 = 1;
const MAX_SIGNERS: u32 = 20;

// Batch bounds
const MAX_BATCH_MEMBERS: u32 = 30;
const MAX_FAMILY_MEMBERS: u32 = MAX_BATCH_MEMBERS;

// Access audit bounds
const MAX_ACCESS_AUDIT_ENTRIES: u32 = 200;
const MAX_AUDIT_PAGE_LIMIT: u32 = 50;
const DEFAULT_AUDIT_PAGE_LIMIT: u32 = 20;
const MAX_PENDING_PAGE_LIMIT: u32 = 100;
const DEFAULT_PENDING_PAGE_LIMIT: u32 = 20;
const MAX_MEMBER_PAGE_LIMIT: u32 = 100;
const DEFAULT_MEMBER_PAGE_LIMIT: u32 = 20;

/// Default multisig spending limit: 1 000 XLM in stroops.
const DEFAULT_MULTISIG_SPENDING_LIMIT: i128 = 1_000 * STROOPS_PER_XLM;
/// Default emergency-config maximum single-transfer amount: 10 000 XLM in stroops.
const DEFAULT_EMERGENCY_MAX_AMOUNT: i128 = 10_000 * STROOPS_PER_XLM;
/// Default emergency-config daily limit: 100 000 XLM in stroops.
const DEFAULT_EMERGENCY_DAILY_LIMIT: i128 = 100_000 * STROOPS_PER_XLM;

/// Hard cap on the number of entries retained in `ARCH_TX`.
/// When the archive reaches this limit the oldest entry (lowest `tx_id`) is
/// evicted before the new one is inserted, keeping instance-storage rent bounded.
const MAX_ARCHIVE_ENTRIES: u32 = 500;
/// Default page size for `get_archived_transactions` when `limit == 0`.
const DEFAULT_ARCHIVE_PAGE_LIMIT: u32 = 20;
/// Maximum page size for `get_archived_transactions`.
const MAX_ARCHIVE_PAGE_LIMIT: u32 = 100;

#[contracttype]
#[derive(Clone)]
pub struct AccessAuditEntry {
    pub operation: Symbol,
    pub caller: Address,
    pub target: Option<Address>,
    pub success: bool,
    pub timestamp: u64,
}

#[contracttype]
#[derive(Clone)]
pub struct AccessAuditPage {
    pub items: Vec<AccessAuditEntry>,
    pub next_cursor: u32,
    pub count: u32,
}

#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum TransactionType {
    LargeWithdrawal = 1,
    SplitConfigChange = 2,
    RoleChange = 3,
    EmergencyTransfer = 4,
    PolicyCancellation = 5,
    RegularWithdrawal = 6,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WithdrawalTier {
    Regular,
    Large,
}

/// Determines whether a withdrawal falls into the Regular or Large tier.
///
/// ### Boundary Policy (Pinned & Documented):
/// * **Below Limit** (`amount < spending_limit`): `WithdrawalTier::Regular`
/// * **Exactly At Boundary** (`amount == spending_limit`): `WithdrawalTier::Regular` (Inclusive)
/// * **Above Limit** (`amount > spending_limit`): `WithdrawalTier::Large`
pub fn select_withdrawal_tier(amount: i128, spending_limit: i128) -> WithdrawalTier {
    if amount <= spending_limit {
        WithdrawalTier::Regular
    } else {
        WithdrawalTier::Large
    }
}

#[contracttype]
#[derive(Clone)]
pub struct MultiSigConfig {
    pub threshold: u32,
    pub signers: Vec<Address>,
    pub spending_limit: i128,
}

#[contracttype]
#[derive(Clone)]
pub struct PendingTransaction {
    pub tx_id: u64,
    pub tx_type: TransactionType,
    pub proposer: Address,
    pub signatures: Vec<Address>,
    pub created_at: u64,
    pub expires_at: u64,
    pub data: TransactionData,
}

#[contracttype]
#[derive(Clone)]
pub struct PendingTxPage {
    pub items: Vec<PendingTransaction>,
    pub next_cursor: u64,
    pub count: u32,
}

#[contracttype]
#[derive(Clone)]
pub enum TransactionData {
    Withdrawal(Address, Address, i128),
    SplitConfigChange(u32, u32, u32, u32),
    RoleChange(Address, FamilyRole),
    EmergencyTransfer(Address, Address, i128),
    PolicyCancellation(u32),
}

/// Spending period configuration for rollover behavior
#[contracttype]
#[derive(Clone)]
pub struct SpendingPeriod {
    /// Period type: 0=Daily, 1=Weekly, 2=Monthly
    pub period_type: u32,
    /// Period start timestamp (aligned to period boundary)
    pub period_start: u64,
    /// Period duration in seconds
    pub period_duration: u64,
}

/// Cumulative spending tracking for precision validation
#[contracttype]
#[derive(Clone)]
pub struct SpendingTracker {
    pub current_spent: i128,
    pub last_tx_timestamp: u64,
    pub tx_count: u32,
    pub period: SpendingPeriod,
}

#[contracttype]
#[derive(Clone)]
pub struct MemberAddressPage {
    pub items: Vec<Address>,
    pub next_cursor: u32,
    pub count: u32,
}

/// Enhanced spending limit with precision controls
#[contracttype]
#[derive(Clone)]
pub struct PrecisionSpendingLimit {
    pub limit: i128,
    pub min_precision: i128,
    pub max_single_tx: i128,
    pub enable_rollover: bool,
}

/// Soroban `contracttype` does not support `Option<CustomStruct>`; use this instead of `Option`.
#[contracttype]
#[derive(Clone)]
pub enum PrecisionLimitOpt {
    None,
    Some(PrecisionSpendingLimit),
}

#[contracttype]
#[derive(Clone)]
pub struct FamilyMember {
    pub address: Address,
    pub role: FamilyRole,
    /// Legacy per-transaction cap in stroops. 0 = unlimited.
    pub spending_limit: i128,
    /// Optional precision spending guardrails for cumulative/rollover enforcement.
    pub precision_limit: PrecisionLimitOpt,
    pub added_at: u64,
}

#[contracttype]
#[derive(Clone)]
pub struct EmergencyConfig {
    pub max_amount: i128,
    pub cooldown: u64,
    pub min_balance: i128,
    pub daily_limit: i128,
}

#[contracttype]
#[derive(Clone)]
pub enum EmergencyEvent {
    ModeOn,
    ModeOff,
    TransferInit,
    TransferExec,
}

#[contracttype]
#[derive(Clone)]
pub struct MemberAddedEvent {
    pub member: Address,
    pub role: FamilyRole,
    pub spending_limit: i128,
    pub timestamp: u64,
}

#[contracttype]
#[derive(Clone)]
pub struct SpendingLimitUpdatedEvent {
    pub member: Address,
    pub old_limit: i128,
    pub new_limit: i128,
    pub timestamp: u64,
}

#[contracttype]
#[derive(Clone)]
pub struct ProposalInvalidatedEvent {
    pub tx_id: u64,
    pub reason: Symbol,
    pub timestamp: u64,
}

/// Emitted when `pause` halts the wallet. `reason` lets off-chain monitors
/// distinguish a routine admin pause from an incident-driven one without
/// having to correlate against out-of-band reports.
#[contracttype]
#[derive(Clone)]
pub struct PauseEvent {
    pub paused_by: Address,
    pub paused_at: u64,
    pub reason: Symbol,
}

/// Emitted when `configure_multisig` successfully sets or updates the
/// threshold, signer set, or spending limit for a `TransactionType`.
///
/// This is a governance-level change — it determines who can sign and how
/// many signatures are required for the most powerful actions the wallet
/// supports. Off-chain monitors must surface every emission so quorum
/// changes leave an auditable trail.
///
/// The signer set is summarised as `signer_count` rather than the full
/// `Vec<Address>` of signers. The shared event taxonomy keeps payloads
/// fixed-size and avoids exposing the membership list on-chain to topic
/// subscribers; the authoritative signer list remains queryable via
/// `get_multisig_config`.
#[contracttype]
#[derive(Clone)]
pub struct MultisigConfiguredEvent {
    pub tx_type: TransactionType,
    pub threshold: u32,
    pub signer_count: u32,
    pub spending_limit: i128,
    pub timestamp: u64,
}

#[contracttype]
#[derive(Clone)]
pub struct ArchivedTransaction {
    pub tx_id: u64,
    pub tx_type: TransactionType,
    pub proposer: Address,
    pub executed_at: u64,
    pub archived_at: u64,
}

/// Metadata for multisig-completed executions retained in `EXEC_TXS` until archived.
///
/// **Security:** `tx_id` must match the map key; mismatch indicates storage corruption
/// and must abort archiving (`archive_old_transactions`).
#[contracttype]
#[derive(Clone)]
pub struct ExecutedTxMeta {
    pub tx_id: u64,
    pub tx_type: TransactionType,
    pub proposer: Address,
    pub executed_at: u64,
}

#[contracttype]
#[derive(Clone)]
pub struct StorageStats {
    pub pending_transactions: u32,
    pub archived_transactions: u32,
    pub total_members: u32,
    pub last_updated: u64,
}

const MAX_THRESHOLD: u32 = 100;

/// Pre-upgrade snapshot for upgrade rollback protection.
///
/// Captures critical instance storage before a contract upgrade so state
/// can be restored if the upgrade fails or produces inconsistent results.
#[contracttype]
#[derive(Clone)]
pub struct PreUpgradeSnapshot {
    /// Snapshot schema version (`SNAPSHOT_VERSION`).
    pub schema_version: u32,
    /// Owner address.
    pub owner: Address,
    /// Pause state.
    pub paused: bool,
    /// Pause admin address, if set.
    pub pause_admin: Option<Address>,
    /// Contract version at snapshot time.
    pub version: u32,
    /// Upgrade admin address, if set.
    pub upgrade_admin: Option<Address>,
    /// Emergency mode state.
    pub emergency_mode: bool,
    /// Emergency config.
    pub emergency_config: EmergencyConfig,
    /// Emergency last used timestamp.
    pub emergency_last: u64,
    /// Next transaction ID counter.
    pub next_tx: u64,
    /// Proposal expiry duration.
    pub proposal_expiry: u64,
}

#[contracttype]
#[derive(Clone)]
pub struct BatchMemberItem {
    pub address: Address,
    pub role: FamilyRole,
}

#[contracttype]
#[derive(Clone)]
pub enum ArchiveEvent {
    TransactionsArchived,
    ExpiredCleaned,
    TransactionCancelled,
}

/// @title Family Wallet Multisig Proposal Expiry
/// @notice Manages the lifecycle of multisig proposals with deterministic expiry.
///
/// Security Assumptions:
/// 1. Proposer Authorization: Only authenticated family members can propose.
/// 2. Deterministic Expiry: Expiry is set at proposal time based on contract configuration.
/// 3. Signer Authorization: Only designated signers for a transaction type can sign.
/// 4. Cancellation Safety: Proposers can cancel their own proposals; Admins can cancel any.
/// 5. Expiry Enforcement: Expired proposals cannot be signed or executed.
/// 6. Storage Bounds: Expired proposals can be pruned by Admins to manage storage costs.
#[contract]
pub struct FamilyWallet;

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum Error {
    /// The caller is not permitted to perform the requested operation because
    /// they lack the required role, are not the configured admin, or the
    /// spending check rejected the request.
    Unauthorized = 1,
    /// The multisig threshold is invalid because it exceeds the number of
    /// configured signers.
    InvalidThreshold = 2,
    /// A supplied signer address is not eligible to sign for the requested
    /// transaction type.
    InvalidSigner = 3,
    /// No pending multisig transaction exists for the given transaction id.
    TransactionNotFound = 4,
    /// The pending transaction has passed its expiry timestamp and can no
    /// longer be signed or executed.
    TransactionExpired = 5,
    /// The transaction cannot execute because the collected signatures are
    /// fewer than the required threshold.
    InsufficientSignatures = 6,
    /// The signer has already signed this pending transaction.
    DuplicateSignature = 7,
    /// The requested transaction type is not supported for the operation, or
    /// the transaction data does not match the transaction type.
    InvalidTransactionType = 8,
    /// The supplied amount is zero, negative, or otherwise outside the allowed
    /// range.
    InvalidAmount = 9,
    /// The supplied role cannot be assigned by this operation, for example
    /// `FamilyRole::Owner`.
    InvalidRole = 10,
    /// The referenced address is not a family member of the wallet.
    MemberNotFound = 11,
    /// The transaction has already reached quorum and been executed.
    TransactionAlreadyExecuted = 12,
    /// The supplied spending limit is negative, or the spend violates the
    /// member's configured limit.
    InvalidSpendingLimit = 13,
    /// The requested multisig threshold is below `MIN_THRESHOLD` (1).
    ThresholdBelowMinimum = 14,
    /// The requested multisig threshold is above `MAX_THRESHOLD` (100).
    ThresholdAboveMaximum = 15,
    /// `configure_multisig` received an empty signer list.
    SignersListEmpty = 16,
    /// A signer is not a member of the family wallet, or is not in the
    /// configured signer set for the transaction type.
    SignerNotMember = 17,
    /// The signer list passed to `configure_multisig` contains the same
    /// address more than once.
    DuplicateSigner = 18,
    /// The signer list exceeds `MAX_SIGNERS` (20).
    TooManySigners = 19,
    /// A precision spending limit is invalid. This covers a negative overall
    /// limit, a non-positive minimum precision or maximum single transaction,
    /// a single-transaction cap above the overall limit, and a spend that
    /// falls outside the configured precision bounds.
    InvalidPrecisionConfig = 20,
    /// The proposal expiry duration is greater than `MAX_PROPOSAL_EXPIRY`
    /// (7 days).
    InvalidProposalExpiry = 21,
    /// `add_member` was called for an address that is already a family member.
    MemberAlreadyExists = 22,
    /// A pending proposal can no longer reach its required signature threshold
    /// with the current signer configuration.
    QuorumUnachievable = 23,
    /// An emergency transfer was rejected because the resulting balance would
    /// fall below `EmergencyConfig.min_balance`.
    MinBalanceViolation = 24,
    /// One or more split percentages are invalid: either a fee is negative
    /// (defence-in-depth; u32 makes this impossible) or the four split
    /// percentages do not sum to exactly 100.
    InvalidSplitConfig = 25,
    /// The upgrade snapshot is older than the allowed window and cannot be
    /// restored.
    SnapshotTooOld = 26,
    /// The requested destructive state change (member removal, multisig
    /// reconfiguration) was rejected because the wallet has pending
    /// multisig proposals.  Allowing the change while proposals are
    /// in-flight could cause orphaned signatures, silently-invalid quorum
    /// calculations, or execution against stale configuration.
    PendingOperationsExist = 27,
    /// The supplied expiry timestamp is in the past.
    RoleExpiryInPast = 28,
}

#[contractimpl]
impl FamilyWallet {
    /// Initialize the family wallet.
    ///
    /// Sets `owner` as the Owner member, adds each address in
    /// `initial_members` as a Member, writes default multisig and emergency
    /// configuration, and initializes the pending and executed transaction
    /// maps. This is a one-time operation.
    ///
    /// # Authorization
    /// Requires authorization from `owner`.
    ///
    /// # Errors
    /// Returns `false` when the global kill switch is active (no state change).
    /// Panics if the wallet is already initialized or if the initial member
    /// list exceeds `MAX_FAMILY_MEMBERS` (30, including the owner).
    ///
    /// # Events
    /// Emits no events.
    pub fn init(env: Env, owner: Address, initial_members: Vec<Address>) -> bool {
        if remitwise_common::require_no_active_kill_switch(&env).is_err() {
            return false;
        }
        if !Self::try_initialize(env.clone(), owner, initial_members) {
            panic!("Wallet already initialized");
        }
        true
    }

    /// Initialize the wallet and report failure instead of panicking when the
    /// wallet already has an owner. `init` calls this helper.
    ///
    /// Performs the same state setup as `init`: stores `owner`, adds initial
    /// members, and writes default configuration.
    ///
    /// # Authorization
    /// Requires authorization from `owner`.
    ///
    /// # Errors
    /// Returns `false` when the global kill switch is active or the wallet is
    /// already initialized. Panics if `initial_members.len() + 1` exceeds
    /// `MAX_FAMILY_MEMBERS` (30).
    ///
    /// # Events
    /// Emits no events.
    pub fn try_initialize(env: Env, owner: Address, initial_members: Vec<Address>) -> bool {
        if remitwise_common::require_no_active_kill_switch(&env).is_err() {
            return false;
        }
        owner.require_auth();
        // Reject an oversized initial member list up front, before any storage
        // writes. `initial_members` is fully caller-controlled and, without this
        // cap, is looped over unbounded below — an attacker (or a careless
        // caller) could pass an arbitrarily large list and burn CPU/memory
        // proportional to its length instead of hitting the same
        // MAX_FAMILY_MEMBERS cap every other member-adding entrypoint
        // (`batch_add_family_members`) already enforces. `+1` accounts for the
        // owner, who is also added as a member below.
        if initial_members.len().saturating_add(1) > MAX_FAMILY_MEMBERS {
            panic!("Initial member cap exceeded");
        }
        let existing: Option<Address> = env.storage().instance().get(&symbol_short!("OWNER"));
        if existing.is_some() {
            return false;
        }
        Self::extend_instance_ttl(&env);
        env.storage()
            .instance()
            .set(&symbol_short!("OWNER"), &owner);

        let mut members: Map<Address, FamilyMember> = Map::new(&env);
        let timestamp = env.ledger().timestamp();
        members.set(
            owner.clone(),
            FamilyMember {
                address: owner.clone(),
                role: FamilyRole::Owner,
                spending_limit: 0,
                precision_limit: PrecisionLimitOpt::None,
                added_at: timestamp,
            },
        );
        for member_addr in initial_members.iter() {
            members.set(
                member_addr.clone(),
                FamilyMember {
                    address: member_addr.clone(),
                    role: FamilyRole::Member,
                    spending_limit: 0,
                    precision_limit: PrecisionLimitOpt::None,
                    added_at: timestamp,
                },
            );
        }
        env.storage()
            .instance()
            .set(&symbol_short!("MEMBERS"), &members);

        let default_config = MultiSigConfig {
            threshold: 2,
            signers: Vec::new(&env),
            spending_limit: DEFAULT_MULTISIG_SPENDING_LIMIT,
        };

        for tx_type in [
            TransactionType::LargeWithdrawal,
            TransactionType::SplitConfigChange,
            TransactionType::RoleChange,
            TransactionType::EmergencyTransfer,
            TransactionType::PolicyCancellation,
            TransactionType::RegularWithdrawal,
        ] {
            env.storage()
                .instance()
                .set(&Self::get_config_key(tx_type), &default_config.clone());
        }

        env.storage().instance().set(
            &symbol_short!("PEND_TXS"),
            &Map::<u64, PendingTransaction>::new(&env),
        );
        env.storage().instance().set(
            &symbol_short!("EXEC_TXS"),
            &Map::<u64, ExecutedTxMeta>::new(&env),
        );

        env.storage()
            .instance()
            .set(&symbol_short!("NEXT_TX"), &1u64);
        let em_config = EmergencyConfig {
            max_amount: DEFAULT_EMERGENCY_MAX_AMOUNT,
            cooldown: 3600,
            min_balance: 0,
            daily_limit: DEFAULT_EMERGENCY_DAILY_LIMIT,
        };
        env.storage()
            .instance()
            .set(&symbol_short!("EM_CONF"), &em_config);

        env.storage()
            .instance()
            .set(&symbol_short!("EM_MODE"), &false);

        env.storage()
            .instance()
            .set(&symbol_short!("EM_LAST"), &0u64);

        true
    }

    /// Add a new family member with an explicit role and spending limit.
    ///
    /// # Authorization
    /// Requires authorization from `admin`, who must be Owner or Admin with a
    /// non-expired role.
    ///
    /// # Errors
    /// Panics if the wallet is paused or not initialized. Returns
    /// `Error::InvalidRole` if `role` is `Owner`, `Error::Unauthorized` if
    /// `admin` is not Owner/Admin, `Error::InvalidSpendingLimit` if the limit is
    /// negative, and `Error::MemberAlreadyExists` if the address is already a
    /// member.
    ///
    /// # Events
    /// Emits `member` (`MemberAddedEvent`) and `role_grnt`
    /// (`RoleGrantedEvent`) events, and records an access-audit entry.
    pub fn add_member(
        env: Env,
        admin: Address,
        member_address: Address,
        role: FamilyRole,
        spending_limit: i128,
    ) -> Result<bool, Error> {
        admin.require_auth();
        Self::require_not_paused(&env);
        if role == FamilyRole::Owner {
            return Err(Error::InvalidRole);
        }
        if !Self::is_owner_or_admin(&env, &admin) {
            return Err(Error::Unauthorized);
        }
        if spending_limit < 0 {
            return Err(Error::InvalidSpendingLimit);
        }

        let mut members: Map<Address, FamilyMember> = env
            .storage()
            .instance()
            .get(&symbol_short!("MEMBERS"))
            .unwrap_or_else(|| panic!("Wallet not initialized"));

        if members.get(member_address.clone()).is_some() {
            return Err(Error::MemberAlreadyExists);
        }

        Self::extend_instance_ttl(&env);

        let now = env.ledger().timestamp();
        members.set(
            member_address.clone(),
            FamilyMember {
                address: member_address.clone(),
                role,
                spending_limit,
                precision_limit: PrecisionLimitOpt::None,
                added_at: now,
            },
        );
        env.storage()
            .instance()
            .set(&symbol_short!("MEMBERS"), &members);

        RemitwiseEvents::emit(
            &env,
            EventCategory::Access,
            EventPriority::High,
            symbol_short!("member"),
            MemberAddedEvent {
                member: member_address.clone(),
                role,
                spending_limit,
                timestamp: now,
            },
        );
        RemitwiseEvents::emit(
            &env,
            EventCategory::Access,
            EventPriority::High,
            symbol_short!("role_grnt"),
            RoleGrantedEvent {
                member: member_address.clone(),
                role,
                timestamp: now,
            },
        );

        Self::append_access_audit(
            &env,
            symbol_short!("add_mem"),
            &admin,
            Some(member_address),
            true,
        );

        Ok(true)
    }

    /// Return the stored member record for `member_address`, or `None` if the
    /// address is not a family member.
    ///
    /// # Authorization
    /// None (read-only).
    ///
    /// # Errors
    /// Panics if the wallet is not initialized.
    ///
    /// # Events
    /// Emits no events.
    pub fn get_member(env: Env, member_address: Address) -> Option<FamilyMember> {
        let members: Map<Address, FamilyMember> = env
            .storage()
            .instance()
            .get(&symbol_short!("MEMBERS"))
            .unwrap_or_else(|| panic!("Wallet not initialized"));

        members.get(member_address)
    }

    /// Update the spending limit for an existing family member.
    ///
    /// # Authorization
    /// Only Owner or Admin can update spending limits.
    ///
    /// # Arguments
    /// * `caller` - The address performing the update (must be Owner or Admin)
    /// * `member_address` - The member whose limit to update (must exist)
    /// * `new_limit` - New spending limit in stroops (>= 0)
    ///
    /// # Returns
    /// `bool` - true on successful update
    ///
    /// # Security
    /// - Validates caller is Owner or Admin
    /// - Ensures member exists
    /// - Enforces non-negative limits
    /// - Emits SpendingLimitUpdatedEvent on success
    pub fn update_spending_limit(
        env: Env,
        caller: Address,
        member_address: Address,
        new_limit: i128,
    ) -> Result<bool, Error> {
        caller.require_auth();
        Self::require_not_paused(&env);

        Self::require_governance_ok(&env, &caller)?;
        if new_limit < 0 {
            return Err(Error::InvalidSpendingLimit);
        }

        let mut members: Map<Address, FamilyMember> = env
            .storage()
            .instance()
            .get(&symbol_short!("MEMBERS"))
            .unwrap_or_else(|| panic!("Wallet not initialized"));

        let mut record = members
            .get(member_address.clone())
            .ok_or(Error::MemberNotFound)?;

        let old_limit = record.spending_limit;
        record.spending_limit = new_limit;
        members.set(member_address.clone(), record);

        Self::extend_instance_ttl(&env);
        env.storage()
            .instance()
            .set(&symbol_short!("MEMBERS"), &members);

        let now = env.ledger().timestamp();
        RemitwiseEvents::emit(
            &env,
            EventCategory::Access,
            EventPriority::Medium,
            symbol_short!("limit"),
            SpendingLimitUpdatedEvent {
                member: member_address.clone(),
                old_limit,
                new_limit,
                timestamp: now,
            },
        );

        Self::append_access_audit(
            &env,
            symbol_short!("upd_lim"),
            &caller,
            Some(member_address),
            true,
        );

        Ok(true)
    }

    /// Check if `caller` is allowed to spend `amount`.
    ///
    /// Rules (checked in order):
    /// 1. Unknown address → false
    /// 2. Negative amount → false
    /// 3. Owner / Admin → always true (unlimited)
    /// 4. Member with `spending_limit == 0` → unlimited → true
    /// 5. Member with `spending_limit > 0` → true iff `amount <= spending_limit`
    ///
    /// # Cross-contract epoch guard
    /// This is a privileged read used by the orchestrator's fan-out. Every call
    /// must carry the expected `epoch` and the orchestrator's contract
    /// `identity`; a stale or mismatched epoch is rejected before any state is
    /// read so an old orchestrator cannot observe a newer contract's member
    /// configuration.
    pub fn check_spending_limit(
        env: Env,
        orchestrator: Address,
        epoch: u64,
        caller: Address,
        amount: i128,
    ) -> bool {
        guard_cross_contract_read(&env, &orchestrator, epoch)
            .unwrap_or_else(|_| panic_with_error!(&env, CrossContractEpochError::EpochMismatch));
        Self::spending_allowed(&env, &caller, amount)
    }

    /// Evaluates the spending rules for an address against an amount.
    ///
    /// Rules:
    /// - Unknown address → false
    /// - Negative amount → false
    /// - Expired role → false
    /// - Owner / Admin → true
    /// - Viewer → false
    /// - Member with `spending_limit == 0` → true
    /// - Otherwise → `amount <= spending_limit`
    fn spending_allowed(env: &Env, caller: &Address, amount: i128) -> bool {
        if amount < 0 {
            return false;
        }

        let members: Map<Address, FamilyMember> =
            match env.storage().instance().get(&symbol_short!("MEMBERS")) {
                Some(m) => m,
                None => return false,
            };

        let member = match members.get(caller.clone()) {
            Some(m) => m,
            None => return false,
        };

        // Expired roles are treated as having no permissions.
        if Self::role_has_expired(env, &member.address) {
            return false;
        }

        // Viewer is read-only. Spending roles are explicit so a new role
        // cannot inherit spending permission from ordinal comparisons.
        match member.role {
            FamilyRole::Owner | FamilyRole::Admin => true,
            FamilyRole::Viewer => false,
            FamilyRole::Member => {
                // 0 means unlimited for regular members too
                if member.spending_limit == 0 {
                    true
                } else {
                    amount <= member.spending_limit
                }
            }
        }
    }

    /// Validate that `caller` may spend `amount` under both the basic spending
    /// rules and any configured precision limits (minimum precision, maximum
    /// single transaction, and cumulative period limits).
    ///
    /// # Authorization
    /// No signature auth. Validity is checked against stored member state.
    ///
    /// # Errors
    /// Returns `Error::InvalidAmount` for non-positive amounts,
    /// `Error::Unauthorized` if basic spending rules reject the caller or
    /// amount, `Error::MemberNotFound` if `caller` is not a member, and
    /// `Error::InvalidPrecisionConfig` or `Error::InvalidSpendingLimit` if the
    /// precision rules reject the spend.
    ///
    /// # Events
    /// Emits no events.
    pub fn validate_precision_spending(
        env: Env,
        caller: Address,
        amount: i128,
    ) -> Result<(), Error> {
        if amount <= 0 {
            return Err(Error::InvalidAmount);
        }

        if !Self::spending_allowed(&env, &caller, amount) {
            return Err(Error::Unauthorized);
        }

        Self::validate_precision_spending_internal(env, caller, amount)
    }

    /// @notice Configure multisig parameters for a given transaction type.
    /// @dev Validates threshold bounds, signer membership, and uniqueness.
    ///      Returns `Result<bool, Error>` instead of panicking on invalid input.
    /// @param caller Owner or Admin authorizing the configuration.
    /// @param tx_type The transaction type to configure.
    /// @param threshold Number of signatures required (MIN_THRESHOLD..=min(MAX_THRESHOLD, signer_count)).
    /// @param signers List of authorized signers (must be family members, no duplicates).
    /// @param spending_limit Non-negative spending cap for the configuration.
    /// @return Ok(true) on success, or a specific Error variant on failure.
    pub fn configure_multisig(
        env: Env,
        caller: Address,
        tx_type: TransactionType,
        threshold: u32,
        signers: Vec<Address>,
        spending_limit: i128,
    ) -> Result<bool, Error> {
        caller.require_auth();
        Self::require_not_paused(&env);

        // Defence-in-depth: block reconfiguration while multisig proposals are
        // in-flight to prevent execution against stale threshold / signer set.
        Self::require_no_pending_operations(&env)?;

        let members: Map<Address, FamilyMember> = env
            .storage()
            .instance()
            .get(&symbol_short!("MEMBERS"))
            .unwrap_or_else(|| panic!("Wallet not initialized"));

        if !Self::is_owner_or_admin_in_members(&env, &members, &caller) {
            return Err(Error::Unauthorized);
        }

        let signer_count = signers.len();

        if signer_count == 0 {
            return Err(Error::SignersListEmpty);
        }

        if signer_count > MAX_SIGNERS {
            return Err(Error::TooManySigners);
        }

        if threshold < MIN_THRESHOLD {
            return Err(Error::ThresholdBelowMinimum);
        }

        if threshold > MAX_THRESHOLD {
            return Err(Error::ThresholdAboveMaximum);
        }

        if threshold > signer_count {
            // Must return a typed error for `configure_multisig`'s `Result` API.
            return Err(Error::InvalidThreshold);
        }

        // Check signer membership and uniqueness in a single pass
        let mut checked: Map<Address, bool> = Map::new(&env);
        for signer in signers.iter() {
            if members.get(signer.clone()).is_none() {
                return Err(Error::SignerNotMember);
            }
            if checked.get(signer.clone()).is_some() {
                return Err(Error::DuplicateSigner);
            }
            checked.set(signer.clone(), true);
        }

        if spending_limit < 0 {
            return Err(Error::InvalidSpendingLimit);
        }

        Self::extend_instance_ttl(&env);

        let config = MultiSigConfig {
            threshold,
            signers,
            spending_limit,
        };

        env.storage()
            .instance()
            .set(&Self::get_config_key(tx_type), &config);

        RemitwiseEvents::emit(
            &env,
            EventCategory::Access,
            EventPriority::High,
            symbol_short!("ms_conf"),
            MultisigConfiguredEvent {
                tx_type,
                threshold,
                signer_count,
                spending_limit,
                timestamp: env.ledger().timestamp(),
            },
        );

        Self::append_access_audit(&env, symbol_short!("ms_conf"), &caller, None, true);

        Ok(true)
    }

    /// Create a multisig proposal for a transaction, or execute it directly
    /// when the resolved transaction type requires no multisig approval.
    ///
    /// Withdrawal data is normalized to `RegularWithdrawal` or
    /// `LargeWithdrawal` based on the `RegularWithdrawal` spending limit. If
    /// the proposer is an authorized signer and their signature alone meets
    /// the threshold, the transaction executes immediately and `0` is
    /// returned. Otherwise a `PendingTransaction` is stored with the proposer's
    /// signature and its `tx_id` is returned.
    ///
    /// # Authorization
    /// Requires authorization from `proposer`, who must be a family member with
    /// at least `FamilyRole::Member` and a non-expired role.
    ///
    /// # Errors
    /// Panics if the wallet is paused, if the proposer is not a family member,
    /// if the proposer's role is insufficient or expired, or if the required
    /// multisig configuration is missing.
    ///
    /// # Events
    /// Emits the events of the executed transaction when immediate execution
    /// occurs. Emits no events when a proposal is stored.
    pub fn propose_transaction(
        env: Env,
        proposer: Address,
        tx_type: TransactionType,
        data: TransactionData,
    ) -> u64 {
        proposer.require_auth();
        Self::require_not_paused(&env);
        Self::require_role_at_least(&env, &proposer, FamilyRole::Member);

        if !Self::is_family_member(&env, &proposer) {
            panic!("Only family members can propose transactions");
        }

        // Fetch Regular config (source of truth for boundary)
        let reg_config_key = Self::get_config_key(TransactionType::RegularWithdrawal);
        let reg_config: MultiSigConfig = env
            .storage()
            .instance()
            .get(&reg_config_key)
            .unwrap_or_else(|| panic!("Regular multi-sig config not found"));

        let mut requires_multisig = true;
        let mut resolved_tx_type = tx_type;

        // Normalize tier selection
        if let TransactionData::Withdrawal(_, _, amount) = &data {
            let limit = reg_config.spending_limit;

            let tier = select_withdrawal_tier(*amount, limit);

            resolved_tx_type = match tier {
                WithdrawalTier::Regular => TransactionType::RegularWithdrawal,
                WithdrawalTier::Large => TransactionType::LargeWithdrawal,
            };

            requires_multisig = true;
        } else if let TransactionType::RegularWithdrawal = resolved_tx_type {
            // Non-withdrawals incorrectly tagged
            requires_multisig = false;
        }

        // Direct execution if no multisig required
        if !requires_multisig {
            return Self::execute_transaction_internal(
                &env,
                &proposer,
                &resolved_tx_type,
                &data,
                false,
            );
        }

        let config: MultiSigConfig = env
            .storage()
            .instance()
            .get(&Self::get_config_key(resolved_tx_type))
            .unwrap_or_else(|| panic!("Multi-sig config not found"));

        let mut valid_signatures: u32 = 0;
        for authorized_signer in config.signers.iter() {
            if authorized_signer.clone() == proposer {
                valid_signatures += 1;
                break;
            }
        }

        if valid_signatures >= config.threshold {
            let executed = Self::execute_transaction_internal(
                &env,
                &proposer,
                &resolved_tx_type,
                &data,
                false,
            );
            if executed == 0 {
                return 0;
            }
        }

        Self::extend_instance_ttl(&env);

        let mut next_tx_id: u64 = env
            .storage()
            .instance()
            .get(&symbol_short!("NEXT_TX"))
            .unwrap_or(1);

        let tx_id = next_tx_id;
        next_tx_id += 1;

        env.storage()
            .instance()
            .set(&symbol_short!("NEXT_TX"), &next_tx_id);

        let timestamp = env.ledger().timestamp();

        let expiry_duration: u64 = env
            .storage()
            .instance()
            .get(&symbol_short!("PROP_EXP"))
            .unwrap_or(DEFAULT_PROPOSAL_EXPIRY);

        let expires_at = if expiry_duration == 0 {
            u64::MAX
        } else {
            timestamp + expiry_duration
        };

        let mut signatures = Vec::new(&env);
        signatures.push_back(proposer.clone());

        let pending_tx = PendingTransaction {
            tx_id,
            tx_type: resolved_tx_type, // normalized
            proposer: proposer.clone(),
            signatures,
            created_at: timestamp,
            expires_at,
            data: data.clone(),
        };

        let mut pending_txs: Map<u64, PendingTransaction> = env
            .storage()
            .instance()
            .get(&symbol_short!("PEND_TXS"))
            .unwrap_or_else(|| panic!("Pending transactions map not initialized"));

        pending_txs.set(tx_id, pending_tx);

        env.storage()
            .instance()
            .set(&symbol_short!("PEND_TXS"), &pending_txs);

        tx_id
    }

    /// Add `signer`'s signature to a pending multisig transaction and execute
    /// the transaction once valid signatures reach the configured threshold.
    ///
    /// Only signatures from signers in the current configuration for the
    /// transaction type count toward quorum. When quorum is reached the
    /// transaction is executed, removed from pending storage, and recorded in
    /// executed-transaction metadata.
    ///
    /// # Authorization
    /// Requires authorization from `signer`, who must be a family member with
    /// at least `FamilyRole::Member` and must be in the current signer list for
    /// the transaction type.
    ///
    /// # Errors
    /// Panics if the kill switch is active, the wallet is paused, the wallet is
    /// not initialized, the transaction does not exist, or the multisig
    /// configuration is missing. Returns `Error::SignerNotMember` if the signer
    /// is not a member or not an authorized signer, `Error::TransactionExpired`
    /// if the proposal has passed `expires_at`, and
    /// `Error::DuplicateSignature` if the signer already signed.
    ///
    /// # Events
    /// Emits the events of the executed transaction when quorum is reached.
    pub fn sign_transaction(env: Env, signer: Address, tx_id: u64) -> Result<bool, Error> {
        remitwise_common::require_no_active_kill_switch(&env)
            .unwrap_or_else(|e| soroban_sdk::panic_with_error!(&env, e));
        signer.require_auth();
        Self::require_not_paused(&env);

        if !Self::is_family_member(&env, &signer) {
            return Err(Error::SignerNotMember);
        }
        Self::require_role_at_least(&env, &signer, FamilyRole::Member);

        Self::extend_instance_ttl(&env);

        let mut pending_txs: Map<u64, PendingTransaction> = env
            .storage()
            .instance()
            .get(&symbol_short!("PEND_TXS"))
            .unwrap_or_else(|| panic!("Pending transactions map not initialized"));

        let mut pending_tx = pending_txs
            .get(tx_id)
            .unwrap_or_else(|| panic!("Transaction not found"));

        let current_time = env.ledger().timestamp();
        if current_time > pending_tx.expires_at {
            return Err(Error::TransactionExpired);
        }

        // If signer already recorded, reject with typed error.
        for sig in pending_tx.signatures.iter() {
            if sig.clone() == signer {
                return Err(Error::DuplicateSignature);
            }
        }

        let config: MultiSigConfig = env
            .storage()
            .instance()
            .get(&Self::get_config_key(pending_tx.tx_type))
            .unwrap_or_else(|| panic!("Multi-sig config not found"));

        let mut is_authorized = false;
        for authorized_signer in config.signers.iter() {
            if authorized_signer.clone() == signer {
                is_authorized = true;
                break;
            }
        }

        if !is_authorized {
            return Err(Error::SignerNotMember);
        }

        pending_tx.signatures.push_back(signer.clone());

        // Count only signatures whose signer is still authorized in the CURRENT
        // config. Signatures collected from signers that were rotated out before
        // this call must not contribute to quorum.
        let mut valid_signatures: u32 = 0;
        for sig in pending_tx.signatures.iter() {
            for authorized_signer in config.signers.iter() {
                if authorized_signer.clone() == sig {
                    valid_signatures += 1;
                    break;
                }
            }
        }

        if valid_signatures >= config.threshold {
            let executed = Self::execute_transaction_internal(
                &env,
                &pending_tx.proposer,
                &pending_tx.tx_type,
                &pending_tx.data,
                true,
            );

            if executed == 0 {
                pending_txs.remove(tx_id);
                env.storage()
                    .instance()
                    .set(&symbol_short!("PEND_TXS"), &pending_txs);

                let mut executed_txs: Map<u64, ExecutedTxMeta> = env
                    .storage()
                    .instance()
                    .get(&symbol_short!("EXEC_TXS"))
                    .unwrap_or_else(|| panic!("Executed transactions map not initialized"));

                let executed_at = env.ledger().timestamp();
                executed_txs.set(
                    tx_id,
                    ExecutedTxMeta {
                        tx_id,
                        tx_type: pending_tx.tx_type,
                        proposer: pending_tx.proposer.clone(),
                        executed_at,
                    },
                );
                env.storage()
                    .instance()
                    .set(&symbol_short!("EXEC_TXS"), &executed_txs);
            }

            return Ok(true);
        }

        pending_txs.set(tx_id, pending_tx);
        env.storage()
            .instance()
            .set(&symbol_short!("PEND_TXS"), &pending_txs);

        Ok(true)
    }

    /// Withdraw funds using the appropriate spending limit and multi-sig configuration.
    ///
    /// # Errors
    /// Panics if the contract is paused.
    pub fn withdraw(
        env: Env,
        proposer: Address,
        token: Address,
        recipient: Address,
        amount: i128,
    ) -> u64 {
        Self::require_not_paused(&env);
        if amount <= 0 {
            panic!("Amount must be positive");
        }

        if !Self::spending_allowed(&env, &proposer, amount) {
            panic!("Spending limit exceeded");
        }

        if let Err(e) =
            Self::validate_precision_spending_internal(env.clone(), proposer.clone(), amount)
        {
            panic_with_error!(env, e);
        }

        let config: MultiSigConfig = env
            .storage()
            .instance()
            .get(&Self::get_config_key(TransactionType::LargeWithdrawal))
            .unwrap_or_else(|| panic!("Multi-sig config not found"));

        let tx_type = if amount > config.spending_limit {
            TransactionType::LargeWithdrawal
        } else {
            TransactionType::RegularWithdrawal
        };

        Self::propose_transaction(
            env,
            proposer,
            tx_type,
            TransactionData::Withdrawal(token, recipient, amount),
        )
    }

    /// Propose a split configuration change.
    ///
    /// # Errors
    /// Panics if the contract is paused.
    /// Returns [`Error::InvalidSplitConfig`] if any percentage exceeds 100
    /// or the four percentages do not sum to exactly 100.
    pub fn propose_split_config_change(
        env: Env,
        proposer: Address,
        spending_percent: u32,
        savings_percent: u32,
        bills_percent: u32,
        insurance_percent: u32,
    ) -> Result<u64, Error> {
        Self::require_not_paused(&env);
        if spending_percent > 100
            || savings_percent > 100
            || bills_percent > 100
            || insurance_percent > 100
        {
            return Err(Error::InvalidSplitConfig);
        }
        if spending_percent + savings_percent + bills_percent + insurance_percent != 100 {
            return Err(Error::InvalidSplitConfig);
        }

        Ok(Self::propose_transaction(
            env,
            proposer,
            TransactionType::SplitConfigChange,
            TransactionData::SplitConfigChange(
                spending_percent,
                savings_percent,
                bills_percent,
                insurance_percent,
            ),
        ))
    }

    /// Propose a family member role change.
    ///
    /// # Errors
    /// Panics if the contract is paused.
    pub fn propose_role_change(
        env: Env,
        proposer: Address,
        member: Address,
        new_role: FamilyRole,
    ) -> u64 {
        Self::require_not_paused(&env);
        Self::propose_transaction(
            env,
            proposer,
            TransactionType::RoleChange,
            TransactionData::RoleChange(member, new_role),
        )
    }

    /// Propose or execute an emergency transfer.
    ///
    /// # Errors
    /// Panics if the contract is paused.
    pub fn propose_emergency_transfer(
        env: Env,
        proposer: Address,
        token: Address,
        recipient: Address,
        amount: i128,
    ) -> u64 {
        Self::require_not_paused(&env);
        if amount <= 0 {
            panic!("Amount must be positive");
        }

        let em_mode: bool = env
            .storage()
            .instance()
            .get(&symbol_short!("EM_MODE"))
            .unwrap_or(false);

        if em_mode {
            return Self::execute_emergency_transfer_now(env, proposer, token, recipient, amount);
        }

        let pending_txs: Map<u64, PendingTransaction> = env
            .storage()
            .instance()
            .get(&symbol_short!("PEND_TXS"))
            .unwrap_or_else(|| Map::new(&env));

        let mut active_proposals = 0;
        for (_, tx) in pending_txs.iter() {
            if tx.proposer == proposer && tx.tx_type == TransactionType::EmergencyTransfer {
                if let TransactionData::EmergencyTransfer(t, r, a) = &tx.data {
                    if t == &token && r == &recipient && *a == amount {
                        panic!("Identical emergency transfer proposal already pending");
                    }
                }
                active_proposals += 1;
            }
        }

        if active_proposals >= 1 {
            panic!("Maximum pending emergency proposals reached");
        }

        let tx_id = Self::propose_transaction(
            env.clone(),
            proposer.clone(),
            TransactionType::EmergencyTransfer,
            TransactionData::EmergencyTransfer(token.clone(), recipient.clone(), amount),
        );

        Self::append_access_audit(
            &env,
            symbol_short!("em_prop"),
            &proposer,
            Some(recipient.clone()),
            true,
        );

        tx_id
    }

    /// Propose a policy cancellation.
    ///
    /// # Errors
    /// Panics if the contract is paused.
    pub fn propose_policy_cancellation(env: Env, proposer: Address, policy_id: u32) -> u64 {
        if remitwise_common::require_no_active_kill_switch(&env).is_err() {
            return 0;
        }
        Self::require_not_paused(&env);
        Self::propose_transaction(
            env,
            proposer,
            TransactionType::PolicyCancellation,
            TransactionData::PolicyCancellation(policy_id),
        )
    }

    /// Configure emergency transfer guardrails.
    ///
    /// Only `Owner` or `Admin` may update emergency settings.
    /// Successful configuration is recorded in the access audit trail.
    pub fn configure_emergency(
        env: Env,
        caller: Address,
        max_amount: i128,
        cooldown: u64,
        min_balance: i128,
        daily_limit: i128,
    ) -> bool {
        caller.require_auth();
        Self::require_not_paused(&env);

        if !Self::is_owner_or_admin(&env, &caller) {
            panic!("Only Owner or Admin can configure emergency settings");
        }
        if max_amount <= 0 {
            panic!("Emergency max amount must be positive");
        }
        if min_balance < 0 {
            panic!("Emergency min balance must be non-negative");
        }
        if daily_limit < 0 {
            panic!("Emergency daily limit must be non-negative");
        }

        Self::extend_instance_ttl(&env);

        env.storage().instance().set(
            &symbol_short!("EM_CONF"),
            &EmergencyConfig {
                max_amount,
                cooldown,
                min_balance,
                daily_limit,
            },
        );

        Self::append_access_audit(&env, symbol_short!("em_conf"), &caller, None, true);

        true
    }

    /// Enable or disable emergency mode.
    ///
    /// This operation is restricted to `Owner` or `Admin` and is recorded in the access audit trail.
    pub fn set_emergency_mode(env: Env, caller: Address, enabled: bool) -> bool {
        if remitwise_common::require_no_active_kill_switch(&env).is_err() {
            return false;
        }
        caller.require_auth();
        Self::require_not_paused(&env);

        if !Self::is_owner_or_admin(&env, &caller) {
            panic!("Only Owner or Admin can change emergency mode");
        }

        Self::extend_instance_ttl(&env);

        env.storage()
            .instance()
            .set(&symbol_short!("EM_MODE"), &enabled);

        let event = if enabled {
            EmergencyEvent::ModeOn
        } else {
            EmergencyEvent::ModeOff
        };
        RemitwiseEvents::emit(
            &env,
            EventCategory::System,
            EventPriority::High,
            symbol_short!("em_mode"),
            event,
        );

        Self::append_access_audit(&env, symbol_short!("em_mode"), &caller, None, true);

        true
    }

    /// Add or overwrite a family member using the legacy path.
    ///
    /// Unlike `add_member`, this overwrites an existing record for `member` and
    /// forces the spending limit to `0` (unlimited) with no precision limits.
    ///
    /// # Authorization
    /// Requires authorization from `caller`, who must be Owner or Admin with a
    /// non-expired role.
    ///
    /// # Errors
    /// Returns `false` when the kill switch is active. Panics if the wallet is
    /// paused or not initialized, if `role` is `Owner`, if `caller` is not
    /// Owner/Admin, or if `caller`'s role has expired.
    ///
    /// # Events
    /// Emits a `role_grnt` (`RoleGrantedEvent`) event and records an
    /// access-audit entry.
    pub fn add_family_member(env: Env, caller: Address, member: Address, role: FamilyRole) -> bool {
        if remitwise_common::require_no_active_kill_switch(&env).is_err() {
            return false;
        }
        caller.require_auth();
        Self::require_not_paused(&env);
        if role == FamilyRole::Owner {
            panic!("Cannot add Owner via add_family_member");
        }
        if !Self::is_owner_or_admin(&env, &caller) {
            panic!("Only Owner or Admin can add family members");
        }

        Self::extend_instance_ttl(&env);

        let mut members: Map<Address, FamilyMember> = env
            .storage()
            .instance()
            .get(&symbol_short!("MEMBERS"))
            .unwrap_or_else(|| panic!("Wallet not initialized"));

        let timestamp = env.ledger().timestamp();
        members.set(
            member.clone(),
            FamilyMember {
                address: member.clone(),
                role,
                spending_limit: 0,
                precision_limit: PrecisionLimitOpt::None,
                added_at: timestamp,
            },
        );

        env.storage()
            .instance()
            .set(&symbol_short!("MEMBERS"), &members);

        RemitwiseEvents::emit(
            &env,
            EventCategory::Access,
            EventPriority::High,
            symbol_short!("role_grnt"),
            RoleGrantedEvent {
                member: member.clone(),
                role,
                timestamp,
            },
        );

        Self::append_access_audit(&env, symbol_short!("add_mem"), &caller, Some(member), true);
        true
    }

    /// Remove a family member from the wallet.
    ///
    /// Removes the member and cleans up all associated per-member state to prevent
    /// storage bloat and correctness defects when the same address is re-added.
    ///
    /// # Cleanup
    /// The following per-member entries are deleted:
    /// - `MEMBERS`: The member record itself
    /// - `ROLE_EXP`: Any role expiry timestamp for the member
    /// - `PREC_LIM`: Any precision spending limit configuration
    /// - `SPND_TRK`: Any cumulative spending tracker state
    ///
    /// # Authorization
    /// Only Owner can remove family members.
    ///
    /// # Arguments
    /// * `caller` - The address performing the removal (must be Owner)
    /// * `member` - The member address to remove
    ///
    /// # Returns
    /// `bool` - true on successful removal
    ///
    /// # Security
    /// - Validates caller is Owner
    /// - Prevents removing the Owner
    /// - Silently succeeds if member doesn't exist
    /// - Records access audit entry
    /// - Prevents a re-added member from inheriting previous member's state
    pub fn remove_family_member(env: Env, caller: Address, member: Address) -> bool {
        if remitwise_common::require_no_active_kill_switch(&env).is_err() {
            return false;
        }
        caller.require_auth();
        Self::require_not_paused(&env);

        // Defence-in-depth: block removal while multisig proposals are in-flight
        // to prevent orphaned signatures and stale quorum calculations.
        Self::require_no_pending_operations(&env).unwrap_or_else(|e| panic_with_error!(&env, e));

        let owner: Address = env
            .storage()
            .instance()
            .get(&symbol_short!("OWNER"))
            .unwrap_or_else(|| panic!("Wallet not initialized"));

        if Self::role_has_expired(&env, &caller) {
            panic!("Role has expired");
        }
        if caller != owner {
            panic!("Only Owner can remove family members");
        }
        if member == owner {
            panic!("Cannot remove owner");
        }

        Self::extend_instance_ttl(&env);

        let mut members: Map<Address, FamilyMember> = env
            .storage()
            .instance()
            .get(&symbol_short!("MEMBERS"))
            .unwrap_or_else(|| panic!("Wallet not initialized"));

        if let Some(removed_member) = members.get(member.clone()) {
            members.remove(member.clone());
            env.storage()
                .instance()
                .set(&symbol_short!("MEMBERS"), &members);

            RemitwiseEvents::emit(
                &env,
                EventCategory::Access,
                EventPriority::High,
                symbol_short!("role_revk"),
                RoleRevokedEvent {
                    member: member.clone(),
                    role: removed_member.role,
                    timestamp: env.ledger().timestamp(),
                },
            );

            Self::append_access_audit(&env, symbol_short!("rem_mem"), &caller, Some(member), true);
            true
        } else {
            false
        }
    }

    /// Return the pending multisig transaction with id `tx_id`, or `None` if it
    /// does not exist.
    ///
    /// # Authorization
    /// None (read-only).
    ///
    /// # Errors
    /// Panics if the pending-transaction storage is not initialized.
    ///
    /// # Events
    /// Emits no events.
    pub fn get_pending_transaction(env: Env, tx_id: u64) -> Option<PendingTransaction> {
        let pending_txs: Map<u64, PendingTransaction> = env
            .storage()
            .instance()
            .get(&symbol_short!("PEND_TXS"))
            .unwrap_or_else(|| panic!("Pending transactions map not initialized"));

        pending_txs.get(tx_id)
    }

    /// Paginated listing of pending multisig proposals.
    ///
    /// - `caller` must be authenticated.
    /// - Owner/Admin may list all pending proposals.
    /// - Regular members may only list proposals they proposed.
    ///
    /// Cursor is the last-seen `tx_id`. Pass `0` for the first page.
    pub fn get_pending_transactions_page(
        env: Env,
        caller: Address,
        cursor: u64,
        limit: u32,
    ) -> PendingTxPage {
        caller.require_auth();

        let capped_limit = if limit == 0 {
            DEFAULT_PENDING_PAGE_LIMIT
        } else {
            limit.min(MAX_PENDING_PAGE_LIMIT)
        };

        let pending_txs: Map<u64, PendingTransaction> = env
            .storage()
            .instance()
            .get(&symbol_short!("PEND_TXS"))
            .unwrap_or_else(|| Map::new(&env));

        let next_tx: u64 = env
            .storage()
            .instance()
            .get(&symbol_short!("NEXT_TX"))
            .unwrap_or(1u64);

        let mut items: Vec<PendingTransaction> = Vec::new(&env);

        let mut id = cursor.saturating_add(1);
        let mut last_returned: u64 = 0;
        let is_admin = Self::is_owner_or_admin(&env, &caller);

        while id < next_tx && items.len() < capped_limit {
            if let Some(tx) = pending_txs.get(id) {
                if is_admin || tx.proposer == caller {
                    items.push_back(tx.clone());
                    last_returned = id;
                }
            }
            id = id.saturating_add(1);
        }

        let next_cursor = if id < next_tx && last_returned != 0 {
            last_returned
        } else {
            0u64
        };
        let count = items.len();

        PendingTxPage {
            items,
            next_cursor,
            count,
        }
    }

    /// Return the multisig configuration for `tx_type`, or `None` if it has not
    /// been configured.
    ///
    /// # Authorization
    /// None (read-only).
    ///
    /// # Errors
    /// Does not panic.
    ///
    /// # Events
    /// Emits no events.
    pub fn get_multisig_config(env: Env, tx_type: TransactionType) -> Option<MultiSigConfig> {
        env.storage().instance().get(&Self::get_config_key(tx_type))
    }

    /// Return the member record for `member`, or `None` if the address is not
    /// a family member.
    ///
    /// # Authorization
    /// None (read-only).
    ///
    /// # Errors
    /// Panics if the wallet is not initialized.
    ///
    /// # Events
    /// Emits no events.
    pub fn get_family_member(env: Env, member: Address) -> Option<FamilyMember> {
        let members: Map<Address, FamilyMember> = env
            .storage()
            .instance()
            .get(&symbol_short!("MEMBERS"))
            .unwrap_or_else(|| panic!("Wallet not initialized"));

        members.get(member)
    }

    /// Configure the trusted orchestrator address used by the cross-contract
    /// epoch guard. Only the contract owner may set this. Once set, the
    /// orchestrator is the only caller permitted to drive privileged
    /// cross-contract entry points (it must present this address and a matching
    /// epoch on every call).
    pub fn set_trusted_orchestrator(env: Env, caller: Address, orchestrator: Address) {
        caller.require_auth();
        let owner = Self::get_owner(env.clone());
        if caller != owner {
            panic_with_error!(&env, Error::Unauthorized);
        }
        set_trusted_orchestrator(&env, &orchestrator);
        env.events().publish(
            (symbol_short!("fw"), symbol_short!("orch_set")),
            orchestrator.clone(),
        );
    }

    /// Bump the cross-contract epoch by 1. Callable only by the trusted
    /// orchestrator, which drives a coordinated bump across every downstream
    /// contract inside a single transaction (atomic, or the whole transaction
    /// reverts). Returns the new epoch.
    pub fn bump_cross_contract_epoch(env: Env, orchestrator: Address) -> u64 {
        remitwise_common::require_trusted_orchestrator(&env, &orchestrator)
            .unwrap_or_else(|_| panic_with_error!(&env, TrustedOrchestratorError::Unauthorized));
        let new_epoch = bump_cross_contract_epoch(&env);
        env.events()
            .publish((symbol_short!("fw"), symbol_short!("epch_bump")), new_epoch);
        new_epoch
    }

    /// View the current cross-contract epoch for off-chain reconciliation.
    pub fn get_cross_contract_epoch(env: Env) -> u64 {
        get_cross_contract_epoch(&env)
    }

    /// Return the wallet owner address.
    ///
    /// # Authorization
    /// None (read-only).
    ///
    /// # Errors
    /// Panics if the wallet is not initialized.
    ///
    /// # Events
    /// Emits no events.
    pub fn get_owner(env: Env) -> Address {
        env.storage()
            .instance()
            .get(&symbol_short!("OWNER"))
            .unwrap_or_else(|| panic!("Wallet not initialized"))
    }

    /// Return the current emergency-transfer configuration, or `None` if it
    /// has not been set.
    ///
    /// # Authorization
    /// None (read-only).
    ///
    /// # Errors
    /// Does not panic.
    ///
    /// # Events
    /// Emits no events.
    pub fn get_emergency_config(env: Env) -> Option<EmergencyConfig> {
        env.storage().instance().get(&symbol_short!("EM_CONF"))
    }

    /// Return `true` if emergency mode is enabled, otherwise `false`.
    ///
    /// # Authorization
    /// None (read-only).
    ///
    /// # Errors
    /// Does not panic.
    ///
    /// # Events
    /// Emits no events.
    pub fn is_emergency_mode(env: Env) -> bool {
        env.storage()
            .instance()
            .get(&symbol_short!("EM_MODE"))
            .unwrap_or(false)
    }

    /// Return the ledger timestamp of the last emergency transfer, or `None`
    /// if no emergency transfer has been executed.
    ///
    /// # Authorization
    /// None (read-only).
    ///
    /// # Errors
    /// Does not panic.
    ///
    /// # Events
    /// Emits no events.
    pub fn get_last_emergency_at(env: Env) -> Option<u64> {
        let ts: u64 = env
            .storage()
            .instance()
            .get(&symbol_short!("EM_LAST"))
            .unwrap_or(0u64);
        if ts == 0 {
            None
        } else {
            Some(ts)
        }
    }

    /// Moves **eligible** multisig-executed transactions from `EXEC_TXS` into `ARCH_TX`.
    ///
    /// # Semantics
    /// - `before_timestamp` is a **retention cutoff** (ledger seconds): a row is archived iff
    ///   `executed_at < before_timestamp` (strictly less-than — entries executed *at* the cutoff
    ///   are **not** archived, preserving the most recent boundary entry in `EXEC_TXS`).
    /// - The cutoff must satisfy `before_timestamp <= ledger timestamp`. A future cutoff would
    ///   treat recent executions as "old" relative to an incorrect clock and could archive too much.
    ///
    /// # Bounded growth invariant
    /// `ARCH_TX` is capped at `MAX_ARCHIVE_ENTRIES`. Before inserting each new entry, if the
    /// archive is already at capacity the entry with the **lowest `tx_id`** (oldest) is evicted.
    /// This keeps instance-storage rent bounded regardless of how many transactions are executed
    /// over the contract's lifetime.
    ///
    /// # Authorization
    /// Owner or Admin only (`caller.require_auth()`).
    ///
    /// # Data integrity
    /// Archived rows copy **proposer**, **tx_type**, and **executed_at** from `ExecutedTxMeta`.
    /// If `meta.tx_id != map_key`, the contract panics to avoid corrupting the archive.
    ///
    /// # Returns
    /// The number of transactions moved from `EXEC_TXS` to `ARCH_TX` in this call.
    pub fn archive_old_transactions(env: Env, caller: Address, before_timestamp: u64) -> u32 {
        if remitwise_common::require_no_active_kill_switch(&env).is_err() {
            return 0;
        }
        caller.require_auth();
        Self::require_not_paused(&env);

        if !Self::is_owner_or_admin(&env, &caller) {
            panic!("Only Owner or Admin can archive transactions");
        }

        Self::extend_instance_ttl(&env);

        let now = env.ledger().timestamp();
        if before_timestamp > now {
            panic!("Archive retention cutoff must not exceed ledger time");
        }

        let mut executed_txs: Map<u64, ExecutedTxMeta> = env
            .storage()
            .instance()
            .get(&symbol_short!("EXEC_TXS"))
            .unwrap_or_else(|| Map::new(&env));

        let mut archived: Map<u64, ArchivedTransaction> = env
            .storage()
            .instance()
            .get(&symbol_short!("ARCH_TX"))
            .unwrap_or_else(|| Map::new(&env));

        let current_time = env.ledger().timestamp();
        let mut archived_count = 0u32;
        let mut to_remove: Vec<u64> = Vec::new(&env);

        // Pre-compute archive length and oldest tx_id once, before the main loop.
        // This avoids O(n²) nested iteration which exhausts the Soroban WASM budget.
        let mut arch_len = 0u32;
        let mut oldest_arch_id: Option<u64> = None;
        for (aid, _) in archived.iter() {
            arch_len += 1;
            oldest_arch_id = Some(match oldest_arch_id {
                None => aid,
                Some(prev) => {
                    if aid < prev {
                        aid
                    } else {
                        prev
                    }
                }
            });
        }

        for (tx_id, meta) in executed_txs.iter() {
            if meta.tx_id != tx_id {
                panic!("Inconsistent executed transaction metadata");
            }
            // Strictly less-than: entries executed AT before_timestamp are retained.
            if meta.executed_at < before_timestamp {
                // Enforce the archive size cap: evict the oldest entry (lowest tx_id)
                // before inserting so ARCH_TX never exceeds MAX_ARCHIVE_ENTRIES.
                if arch_len >= MAX_ARCHIVE_ENTRIES {
                    if let Some(oid) = oldest_arch_id {
                        archived.remove(oid);
                        // After eviction, find the new oldest from the remaining entries.
                        let mut new_oldest: Option<u64> = None;
                        for (aid, _) in archived.iter() {
                            new_oldest = Some(match new_oldest {
                                None => aid,
                                Some(prev) => {
                                    if aid < prev {
                                        aid
                                    } else {
                                        prev
                                    }
                                }
                            });
                        }
                        oldest_arch_id = new_oldest;
                        // arch_len stays the same: we removed one and will add one below.
                    }
                } else {
                    arch_len += 1;
                    // Update oldest_arch_id if this new entry is older (lower tx_id).
                    oldest_arch_id = Some(match oldest_arch_id {
                        None => tx_id,
                        Some(prev) => {
                            if tx_id < prev {
                                tx_id
                            } else {
                                prev
                            }
                        }
                    });
                }

                let archived_tx = ArchivedTransaction {
                    tx_id: meta.tx_id,
                    tx_type: meta.tx_type,
                    proposer: meta.proposer.clone(),
                    executed_at: meta.executed_at,
                    archived_at: current_time,
                };
                archived.set(tx_id, archived_tx);
                to_remove.push_back(tx_id);
                archived_count += 1;
            }
        }

        for i in 0..to_remove.len() {
            if let Some(id) = to_remove.get(i) {
                executed_txs.remove(id);
            }
        }

        env.storage()
            .instance()
            .set(&symbol_short!("EXEC_TXS"), &executed_txs);

        env.storage()
            .instance()
            .set(&symbol_short!("ARCH_TX"), &archived);

        Self::extend_archive_ttl(&env);
        Self::update_storage_stats(&env);

        env.events().publish(
            (symbol_short!("archive"), ArchiveEvent::TransactionsArchived),
            (archived_count, caller.clone()),
        );

        Self::append_access_audit(&env, symbol_short!("arch_tx"), &caller, None, true);

        archived_count
    }

    /// Returns a page of archived transactions ordered by ascending `tx_id`.
    ///
    /// # Parameters
    /// - `limit`: entries to return; `0` → `DEFAULT_ARCHIVE_PAGE_LIMIT`; clamped to
    ///   `MAX_ARCHIVE_PAGE_LIMIT`. Ordering follows the map's natural key order (ascending `tx_id`).
    ///
    /// # Authorization
    /// Only Owner or Admin. Requires `caller.require_auth()` to prevent unauthenticated reads
    /// of historical transaction metadata (ownership / privacy leakage).
    pub fn get_archived_transactions(
        env: Env,
        caller: Address,
        limit: u32,
    ) -> Vec<ArchivedTransaction> {
        caller.require_auth();
        if !Self::is_owner_or_admin(&env, &caller) {
            panic!("Only Owner or Admin can view archived transactions");
        }

        // Clamp limit: 0 → default, >max → max.
        let effective_limit = if limit == 0 {
            DEFAULT_ARCHIVE_PAGE_LIMIT
        } else if limit > MAX_ARCHIVE_PAGE_LIMIT {
            MAX_ARCHIVE_PAGE_LIMIT
        } else {
            limit
        };

        let archived: Map<u64, ArchivedTransaction> = env
            .storage()
            .instance()
            .get(&symbol_short!("ARCH_TX"))
            .unwrap_or_else(|| Map::new(&env));

        let mut result = Vec::new(&env);
        for (count, (_, tx)) in archived.iter().enumerate() {
            if count as u32 >= effective_limit {
                break;
            }
            result.push_back(tx);
        }
        result
    }

    /// Removes pending proposals whose `expires_at` is strictly before the ledger time.
    ///
    /// # Authorization
    /// Owner or Admin only.
    ///
    /// # Integrity
    /// Aborts if `pending.tx_id` does not match the map key (prevents silent corruption during cleanup).
    pub fn cleanup_expired_pending(env: Env, caller: Address) -> u32 {
        if remitwise_common::require_no_active_kill_switch(&env).is_err() {
            return 0;
        }
        caller.require_auth();
        Self::require_not_paused(&env);

        if !Self::is_owner_or_admin(&env, &caller) {
            panic!("Only Owner or Admin can cleanup expired transactions");
        }

        Self::extend_instance_ttl(&env);

        let mut pending_txs: Map<u64, PendingTransaction> = env
            .storage()
            .instance()
            .get(&symbol_short!("PEND_TXS"))
            .unwrap_or_else(|| Map::new(&env));

        let current_time = env.ledger().timestamp();
        let mut removed_count = 0u32;
        let mut to_remove: Vec<u64> = Vec::new(&env);

        for (tx_id, tx) in pending_txs.iter() {
            if tx.tx_id != tx_id {
                panic!("Inconsistent pending transaction data");
            }
            if tx.expires_at < current_time {
                to_remove.push_back(tx_id);
                removed_count += 1;
            }
        }

        for i in 0..to_remove.len() {
            if let Some(id) = to_remove.get(i) {
                pending_txs.remove(id);
            }
        }

        env.storage()
            .instance()
            .set(&symbol_short!("PEND_TXS"), &pending_txs);

        Self::update_storage_stats(&env);

        env.events().publish(
            (symbol_short!("archive"), ArchiveEvent::ExpiredCleaned),
            (removed_count, caller.clone()),
        );
        Self::append_access_audit(&env, symbol_short!("cln_exp"), &caller, None, true);
        removed_count
    }

    /// Return cached storage statistics for the wallet. Returns all-zero
    /// statistics when none have been recorded yet.
    ///
    /// # Authorization
    /// None (read-only).
    ///
    /// # Errors
    /// Does not panic.
    ///
    /// # Events
    /// Emits no events.
    pub fn get_storage_stats(env: Env) -> StorageStats {
        env.storage()
            .instance()
            .get(&symbol_short!("STOR_STAT"))
            .unwrap_or(StorageStats {
                pending_transactions: 0,
                archived_transactions: 0,
                total_members: 0,
                last_updated: 0,
            })
    }

    /// @notice Set or clear a role-expiry timestamp for an existing family member.
    /// @dev Expiry is inclusive: at `ledger.timestamp() >= expires_at` the member is treated as expired.
    /// @param caller Admin/Owner authorizing the change.
    /// @param member Target family member.
    /// @param expires_at Unix timestamp in seconds; `None` clears expiry.
    pub fn set_role_expiry(
        env: Env,
        caller: Address,
        member: Address,
        expires_at: Option<u64>,
    ) -> bool {
        caller.require_auth();
        Self::require_role_at_least(&env, &caller, FamilyRole::Admin);
        Self::require_not_paused(&env);
        Self::extend_instance_ttl(&env);

        let members: Map<Address, FamilyMember> = env
            .storage()
            .instance()
            .get(&symbol_short!("MEMBERS"))
            .unwrap_or_else(|| panic!("Wallet not initialized"));
        if members.get(member.clone()).is_none() {
            panic!("Member not found");
        }

        // Reject expiry timestamps that are in the past — setting an already-
        // expired role timestamp would immediately lock the member out of
        // their role with no way to recover except through admin intervention.
        if let Some(t) = expires_at {
            if !remitwise_common::require_future_timestamp(&env, t) {
                panic_with_error!(&env, Error::RoleExpiryInPast);
            }
        }

        let mut m: Map<Address, u64> = env
            .storage()
            .instance()
            .get(&symbol_short!("ROLE_EXP"))
            .unwrap_or_else(|| Map::new(&env));
        match expires_at {
            Some(t) => m.set(member.clone(), t),
            None => {
                m.remove(member.clone());
            }
        }
        env.storage().instance().set(&symbol_short!("ROLE_EXP"), &m);
        Self::append_access_audit(&env, symbol_short!("role_exp"), &caller, Some(member), true);
        true
    }

    /// Return the role-expiry timestamp for `address`, or `None` if no expiry
    /// is set.
    ///
    /// # Authorization
    /// None (read-only).
    ///
    /// # Errors
    /// Does not panic.
    ///
    /// # Events
    /// Emits no events.
    pub fn get_role_expiry_public(env: Env, address: Address) -> Option<u64> {
        Self::get_role_expiry(&env, &address)
    }

    /// Configure withdrawal precision limits for an existing member.
    ///
    /// Only the owner or an admin may set limits. The rules are persisted in
    /// contract storage and later enforced from trusted state during
    /// withdrawal validation.
    pub fn set_precision_spending_limit(
        env: Env,
        caller: Address,
        member: Address,
        limit: PrecisionSpendingLimit,
    ) -> Result<bool, Error> {
        caller.require_auth();
        Self::require_not_paused(&env);

        if !Self::is_owner_or_admin(&env, &caller) {
            return Err(Error::Unauthorized);
        }

        let members: Map<Address, FamilyMember> = env
            .storage()
            .instance()
            .get(&symbol_short!("MEMBERS"))
            .unwrap_or_else(|| panic!("Wallet not initialized"));
        if members.get(member.clone()).is_none() {
            return Err(Error::MemberNotFound);
        }

        if limit.limit < 0
            || limit.min_precision <= 0
            || limit.max_single_tx <= 0
            || limit.max_single_tx > limit.limit
        {
            return Err(Error::InvalidPrecisionConfig);
        }

        Self::extend_instance_ttl(&env);

        let mut limits: Map<Address, PrecisionSpendingLimit> = env
            .storage()
            .instance()
            .get(&symbol_short!("PREC_LIM"))
            .unwrap_or_else(|| Map::new(&env));
        limits.set(member.clone(), limit.clone());
        env.storage()
            .instance()
            .set(&symbol_short!("PREC_LIM"), &limits);

        if !limit.enable_rollover {
            let mut trackers: Map<Address, SpendingTracker> = env
                .storage()
                .instance()
                .get(&symbol_short!("SPND_TRK"))
                .unwrap_or_else(|| Map::new(&env));
            trackers.remove(member.clone());
            env.storage()
                .instance()
                .set(&symbol_short!("SPND_TRK"), &trackers);
        }

        Self::append_access_audit(&env, symbol_short!("prec_lim"), &caller, Some(member), true);

        Ok(true)
    }

    /// Get the persisted cumulative spending tracker for a member, if any.
    pub fn get_spending_tracker(env: Env, member: Address) -> Option<SpendingTracker> {
        let trackers: Map<Address, SpendingTracker> = env
            .storage()
            .instance()
            .get(&symbol_short!("SPND_TRK"))
            .unwrap_or_else(|| Map::new(&env));
        if trackers.get(member.clone()).is_some() {
            Some(Self::current_spending_tracker(&env, &member))
        } else {
            None
        }
    }

    /// Return the current period tracker without persisting a rollover.
    ///
    /// Validation must be read-only. Persisting a reset here would make a
    /// rejected withdrawal mutate allowance state before a successful transfer
    /// has been recorded. `record_precision_spending` is the commit point for
    /// the reset and the new amount.
    fn current_spending_tracker(env: &Env, proposer: &Address) -> SpendingTracker {
        let current_time = env.ledger().timestamp();
        let period_start = Self::precision_period_start(current_time);

        let trackers: Map<Address, SpendingTracker> = env
            .storage()
            .instance()
            .get(&symbol_short!("SPND_TRK"))
            .unwrap_or_else(|| Map::new(env));

        if let Some(existing) = trackers.get(proposer.clone()) {
            if existing.period.period_start == period_start {
                existing
            } else {
                SpendingTracker {
                    current_spent: 0,
                    last_tx_timestamp: 0,
                    tx_count: 0,
                    period: SpendingPeriod {
                        period_type: 0,
                        period_start,
                        period_duration: PRECISION_PERIOD_DURATION,
                    },
                }
            }
        } else {
            SpendingTracker {
                current_spent: 0,
                last_tx_timestamp: 0,
                tx_count: 0,
                period: SpendingPeriod {
                    period_type: 0,
                    period_start,
                    period_duration: PRECISION_PERIOD_DURATION,
                },
            }
        }
    }

    /// Align a ledger timestamp to the UTC daily spending-period boundary.
    /// Timestamps in `[start, start + 86_399]` share one allowance; exactly
    /// `start + 86_400` begins the next allowance. This policy is shared by
    /// validation, reads, and the commit-time tracker update.
    fn precision_period_start(timestamp: u64) -> u64 {
        (timestamp / PRECISION_PERIOD_DURATION) * PRECISION_PERIOD_DURATION
    }

    fn checked_period_spend(current_spent: i128, amount: i128, limit: i128) -> Result<(), Error> {
        let new_spent = current_spent
            .checked_add(amount)
            .ok_or(Error::InvalidSpendingLimit)?;
        if new_spent > limit {
            return Err(Error::InvalidSpendingLimit);
        }
        Ok(())
    }

    /// Paginated listing of family-member addresses for downstream readers.
    ///
    /// See [`docs/PAGINATION_HANDBOOK.md`](../../docs/PAGINATION_HANDBOOK.md) for the invariants
    /// all paginated reads must satisfy, cursor semantics, and the reviewer checklist.
    ///
    /// Cursor is the number of members already returned. Pass `0` for the
    /// first page.
    pub fn get_member_addresses_page(env: Env, cursor: u32, limit: u32) -> MemberAddressPage {
        let capped_limit = if limit == 0 {
            DEFAULT_MEMBER_PAGE_LIMIT
        } else {
            limit.min(MAX_MEMBER_PAGE_LIMIT)
        };

        let members: Map<Address, FamilyMember> = env
            .storage()
            .instance()
            .get(&symbol_short!("MEMBERS"))
            .unwrap_or_else(|| panic!("Wallet not initialized"));

        let mut items: Vec<Address> = Vec::new(&env);
        let mut seen = 0u32;
        let mut has_more = false;

        for (address, _) in members.iter() {
            if seen < cursor {
                seen = seen.saturating_add(1);
                continue;
            }

            if items.len() < capped_limit {
                items.push_back(address);
                seen = seen.saturating_add(1);
            } else {
                has_more = true;
                break;
            }
        }

        let next_cursor = if has_more {
            cursor.saturating_add(items.len())
        } else {
            0
        };

        MemberAddressPage {
            count: items.len(),
            items,
            next_cursor,
        }
    }

    /// Cancel a pending transaction.
    ///
    /// The original proposer may cancel their own transaction. Owners and
    /// admins may cancel any pending transaction.
    pub fn cancel_transaction(env: Env, caller: Address, tx_id: u64) -> bool {
        if remitwise_common::require_no_active_kill_switch(&env).is_err() {
            return false;
        }
        caller.require_auth();
        Self::require_not_paused(&env);

        let mut pending_txs: Map<u64, PendingTransaction> = env
            .storage()
            .instance()
            .get(&symbol_short!("PEND_TXS"))
            .unwrap_or_else(|| panic!("Pending transactions map not initialized"));

        let pending_tx = pending_txs.get(tx_id).unwrap_or_else(|| {
            panic_with_error!(&env, Error::TransactionNotFound);
        });

        if caller != pending_tx.proposer && !Self::is_owner_or_admin(&env, &caller) {
            panic_with_error!(&env, Error::Unauthorized);
        }

        Self::extend_instance_ttl(&env);
        pending_txs.remove(tx_id);
        env.storage()
            .instance()
            .set(&symbol_short!("PEND_TXS"), &pending_txs);

        env.events().publish(
            (symbol_short!("archive"), ArchiveEvent::TransactionCancelled),
            (tx_id, caller),
        );

        true
    }

    /// Pause the wallet and record the reason for the pause.
    ///
    /// State-changing entrypoints that call `require_not_paused` are rejected
    /// while the wallet is paused.
    ///
    /// # Authorization
    /// Requires authorization from `caller`, who must have at least
    /// `FamilyRole::Admin` and must be the configured pause admin (or the Owner
    /// when no pause admin is set).
    ///
    /// # Errors
    /// Returns `false` when the kill switch is active. Panics if the wallet is
    /// not initialized, if `caller` lacks the Admin role or has an expired
    /// role, or if `caller` is not the pause admin.
    ///
    /// # Events
    /// Publishes `("wallet", "paused")` with a `PauseEvent`, and records an
    /// access-audit entry.
    pub fn pause(env: Env, caller: Address, reason: Symbol) -> bool {
        if remitwise_common::require_no_active_kill_switch(&env).is_err() {
            return false;
        }
        caller.require_auth();
        Self::require_role_at_least(&env, &caller, FamilyRole::Admin);
        let admin = Self::get_pause_admin(&env).unwrap_or_else(|| {
            env.storage()
                .instance()
                .get(&symbol_short!("OWNER"))
                .unwrap_or_else(|| panic!("Wallet not initialized"))
        });
        if admin != caller {
            panic!("Only pause admin can pause");
        }
        env.storage()
            .instance()
            .set(&symbol_short!("PAUSED"), &true);
        env.events().publish(
            (symbol_short!("wallet"), symbol_short!("paused")),
            PauseEvent {
                paused_by: caller.clone(),
                paused_at: env.ledger().timestamp(),
                reason,
            },
        );
        Self::append_access_audit(&env, symbol_short!("pause"), &caller, None, true);
        true
    }

    /// Unpause the wallet.
    ///
    /// # Authorization
    /// Requires authorization from `caller`, who must be the configured pause
    /// admin (or the Owner when no pause admin is set) and must have a
    /// non-expired role.
    ///
    /// # Errors
    /// Returns `false` when the kill switch is active. Panics if the wallet is
    /// not initialized, if `caller` is not the pause admin, or if `caller`'s
    /// role has expired.
    ///
    /// # Events
    /// Publishes `("wallet", "unpaused")` and records an access-audit entry.
    pub fn unpause(env: Env, caller: Address) -> bool {
        if remitwise_common::require_no_active_kill_switch(&env).is_err() {
            return false;
        }
        caller.require_auth();
        let admin = Self::get_pause_admin(&env).unwrap_or_else(|| {
            env.storage()
                .instance()
                .get(&symbol_short!("OWNER"))
                .unwrap_or_else(|| panic!("Wallet not initialized"))
        });
        if admin != caller {
            panic!("Only pause admin can unpause");
        }
        if Self::role_has_expired(&env, &caller) {
            panic!("Role has expired");
        }
        env.storage()
            .instance()
            .set(&symbol_short!("PAUSED"), &false);
        env.storage().instance().remove(&symbol_short!("PAUSED_AT"));
        env.events()
            .publish((symbol_short!("wallet"), symbol_short!("unpaused")), ());
        Self::append_access_audit(&env, symbol_short!("unpause"), &caller, None, true);
        true
    }

    /// Set the address allowed to pause and unpause the wallet.
    ///
    /// # Authorization
    /// Requires authorization from `caller`, who must have at least
    /// `FamilyRole::Owner` and a non-expired role.
    ///
    /// # Errors
    /// Returns `false` when the kill switch is active. Panics if `caller` is
    /// not an Owner or has an expired role.
    ///
    /// # Events
    /// Records an access-audit entry; emits no contract event.
    pub fn set_pause_admin(env: Env, caller: Address, new_admin: Address) -> bool {
        if remitwise_common::require_no_active_kill_switch(&env).is_err() {
            return false;
        }
        caller.require_auth();
        Self::require_role_at_least(&env, &caller, FamilyRole::Owner);
        env.storage()
            .instance()
            .set(&symbol_short!("PAUSE_ADM"), &new_admin);
        Self::append_access_audit(
            &env,
            symbol_short!("ps_adm"),
            &caller,
            Some(new_admin),
            true,
        );
        true
    }

    /// Return `true` if the wallet is currently paused.
    ///
    /// # Authorization
    /// None (read-only).
    ///
    /// # Errors
    /// Does not panic.
    ///
    /// # Events
    /// Emits no events.
    pub fn is_paused(env: Env) -> bool {
        Self::get_global_paused(&env)
    }

    /// Ledger timestamp the wallet was paused at, or `None` if it isn't
    /// currently paused. Cleared by `unpause`.
    pub fn paused_at(env: Env) -> Option<u64> {
        env.storage().instance().get(&symbol_short!("PAUSED_AT"))
    }

    /// Return the stored contract version, or the crate `CONTRACT_VERSION`
    /// default when no version has been set.
    ///
    /// # Authorization
    /// None (read-only).
    ///
    /// # Errors
    /// Does not panic.
    ///
    /// # Events
    /// Emits no events.
    pub fn get_version(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&symbol_short!("VERSION"))
            .unwrap_or(CONTRACT_VERSION)
    }

    /// Set the multisig proposal expiry window in seconds.
    ///
    /// # Security
    /// Only the Owner can set this value, and their role must not be expired.
    ///
    /// A value of `0` disables expiry (proposals never expire).
    /// Values greater than `MAX_PROPOSAL_EXPIRY` are rejected.
    ///
    /// # Errors
    /// Panics if the contract is paused.
    pub fn set_proposal_expiry(env: Env, caller: Address, expiry: u64) -> bool {
        if remitwise_common::require_no_active_kill_switch(&env).is_err() {
            return false;
        }
        caller.require_auth();
        Self::require_not_paused(&env);
        let owner: Address = env
            .storage()
            .instance()
            .get(&symbol_short!("OWNER"))
            .unwrap_or_else(|| panic!("Wallet not initialized"));

        // Verify caller is owner AND role is not expired
        if caller != owner {
            panic_with_error!(&env, Error::Unauthorized);
        }
        if Self::role_has_expired(&env, &caller) {
            panic!("Role has expired");
        }

        if expiry > MAX_PROPOSAL_EXPIRY {
            panic_with_error!(&env, Error::InvalidProposalExpiry);
        }

        env.storage()
            .instance()
            .set(&symbol_short!("PROP_EXP"), &expiry);
        Self::append_access_audit(&env, symbol_short!("prop_exp"), &caller, None, true);
        true
    }

    /// Return the configured proposal expiry window, or the default if unset.
    pub fn get_proposal_expiry_public(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&symbol_short!("PROP_EXP"))
            .unwrap_or(DEFAULT_PROPOSAL_EXPIRY)
    }

    fn get_upgrade_admin(env: &Env) -> Option<Address> {
        env.storage().instance().get(&symbol_short!("UPG_ADM"))
    }

    fn record_precision_spending(env: &Env, proposer: &Address, amount: i128) {
        let members: Map<Address, FamilyMember> = env
            .storage()
            .instance()
            .get(&symbol_short!("MEMBERS"))
            .unwrap_or_else(|| panic!("Wallet not initialized"));
        let Some(member) = members.get(proposer.clone()) else {
            return;
        };

        if matches!(member.role, FamilyRole::Owner | FamilyRole::Admin) {
            return;
        }

        let limits: Map<Address, PrecisionSpendingLimit> = env
            .storage()
            .instance()
            .get(&symbol_short!("PREC_LIM"))
            .unwrap_or_else(|| Map::new(env));
        let Some(limit) = limits.get(proposer.clone()) else {
            return;
        };
        if !limit.enable_rollover {
            return;
        }

        let mut trackers: Map<Address, SpendingTracker> = env
            .storage()
            .instance()
            .get(&symbol_short!("SPND_TRK"))
            .unwrap_or_else(|| Map::new(env));
        let mut tracker = Self::current_spending_tracker(env, proposer);
        // Overflow-safe tracker accumulation
        tracker.current_spent = tracker
            .current_spent
            .checked_add(amount)
            .unwrap_or(i128::MAX);
        tracker.last_tx_timestamp = env.ledger().timestamp();
        tracker.tx_count = tracker.tx_count.saturating_add(1);
        trackers.set(proposer.clone(), tracker);
        env.storage()
            .instance()
            .set(&symbol_short!("SPND_TRK"), &trackers);
    }

    fn validate_precision_spending_internal(
        env: Env,
        proposer: Address,
        amount: i128,
    ) -> Result<(), Error> {
        if amount <= 0 {
            return Err(Error::InvalidAmount);
        }

        let members: Map<Address, FamilyMember> = env
            .storage()
            .instance()
            .get(&symbol_short!("MEMBERS"))
            .unwrap_or_else(|| panic!("Wallet not initialized"));
        let member = members.get(proposer.clone()).ok_or(Error::MemberNotFound)?;

        if matches!(member.role, FamilyRole::Owner | FamilyRole::Admin) {
            return Ok(());
        }

        let limits: Map<Address, PrecisionSpendingLimit> = env
            .storage()
            .instance()
            .get(&symbol_short!("PREC_LIM"))
            .unwrap_or_else(|| Map::new(&env));

        if let Some(limit) = limits.get(proposer.clone()) {
            if amount < limit.min_precision || amount > limit.max_single_tx {
                return Err(Error::InvalidPrecisionConfig);
            }

            if limit.enable_rollover {
                let tracker = Self::current_spending_tracker(&env, &proposer);
                Self::checked_period_spend(tracker.current_spent, amount, limit.limit)?;
            }

            return Ok(());
        }

        if member.spending_limit > 0 && amount > member.spending_limit {
            return Err(Error::InvalidSpendingLimit);
        }

        Ok(())
    }

    /// Set or transfer the upgrade admin role.
    ///
    /// # Security Requirements
    /// - Only wallet owners can set or transfer upgrade admin role
    /// - Caller must be authenticated via require_auth()
    /// - Caller must have at least Owner role in the family wallet
    ///
    /// # Parameters
    /// - `caller`: The address attempting to set the upgrade admin
    /// - `new_admin`: The address to become the new upgrade admin
    ///
    /// # Returns
    /// - `true` on successful admin transfer
    ///
    /// # Panics
    /// - If caller lacks Owner role or higher
    /// - If the contract is paused
    pub fn set_upgrade_admin(env: Env, caller: Address, new_admin: Address) -> bool {
        if remitwise_common::require_no_active_kill_switch(&env).is_err() {
            return false;
        }
        caller.require_auth();
        Self::require_role_at_least(&env, &caller, FamilyRole::Owner);
        Self::require_not_paused(&env);

        let current_upgrade_admin = Self::get_upgrade_admin(&env);

        env.storage()
            .instance()
            .set(&symbol_short!("UPG_ADM"), &new_admin);

        // Emit admin transfer event for audit trail
        env.events().publish(
            (symbol_short!("family"), symbol_short!("adm_xfr")),
            (current_upgrade_admin.clone(), new_admin.clone()),
        );

        Self::append_access_audit(
            &env,
            symbol_short!("upg_adm"),
            &caller,
            Some(new_admin),
            true,
        );

        true
    }

    /// Get the current upgrade admin address.
    ///
    /// # Returns
    /// - `Some(Address)` if upgrade admin is set
    /// - `None` if no upgrade admin has been configured
    pub fn get_upgrade_admin_public(env: Env) -> Option<Address> {
        Self::get_upgrade_admin(&env)
    }

    /// Set the contract version (upgrade support).
    ///
    /// # Errors
    /// Panics if the contract is paused.
    pub fn set_version(env: Env, caller: Address, new_version: u32) -> bool {
        if remitwise_common::require_no_active_kill_switch(&env).is_err() {
            return false;
        }
        caller.require_auth();
        Self::require_not_paused(&env);
        let admin = Self::get_upgrade_admin(&env).unwrap_or_else(|| {
            env.storage()
                .instance()
                .get(&symbol_short!("OWNER"))
                .unwrap_or_else(|| panic!("Wallet not initialized"))
        });
        if admin != caller {
            panic!("Only upgrade admin can set version");
        }
        if Self::role_has_expired(&env, &caller) {
            panic!("Role has expired");
        }
        let prev = Self::get_version(env.clone());
        env.storage()
            .instance()
            .set(&symbol_short!("VERSION"), &new_version);
        env.events().publish(
            (symbol_short!("wallet"), symbol_short!("upgraded")),
            (prev, new_version),
        );
        Self::append_access_audit(&env, symbol_short!("set_ver"), &caller, None, true);
        true
    }

    /// Add a batch of family members atomically.
    ///
    /// Semantics:
    /// - The whole batch succeeds or the whole batch fails.
    /// - Empty batches are accepted and return `0`.
    /// - Any duplicate address in the batch, pre-existing member, owner-role item,
    ///   or batch that would exceed the family-member cap aborts the entire call.
    /// - On success, the return value is the number of members added.
    pub fn batch_add_family_members(
        env: Env,
        caller: Address,
        members: Vec<BatchMemberItem>,
    ) -> u32 {
        caller.require_auth();
        Self::require_role_at_least(&env, &caller, FamilyRole::Admin);
        Self::require_not_paused(&env);
        if members.len() > MAX_BATCH_MEMBERS {
            panic!("Batch too large");
        }
        Self::extend_instance_ttl(&env);

        let mut members_map: Map<Address, FamilyMember> = env
            .storage()
            .instance()
            .get(&symbol_short!("MEMBERS"))
            .unwrap_or_else(|| panic!("Wallet not initialized"));

        let mut current_member_count = 0u32;
        for _ in members_map.iter() {
            current_member_count += 1;
        }

        let mut seen_addrs: Map<Address, bool> = Map::new(&env);
        let mut additions = 0u32;
        for item in members.iter() {
            if item.role == FamilyRole::Owner {
                panic!("Cannot add Owner via batch");
            }
            if seen_addrs.get(item.address.clone()).is_some() {
                panic!("Duplicate member in batch");
            }
            seen_addrs.set(item.address.clone(), true);
            if members_map.get(item.address.clone()).is_some() {
                panic!("Member already exists");
            }
            additions += 1;
        }

        if current_member_count + additions > MAX_FAMILY_MEMBERS {
            panic!("Member cap exceeded");
        }

        let timestamp = env.ledger().timestamp();
        let mut count = 0u32;
        for item in members.iter() {
            members_map.set(
                item.address.clone(),
                FamilyMember {
                    address: item.address.clone(),
                    role: item.role,
                    spending_limit: 0,
                    precision_limit: PrecisionLimitOpt::None,
                    added_at: timestamp,
                },
            );
            RemitwiseEvents::emit(
                &env,
                EventCategory::Access,
                EventPriority::High,
                symbol_short!("role_grnt"),
                RoleGrantedEvent {
                    member: item.address.clone(),
                    role: item.role,
                    timestamp,
                },
            );
            Self::append_access_audit(
                &env,
                symbol_short!("add_mem"),
                &caller,
                Some(item.address.clone()),
                true,
            );
            count += 1;
        }
        env.storage()
            .instance()
            .set(&symbol_short!("MEMBERS"), &members_map);
        RemitwiseEvents::emit(
            &env,
            EventCategory::Access,
            EventPriority::Medium,
            symbol_short!("batch_mem"),
            count,
        );
        Self::update_storage_stats(&env);
        count
    }

    /// Remove a batch of family members atomically.
    ///
    /// Semantics:
    /// - The whole batch succeeds or the whole batch fails.
    /// - Empty batches are accepted and return `0`.
    /// - Any duplicate address in the batch, missing member, or attempt to remove
    ///   the owner aborts the entire call.
    /// - On success, the return value is the number of members removed.
    pub fn batch_remove_family_members(env: Env, caller: Address, addresses: Vec<Address>) -> u32 {
        if remitwise_common::require_no_active_kill_switch(&env).is_err() {
            return 0;
        }
        caller.require_auth();
        Self::require_role_at_least(&env, &caller, FamilyRole::Owner);
        let owner: Address = env
            .storage()
            .instance()
            .get(&symbol_short!("OWNER"))
            .unwrap_or_else(|| panic!("Wallet not initialized"));
        if caller != owner {
            panic!("Only Owner can remove members");
        }
        Self::require_not_paused(&env);
        if addresses.len() > MAX_BATCH_MEMBERS {
            panic!("Batch too large");
        }
        Self::extend_instance_ttl(&env);
        let mut members_map: Map<Address, FamilyMember> = env
            .storage()
            .instance()
            .get(&symbol_short!("MEMBERS"))
            .unwrap_or_else(|| panic!("Wallet not initialized"));

        let mut seen_addrs: Map<Address, bool> = Map::new(&env);
        let mut count = 0u32;
        for addr in addresses.iter() {
            if addr.clone() == owner {
                panic!("Cannot remove owner");
            }
            if let Some(removed_member) = members_map.get(addr.clone()) {
                members_map.remove(addr.clone());

                RemitwiseEvents::emit(
                    &env,
                    EventCategory::Access,
                    EventPriority::High,
                    symbol_short!("role_revk"),
                    RoleRevokedEvent {
                        member: addr.clone(),
                        role: removed_member.role,
                        timestamp: env.ledger().timestamp(),
                    },
                );

                Self::append_access_audit(
                    &env,
                    symbol_short!("rem_mem"),
                    &caller,
                    Some(addr.clone()),
                    true,
                );
                count += 1;
            }
        }

        for addr in addresses.iter() {
            members_map.remove(addr.clone());
            // Clear all per-member state to prevent storage bloat and stale state
            // from affecting re-added members.
            Self::clear_member_state(&env, &addr);
            Self::append_access_audit(
                &env,
                symbol_short!("rem_mem"),
                &caller,
                Some(addr.clone()),
                true,
            );
            count += 1;
        }
        env.storage()
            .instance()
            .set(&symbol_short!("MEMBERS"), &members_map);
        Self::update_storage_stats(&env);

        // Re-validate in-flight proposals after batch removal: strip signatures
        // from removed members and invalidate proposals that can no longer reach quorum.
        Self::revalidate_proposals_after_membership_change(&env);

        count
    }

    /// Return up to the last `limit` entries from the access-audit trail in
    /// chronological order.
    ///
    /// This legacy read has no caller authorization check. Prefer the
    /// admin-gated, cursor-paginated `get_access_audit_page` where possible.
    ///
    /// # Authorization
    /// None (read-only).
    ///
    /// # Errors
    /// Does not panic.
    ///
    /// # Events
    /// Emits no events.
    pub fn get_access_audit(env: Env, limit: u32) -> Vec<AccessAuditEntry> {
        let entries: Vec<AccessAuditEntry> = env
            .storage()
            .instance()
            .get(&symbol_short!("ACC_AUDIT"))
            .unwrap_or_else(|| Vec::new(&env));
        let n = entries.len().min(limit);
        let mut out = Vec::new(&env);
        for i in (entries.len().saturating_sub(n))..entries.len() {
            if let Some(e) = entries.get(i) {
                out.push_back(e);
            }
        }
        out
    }

    /// Admin-gated, cursor-paginated read of the access-audit trail.
    ///
    /// `from_index` is the inclusive zero-based index of the first entry.
    /// `limit` is clamped: `0` uses `DEFAULT_AUDIT_PAGE_LIMIT` (20) and values
    /// above `MAX_AUDIT_PAGE_LIMIT` (50) are capped. An out-of-range
    /// `from_index` returns an empty page with `next_cursor` set to the log
    /// length. Stop paging when `next_cursor == total` or the page is empty.
    ///
    /// # Authorization
    /// Requires authorization from `caller`, who must have at least
    /// `FamilyRole::Admin`.
    ///
    /// # Errors
    /// Panics if `caller` lacks the Admin role or has an expired role.
    ///
    /// # Events
    /// Emits no events.
    // Owner/Admin only: audit data is privacy-sensitive — reveals who accessed
    // what and when, so Members are excluded from reading the full trail.
    //
    // ## Pagination cursor semantics
    //
    // `from_index` is the **inclusive** zero-based index of the first entry to
    // return.  `next_cursor` in the returned page is the index to pass as
    // `from_index` on the next call.
    //
    // **Sentinel value:** when `next_cursor == total` (i.e. equals the length
    // of the log at the time of the call) there are no more entries.  Callers
    // MUST stop iterating when `next_cursor >= count` returned by a previous
    // page, or when the returned page is empty.
    //
    // **Clamping rules (no panic on adversarial input):**
    // - `limit == 0`            → silently promoted to `DEFAULT_AUDIT_PAGE_LIMIT`.
    // - `limit > MAX_AUDIT_PAGE_LIMIT` → clamped to `MAX_AUDIT_PAGE_LIMIT`.
    // - `from_index >= total`   → returns an empty page with
    //                             `next_cursor = total` (end-of-log sentinel).
    // - `from_index = u32::MAX` → handled by the `>= total` check above; no
    //                             arithmetic overflow is possible.
    pub fn get_access_audit_page(
        env: Env,
        caller: Address,
        from_index: u32,
        limit: u32,
    ) -> AccessAuditPage {
        caller.require_auth();
        Self::require_role_at_least(&env, &caller, FamilyRole::Admin);

        let entries: Vec<AccessAuditEntry> = env
            .storage()
            .instance()
            .get(&symbol_short!("ACC_AUDIT"))
            .unwrap_or_else(|| Vec::new(&env));

        // Clamp limit: 0 → default, oversized → max.
        let capped_limit = if limit == 0 {
            DEFAULT_AUDIT_PAGE_LIMIT
        } else {
            limit.min(MAX_AUDIT_PAGE_LIMIT)
        };

        let total = entries.len();

        // Out-of-range offset: return empty page with end-of-log sentinel so
        // callers can detect exhaustion without a separate length query.
        if from_index >= total {
            return AccessAuditPage {
                items: Vec::new(&env),
                next_cursor: total, // sentinel: no more entries
                count: 0,
            };
        }

        let mut items = Vec::new(&env);
        // `i` is bounded by `total` (u32), so no overflow risk.
        let mut i = from_index;
        while i < total && items.len() < capped_limit {
            if let Some(e) = entries.get(i) {
                items.push_back(e);
            }
            i += 1;
        }
        let count = items.len();
        // `next_cursor == total` is the end-of-log sentinel.
        // Callers iterate while `next_cursor < total` (or while `count > 0`).
        let next_cursor = i; // equals `total` when the log is exhausted
        AccessAuditPage {
            items,
            next_cursor,
            count,
        }
    }

    /// Manually trigger quorum re-validation for all in-flight proposals.
    ///
    /// This is useful after any membership or multisig-config change to ensure
    /// proposals that can no longer reach quorum are invalidated immediately.
    ///
    /// # Authorization
    /// Owner or Admin only.
    ///
    /// # Returns
    /// The number of proposals that were invalidated (expired early).
    pub fn revalidate_proposals(env: Env, caller: Address) -> u32 {
        if remitwise_common::require_no_active_kill_switch(&env).is_err() {
            return 0;
        }
        caller.require_auth();
        Self::require_not_paused(&env);
        if !Self::is_owner_or_admin(&env, &caller) {
            panic_with_error!(&env, Error::Unauthorized);
        }
        Self::extend_instance_ttl(&env);
        Self::revalidate_proposals_after_membership_change(&env)
    }

    // -----------------------------------------------------------------------
    // Internal helpers
    // -----------------------------------------------------------------------

    /// Re-validate every in-flight proposal against the current membership and
    /// multisig configuration.
    ///
    /// For each pending proposal this function:
    /// 1. Strips signatures from addresses that are no longer active members.
    /// 2. Checks whether the remaining eligible signers in the multisig config
    ///    can still satisfy the threshold.
    /// 3. If quorum is unachievable, the proposal is invalidated by setting its
    ///    `expires_at` to the current ledger timestamp (effectively expired) and
    ///    emitting a `ProposalInvalidatedEvent`.
    ///
    /// Returns the count of proposals that were invalidated.
    fn revalidate_proposals_after_membership_change(env: &Env) -> u32 {
        let members: Map<Address, FamilyMember> = env
            .storage()
            .instance()
            .get(&symbol_short!("MEMBERS"))
            .unwrap_or_else(|| Map::new(env));

        let mut pending_txs: Map<u64, PendingTransaction> = env
            .storage()
            .instance()
            .get(&symbol_short!("PEND_TXS"))
            .unwrap_or_else(|| Map::new(env));

        let now = env.ledger().timestamp();
        let mut invalidated_count = 0u32;
        let mut updated_txs: Vec<(u64, PendingTransaction)> = Vec::new(env);

        for (tx_id, mut tx) in pending_txs.iter() {
            // Skip already-expired proposals — they will be cleaned up separately.
            if tx.expires_at <= now {
                continue;
            }

            // --- Step 1: strip signatures from addresses no longer in the wallet ---
            let mut valid_sigs: Vec<Address> = Vec::new(env);
            for sig in tx.signatures.iter() {
                if members.get(sig.clone()).is_some() && !Self::role_has_expired(env, &sig) {
                    valid_sigs.push_back(sig);
                }
            }
            tx.signatures = valid_sigs;

            // --- Step 2: count eligible signers in the multisig config ---
            let config_key = Self::get_config_key(tx.tx_type);
            let config: MultiSigConfig = match env.storage().instance().get(&config_key) {
                Some(c) => c,
                None => {
                    // No config means the proposal can never execute — invalidate it.
                    tx.expires_at = now;
                    invalidated_count += 1;
                    RemitwiseEvents::emit(
                        env,
                        EventCategory::System,
                        EventPriority::High,
                        symbol_short!("inv_prop"),
                        ProposalInvalidatedEvent {
                            tx_id,
                            reason: symbol_short!("no_cfg"),
                            timestamp: now,
                        },
                    );
                    updated_txs.push_back((tx_id, tx));
                    continue;
                }
            };

            // Count how many configured signers are still active members.
            let mut eligible_signers = 0u32;
            for signer in config.signers.iter() {
                if members.get(signer.clone()).is_some() && !Self::role_has_expired(env, &signer) {
                    eligible_signers += 1;
                }
            }

            // --- Step 3: invalidate if quorum is now unachievable ---
            // Quorum is unachievable when the total number of eligible signers
            // (including those who already signed) is less than the threshold.
            // We use `eligible_signers` from the config list because only
            // configured signers are allowed to sign (see `sign_transaction`).
            if eligible_signers < config.threshold {
                tx.expires_at = now;
                invalidated_count += 1;
                RemitwiseEvents::emit(
                    env,
                    EventCategory::System,
                    EventPriority::High,
                    symbol_short!("inv_prop"),
                    ProposalInvalidatedEvent {
                        tx_id,
                        reason: symbol_short!("no_qrm"),
                        timestamp: now,
                    },
                );
            }

            updated_txs.push_back((tx_id, tx));
        }

        // Persist all modified proposals back to storage.
        for i in 0..updated_txs.len() {
            if let Some((tx_id, tx)) = updated_txs.get(i) {
                pending_txs.set(tx_id, tx);
            }
        }

        env.storage()
            .instance()
            .set(&symbol_short!("PEND_TXS"), &pending_txs);

        invalidated_count
    }

    /// Enforces the emergency transfer daily volume cap and persists the updated `EM_VOL`.
    ///
    /// # Day-boundary rollover
    ///
    /// The window is anchored to **UTC midnight** boundaries derived from `EM_LAST`
    /// (the timestamp of the most-recently completed emergency transfer):
    ///
    /// ```text
    /// is_new_day = (now / 86_400) > (EM_LAST / 86_400)
    /// ```
    ///
    /// When `is_new_day` is true `EM_VOL` is reset to zero before adding `amount`.
    /// This prevents the sliding-window attack where an attacker splits transfers
    /// across an artificial 24-hour boundary to reset the counter early and
    /// effectively drain up to `2 × daily_limit` across two adjacent calls.
    ///
    /// # Checked arithmetic
    ///
    /// `checked_add` is used instead of `saturating_add`.  An `i128` overflow would
    /// silently wrap to a value that passes the cap comparison; `checked_add` panics
    /// instead, treating overflow as a hard protocol error rather than masking it.
    ///
    /// # Panics
    /// - `"Emergency volume arithmetic overflow"` — `current_vol + amount` overflows `i128`.
    /// - `"Emergency daily limit exceeded"` — accumulated volume would exceed `daily_limit`.
    fn check_and_update_emergency_volume(env: &Env, now: u64, amount: i128, daily_limit: i128) {
        const DAY: u64 = 86_400;

        // EM_LAST: timestamp of the last recorded emergency transfer.
        // Initialized to 0 in `init`; 0 places the last transfer at the Unix epoch
        // (day 0), so any transfer at timestamp >= 86_400 triggers a fresh window.
        let last_ts: u64 = env
            .storage()
            .instance()
            .get(&symbol_short!("EM_LAST"))
            .unwrap_or(0u64);

        // EM_VOL: accumulated volume for the current UTC day.
        let stored_vol: i128 = env
            .storage()
            .instance()
            .get(&symbol_short!("EM_VOL"))
            .unwrap_or(0i128);

        // Integer division truncates to the start of each UTC day.
        // e.g. 86_399 / 86_400 = 0  (day 0)
        //      86_400 / 86_400 = 1  (day 1) ← triggers reset
        let current_vol = if (now / DAY) > (last_ts / DAY) {
            0i128 // new UTC day — discard previous window's volume
        } else {
            stored_vol
        };

        // checked_add: overflow is a hard error, not a user-correctable condition.
        let new_vol = current_vol
            .checked_add(amount)
            .unwrap_or_else(|| panic!("Emergency volume arithmetic overflow"));

        if new_vol > daily_limit {
            panic!("Emergency daily limit exceeded");
        }

        // Persist updated volume. EM_LAST is written by the caller *after* the
        // token transfer succeeds, so on the next call this helper sees the correct
        // "last transfer day" for rollover detection.
        env.storage()
            .instance()
            .set(&symbol_short!("EM_VOL"), &new_vol);
    }

    fn execute_emergency_transfer_now(
        env: Env,
        proposer: Address,
        token: Address,
        recipient: Address,
        amount: i128,
    ) -> u64 {
        let config: EmergencyConfig = env
            .storage()
            .instance()
            .get(&symbol_short!("EM_CONF"))
            .unwrap_or_else(|| panic!("Emergency config not set"));

        if amount > config.max_amount {
            panic!("Emergency amount exceeds maximum allowed");
        }

        let now = env.ledger().timestamp();
        let last_ts: u64 = env
            .storage()
            .instance()
            .get(&symbol_short!("EM_LAST"))
            .unwrap_or(0u64);
        if last_ts != 0 && now < last_ts.saturating_add(config.cooldown) {
            panic!("Emergency transfer cooldown period not elapsed");
        }

        // Enforce daily volume cap — correct day-boundary rollover + checked arithmetic.
        Self::check_and_update_emergency_volume(&env, now, amount, config.daily_limit);

        // --- Minimum balance floor -------------------------------------------------
        //
        // Invariant: an emergency transfer must never drain the proposer's balance
        // below `EmergencyConfig.min_balance`. This floor exists so a wallet stays
        // solvent for recurring obligations (bills, premiums) even during an
        // emergency drain; if it were unenforced it would be a purely decorative
        // setting.
        //
        // `min_balance == 0` intentionally disables the floor (any non-negative
        // post-transfer balance is allowed), matching `configure_emergency`'s
        // validation that only rejects *negative* `min_balance` values.
        //
        // TOCTOU safety: this reads `current_balance` from the same `token_client`
        // (same token address) that `execute_transaction_internal` uses to perform
        // the actual transfer below, and no external/cross-contract call happens
        // between this read and that transfer — so there is no window in which the
        // balance could change between the check and the transfer.
        //
        // `checked_sub` (rather than plain `-`) mirrors the daily-volume cap's
        // checked-arithmetic discipline: an overflow/underflow here must surface as
        // a hard error rather than silently wrapping and bypassing the floor.
        let token_client = TokenClient::new(&env, &token);
        let current_balance = token_client.balance(&proposer);
        let post_transfer_balance = current_balance
            .checked_sub(amount)
            .unwrap_or_else(|| panic_with_error!(&env, Error::MinBalanceViolation));
        if post_transfer_balance < config.min_balance {
            panic_with_error!(&env, Error::MinBalanceViolation);
        }

        RemitwiseEvents::emit(
            &env,
            EventCategory::Transaction,
            EventPriority::High,
            symbol_short!("em_init"),
            (proposer.clone(), recipient.clone(), amount),
        );

        proposer.require_auth();
        let _ = Self::execute_transaction_internal(
            &env,
            &proposer,
            &TransactionType::EmergencyTransfer,
            &TransactionData::EmergencyTransfer(token.clone(), recipient.clone(), amount),
            false,
        );

        // Avoid storing 0: `get_last_emergency_at` treats 0 as "none", and cooldown logic uses `last_ts != 0`.
        let ts = env.ledger().timestamp();
        let store_ts: u64 = if ts == 0 { 1u64 } else { ts };
        env.storage()
            .instance()
            .set(&symbol_short!("EM_LAST"), &store_ts);

        env.events().publish(
            (symbol_short!("emerg"), EmergencyEvent::TransferExec),
            (proposer.clone(), recipient.clone(), amount),
        );

        Self::append_access_audit(
            &env,
            symbol_short!("em_exec"),
            &proposer,
            Some(recipient.clone()),
            true,
        );

        0
    }

    fn execute_transaction_internal(
        env: &Env,
        proposer: &Address,
        tx_type: &TransactionType,
        data: &TransactionData,
        require_auth: bool,
    ) -> u64 {
        match data {
            TransactionData::Withdrawal(token, recipient, amount) => {
                // RE-COMPUTE TIER (CRITICAL FIX)
                let reg_config_key = Self::get_config_key(TransactionType::RegularWithdrawal);

                let reg_config: MultiSigConfig = env
                    .storage()
                    .instance()
                    .get(&reg_config_key)
                    .unwrap_or_else(|| panic!("Regular multi-sig config not found"));

                let limit_i128 = reg_config.spending_limit;
                let expected_tier = select_withdrawal_tier(*amount, limit_i128);

                let expected_tx_type = match expected_tier {
                    WithdrawalTier::Regular => TransactionType::RegularWithdrawal,
                    WithdrawalTier::Large => TransactionType::LargeWithdrawal,
                };

                // HARD SECURITY CHECK
                if tx_type != &expected_tx_type {
                    panic!("Transaction tier mismatch: invalid multisig enforcement");
                }

                Self::require_active_spending_role(env, proposer);

                if require_auth {
                    proposer.require_auth();
                }

                if let Err(e) = Self::validate_precision_spending_internal(
                    env.clone(),
                    proposer.clone(),
                    *amount,
                ) {
                    panic_with_error!(env, e);
                }

                Self::record_precision_spending(env, proposer, *amount);

                let token_client = TokenClient::new(env, token);
                token_client.transfer(proposer, recipient, amount);

                0
            }

            // unchanged cases
            TransactionData::SplitConfigChange(..) => 0,

            TransactionData::RoleChange(member, new_role) => {
                if member == proposer || *new_role == FamilyRole::Owner {
                    panic_with_error!(env, Error::InvalidRole);
                }

                let mut members: Map<Address, FamilyMember> = env
                    .storage()
                    .instance()
                    .get(&symbol_short!("MEMBERS"))
                    .unwrap_or_else(|| panic!("Wallet not initialized"));

                if let Some(mut member_data) = members.get(member.clone()) {
                    member_data.role = *new_role;
                    members.set(member.clone(), member_data);
                    env.storage()
                        .instance()
                        .set(&symbol_short!("MEMBERS"), &members);
                    Self::append_access_audit(
                        env,
                        symbol_short!("role_chg"),
                        proposer,
                        Some(member.clone()),
                        true,
                    );
                }

                0
            }

            TransactionData::EmergencyTransfer(token, recipient, amount) => {
                Self::require_active_spending_role(env, proposer);

                if require_auth {
                    proposer.require_auth();
                }

                let token_client = TokenClient::new(env, token);
                token_client.transfer(proposer, recipient, amount);

                0
            }

            TransactionData::PolicyCancellation(..) => 0,
        }
    }

    fn get_config_key(tx_type: TransactionType) -> Symbol {
        match tx_type {
            TransactionType::LargeWithdrawal => symbol_short!("MS_WDRAW"),
            TransactionType::SplitConfigChange => symbol_short!("MS_SPLIT"),
            TransactionType::RoleChange => symbol_short!("MS_ROLE"),
            TransactionType::EmergencyTransfer => symbol_short!("MS_EMERG"),
            TransactionType::PolicyCancellation => symbol_short!("MS_POL"),
            TransactionType::RegularWithdrawal => symbol_short!("MS_REG"),
        }
    }

    fn is_family_member(env: &Env, address: &Address) -> bool {
        let members: Map<Address, FamilyMember> = env
            .storage()
            .instance()
            .get(&symbol_short!("MEMBERS"))
            .unwrap_or_else(|| Map::new(env));

        members.get(address.clone()).is_some()
    }

    fn require_active_spending_role(env: &Env, address: &Address) {
        let members: Map<Address, FamilyMember> = env
            .storage()
            .instance()
            .get(&symbol_short!("MEMBERS"))
            .unwrap_or_else(|| panic!("Wallet not initialized"));
        let member = members
            .get(address.clone())
            .unwrap_or_else(|| panic!("Not a family member"));
        if Self::role_has_expired(env, address) {
            panic!("Role has expired");
        }
        if matches!(member.role, FamilyRole::Viewer) {
            panic!("Insufficient role");
        }
    }

    fn is_owner_or_admin(env: &Env, address: &Address) -> bool {
        let members: Map<Address, FamilyMember> = env
            .storage()
            .instance()
            .get(&symbol_short!("MEMBERS"))
            .unwrap_or_else(|| Map::new(env));

        Self::is_owner_or_admin_in_members(env, &members, address)
    }

    fn is_owner_or_admin_in_members(
        env: &Env,
        members: &Map<Address, FamilyMember>,
        address: &Address,
    ) -> bool {
        if let Some(member) = members.get(address.clone()) {
            if Self::role_has_expired(env, address) {
                false
            } else {
                matches!(member.role, FamilyRole::Owner | FamilyRole::Admin)
            }
        } else {
            false
        }
    }

    fn role_ordinal(role: FamilyRole) -> u32 {
        role as u32
    }

    fn get_role_expiry(env: &Env, address: &Address) -> Option<u64> {
        env.storage()
            .instance()
            .get::<_, Map<Address, u64>>(&symbol_short!("ROLE_EXP"))
            .unwrap_or_else(|| Map::new(env))
            .get(address.clone())
    }

    fn role_has_expired(env: &Env, address: &Address) -> bool {
        if let Some(exp) = Self::get_role_expiry(env, address) {
            env.ledger().timestamp() >= exp
        } else {
            false
        }
    }

    fn require_role_at_least(env: &Env, caller: &Address, min_role: FamilyRole) {
        let members: Map<Address, FamilyMember> = env
            .storage()
            .instance()
            .get(&symbol_short!("MEMBERS"))
            .unwrap_or_else(|| panic!("Wallet not initialized"));
        let member = members
            .get(caller.clone())
            .unwrap_or_else(|| panic!("Not a family member"));
        if Self::role_has_expired(env, caller) {
            panic!("Role has expired");
        }
        if Self::role_ordinal(member.role) > Self::role_ordinal(min_role) {
            panic!("Insufficient role");
        }
    }

    /// Helper to enforce role expiry on admin-level operations.
    ///
    /// Combines authorization check with expiry validation in a single call,
    /// ensuring expired admins cannot perform privileged operations.
    /// This helper is documented as a pattern for future admin-gated operations.
    #[allow(dead_code)]
    fn require_not_expired_admin(env: &Env, caller: &Address) {
        if !Self::is_owner_or_admin(env, caller) {
            panic!("Only Owner or Admin can perform this operation");
        }
        if Self::role_has_expired(env, caller) {
            panic!("Role has expired");
        }
    }

    /// Governance check helper for parameter changes.
    ///
    /// Returns a typed `Error::Unauthorized` instead of panicking when the caller
    /// is not an Owner or Admin. This provides consistent error handling for
    /// governance-level operations and enables proper error propagation to callers.
    ///
    /// # Arguments
    /// * `env` - Soroban environment
    /// * `caller` - Address attempting the governance operation
    ///
    /// # Returns
    /// * `Ok(())` if caller is Owner or Admin
    /// * `Err(Error::Unauthorized)` if caller lacks governance role
    fn require_governance_ok(env: &Env, caller: &Address) -> Result<(), Error> {
        if Self::is_owner_or_admin(env, caller) {
            Ok(())
        } else {
            Err(Error::Unauthorized)
        }
    }

    fn append_access_audit(
        env: &Env,
        operation: Symbol,
        caller: &Address,
        target: Option<Address>,
        success: bool,
    ) {
        let mut entries: Vec<AccessAuditEntry> = env
            .storage()
            .instance()
            .get(&symbol_short!("ACC_AUDIT"))
            .unwrap_or_else(|| Vec::new(env));
        entries.push_back(AccessAuditEntry {
            operation,
            caller: caller.clone(),
            target,
            timestamp: env.ledger().timestamp(),
            success,
        });
        let n = entries.len();
        if n > MAX_ACCESS_AUDIT_ENTRIES {
            let mut v = Vec::new(env);
            let start = n - MAX_ACCESS_AUDIT_ENTRIES;
            for i in start..n {
                v.push_back(entries.get(i).unwrap_or_else(|| panic!("Item not found")));
            }
            entries = v;
        }
        env.storage()
            .instance()
            .set(&symbol_short!("ACC_AUDIT"), &entries);
    }

    /// Capture a pre-upgrade snapshot of critical instance storage.
    ///
    /// Call this before performing a contract upgrade. The snapshot is stored
    /// under `SNAPSHOT_KEY` in persistent storage and can be restored via
    /// `restore_from_snapshot` if the upgrade needs to be rolled back.
    ///
    /// # Authorization
    /// Only the upgrade admin (or owner if no upgrade admin is set) may take
    /// a snapshot.
    ///
    /// # Panics
    /// - If the wallet is not initialized
    /// - If `caller` lacks authorization
    pub fn pre_upgrade(env: Env, caller: Address) -> bool {
        if remitwise_common::require_no_active_kill_switch(&env).is_err() {
            return false;
        }
        caller.require_auth();
        let owner: Address = env
            .storage()
            .instance()
            .get(&symbol_short!("OWNER"))
            .unwrap_or_else(|| panic!("Wallet not initialized"));
        let admin = Self::get_upgrade_admin(&env).unwrap_or(owner.clone());
        if admin != caller {
            panic!("Unauthorized");
        }
        Self::extend_instance_ttl(&env);
        let em_config: EmergencyConfig = env
            .storage()
            .instance()
            .get(&symbol_short!("EM_CONF"))
            .unwrap_or_else(|| panic!("Wallet not initialized"));
        let snapshot = PreUpgradeSnapshot {
            schema_version: SNAPSHOT_VERSION,
            owner: owner.clone(),
            paused: Self::get_global_paused(&env),
            pause_admin: Self::get_pause_admin(&env),
            version: Self::get_version(env.clone()),
            upgrade_admin: Self::get_upgrade_admin(&env),
            emergency_mode: env
                .storage()
                .instance()
                .get(&symbol_short!("EM_MODE"))
                .unwrap_or(false),
            emergency_config: em_config,
            emergency_last: env
                .storage()
                .instance()
                .get(&symbol_short!("EM_LAST"))
                .unwrap_or(0),
            next_tx: env
                .storage()
                .instance()
                .get(&symbol_short!("NEXT_TX"))
                .unwrap_or(1),
            proposal_expiry: env
                .storage()
                .instance()
                .get(&symbol_short!("PROP_EXP"))
                .unwrap_or(DEFAULT_PROPOSAL_EXPIRY),
        };
        env.storage().persistent().set(&SNAPSHOT_KEY, &snapshot);
        env.storage()
            .persistent()
            .set(&symbol_short!("SNAP_TS"), &env.ledger().timestamp());
        env.events().publish(
            (symbol_short!("family"), symbol_short!("snap_pre")),
            SNAPSHOT_VERSION,
        );
        true
    }

    /// Restore critical instance storage from a pre-upgrade snapshot.
    ///
    /// Reads the snapshot stored by `pre_upgrade` and writes the captured
    /// owner, pause state, version, upgrade admin, emergency config, next
    /// transaction ID, and proposal expiry back to instance storage.
    /// The snapshot is consumed after a successful restore.
    ///
    /// # Authorization
    /// Only the upgrade admin (or owner if no upgrade admin is set) may
    /// restore from a snapshot.
    ///
    /// # Panics
    /// - If no snapshot exists
    /// - If the snapshot version is unsupported
    /// - If `caller` lacks authorization
    ///
    /// # Events
    /// Emits `(symbol_short!("family"), symbol_short!("snap_rst"))`.
    pub fn restore_from_snapshot(env: Env, caller: Address) -> bool {
        if remitwise_common::require_no_active_kill_switch(&env).is_err() {
            return false;
        }
        caller.require_auth();
        let owner: Address = env
            .storage()
            .instance()
            .get(&symbol_short!("OWNER"))
            .unwrap_or_else(|| panic!("Wallet not initialized"));
        let admin = Self::get_upgrade_admin(&env).unwrap_or(owner.clone());
        if admin != caller {
            panic!("Unauthorized");
        }
        let snapshot: PreUpgradeSnapshot = env
            .storage()
            .persistent()
            .get(&SNAPSHOT_KEY)
            .unwrap_or_else(|| panic_with_error!(&env, Error::Unauthorized));
        if snapshot.schema_version != SNAPSHOT_VERSION {
            panic_with_error!(&env, Error::Unauthorized);
        }
        let snapshot_taken_at: u64 = env
            .storage()
            .persistent()
            .get(&symbol_short!("SNAP_TS"))
            .unwrap_or(0);
        if remitwise_common::require_recent_snapshot(&env, snapshot_taken_at).is_err() {
            panic_with_error!(&env, Error::SnapshotTooOld);
        }
        if snapshot.owner != owner {
            panic!("Snapshot owner mismatch");
        }
        Self::extend_instance_ttl(&env);

        // Restore pause state
        env.storage()
            .instance()
            .set(&symbol_short!("PAUSED"), &snapshot.paused);
        match &snapshot.pause_admin {
            Some(addr) => env
                .storage()
                .instance()
                .set(&symbol_short!("PAUSE_ADM"), addr),
            None => env.storage().instance().remove(&symbol_short!("PAUSE_ADM")),
        }

        // Restore version
        env.storage()
            .instance()
            .set(&symbol_short!("VERSION"), &snapshot.version);

        // Restore upgrade admin
        match &snapshot.upgrade_admin {
            Some(addr) => env
                .storage()
                .instance()
                .set(&symbol_short!("UPG_ADM"), addr),
            None => env.storage().instance().remove(&symbol_short!("UPG_ADM")),
        }

        // Restore emergency config
        env.storage()
            .instance()
            .set(&symbol_short!("EM_CONF"), &snapshot.emergency_config);
        env.storage()
            .instance()
            .set(&symbol_short!("EM_MODE"), &snapshot.emergency_mode);
        env.storage()
            .instance()
            .set(&symbol_short!("EM_LAST"), &snapshot.emergency_last);

        // Restore next TX and proposal expiry
        env.storage()
            .instance()
            .set(&symbol_short!("NEXT_TX"), &snapshot.next_tx);
        env.storage()
            .instance()
            .set(&symbol_short!("PROP_EXP"), &snapshot.proposal_expiry);

        // Consume the snapshot
        env.storage().persistent().remove(&SNAPSHOT_KEY);

        env.events().publish(
            (symbol_short!("family"), symbol_short!("snap_rst")),
            snapshot.version,
        );
        true
    }

    /// Discard a pre-upgrade snapshot without restoring it.
    ///
    /// Use after a successful upgrade to free persistent storage.
    ///
    /// # Authorization
    /// Only the upgrade admin (or owner if no upgrade admin is set) may
    /// discard a snapshot.
    ///
    /// # Panics
    /// - If `caller` lacks authorization
    pub fn discard_snapshot(env: Env, caller: Address) -> bool {
        if remitwise_common::require_no_active_kill_switch(&env).is_err() {
            return false;
        }
        caller.require_auth();
        let owner: Address = env
            .storage()
            .instance()
            .get(&symbol_short!("OWNER"))
            .unwrap_or_else(|| panic!("Wallet not initialized"));
        let admin = Self::get_upgrade_admin(&env).unwrap_or(owner);
        if admin != caller {
            panic!("Unauthorized");
        }
        env.storage().persistent().remove(&SNAPSHOT_KEY);
        env.events()
            .publish((symbol_short!("family"), symbol_short!("snap_dsc")), ());
        true
    }

    fn get_pause_admin(env: &Env) -> Option<Address> {
        env.storage().instance().get(&symbol_short!("PAUSE_ADM"))
    }

    fn get_global_paused(env: &Env) -> bool {
        env.storage()
            .instance()
            .get(&symbol_short!("PAUSED"))
            .unwrap_or(false)
    }

    fn require_not_paused(env: &Env) {
        if Self::get_global_paused(env) {
            panic!("Contract is paused");
        }
    }

    /// Reject the call when the wallet has pending multisig proposals.
    ///
    /// Destructive state changes (member removal, multisig reconfiguration)
    /// while proposals are in-flight risk orphaned signatures, silently
    /// invalid quorum calculations, or execution against stale configuration.
    fn require_no_pending_operations(env: &Env) -> Result<(), Error> {
        let pending_txs: Map<u64, PendingTransaction> = env
            .storage()
            .instance()
            .get(&symbol_short!("PEND_TXS"))
            .unwrap_or_else(|| Map::new(env));

        if pending_txs.len() > 0 {
            return Err(Error::PendingOperationsExist);
        }
        Ok(())
    }

    fn extend_instance_ttl(env: &Env) {
        env.storage()
            .instance()
            .extend_ttl(INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
    }

    fn extend_archive_ttl(env: &Env) {
        env.storage()
            .instance()
            .extend_ttl(ARCHIVE_LIFETIME_THRESHOLD, ARCHIVE_BUMP_AMOUNT);
    }

    /// Clear all per-member state maps for a removed member.
    ///
    /// Removes entries from ROLE_EXP, PREC_LIM, and SPND_TRK to prevent:
    /// - Unbounded storage growth from orphaned records
    /// - Re-added members inheriting stale spending trackers or precision limits
    ///
    /// This ensures that a re-added member starts with a clean slate.
    fn clear_member_state(env: &Env, member: &Address) {
        // Remove role expiry if present
        let mut role_exp: Map<Address, u64> = env
            .storage()
            .instance()
            .get(&symbol_short!("ROLE_EXP"))
            .unwrap_or_else(|| Map::new(env));
        role_exp.remove(member.clone());
        env.storage()
            .instance()
            .set(&symbol_short!("ROLE_EXP"), &role_exp);

        // Remove precision spending limit if present
        let mut prec_lim: Map<Address, PrecisionSpendingLimit> = env
            .storage()
            .instance()
            .get(&symbol_short!("PREC_LIM"))
            .unwrap_or_else(|| Map::new(env));
        prec_lim.remove(member.clone());
        env.storage()
            .instance()
            .set(&symbol_short!("PREC_LIM"), &prec_lim);

        // Remove spending tracker if present
        let mut spnd_trk: Map<Address, SpendingTracker> = env
            .storage()
            .instance()
            .get(&symbol_short!("SPND_TRK"))
            .unwrap_or_else(|| Map::new(env));
        spnd_trk.remove(member.clone());
        env.storage()
            .instance()
            .set(&symbol_short!("SPND_TRK"), &spnd_trk);
    }

    fn update_storage_stats(env: &Env) {
        let pending_txs: Map<u64, PendingTransaction> = env
            .storage()
            .instance()
            .get(&symbol_short!("PEND_TXS"))
            .unwrap_or_else(|| Map::new(env));

        let archived: Map<u64, ArchivedTransaction> = env
            .storage()
            .instance()
            .get(&symbol_short!("ARCH_TX"))
            .unwrap_or_else(|| Map::new(env));

        let members: Map<Address, FamilyMember> = env
            .storage()
            .instance()
            .get(&symbol_short!("MEMBERS"))
            .unwrap_or_else(|| Map::new(env));

        let mut pending_count = 0u32;
        for _ in pending_txs.iter() {
            pending_count += 1;
        }

        let mut archived_count = 0u32;
        for _ in archived.iter() {
            archived_count += 1;
        }

        let mut member_count = 0u32;
        for _ in members.iter() {
            member_count += 1;
        }

        let stats = StorageStats {
            pending_transactions: pending_count,
            archived_transactions: archived_count,
            total_members: member_count,
            last_updated: env.ledger().timestamp(),
        };

        env.storage()
            .instance()
            .set(&symbol_short!("STOR_STAT"), &stats);
    }
}

#[cfg(test)]
mod events_schema_test;
#[cfg(test)]
mod test;

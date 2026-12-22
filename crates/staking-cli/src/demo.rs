use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt,
    path::PathBuf,
    time::Duration,
};

use alloy::{
    contract::Error as ContractError,
    network::{Ethereum, EthereumWallet, TransactionBuilder as _},
    primitives::{
        Address, U256,
        utils::{format_ether, parse_ether},
    },
    providers::{PendingTransactionBuilder, Provider, ProviderBuilder, WalletProvider},
    rpc::{
        client::RpcClient,
        types::{BlockId, TransactionReceipt, TransactionRequest},
    },
    signers::local::{
        PrivateKeySigner,
        coins_bip39::{English, Mnemonic},
    },
    transports::{TransportError, http::Http},
};
use anyhow::{Context as _, Result, bail};
use clap::{Args, Subcommand, ValueEnum};
use espresso_contract_deployer::{HttpProviderWithWallet, build_provider, build_signer};
use espresso_keyset::KeySet;
use espresso_types::parse_duration;
use futures_util::{StreamExt as _, TryStreamExt as _, stream};
use hotshot_contract_adapter::{
    sol_types::{EspToken, StakeTableV3, StakeTableV4},
    stake_table::StakeTableContractVersion,
};
use hotshot_types::{
    addr::NetAddr, light_client::StateKeyPair, signature_key::BLSKeyPair, slh_dsa::SlhDsaPrivKey,
    x25519,
};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha20Rng;
use thiserror::Error;
use url::Url;

use crate::{
    Config, DEMO_VALIDATOR_START_INDEX,
    entry::fetch_registration,
    info::{fetch_stake_table_version, fetch_token_address},
    metadata::MetadataUri,
    parse::{
        Commission, ParseCommissionError, parse_bls_priv_key, parse_state_priv_key,
        parse_x25519_priv_key,
    },
    receipt::ReceiptExt as _,
    signature::{NodeSignatures, SlhDsaProof},
    transaction::{Transaction, slh_dsa_vk_word},
    tx_log::{TxInput, TxLog, TxPhase, execute_signed_tx_log, sign_all_transactions},
};

/// A set of cryptographic keys and network info for a validator node used in staking operations.
pub struct StakingKeySet {
    pub signer: PrivateKeySigner,
    pub bls: BLSKeyPair,
    pub state: StateKeyPair,
    pub x25519: x25519::Keypair,
    pub p2p_addr: NetAddr,
    /// `None` registers the demo placeholder URI.
    pub metadata_uri: Option<Url>,
    /// The SLH-DSA key that StakeTable V4 registers. Required on V4; not used before V4, which has
    /// no SLH-DSA key.
    pub slh_dsa: Option<SlhDsaPrivKey>,
}

#[derive(Debug, Error)]
pub enum CreateTransactionsError {
    #[error(
        "insufficient ESP balance: have {have} ESP, need {need} ESP to fund {delegators} \
         delegators"
    )]
    InsufficientEsp {
        have: String,
        need: String,
        delegators: usize,
    },
    #[error(
        "insufficient ETH balance: have {have} ETH, need {need} ETH (including gas buffer) to \
         fund {recipients} recipients"
    )]
    InsufficientEth {
        have: String,
        need: String,
        recipients: usize,
    },
    #[error("delegation amount {amount} ESP is below minimum of {min} ESP")]
    DelegationBelowMinimum { amount: String, min: String },
    #[error("StakeTable V4 registration needs an SLH-DSA key, but validator {validator} has none")]
    MissingSlhDsaKey { validator: Address },
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error(transparent)]
    Contract(#[from] ContractError),
    #[error(transparent)]
    Commission(#[from] ParseCommissionError),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

#[derive(Args, Debug, Clone)]
pub struct Demo {
    #[command(subcommand)]
    pub command: DemoCommands,
}

#[derive(Subcommand, Debug, Clone)]
pub enum DemoCommands {
    /// Register validators and create delegators for demo
    Stake {
        /// The number of validators to register.
        #[clap(long, default_value_t = 5)]
        num_validators: u16,

        /// The number of delegators to create per validator.
        #[clap(long, env = "NUM_DELEGATORS_PER_VALIDATOR", value_parser = clap::value_parser!(u64).range(..=100000))]
        num_delegators_per_validator: Option<u64>,

        #[clap(long, value_enum, env = "DELEGATION_CONFIG", default_value_t = DelegationConfig::default())]
        delegation_config: DelegationConfig,

        /// Network label embedded in per-validator metadata URIs.
        #[clap(long, env = "ESPRESSO_DEMO_METADATA_NETWORK")]
        metadata_network: Option<String>,

        /// Per-validator host labels for metadata URIs (e.g. `query-1,query-2`).
        #[clap(long, value_delimiter = ',', env = "ESPRESSO_DEMO_METADATA_HOSTS")]
        metadata_hosts: Vec<String>,

        /// Number of concurrent transaction submissions
        #[clap(long, default_value_t = crate::tx_log::DEFAULT_CONCURRENCY)]
        concurrency: usize,
    },
    /// Mass delegate to existing validators
    Delegate {
        /// Comma-separated validator addresses to delegate to
        #[clap(long, value_delimiter = ',')]
        validators: Vec<Address>,

        /// Starting index for delegator generation
        #[clap(long)]
        delegator_start_index: u64,

        /// Number of delegators to create
        #[clap(long)]
        num_delegators: u64,

        /// Minimum delegation amount (ESP)
        #[clap(long, value_parser = parse_ether)]
        min_amount: U256,

        /// Maximum delegation amount (ESP)
        #[clap(long, value_parser = parse_ether)]
        max_amount: U256,

        /// Path to transaction log file for recoverable execution
        #[clap(long, default_value_os_t = crate::tx_log::default_tx_log_path())]
        log_path: PathBuf,

        /// Number of concurrent transaction submissions
        #[clap(long, default_value_t = crate::tx_log::DEFAULT_CONCURRENCY)]
        concurrency: usize,
    },
    /// Mass undelegate from validators
    Undelegate {
        /// Comma-separated validator addresses to undelegate from
        #[clap(long, value_delimiter = ',')]
        validators: Vec<Address>,

        /// Starting index for delegator generation
        #[clap(long)]
        delegator_start_index: u64,

        /// Number of delegators
        #[clap(long)]
        num_delegators: u64,

        /// Path to transaction log file for recoverable execution
        #[clap(long, default_value_os_t = crate::tx_log::default_tx_log_path())]
        log_path: PathBuf,

        /// Number of concurrent transaction submissions
        #[clap(long, default_value_t = crate::tx_log::DEFAULT_CONCURRENCY)]
        concurrency: usize,
    },
    /// Set the SLH-DSA key of every demo validator on StakeTable V4.
    ///
    /// For validators that `demo stake` registered before the stake table upgrade to V4. The keys
    /// come from `ESPRESSO_NODE_KEY_MNEMONIC` at the indices `demo stake` uses, so they are the
    /// keys the nodes derive.
    UpdateSlhDsaKeys {
        /// The number of validators to update.
        #[clap(long, default_value_t = 5)]
        num_validators: u16,
    },
    /// Deploy staking contracts for testing (requires --features testing)
    #[cfg(feature = "testing")]
    DeployContracts {
        /// Path to output .env file with contract addresses
        #[clap(long, default_value = ".env.contracts")]
        output: PathBuf,
    },
    /// Continuous delegation/undelegation activity
    Churn {
        /// Starting mnemonic index for validators
        #[clap(long, default_value_t = 20)]
        validator_start_index: u32,

        /// Number of validators to target
        #[clap(long)]
        num_validators: u16,

        /// Starting index for delegator generation
        #[clap(long)]
        delegator_start_index: u64,

        /// Number of delegators in the pool
        #[clap(long)]
        num_delegators: u64,

        /// Minimum delegation amount (ESP)
        #[clap(long, value_parser = parse_ether)]
        min_amount: U256,

        /// Maximum delegation amount (ESP)
        #[clap(long, value_parser = parse_ether)]
        max_amount: U256,

        /// Delay between operations
        #[clap(long, value_parser = parse_duration, default_value = "1s")]
        delay: Duration,

        /// Number of concurrent transaction submissions for initial funding
        #[clap(long, default_value_t = crate::tx_log::DEFAULT_CONCURRENCY)]
        concurrency: usize,
    },
}

#[derive(Debug, Clone, Copy, Default, ValueEnum)]
pub enum DelegationConfig {
    EqualAmounts,
    #[default]
    VariableAmounts,
    MultipleDelegators,
    NoSelfDelegation,
}

// Manual implementation to match parsing of clap's ValueEnum
impl fmt::Display for DelegationConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            DelegationConfig::EqualAmounts => "equal-amounts",
            DelegationConfig::VariableAmounts => "variable-amounts",
            DelegationConfig::MultipleDelegators => "multiple-delegators",
            DelegationConfig::NoSelfDelegation => "no-self-delegation",
        };
        write!(f, "{s}")
    }
}

/// Validator registration info used by staking UI service tests.
///
/// Retrieved after calling `staking_cli::demo::create()` to get validator addresses.
/// The staking UI service tests use these addresses to verify that registration
/// events are correctly processed on the L1 stake table contract.
///
/// On StakeTable V4 only the Schnorr half of `payload` is registered: V4 records no BLS key.
#[derive(Clone, Debug)]
pub struct RegistrationInfo {
    pub from: Address,
    pub commission: Commission,
    pub payload: NodeSignatures,
    pub x25519_key: x25519::PublicKey,
    pub p2p_addr: NetAddr,
}

/// Delegation info used by staking UI service tests.
///
/// Retrieved after calling `staking_cli::demo::create()` to get delegator addresses.
/// The staking UI service tests use these addresses to verify that delegation
/// events are correctly processed on the L1 stake table contract.
#[derive(Clone, Debug)]
pub struct DelegationInfo {
    pub from: Address,
    pub validator: Address,
    pub amount: U256,
}

#[derive(Clone, Debug)]
enum StakeTableTx {
    SendEth {
        to: Address,
        amount: U256,
    },
    SendEsp {
        to: Address,
        amount: U256,
    },
    RegisterValidator {
        from: Address,
        commission: Commission,
        payload: Box<NodeSignatures>,
        x25519_key: x25519::PublicKey,
        p2p_addr: NetAddr,
        metadata_uri: MetadataUri,
    },
    /// Registration on StakeTable V4, which takes an SLH-DSA key and no BLS key: only the Schnorr
    /// half of `payload` is sent.
    RegisterValidatorV4 {
        from: Address,
        commission: Commission,
        payload: Box<NodeSignatures>,
        slh_dsa: SlhDsaProof,
        x25519_key: x25519::PublicKey,
        p2p_addr: NetAddr,
        metadata_uri: MetadataUri,
    },
    Approve {
        from: Address,
        amount: U256,
    },
    Delegate {
        from: Address,
        validator: Address,
        amount: U256,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SetupPhase {
    Funding,
    Approval,
    Registration,
    Delegation,
}

impl SetupPhase {
    fn next(self) -> Option<Self> {
        match self {
            Self::Funding => Some(Self::Approval),
            Self::Approval => Some(Self::Registration),
            Self::Registration => Some(Self::Delegation),
            Self::Delegation => None,
        }
    }
}

struct ValidatorConfig {
    signer: PrivateKeySigner,
    commission: Commission,
    bls_key_pair: BLSKeyPair,
    state_key_pair: StateKeyPair,
    x25519: x25519::Keypair,
    p2p_addr: NetAddr,
    metadata_uri: MetadataUri,
    slh_dsa: Option<SlhDsaPrivKey>,
    index: usize,
}

impl ValidatorConfig {
    /// The registration of this validator on a stake table of `version`.
    fn registration(
        &self,
        version: StakeTableContractVersion,
    ) -> Result<StakeTableTx, CreateTransactionsError> {
        let from = self.signer.address();
        let commission = self.commission;
        let payload = Box::new(NodeSignatures::create(
            from,
            &self.bls_key_pair,
            &self.state_key_pair,
        ));
        let x25519_key = self.x25519.public_key();
        let p2p_addr = self.p2p_addr.clone();
        let metadata_uri = self.metadata_uri.clone();
        match version {
            StakeTableContractVersion::V4 => {
                let key = self
                    .slh_dsa
                    .as_ref()
                    .ok_or(CreateTransactionsError::MissingSlhDsaKey { validator: from })?;
                tracing::info!(
                    %from,
                    slh_dsa_key = %key.public_key(),
                    "registering on stake table V4 with this SLH-DSA key and no BLS key",
                );
                Ok(StakeTableTx::RegisterValidatorV4 {
                    from,
                    commission,
                    payload,
                    slh_dsa: SlhDsaProof::create(from, key)?,
                    x25519_key,
                    p2p_addr,
                    metadata_uri,
                })
            },
            StakeTableContractVersion::V1
            | StakeTableContractVersion::V2
            | StakeTableContractVersion::V3 => Ok(StakeTableTx::RegisterValidator {
                from,
                commission,
                payload,
                x25519_key,
                p2p_addr,
                metadata_uri,
            }),
        }
    }
}

struct DelegatorConfig {
    validator: Address,
    signer: PrivateKeySigner,
    delegate_amount: U256,
}

#[derive(Clone, Debug)]
struct TransactionQueues {
    funding: VecDeque<StakeTableTx>,
    approvals: VecDeque<StakeTableTx>,
    registration: VecDeque<StakeTableTx>,
    delegations: VecDeque<StakeTableTx>,
    current_phase: SetupPhase,
}

impl TransactionQueues {
    fn current_group_mut(&mut self) -> &mut VecDeque<StakeTableTx> {
        match self.current_phase {
            SetupPhase::Funding => &mut self.funding,
            SetupPhase::Approval => &mut self.approvals,
            SetupPhase::Registration => &mut self.registration,
            SetupPhase::Delegation => &mut self.delegations,
        }
    }

    fn pop_next(&mut self) -> Option<StakeTableTx> {
        loop {
            if let Some(tx) = self.current_group_mut().pop_front() {
                return Some(tx);
            }
            self.current_phase = self.current_phase.next()?;
        }
    }
}

#[derive(Clone, Debug)]
struct TransactionProcessor<P> {
    providers: HashMap<Address, P>,
    funder: P,
    stake_table: Address,
    token: Address,
    version: StakeTableContractVersion,
}

impl<P: Provider + Clone> TransactionProcessor<P> {
    fn provider(&self, address: Address) -> Result<&P> {
        self.providers
            .get(&address)
            .ok_or_else(|| anyhow::anyhow!("provider not found for {address}"))
    }

    async fn send_next(&self, tx: StakeTableTx) -> Result<PendingTransactionBuilder<Ethereum>> {
        match tx {
            StakeTableTx::SendEth { to, amount } => {
                let tx = TransactionRequest::default().with_to(to).with_value(amount);
                Ok(self.funder.send_transaction(tx).await?)
            },
            StakeTableTx::SendEsp { to, amount } => {
                Transaction::Transfer {
                    token: self.token,
                    to,
                    amount,
                }
                .send(&self.funder)
                .await
            },
            StakeTableTx::RegisterValidator {
                from,
                commission,
                payload,
                x25519_key,
                p2p_addr,
                metadata_uri,
            } => {
                let (x25519_key, p2p_addr) = match self.version {
                    StakeTableContractVersion::V3 | StakeTableContractVersion::V4 => {
                        (Some(x25519_key), Some(p2p_addr))
                    },
                    StakeTableContractVersion::V1 | StakeTableContractVersion::V2 => (None, None),
                };
                Transaction::RegisterValidator {
                    stake_table: self.stake_table,
                    commission,
                    metadata_uri,
                    payload: *payload,
                    version: self.version,
                    x25519_key,
                    p2p_addr,
                }
                .send(self.provider(from)?)
                .await
            },
            StakeTableTx::RegisterValidatorV4 {
                from,
                commission,
                payload,
                slh_dsa,
                x25519_key,
                p2p_addr,
                metadata_uri,
            } => {
                Transaction::RegisterValidatorV4 {
                    stake_table: self.stake_table,
                    commission,
                    metadata_uri,
                    schnorr_vk: payload.schnorr_vk,
                    schnorr_signature: payload.schnorr_signature,
                    x25519_key,
                    p2p_addr,
                    slh_dsa,
                }
                .send(self.provider(from)?)
                .await
            },
            StakeTableTx::Approve { from, amount } => {
                Transaction::Approve {
                    token: self.token,
                    spender: self.stake_table,
                    amount,
                }
                .send(self.provider(from)?)
                .await
            },
            StakeTableTx::Delegate {
                from,
                validator,
                amount,
            } => {
                Transaction::Delegate {
                    stake_table: self.stake_table,
                    validator,
                    amount,
                }
                .send(self.provider(from)?)
                .await
            },
        }
    }

    async fn process_group(
        &self,
        txs: &mut VecDeque<StakeTableTx>,
    ) -> Result<Vec<TransactionReceipt>> {
        let mut pending = vec![];
        while let Some(tx) = txs.pop_front() {
            pending.push(self.send_next(tx).await?);
        }
        stream::iter(pending)
            .map(|pending| async move { pending.assert_success().await })
            .buffer_unordered(32)
            .try_collect()
            .await
    }
}

#[derive(Clone, Debug)]
pub struct StakingTransactions<P> {
    processor: TransactionProcessor<P>,
    queues: TransactionQueues,
}

impl<P: Provider + Clone> StakingTransactions<P> {
    /// Sends and awaits all transactions with high concurrency.
    ///
    /// This is the preferred way to make the changes to the stake table
    /// contract as quickly as possible, while still allowing alloy's implicit
    /// estimateGas calls to succeed.
    ///
    /// Ensures that dependent transactions are finalized before
    /// continuing.
    ///
    /// The synchronization points are after
    ///
    /// 1. Ether + token funding
    /// 2. Approvals
    /// 3. Registrations
    /// 4. Delegations
    ///
    /// For each them at least one L1 block will be required.
    pub async fn apply_all(&mut self) -> Result<Vec<TransactionReceipt>> {
        let mut receipts = Vec::new();

        for queue in [
            &mut self.queues.funding,
            &mut self.queues.approvals,
            &mut self.queues.registration,
            &mut self.queues.delegations,
        ] {
            receipts.extend(self.processor.process_group(queue).await?);
        }

        tracing::info!("completed all staking transactions");

        Ok(receipts)
    }

    /// Sends and awaits receipts on all funding and approval transactions
    ///
    /// If the caller wants more control but quickly get to a point where actual
    /// changes are made to the stake table it is useful to call this function
    /// first.
    ///
    /// This processes funding and approvals with a synchronization point between them.
    pub async fn apply_prerequisites(&mut self) -> Result<Vec<TransactionReceipt>> {
        if !matches!(self.queues.current_phase, SetupPhase::Funding) {
            return Err(anyhow::anyhow!("apply_prerequisites must be called first"));
        }

        let mut receipts = Vec::new();

        for queue in [&mut self.queues.funding, &mut self.queues.approvals] {
            receipts.extend(self.processor.process_group(queue).await?);
        }

        self.queues.current_phase = SetupPhase::Registration;

        Ok(receipts)
    }

    /// Sends and awaits one transaction
    ///
    /// The caller can use this function to rate limit changes to the L1 stake
    /// table contract during setup.
    pub async fn apply_one(&mut self) -> Result<Option<TransactionReceipt>> {
        let Some(tx) = self.queues.pop_next() else {
            return Ok(None);
        };
        let pending = self.processor.send_next(tx).await?;
        Ok(Some(pending.assert_success().await?))
    }

    /// Sends and awaits all transactions with backpressure using the tx_log pattern.
    ///
    /// This method pre-signs all transactions and executes them with bounded concurrency,
    /// providing backpressure when the node is overloaded. Registration transactions are
    /// handled sequentially since they are typically few in number and have complex calldata.
    ///
    /// The phases are executed in order with synchronization between:
    /// 1. Funding (ETH + ESP sends) and Approvals
    /// 2. Registrations (sequential)
    /// 3. Delegations
    ///
    /// Delegations must happen after registrations because you cannot delegate to a validator
    /// that doesn't exist yet.
    pub async fn apply_with_backpressure(&mut self, concurrency: usize) -> Result<()>
    where
        P: WalletProvider<Wallet = EthereumWallet> + Clone + 'static,
    {
        tracing::info!(
            "applying staking transactions with backpressure (concurrency={})",
            concurrency
        );

        let token = self.processor.token;
        let stake_table = self.processor.stake_table;

        // Build wallets map from providers
        let wallets: HashMap<Address, EthereumWallet> = self
            .processor
            .providers
            .iter()
            .map(|(addr, p)| (*addr, p.wallet().clone()))
            .collect();

        // Get funder wallet
        let funder_address = self.processor.funder.default_signer_address();
        let funder_wallet = self.processor.funder.wallet().clone();

        // Build complete wallets map including funder
        let mut all_wallets = wallets.clone();
        all_wallets.insert(funder_address, funder_wallet);

        // Phase 1: Build TxInput entries for funding and approvals only (no delegations yet)
        let mut funding_approval_inputs: Vec<TxInput> = Vec::new();

        // Funding phase: ETH sends then ESP sends (from funder)
        for tx in &self.queues.funding {
            match tx {
                StakeTableTx::SendEth { to, amount } => {
                    funding_approval_inputs.push(TxInput {
                        phase: TxPhase::FundEth,
                        from: funder_address,
                        to: *to,
                        amount: *amount,
                        delegator_index: None,
                    });
                },
                StakeTableTx::SendEsp { to, amount } => {
                    funding_approval_inputs.push(TxInput {
                        phase: TxPhase::FundEsp,
                        from: funder_address,
                        to: *to,
                        amount: *amount,
                        delegator_index: None,
                    });
                },
                _ => {},
            }
        }

        // Approval phase
        for tx in &self.queues.approvals {
            if let StakeTableTx::Approve { from, amount } = tx {
                funding_approval_inputs.push(TxInput {
                    phase: TxPhase::Approve,
                    from: *from,
                    to: stake_table,
                    amount: *amount,
                    delegator_index: None,
                });
            }
        }

        // Execute funding and approvals
        if !funding_approval_inputs.is_empty() {
            tracing::info!(
                "signing {} funding/approval transactions...",
                funding_approval_inputs.len()
            );
            let signed_txs = sign_all_transactions(
                &self.processor.funder,
                &all_wallets,
                funding_approval_inputs,
                concurrency,
                |input| {
                    match input.phase {
                        TxPhase::FundEth => TransactionRequest::default()
                            .with_to(input.to)
                            .with_value(input.amount),
                        TxPhase::FundEsp => {
                            let call = EspToken::transferCall {
                                to: input.to,
                                value: input.amount,
                            };
                            TransactionRequest::default()
                                .with_to(token)
                                .with_call(&call)
                        },
                        TxPhase::Approve => {
                            let call = EspToken::approveCall {
                                spender: stake_table,
                                value: input.amount,
                            };
                            TransactionRequest::default()
                                .with_to(token)
                                .with_call(&call)
                        },
                        // Delegate and Undelegate are not included in funding/approval phase
                        TxPhase::Delegate | TxPhase::Undelegate => unreachable!(),
                    }
                },
            )
            .await?;

            let log = TxLog::new(signed_txs);
            execute_signed_tx_log(self.processor.funder.clone(), &log, concurrency, false).await?;
        }

        // Phase 2: Handle registrations sequentially (typically few transactions, complex calldata)
        if !self.queues.registration.is_empty() {
            tracing::info!(
                "processing {} registrations sequentially",
                self.queues.registration.len()
            );
            for tx in std::mem::take(&mut self.queues.registration) {
                let pending = self.processor.send_next(tx).await?;
                pending.assert_success().await?;
            }
        }

        // Phase 3: Build TxInput entries for delegations (after registrations complete)
        let mut delegation_inputs: Vec<TxInput> = Vec::new();

        for tx in &self.queues.delegations {
            if let StakeTableTx::Delegate {
                from,
                validator,
                amount,
            } = tx
            {
                delegation_inputs.push(TxInput {
                    phase: TxPhase::Delegate,
                    from: *from,
                    to: *validator,
                    amount: *amount,
                    delegator_index: None,
                });
            }
        }

        // Execute delegations
        if !delegation_inputs.is_empty() {
            tracing::info!(
                "signing {} delegation transactions...",
                delegation_inputs.len()
            );
            let signed_txs = sign_all_transactions(
                &self.processor.funder,
                &all_wallets,
                delegation_inputs,
                concurrency,
                |input| {
                    match input.phase {
                        TxPhase::Delegate => {
                            let call = StakeTableV3::delegateCall {
                                validator: input.to,
                                amount: input.amount,
                            };
                            TransactionRequest::default()
                                .with_to(stake_table)
                                .with_call(&call)
                        },
                        // Only Delegate phase is expected here; Undelegate is never used in
                        // apply_with_backpressure (it's only for the undelegate_for_demo flow)
                        TxPhase::FundEth
                        | TxPhase::FundEsp
                        | TxPhase::Approve
                        | TxPhase::Undelegate => {
                            unreachable!()
                        },
                    }
                },
            )
            .await?;

            let log = TxLog::new(signed_txs);
            execute_signed_tx_log(self.processor.funder.clone(), &log, concurrency, false).await?;
        }

        // Clear processed queues
        self.queues.funding.clear();
        self.queues.approvals.clear();
        self.queues.delegations.clear();
        self.queues.current_phase = SetupPhase::Delegation;

        tracing::info!("completed all staking transactions with backpressure");
        Ok(())
    }

    /// Returns pending validator registrations for staking UI service tests.
    ///
    /// Retrieves validator addresses that were set up by `staking_cli::demo::create()`.
    /// Tests use these addresses to verify registration event processing.
    pub fn registrations(&self) -> Vec<RegistrationInfo> {
        self.queues
            .registration
            .iter()
            .filter_map(|tx| {
                if let StakeTableTx::RegisterValidator {
                    from,
                    commission,
                    payload,
                    x25519_key,
                    p2p_addr,
                    metadata_uri: _,
                }
                | StakeTableTx::RegisterValidatorV4 {
                    from,
                    commission,
                    payload,
                    x25519_key,
                    p2p_addr,
                    metadata_uri: _,
                    slh_dsa: _,
                } = tx
                {
                    Some(RegistrationInfo {
                        from: *from,
                        commission: *commission,
                        payload: *payload.clone(),
                        x25519_key: *x25519_key,
                        p2p_addr: p2p_addr.clone(),
                    })
                } else {
                    None
                }
            })
            .collect()
    }

    /// Returns pending delegations for staking UI service tests.
    ///
    /// Used to retrieve delegator and validator addresses after calling `staking_cli::demo::create()`.
    /// Tests use this data to verify delegation event processing in the staking UI service.
    pub fn delegations(&self) -> Vec<DelegationInfo> {
        self.queues
            .delegations
            .iter()
            .filter_map(|tx| {
                if let StakeTableTx::Delegate {
                    from,
                    validator,
                    amount,
                } = tx
                {
                    Some(DelegationInfo {
                        from: *from,
                        validator: *validator,
                        amount: *amount,
                    })
                } else {
                    None
                }
            })
            .collect()
    }

    /// Returns the provider for a given address.
    ///
    /// This is useful when you need to get the provider for a delegator or validator
    /// that was created during `StakingTransactions::create()`.
    ///
    /// Currently this is used by staking UI service to get the provider
    /// so that we can also undelegate stake because we need the signer that
    /// signed the delegate transaction
    pub fn provider(&self, address: Address) -> Option<&P> {
        self.processor.providers.get(&address)
    }
}

impl StakingTransactions<HttpProviderWithWallet> {
    /// Create staking transactions for test setup
    ///
    /// Prepares all transactions needed to setup the stake table with validators and delegations.
    /// The transactions can be applied with different levels of concurrency using the methods on
    /// the returned instance.
    ///
    /// Amounts used for funding, delegations, number of delegators are chosen somewhat arbitrarily.
    ///
    /// Assumptions:
    ///
    /// - Full control of Validators Ethereum wallets and the Ethereum node. Transactions are
    ///   constructed in a way that they should always apply, if some (but not all) transactions
    ///   fail to apply the easiest fix is probably to re-deploy the Ethereum network. Recovery,
    ///   replacing of transactions is not implemented.
    ///
    /// - Nobody else is using the Ethereum accounts for anything else between calling this function
    ///   and applying the returned transactions.
    ///
    /// Requirements:
    ///
    /// - token_holder: Requires Eth to fund validators and delegators, ESP tokens to fund delegators.
    ///
    /// Errors:
    ///
    /// - If Eth or ESP balances of the token_holder are insufficient.
    /// - If any RPC request to the Ethereum node or contract calls fail.
    pub async fn create(
        rpc_url: Url,
        token_holder: &(impl Provider + WalletProvider<Wallet = EthereumWallet>),
        stake_table: Address,
        validators: Vec<StakingKeySet>,
        num_delegators_per_validator: Option<u64>,
        config: DelegationConfig,
    ) -> Result<Self, CreateTransactionsError> {
        tracing::info!(%stake_table, "staking to stake table contract for demo");

        let token = fetch_token_address(rpc_url.clone(), stake_table).await?;

        // Create shared HTTP client to reuse connection pool across all providers. Avoids creating
        // too many connections to our geth node.
        let shared_client = RpcClient::new(Http::new(rpc_url), /*is_local*/ true);

        let token_holder_provider = ProviderBuilder::new()
            .wallet(token_holder.wallet().clone())
            .connect_client(shared_client.clone());

        tracing::info!("ESP token address: {token}");
        let token_holder_addr = token_holder.default_signer_address();
        let token_balance = EspToken::new(token, &token_holder_provider)
            .balanceOf(token_holder_addr)
            .call()
            .await?;
        tracing::info!(
            "token distributor account {} balance: {} ESP",
            token_holder_addr,
            format_ether(token_balance)
        );

        let fund_amount_esp = parse_ether("1000").unwrap();
        let fund_amount_eth = parse_ether("10").unwrap();

        let seed = [42u8; 32];
        let mut rng = ChaCha20Rng::from_seed(seed);

        let mut validator_info = vec![];
        let mut configured_metadata_uris = false;
        for (val_index, key_set) in validators.into_iter().enumerate() {
            let commission = Commission::try_from(100u64 + 10u64 * val_index as u64)?;
            configured_metadata_uris |= key_set.metadata_uri.is_some();

            validator_info.push(ValidatorConfig {
                signer: key_set.signer,
                commission,
                bls_key_pair: key_set.bls,
                state_key_pair: key_set.state,
                x25519: key_set.x25519,
                p2p_addr: key_set.p2p_addr,
                metadata_uri: MetadataUri::try_from(
                    key_set
                        .metadata_uri
                        .unwrap_or_else(placeholder_metadata_uri),
                )?,
                slh_dsa: key_set.slh_dsa,
                index: val_index,
            });
        }

        let mut delegator_info = vec![];

        for validator in &validator_info {
            let delegate_amount = match config {
                DelegationConfig::EqualAmounts => Some(parse_ether("100").unwrap()),
                DelegationConfig::MultipleDelegators | DelegationConfig::VariableAmounts => {
                    Some(parse_ether("100").unwrap() * U256::from(validator.index % 5 + 1))
                },
                DelegationConfig::NoSelfDelegation => None,
            };

            if let Some(amount) = delegate_amount {
                delegator_info.push(DelegatorConfig {
                    validator: validator.signer.address(),
                    signer: validator.signer.clone(),
                    delegate_amount: amount,
                });
            }
        }

        if matches!(
            config,
            DelegationConfig::MultipleDelegators | DelegationConfig::NoSelfDelegation
        ) {
            for validator in &validator_info {
                let delegators_per_validator = num_delegators_per_validator
                    .map(|n| n as usize)
                    .unwrap_or_else(|| rng.gen_range(2..=5));
                for _ in 0..delegators_per_validator {
                    let random_amount: u64 = rng.gen_range(100..=500);
                    delegator_info.push(DelegatorConfig {
                        validator: validator.signer.address(),
                        signer: PrivateKeySigner::random(),
                        delegate_amount: parse_ether(&random_amount.to_string()).unwrap(),
                    });
                }
            }
        }

        let st = StakeTableV3::new(stake_table, &token_holder_provider);
        let version: StakeTableContractVersion = st.getVersion().call().await?.try_into()?;
        tracing::info!(?version, "stake table contract version");
        if configured_metadata_uris && matches!(version, StakeTableContractVersion::V1) {
            // `registerValidator` has no metadataUri argument before V2, so the demo drops the URI
            // here the same way it drops x25519 keys and p2p addresses on pre-V3 contracts.
            tracing::warn!(
                "stake table V1 does not record metadata URIs: the configured metadata hosts will \
                 not be registered"
            );
        }
        if matches!(version, StakeTableContractVersion::V4) {
            tracing::warn!(
                "stake table V4 registers an SLH-DSA key and no BLS key: these validators take \
                 part in consensus only after the switch to SLH-DSA"
            );
        }
        if !matches!(version, StakeTableContractVersion::V1) {
            let min_delegate_amount = st.minDelegateAmount().call().await?;
            for delegator in &delegator_info {
                if delegator.delegate_amount < min_delegate_amount {
                    return Err(CreateTransactionsError::DelegationBelowMinimum {
                        amount: format_ether(delegator.delegate_amount),
                        min: format_ether(min_delegate_amount),
                    });
                }
            }
        }

        let mut funding = VecDeque::new();

        let eth_recipients: HashSet<Address> = validator_info
            .iter()
            .map(|v| v.signer.address())
            .chain(delegator_info.iter().map(|d| d.signer.address()))
            .collect();

        for &address in &eth_recipients {
            funding.push_back(StakeTableTx::SendEth {
                to: address,
                amount: fund_amount_eth,
            });
        }

        for delegator in &delegator_info {
            funding.push_back(StakeTableTx::SendEsp {
                to: delegator.signer.address(),
                amount: fund_amount_esp,
            });
        }

        // Only create one provider per address to avoid nonce errors.
        let mut providers: HashMap<Address, _> = HashMap::new();

        let mut registration = VecDeque::new();

        for validator in &validator_info {
            let address = validator.signer.address();
            providers.entry(address).or_insert_with(|| {
                ProviderBuilder::new()
                    .wallet(EthereumWallet::from(validator.signer.clone()))
                    .connect_client(shared_client.clone())
            });

            registration.push_back(validator.registration(version)?);
        }

        let mut approvals = VecDeque::new();
        let mut delegations = VecDeque::new();

        for delegator in &delegator_info {
            let address = delegator.signer.address();
            providers.entry(address).or_insert_with(|| {
                ProviderBuilder::new()
                    .wallet(EthereumWallet::from(delegator.signer.clone()))
                    .connect_client(shared_client.clone())
            });

            approvals.push_back(StakeTableTx::Approve {
                from: address,
                amount: delegator.delegate_amount,
            });

            delegations.push_back(StakeTableTx::Delegate {
                from: address,
                validator: delegator.validator,
                amount: delegator.delegate_amount,
            });
        }

        let esp_required = fund_amount_esp * U256::from(delegator_info.len());
        let eth_required = fund_amount_eth * U256::from(eth_recipients.len()) * U256::from(2);

        tracing::info!(
            "Balance check: have {} ESP, need {} ESP for {} delegators",
            format_ether(token_balance),
            format_ether(esp_required),
            delegator_info.len()
        );

        if token_balance < esp_required {
            return Err(CreateTransactionsError::InsufficientEsp {
                have: format_ether(token_balance),
                need: format_ether(esp_required),
                delegators: delegator_info.len(),
            });
        }

        let eth_balance = token_holder_provider.get_balance(token_holder_addr).await?;

        tracing::info!(
            "Balance check: have {} ETH, need {} ETH for {} recipients",
            format_ether(eth_balance),
            format_ether(eth_required),
            eth_recipients.len()
        );

        if eth_balance < eth_required {
            return Err(CreateTransactionsError::InsufficientEth {
                have: format_ether(eth_balance),
                need: format_ether(eth_required),
                recipients: eth_recipients.len(),
            });
        }

        Ok(StakingTransactions {
            processor: TransactionProcessor {
                providers,
                funder: token_holder_provider,
                stake_table,
                token,
                version,
            },
            queues: TransactionQueues {
                funding,
                approvals,
                registration,
                delegations,
                current_phase: SetupPhase::Funding,
            },
        })
    }
}

const DELEGATOR_SEED: u64 = 42;

pub fn generate_delegator_signer(index: u64) -> PrivateKeySigner {
    let seed = DELEGATOR_SEED.wrapping_add(index);
    let mut seed_bytes = [0u8; 32];
    seed_bytes[..8].copy_from_slice(&seed.to_le_bytes());
    let mut rng = ChaCha20Rng::from_seed(seed_bytes);
    PrivateKeySigner::random_with(&mut rng)
}

/// Read a required environment variable, returning a distinct error for unset and empty values.
fn dotenv_require(name: &str) -> Result<String> {
    let value =
        dotenvy::var(name).with_context(|| format!("environment variable {name} is not set"))?;
    if value.is_empty() {
        bail!("environment variable {name} is empty");
    }
    Ok(value)
}

/// Load the node keys of a validator.
///
/// If `mnemonic_phrase` is `Some`, derives the keys from the mnemonic at index
/// `DEMO_VALIDATOR_START_INDEX + val_index`, matching the Ethereum signer account index for the
/// same validator, as a node does with `ESPRESSO_NODE_KEY_MNEMONIC`. Otherwise reads the consensus,
/// state and x25519 keys from the corresponding
/// `ESPRESSO_DEMO_NODE_{STAKING,STATE,X25519}_PRIVATE_KEY_{val_index}` environment variable; these
/// give no SLH-DSA key.
fn load_validator_keys(val_index: u16, mnemonic_phrase: Option<&str>) -> Result<KeySet> {
    if let Some(phrase) = mnemonic_phrase {
        let mnemonic = Mnemonic::<English>::new_from_phrase(phrase)?;
        return KeySet::from_mnemonic(
            mnemonic,
            Some(u64::from(DEMO_VALIDATOR_START_INDEX) + u64::from(val_index)),
        );
    }
    Ok(KeySet {
        staking: parse_bls_priv_key(&dotenv_require(&format!(
            "ESPRESSO_DEMO_NODE_STAKING_PRIVATE_KEY_{val_index}"
        ))?)?,
        state: parse_state_priv_key(&dotenv_require(&format!(
            "ESPRESSO_DEMO_NODE_STATE_PRIVATE_KEY_{val_index}"
        ))?)?,
        x25519: parse_x25519_priv_key(&dotenv_require(&format!(
            "ESPRESSO_DEMO_NODE_X25519_PRIVATE_KEY_{val_index}"
        ))?)?,
        slh_dsa: None,
    })
}

/// Load the p2p advertise address for the validator at `val_index`.
///
/// Two configuration modes:
/// - **Base form**: set `ESPRESSO_DEMO_NODE_CLIQUENET_ADVERTISE_HOSTNAME` and
///   `ESPRESSO_DEMO_NODE_CLIQUENET_ADVERTISE_BASE_PORT`. The address is
///   `{hostname}:{base_port + val_index}`. Lets you register an arbitrary number of validators
///   without per-index env vars.
/// - **Per-validator form**: set `ESPRESSO_DEMO_NODE_CLIQUENET_ADVERTISE_ADDRESS_{val_index}`
///   directly. Used by the local demo where each validator has a distinct address in `.env`.
///
/// The base form takes precedence when `HOSTNAME` is set.
fn load_p2p_addr(val_index: u16) -> Result<NetAddr> {
    if let Ok(hostname) = dotenv_require("ESPRESSO_DEMO_NODE_CLIQUENET_ADVERTISE_HOSTNAME") {
        let base_port_var = "ESPRESSO_DEMO_NODE_CLIQUENET_ADVERTISE_BASE_PORT";
        let base_port: u16 = dotenv_require(base_port_var)?
            .parse()
            .with_context(|| format!("{base_port_var} must be a u16"))?;
        let port = base_port
            .checked_add(val_index)
            .with_context(|| format!("{base_port_var} + val_index overflows u16"))?;
        let addr = format!("{hostname}:{port}");
        return addr
            .parse()
            .with_context(|| format!("invalid p2p address {addr}"));
    }

    let name = format!("ESPRESSO_DEMO_NODE_CLIQUENET_ADVERTISE_ADDRESS_{val_index}");
    let value = dotenv_require(&name)?;
    value
        .parse()
        .with_context(|| format!("invalid p2p address {name}={value}"))
}

/// Fixed domain suffix for demo validator metadata URIs.
const METADATA_URI_DOMAIN: &str = "devnet.espresso.network";

/// Fixed path for demo validator metadata URIs (a node's OpenMetrics endpoint).
const METADATA_URI_PATH: &str = "v1/status/metrics";

/// URI registered for every validator when no metadata hosts are configured.
const METADATA_URI_PLACEHOLDER: &str = "https://example.com/metadata";

fn placeholder_metadata_uri() -> Url {
    METADATA_URI_PLACEHOLDER
        .parse()
        .expect("placeholder metadata URI parses")
}

/// A label interpolated into a metadata URI must be a bare DNS label: `format!` + `Url::parse`
/// accepts `/`, `@`, `:`, `?` and `#`, but silently yields a URI with a different structure.
fn check_dns_label(kind: &str, label: &str) -> Result<()> {
    if label.is_empty() || !label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        bail!("invalid metadata {kind} label {label:?}: expected [A-Za-z0-9-]");
    }
    Ok(())
}

/// Build the per-validator metadata URIs registered by the demo.
fn demo_metadata_uris(
    num_validators: u16,
    network: Option<&str>,
    hosts: &[String],
) -> Result<Option<Vec<Url>>> {
    let num_validators = num_validators as usize;

    // `ESPRESSO_DEMO_METADATA_HOSTS=` and trailing commas arrive as blank entries; treating them
    // as unset is what lets an env file disable the feature.
    let hosts: Vec<&str> = hosts
        .iter()
        .map(|host| host.trim())
        .filter(|host| !host.is_empty())
        .collect();

    if hosts.is_empty() {
        return Ok(None);
    }

    let network = network.context(
        "--metadata-network (ESPRESSO_DEMO_METADATA_NETWORK) is required when --metadata-hosts is \
         set",
    )?;
    check_dns_label("network", network)?;

    if hosts.len() < num_validators {
        bail!(
            "not enough metadata hosts: {} provided for {num_validators} validators",
            hosts.len()
        );
    }
    if hosts.len() > num_validators {
        tracing::warn!(
            hosts = hosts.len(),
            num_validators,
            "more metadata hosts than validators, ignoring the surplus"
        );
    }

    hosts
        .iter()
        .take(num_validators)
        .map(|host| {
            check_dns_label("host", host)?;
            let url = format!("https://{host}.{network}.{METADATA_URI_DOMAIN}/{METADATA_URI_PATH}");
            url.parse()
                .with_context(|| format!("invalid metadata URI {url}"))
        })
        .collect::<Result<Vec<_>>>()
        .map(Some)
}

/// Register validators, and delegate to themselves for demo purposes.
///
/// The environment variables used only for this function but not for the normal staking CLI are
/// loaded directly from the environment.
///
/// Account indexes 20+ of the dev mnemonic are used for the validator accounts.
pub(crate) async fn stake_for_demo(
    config: &Config,
    num_validators: u16,
    num_delegators_per_validator: Option<u64>,
    delegation_config: DelegationConfig,
    metadata_network: Option<String>,
    metadata_hosts: Vec<String>,
    concurrency: usize,
) -> Result<()> {
    tracing::info!("staking to stake table contract for demo");

    // Validate the metadata options before any RPC work, so a bad `--metadata-hosts` fails fast.
    let metadata_uris =
        demo_metadata_uris(num_validators, metadata_network.as_deref(), &metadata_hosts)?;

    // let grant_recipient = mk_signer(config.signer.account_index.unwrap())?;
    let grant_recipient = build_provider(
        config.signer.mnemonic.clone().unwrap(),
        config.signer.account_index.unwrap(),
        config.rpc_url.clone(),
        /* polling_interval */ None,
    );

    tracing::info!(
        "grant recipient account for token funding: {}",
        grant_recipient.default_signer_address()
    );

    let token_address =
        fetch_token_address(config.rpc_url.clone(), config.stake_table_address).await?;
    tracing::info!("ESP token address: {}", token_address);
    let stake_table_address = config.stake_table_address;
    tracing::info!("stake table address: {}", stake_table_address);

    let mnemonic_env = dotenvy::var("ESPRESSO_NODE_KEY_MNEMONIC")
        .ok()
        .filter(|v| !v.is_empty());
    if mnemonic_env.is_some() {
        tracing::info!(
            "ESPRESSO_NODE_KEY_MNEMONIC is set: deriving validator consensus keys from mnemonic"
        );
    } else {
        tracing::info!(
            "ESPRESSO_NODE_KEY_MNEMONIC is not set: reading validator consensus keys from \
             per-validator ESPRESSO_DEMO_NODE_{{STAKING,STATE,X25519}}_PRIVATE_KEY_N env vars"
        );
    }

    let mut validator_keys = vec![];
    for val_index in 0..num_validators {
        let signer = build_signer(
            config.signer.mnemonic.clone().unwrap(),
            DEMO_VALIDATOR_START_INDEX + val_index as u32,
        );

        let keys = load_validator_keys(val_index, mnemonic_env.as_deref())?;
        let bls = BLSKeyPair::from(keys.staking);
        let state = StateKeyPair::from_sign_key(keys.state);
        let x25519 = x25519::Keypair::from(keys.x25519);
        let p2p_addr = load_p2p_addr(val_index)?;
        let metadata_uri = metadata_uris
            .as_ref()
            .map(|uris| uris[val_index as usize].clone());
        tracing::info!(
            val_index,
            address = %signer.address(),
            bls_key = %bls.ver_key(),
            state_key = %state.ver_key(),
            x25519_key = %x25519.public_key(),
            %p2p_addr,
            ?metadata_uri,
            "registering validator",
        );
        validator_keys.push(StakingKeySet {
            signer,
            bls,
            state,
            x25519,
            p2p_addr,
            metadata_uri,
            slh_dsa: keys.slh_dsa,
        });
    }

    StakingTransactions::create(
        config.rpc_url.clone(),
        &grant_recipient,
        config.stake_table_address,
        validator_keys,
        num_delegators_per_validator,
        delegation_config,
    )
    .await
    .map_err(|err| match err {
        err @ CreateTransactionsError::MissingSlhDsaKey { .. } => anyhow::Error::new(err).context(
            "set ESPRESSO_NODE_KEY_MNEMONIC: demo stake derives from it the SLH-DSA keys that \
             StakeTable V4 registers",
        ),
        err => err.into(),
    })?
    .apply_with_backpressure(concurrency)
    .await?;

    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn delegate_for_demo(
    config: &Config,
    validators: Vec<Address>,
    delegator_start_index: u64,
    num_delegators: u64,
    min_amount: U256,
    max_amount: U256,
    log_path: PathBuf,
    concurrency: usize,
) -> Result<()> {
    tracing::info!("mass delegating to {} validators", validators.len());

    let grant_recipient = build_provider(
        config.signer.mnemonic.clone().unwrap(),
        config.signer.account_index.unwrap(),
        config.rpc_url.clone(),
        None,
    );

    let token_address =
        fetch_token_address(config.rpc_url.clone(), config.stake_table_address).await?;

    let fund_amount_esp = max_amount + parse_ether("100").unwrap();
    let fund_amount_eth = parse_ether("10").unwrap();

    let shared_client = RpcClient::new(Http::new(config.rpc_url.clone()), true);
    let funder_provider = ProviderBuilder::new()
        .wallet(grant_recipient.wallet().clone())
        .connect_client(shared_client.clone());

    let seed_offset = DELEGATOR_SEED.wrapping_add(delegator_start_index);
    let mut rng = ChaCha20Rng::seed_from_u64(seed_offset);

    struct DelegatorInfo {
        signer: PrivateKeySigner,
        validator: Address,
        amount: U256,
    }

    let mut delegators = Vec::with_capacity(num_delegators as usize);
    for i in 0..num_delegators {
        let delegator_index = delegator_start_index + i;
        let delegator_signer = generate_delegator_signer(delegator_index);
        let validator = validators[(i as usize) % validators.len()];

        let delegation_amount = if min_amount == max_amount {
            min_amount
        } else {
            let range = max_amount - min_amount;
            let random_offset = U256::from(rng.gen_range(0..=u128::MAX)) % range;
            min_amount + random_offset
        };

        tracing::debug!(
            "delegator {} (index {}) -> validator {}: {} ESP",
            delegator_signer.address(),
            delegator_index,
            validator,
            format_ether(delegation_amount)
        );

        delegators.push(DelegatorInfo {
            signer: delegator_signer,
            validator,
            amount: delegation_amount,
        });
    }

    tracing::info!(
        "using tx_log for recoverable execution (concurrency={})",
        concurrency
    );

    let funder_address = grant_recipient.default_signer_address();
    let stake_table_address = config.stake_table_address;

    let log = match TxLog::load(&log_path)? {
        Some(existing) => {
            tracing::info!(
                "resuming from tx log at {} ({} txs)",
                log_path.display(),
                existing.transactions.len()
            );
            existing
        },
        None => {
            // Check funder has sufficient balance before creating any transactions
            let esp_required = fund_amount_esp * U256::from(delegators.len());
            // ETH required: fund each delegator + gas buffer (2x the funding amount)
            let eth_required = fund_amount_eth * U256::from(delegators.len()) * U256::from(2);

            let token_contract = EspToken::new(token_address, &funder_provider);
            let esp_balance = token_contract.balanceOf(funder_address).call().await?;

            tracing::info!(
                "Balance check: have {} ESP, need {} ESP for {} delegators",
                format_ether(esp_balance),
                format_ether(esp_required),
                delegators.len()
            );

            if esp_balance < esp_required {
                return Err(CreateTransactionsError::InsufficientEsp {
                    have: format_ether(esp_balance),
                    need: format_ether(esp_required),
                    delegators: delegators.len(),
                }
                .into());
            }

            let eth_balance = funder_provider.get_balance(funder_address).await?;

            tracing::info!(
                "Balance check: have {} ETH, need {} ETH for {} delegators",
                format_ether(eth_balance),
                format_ether(eth_required),
                delegators.len()
            );

            if eth_balance < eth_required {
                return Err(CreateTransactionsError::InsufficientEth {
                    have: format_ether(eth_balance),
                    need: format_ether(eth_required),
                    recipients: delegators.len(),
                }
                .into());
            }

            let total_txs = delegators.len() * 4;
            tracing::info!(
                "creating tx log at {} ({} transactions)",
                log_path.display(),
                total_txs
            );

            let mut tx_inputs = Vec::with_capacity(total_txs);

            // Group by phase to ensure contiguous nonces per sender within each phase.
            // FundEth and FundEsp are from funder, so they need sequential nonces.
            // Approve and Delegate are from each delegator (1 tx each per phase).
            for d in delegators.iter() {
                tx_inputs.push(TxInput {
                    phase: TxPhase::FundEth,
                    from: funder_address,
                    to: d.signer.address(),
                    amount: fund_amount_eth,
                    delegator_index: None,
                });
            }
            for d in delegators.iter() {
                tx_inputs.push(TxInput {
                    phase: TxPhase::FundEsp,
                    from: funder_address,
                    to: d.signer.address(),
                    amount: fund_amount_esp,
                    delegator_index: None,
                });
            }
            for (i, d) in delegators.iter().enumerate() {
                let delegator_index = delegator_start_index + i as u64;
                tx_inputs.push(TxInput {
                    phase: TxPhase::Approve,
                    from: d.signer.address(),
                    to: stake_table_address,
                    amount: d.amount,
                    delegator_index: Some(delegator_index),
                });
            }
            for (i, d) in delegators.iter().enumerate() {
                let delegator_index = delegator_start_index + i as u64;
                tx_inputs.push(TxInput {
                    phase: TxPhase::Delegate,
                    from: d.signer.address(),
                    to: d.validator,
                    amount: d.amount,
                    delegator_index: Some(delegator_index),
                });
            }

            let mut wallets: HashMap<Address, EthereumWallet> = HashMap::new();
            wallets.insert(funder_address, grant_recipient.wallet().clone());
            for d in &delegators {
                wallets.insert(d.signer.address(), EthereumWallet::from(d.signer.clone()));
            }

            tracing::info!("signing {} transactions...", tx_inputs.len());
            let signed_txs = sign_all_transactions(
                &funder_provider,
                &wallets,
                tx_inputs,
                concurrency,
                |input| match input.phase {
                    TxPhase::FundEth => TransactionRequest::default()
                        .with_to(input.to)
                        .with_value(input.amount),
                    TxPhase::FundEsp => {
                        let call = EspToken::transferCall {
                            to: input.to,
                            value: input.amount,
                        };
                        TransactionRequest::default()
                            .with_to(token_address)
                            .with_call(&call)
                    },
                    TxPhase::Approve => {
                        let call = EspToken::approveCall {
                            spender: stake_table_address,
                            value: input.amount,
                        };
                        TransactionRequest::default()
                            .with_to(token_address)
                            .with_call(&call)
                    },
                    TxPhase::Delegate => {
                        let call = StakeTableV3::delegateCall {
                            validator: input.to,
                            amount: input.amount,
                        };
                        TransactionRequest::default()
                            .with_to(stake_table_address)
                            .with_call(&call)
                    },
                    TxPhase::Undelegate => unreachable!(),
                },
            )
            .await?;

            let log = TxLog::new(signed_txs);
            log.save(&log_path)?;
            log
        },
    };

    execute_signed_tx_log(funder_provider, &log, concurrency, false).await?;

    log.archive(&log_path)?;
    tracing::info!("completed mass delegation");
    Ok(())
}

pub(crate) async fn undelegate_for_demo(
    config: &Config,
    validators: Vec<Address>,
    delegator_start_index: u64,
    num_delegators: u64,
    log_path: PathBuf,
    concurrency: usize,
) -> Result<()> {
    tracing::info!("mass undelegating from {} validators", validators.len());

    let shared_client = RpcClient::new(Http::new(config.rpc_url.clone()), true);
    let query_provider = ProviderBuilder::new().connect_client(shared_client.clone());

    struct UndelegationInfo {
        signer: PrivateKeySigner,
        validator: Address,
        amount: U256,
    }

    let log = match TxLog::load(&log_path)? {
        Some(existing) => {
            tracing::info!(
                "resuming from tx log at {} ({} txs)",
                log_path.display(),
                existing.transactions.len()
            );
            existing
        },
        None => {
            let mut queries = Vec::new();
            for i in 0..num_delegators {
                let delegator_index = delegator_start_index + i;
                let delegator_signer = generate_delegator_signer(delegator_index);
                for validator in &validators {
                    queries.push((delegator_signer.clone(), *validator));
                }
            }

            tracing::info!(
                "querying {} delegation amounts (concurrency={})",
                queries.len(),
                concurrency
            );

            let stake_table_addr = config.stake_table_address;
            let results =
                crate::concurrent::map_concurrent("querying delegations", queries, concurrency, {
                    let client = shared_client.clone();
                    move |(signer, validator): (PrivateKeySigner, Address)| {
                        let client = client.clone();
                        async move {
                            let provider = ProviderBuilder::new().connect_client(client);
                            let stake_table = StakeTableV3::new(stake_table_addr, &provider);
                            let amount = stake_table
                                .delegations(validator, signer.address())
                                .call()
                                .await?;
                            Ok((signer, validator, amount))
                        }
                    }
                })
                .await?;

            let mut undelegations = Vec::new();
            for (signer, validator, amount) in results {
                if amount.is_zero() {
                    continue;
                }
                tracing::debug!(
                    "undelegating delegator {} from validator {}: {} ESP",
                    signer.address(),
                    validator,
                    format_ether(amount)
                );
                undelegations.push(UndelegationInfo {
                    signer,
                    validator,
                    amount,
                });
            }

            if undelegations.is_empty() {
                tracing::info!("no delegations to undelegate");
                return Ok(());
            }

            tracing::info!("found {} delegations to undelegate", undelegations.len());

            let stake_table_address = config.stake_table_address;

            let tx_inputs: Vec<_> = undelegations
                .iter()
                .enumerate()
                .map(|(i, u)| TxInput {
                    phase: TxPhase::Undelegate,
                    from: u.signer.address(),
                    to: u.validator,
                    amount: u.amount,
                    delegator_index: Some(delegator_start_index + i as u64),
                })
                .collect();

            let wallets: HashMap<Address, EthereumWallet> = undelegations
                .iter()
                .map(|u| (u.signer.address(), EthereumWallet::from(u.signer.clone())))
                .collect();

            tracing::info!("signing {} transactions...", tx_inputs.len());
            let signed_txs =
                sign_all_transactions(&query_provider, &wallets, tx_inputs, concurrency, |input| {
                    let call = StakeTableV3::undelegateCall {
                        validator: input.to,
                        amount: input.amount,
                    };
                    TransactionRequest::default()
                        .with_to(stake_table_address)
                        .with_call(&call)
                })
                .await?;

            let log = TxLog::new(signed_txs);
            log.save(&log_path)?;
            tracing::info!(
                "created tx log at {} ({} transactions)",
                log_path.display(),
                log.transactions.len()
            );
            log
        },
    };

    tracing::info!(
        "using tx_log for recoverable execution (concurrency={})",
        concurrency
    );

    execute_signed_tx_log(query_provider, &log, concurrency, false).await?;

    log.archive(&log_path)?;
    tracing::info!("completed mass undelegation");
    Ok(())
}

pub struct ChurnParams {
    pub validator_start_index: u32,
    pub num_validators: u16,
    pub delegator_start_index: u64,
    pub num_delegators: u64,
    pub min_amount: U256,
    pub max_amount: U256,
    pub delay: Duration,
    pub concurrency: usize,
}

/// Sets the SLH-DSA key of demo validators `0..num_validators` on StakeTable V4, sending from the
/// accounts `demo stake` registers. Each key is the one the validator's node derives from
/// `ESPRESSO_NODE_KEY_MNEMONIC` at the same index. A validator that already has its key is
/// skipped, so a failed run can be repeated. A validator with another key, or a key held by
/// another account, is an error: the contract never takes a used key again.
pub(crate) async fn update_slh_dsa_keys_for_demo(
    config: &Config,
    num_validators: u16,
) -> Result<()> {
    let node_mnemonic = dotenv_require("ESPRESSO_NODE_KEY_MNEMONIC")?;
    let eth_mnemonic = config.signer.mnemonic.clone().context(
        "demo update-slh-dsa-keys needs --mnemonic (MNEMONIC), the mnemonic of the demo validator \
         accounts",
    )?;
    let readonly = ProviderBuilder::new().connect_http(config.rpc_url.clone());
    match fetch_stake_table_version(&readonly, config.stake_table_address).await? {
        StakeTableContractVersion::V4 => {},
        version @ (StakeTableContractVersion::V1
        | StakeTableContractVersion::V2
        | StakeTableContractVersion::V3) => {
            bail!(
                "demo update-slh-dsa-keys needs StakeTable V4; the deployed contract is \
                 {version:?}"
            )
        },
    }

    for val_index in 0..num_validators {
        let provider = build_provider(
            &eth_mnemonic,
            DEMO_VALIDATOR_START_INDEX + u32::from(val_index),
            config.rpc_url.clone(),
            /* polling_interval */ None,
        );
        let address = provider.default_signer_address();
        let key = load_validator_keys(val_index, Some(&node_mnemonic))?
            .slh_dsa
            .context("the node key mnemonic derives no SLH-DSA key")?;
        let proof = SlhDsaProof::create(address, &key)?;
        let validator = || format!("demo validator {val_index} ({address})");
        if slh_dsa_key_already_set(&readonly, config.stake_table_address, address, &proof)
            .await
            .with_context(validator)?
        {
            tracing::info!(val_index, %address, "SLH-DSA key already set, skipping");
            continue;
        }
        Transaction::UpdateSlhDsaKey {
            stake_table: config.stake_table_address,
            slh_dsa: proof,
        }
        .send(&provider)
        .await
        .with_context(validator)?
        .assert_success()
        .await
        .with_context(validator)?;
        tracing::info!(val_index, %address, "SLH-DSA key set");
    }
    Ok(())
}

/// Whether `validator` already has the SLH-DSA key of `proof`, with every read at one L1 block.
/// Fails when the validator has another key, or when another account holds this one: the stake
/// table never takes a used key again, so an update would burn the current key, or revert.
async fn slh_dsa_key_already_set(
    provider: &impl Provider,
    stake_table: Address,
    validator: Address,
    proof: &SlhDsaProof,
) -> Result<bool> {
    let block = provider.get_block_number().await?;
    let current = fetch_registration(provider, stake_table, validator, block)
        .await?
        .and_then(|registration| registration.slh_dsa_public_key);
    match current {
        Some(current) if current == proof.slh_dsa_vk => Ok(true),
        Some(_) => bail!(
            "validator {validator} already has another SLH-DSA key; setting the derived key would \
             replace it, and the stake table never takes a replaced key again"
        ),
        None => {
            let used = StakeTableV4::new(stake_table, provider)
                .slhDsaKeys(slh_dsa_vk_word(proof)?)
                .block(BlockId::number(block))
                .call()
                .await?;
            if used {
                bail!(
                    "the SLH-DSA key derived for validator {validator} is already used by another \
                     account, and the stake table never takes a used key again"
                );
            }
            Ok(false)
        },
    }
}

pub(crate) async fn churn_for_demo(config: &Config, params: ChurnParams) -> Result<()> {
    let ChurnParams {
        validator_start_index,
        num_validators,
        delegator_start_index,
        num_delegators,
        min_amount,
        max_amount,
        delay,
        concurrency,
    } = params;
    tracing::info!(
        "starting churn with {} validators and {} delegators (concurrency={})",
        num_validators,
        num_delegators,
        concurrency
    );

    let mnemonic = config.signer.mnemonic.clone().unwrap();
    let mut validator_addresses = Vec::new();
    for i in 0..num_validators {
        let signer = build_signer(mnemonic.clone(), validator_start_index + i as u32);
        validator_addresses.push(signer.address());
    }

    let grant_recipient = build_provider(
        mnemonic.clone(),
        config.signer.account_index.unwrap(),
        config.rpc_url.clone(),
        None,
    );

    let token_address =
        fetch_token_address(config.rpc_url.clone(), config.stake_table_address).await?;
    let fund_amount_esp = max_amount + parse_ether("100").unwrap();
    let fund_amount_eth = parse_ether("10").unwrap();

    let shared_client = RpcClient::new(Http::new(config.rpc_url.clone()), true);
    let funder_provider = ProviderBuilder::new()
        .wallet(grant_recipient.wallet().clone())
        .connect_client(shared_client.clone());

    // Build delegator info
    let delegators: Vec<_> = (0..num_delegators)
        .map(|i| {
            let delegator_index = delegator_start_index + i;
            generate_delegator_signer(delegator_index)
        })
        .collect();

    // Check funder has sufficient balance before creating any transactions
    let funder_address = grant_recipient.default_signer_address();
    let esp_required = fund_amount_esp * U256::from(delegators.len());
    // ETH required: fund each delegator + gas buffer (2x the funding amount)
    let eth_required = fund_amount_eth * U256::from(delegators.len()) * U256::from(2);

    let token_contract = EspToken::new(token_address, &funder_provider);
    let esp_balance = token_contract.balanceOf(funder_address).call().await?;

    tracing::info!(
        "Balance check: have {} ESP, need {} ESP for {} delegators",
        format_ether(esp_balance),
        format_ether(esp_required),
        delegators.len()
    );

    if esp_balance < esp_required {
        return Err(CreateTransactionsError::InsufficientEsp {
            have: format_ether(esp_balance),
            need: format_ether(esp_required),
            delegators: delegators.len(),
        }
        .into());
    }

    let eth_balance = funder_provider.get_balance(funder_address).await?;

    tracing::info!(
        "Balance check: have {} ETH, need {} ETH for {} delegators",
        format_ether(eth_balance),
        format_ether(eth_required),
        delegators.len()
    );

    if eth_balance < eth_required {
        return Err(CreateTransactionsError::InsufficientEth {
            have: format_ether(eth_balance),
            need: format_ether(eth_required),
            recipients: delegators.len(),
        }
        .into());
    }

    // Build tx_inputs for funding phase with backpressure
    let stake_table_address = config.stake_table_address;

    let mut tx_inputs: Vec<TxInput> = Vec::with_capacity(delegators.len() * 3);

    // FundEth for each delegator
    for d in &delegators {
        tx_inputs.push(TxInput {
            phase: TxPhase::FundEth,
            from: funder_address,
            to: d.address(),
            amount: fund_amount_eth,
            delegator_index: None,
        });
    }

    // FundEsp for each delegator
    for d in &delegators {
        tx_inputs.push(TxInput {
            phase: TxPhase::FundEsp,
            from: funder_address,
            to: d.address(),
            amount: fund_amount_esp,
            delegator_index: None,
        });
    }

    // Approve for each delegator
    for d in &delegators {
        tx_inputs.push(TxInput {
            phase: TxPhase::Approve,
            from: d.address(),
            to: stake_table_address,
            amount: fund_amount_esp,
            delegator_index: None,
        });
    }

    // Build wallets map
    let mut wallets: HashMap<Address, EthereumWallet> = HashMap::new();
    wallets.insert(funder_address, grant_recipient.wallet().clone());
    for d in &delegators {
        wallets.insert(d.address(), EthereumWallet::from(d.clone()));
    }

    tracing::info!(
        "funding {} delegators ({} transactions)",
        num_delegators,
        tx_inputs.len()
    );

    let signed_txs = sign_all_transactions(
        &funder_provider,
        &wallets,
        tx_inputs,
        concurrency,
        |input| match input.phase {
            TxPhase::FundEth => TransactionRequest::default()
                .with_to(input.to)
                .with_value(input.amount),
            TxPhase::FundEsp => {
                let call = EspToken::transferCall {
                    to: input.to,
                    value: input.amount,
                };
                TransactionRequest::default()
                    .with_to(token_address)
                    .with_call(&call)
            },
            TxPhase::Approve => {
                let call = EspToken::approveCall {
                    spender: stake_table_address,
                    value: input.amount,
                };
                TransactionRequest::default()
                    .with_to(token_address)
                    .with_call(&call)
            },
            TxPhase::Delegate | TxPhase::Undelegate => unreachable!(),
        },
    )
    .await?;

    let log = TxLog::new(signed_txs);
    execute_signed_tx_log(funder_provider, &log, concurrency, false).await?;

    let query_provider = ProviderBuilder::new().connect_client(shared_client.clone());
    let stake_table = StakeTableV3::new(config.stake_table_address, &query_provider);

    let mut rng = ChaCha20Rng::seed_from_u64(DELEGATOR_SEED);

    tracing::info!("starting continuous churn loop");
    loop {
        let delegator_index = delegator_start_index + rng.gen_range(0..num_delegators);
        let delegator_signer = generate_delegator_signer(delegator_index);
        let delegator_address = delegator_signer.address();

        let mut has_delegation = false;
        for validator in &validator_addresses {
            let delegation_amount = stake_table
                .delegations(*validator, delegator_address)
                .call()
                .await?;
            if !delegation_amount.is_zero() {
                has_delegation = true;
                tracing::info!(
                    "churn: undelegating delegator {} (index {}) from validator {}: {} ESP",
                    delegator_address,
                    delegator_index,
                    validator,
                    format_ether(delegation_amount)
                );

                let delegator_provider = ProviderBuilder::new()
                    .wallet(EthereumWallet::from(delegator_signer.clone()))
                    .connect_client(shared_client.clone());

                Transaction::Undelegate {
                    stake_table: config.stake_table_address,
                    validator: *validator,
                    amount: delegation_amount,
                }
                .send(&delegator_provider)
                .await?
                .assert_success()
                .await?;
                break;
            }
        }

        if !has_delegation {
            let validator = validator_addresses[rng.gen_range(0..validator_addresses.len())];
            let delegation_amount = if min_amount == max_amount {
                min_amount
            } else {
                let range = max_amount - min_amount;
                let random_offset = U256::from(rng.gen_range(0..=u128::MAX)) % range;
                min_amount + random_offset
            };

            tracing::info!(
                "churn: delegating delegator {} (index {}) to validator {}: {} ESP",
                delegator_address,
                delegator_index,
                validator,
                format_ether(delegation_amount)
            );

            let delegator_provider = ProviderBuilder::new()
                .wallet(EthereumWallet::from(delegator_signer))
                .connect_client(shared_client.clone());

            Transaction::Delegate {
                stake_table: config.stake_table_address,
                validator,
                amount: delegation_amount,
            }
            .send(&delegator_provider)
            .await?
            .assert_success()
            .await?;
        }

        tokio::time::sleep(delay).await;
    }
}

#[cfg(test)]
mod test {
    use alloy::providers::ext::AnvilApi as _;
    use espresso_types::v0_3::RegisteredValidator;
    use hotshot_types::signature_key::BLSPubKey;
    use pretty_assertions::assert_matches;
    use rand::rngs::StdRng;
    use tagged_base64::TaggedBase64;

    use super::*;
    use crate::{deploy::TestSystem, info::stake_table_info};

    #[test]
    fn demo_metadata_uris_placeholder_when_no_hosts() {
        assert_eq!(demo_metadata_uris(3, Some("milk"), &[]).unwrap(), None);
        assert_eq!(
            placeholder_metadata_uri().to_string(),
            "https://example.com/metadata"
        );
    }

    /// `ESPRESSO_DEMO_METADATA_HOSTS=` and trailing commas reach clap as blank entries, and must
    /// disable the feature rather than build `https://.milk.devnet.espresso.network/...` or trip
    /// the missing-network error.
    #[test]
    fn demo_metadata_uris_ignores_blank_hosts() {
        for hosts in [
            vec!["".to_string()],
            vec!["  ".to_string()],
            vec!["".to_string(), "".to_string()],
        ] {
            assert_eq!(demo_metadata_uris(2, None, &hosts).unwrap(), None);
        }

        let trailing_comma = ["query-1".to_string(), "".to_string()];
        let uris = demo_metadata_uris(1, Some("milk"), &trailing_comma)
            .unwrap()
            .unwrap();
        assert_eq!(
            uris,
            vec![
                "https://query-1.milk.devnet.espresso.network/v1/status/metrics"
                    .parse::<Url>()
                    .unwrap()
            ]
        );
    }

    #[test]
    fn demo_metadata_uris_builds_per_host_urls() {
        let hosts = ["query-1".to_string(), "query-2".to_string()];
        let uris = demo_metadata_uris(2, Some("milk"), &hosts)
            .unwrap()
            .unwrap();
        assert_eq!(
            uris.iter().map(|u| u.to_string()).collect::<Vec<_>>(),
            vec![
                "https://query-1.milk.devnet.espresso.network/v1/status/metrics",
                "https://query-2.milk.devnet.espresso.network/v1/status/metrics",
            ]
        );
    }

    #[test]
    fn demo_metadata_uris_uses_only_first_n_hosts() {
        let hosts = [
            "query-1".to_string(),
            "query-2".to_string(),
            "query-3".to_string(),
        ];
        let uris = demo_metadata_uris(2, Some("milk"), &hosts)
            .unwrap()
            .unwrap();
        assert_eq!(uris.len(), 2);
        assert_eq!(
            uris[1].to_string(),
            "https://query-2.milk.devnet.espresso.network/v1/status/metrics"
        );
    }

    #[test]
    fn demo_metadata_uris_requires_network_with_hosts() {
        let hosts = ["query-1".to_string()];
        let err = demo_metadata_uris(1, None, &hosts).unwrap_err();
        assert!(err.to_string().contains("metadata-network"));
    }

    #[test]
    fn demo_metadata_uris_requires_enough_hosts() {
        let hosts = ["query-1".to_string()];
        let err = demo_metadata_uris(3, Some("milk"), &hosts).unwrap_err();
        assert!(err.to_string().contains("not enough metadata hosts"));
    }

    /// A label containing URL syntax still parses, but as a different URI: `query-1/x` would put
    /// the domain in the path. Reject such labels instead of registering the wrong URI on-chain.
    #[test]
    fn demo_metadata_uris_rejects_url_syntax_in_labels() {
        for bad in ["query-1/x", "query-1:8080", "query@1", "query?x", "query#x"] {
            let hosts = [bad.to_string()];
            let err = demo_metadata_uris(1, Some("milk"), &hosts).unwrap_err();
            assert!(
                err.to_string().contains("invalid metadata host label"),
                "unexpected error for host {bad}: {err}"
            );
        }

        let hosts = ["query-1".to_string()];
        for bad_network in ["milk/x", "milk.devnet", ""] {
            let err = demo_metadata_uris(1, Some(bad_network), &hosts).unwrap_err();
            assert!(
                err.to_string().contains("invalid metadata network label"),
                "unexpected error for network {bad_network:?}: {err}"
            );
        }
    }

    /// Verify that the per-validator consensus keys in `.env` are exactly what `DEV_MNEMONIC` at
    /// mnemonic index `DEMO_VALIDATOR_START_INDEX + val_index` produces. Otherwise the demo would
    /// diverge depending on whether `ESPRESSO_NODE_KEY_MNEMONIC` is set: nodes (using individual
    /// `.env` keys) would have different consensus keys than the validator records registered
    /// on-chain by `staking-cli`.
    #[test]
    fn dev_mnemonic_matches_env_demo_keys() {
        for val_index in 0..5u64 {
            let mnemonic = Mnemonic::<English>::new_from_phrase(crate::DEV_MNEMONIC).unwrap();
            let keyset = KeySet::from_mnemonic(
                mnemonic,
                Some(u64::from(DEMO_VALIDATOR_START_INDEX) + val_index),
            )
            .unwrap();

            let env_bls = parse_bls_priv_key(
                &dotenv_require(&format!(
                    "ESPRESSO_DEMO_NODE_STAKING_PRIVATE_KEY_{val_index}"
                ))
                .unwrap(),
            )
            .unwrap();
            let env_state = parse_state_priv_key(
                &dotenv_require(&format!("ESPRESSO_DEMO_NODE_STATE_PRIVATE_KEY_{val_index}"))
                    .unwrap(),
            )
            .unwrap();
            let env_x25519 = parse_x25519_priv_key(
                &dotenv_require(&format!(
                    "ESPRESSO_DEMO_NODE_X25519_PRIVATE_KEY_{val_index}"
                ))
                .unwrap(),
            )
            .unwrap();
            let env_slh_dsa = SlhDsaPrivKey::try_from(
                &TaggedBase64::parse(
                    &dotenv_require(&format!(
                        "ESPRESSO_DEMO_NODE_SLH_DSA_PRIVATE_KEY_{val_index}"
                    ))
                    .unwrap(),
                )
                .unwrap(),
            )
            .unwrap();

            assert_eq!(
                keyset.staking, env_bls,
                "staking key mismatch at validator {val_index}"
            );
            assert_eq!(
                keyset.state, env_state,
                "state key mismatch at validator {val_index}"
            );
            assert_eq!(
                keyset.x25519, env_x25519,
                "x25519 key mismatch at validator {val_index}"
            );
            assert_eq!(
                keyset.slh_dsa,
                Some(env_slh_dsa),
                "SLH-DSA key mismatch at validator {val_index}"
            );
        }
    }

    async fn shared_setup(
        config: DelegationConfig,
    ) -> Result<(
        RegisteredValidator<BLSPubKey>,
        RegisteredValidator<BLSPubKey>,
    )> {
        let system = TestSystem::deploy().await?;

        let mut rng = StdRng::from_seed([42u8; 32]);
        let keys = vec![
            TestSystem::gen_keys(&mut rng),
            TestSystem::gen_keys(&mut rng),
        ];

        StakingTransactions::create(
            system.rpc_url.clone(),
            &system.provider,
            system.stake_table,
            keys,
            None,
            config,
        )
        .await?
        .apply_all()
        .await?;
        let l1_block_number = system.provider.get_block_number().await?;
        let st = stake_table_info(system.rpc_url, system.stake_table, l1_block_number).await?;

        // The stake table should have 2 validators
        assert_eq!(st.len(), 2);
        let val1 = st[0].clone();
        let val2 = st[1].clone();

        // The validators are not the same
        assert_ne!(val1.account, val2.account);

        Ok((val1, val2))
    }

    #[test_log::test(tokio::test)]
    async fn test_stake_for_demo_equal_amounts() -> Result<()> {
        let (val1, val2) = shared_setup(DelegationConfig::EqualAmounts).await?;

        // The total stake of the validator is equal to it's own delegation
        assert_eq!(val1.delegators.get(&val1.account), Some(&val1.stake));
        assert_eq!(val2.delegators.get(&val2.account), Some(&val2.stake));

        // The are no other delegators
        assert_eq!(val1.delegators.len(), 1);
        assert_eq!(val2.delegators.len(), 1);

        // The stake amounts are equal
        assert_eq!(val1.stake, val2.stake);

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn test_stake_for_demo_variable_amounts() -> Result<()> {
        let (val1, val2) = shared_setup(DelegationConfig::VariableAmounts).await?;

        // The total stake of the validator is equal to it's own delegation
        assert_eq!(val1.delegators.get(&val1.account), Some(&val1.stake));
        assert_eq!(val2.delegators.get(&val2.account), Some(&val2.stake));

        // The are no other delegators
        assert_eq!(val1.delegators.len(), 1);
        assert_eq!(val2.delegators.len(), 1);

        // The stake amounts are not equal
        assert_ne!(val1.stake, val2.stake);

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn test_stake_for_demo_multiple_delegators() -> Result<()> {
        let (val1, val2) = shared_setup(DelegationConfig::MultipleDelegators).await?;

        // The total stake of the validator is not equal to it's own delegation
        assert_ne!(val1.delegators.get(&val1.account), Some(&val1.stake));
        assert_ne!(val2.delegators.get(&val2.account), Some(&val2.stake));

        // The are other delegators
        assert!(val1.delegators.len() > 1);
        assert!(val2.delegators.len() > 1);

        // The stake amounts are not equal
        assert_ne!(val1.stake, val2.stake);

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn test_stake_for_demo_no_self_delegation() -> Result<()> {
        let (val1, val2) = shared_setup(DelegationConfig::NoSelfDelegation).await?;

        // The validators have no self delegation
        assert_eq!(val1.delegators.get(&val1.account), None);
        assert_eq!(val2.delegators.get(&val2.account), None);

        // The are other delegators
        assert!(val1.delegators.len() > 1);
        assert!(val2.delegators.len() > 1);

        // The stake amounts are not equal
        assert_ne!(val1.stake, val2.stake);

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn test_configurable_delegators_per_validator() -> Result<()> {
        let system = TestSystem::deploy().await?;

        let mut rng = StdRng::from_seed([42u8; 32]);
        let keys = vec![
            TestSystem::gen_keys(&mut rng),
            TestSystem::gen_keys(&mut rng),
        ];

        StakingTransactions::create(
            system.rpc_url.clone(),
            &system.provider,
            system.stake_table,
            keys,
            Some(10),
            DelegationConfig::MultipleDelegators,
        )
        .await?
        .apply_all()
        .await?;
        let l1_block_number = system.provider.get_block_number().await?;
        let st = stake_table_info(system.rpc_url, system.stake_table, l1_block_number).await?;

        assert_eq!(st.len(), 2);

        let val1 = &st[0];
        let val2 = &st[1];

        // Each validator should have exactly 10 additional delegators plus self-delegation
        assert_eq!(val1.delegators.len(), 11);
        assert_eq!(val2.delegators.len(), 11);

        Ok(())
    }

    enum Failure {
        Esp,
        Eth,
    }

    #[rstest::rstest]
    #[case::esp(Failure::Esp)]
    #[case::eth(Failure::Eth)]
    #[test_log::test(tokio::test)]
    async fn test_insufficient_balance(#[case] case: Failure) -> Result<()> {
        let system = TestSystem::deploy().await?;

        let drain_address = PrivateKeySigner::random().address();

        match case {
            Failure::Esp => {
                let balance = system
                    .balance(system.provider.default_signer_address())
                    .await?;
                system.transfer(drain_address, balance).await?;
            },
            Failure::Eth => {
                let eth_balance = system
                    .provider
                    .get_balance(system.provider.default_signer_address())
                    .await?;
                // keep a bit for estimateGas calls to succeed
                let drain_amount = eth_balance - parse_ether("1").unwrap();
                system.transfer_eth(drain_address, drain_amount).await?;
            },
        }

        let mut rng = StdRng::from_seed([42u8; 32]);
        let keys = vec![TestSystem::gen_keys(&mut rng)];

        let result = StakingTransactions::create(
            system.rpc_url.clone(),
            &system.provider,
            system.stake_table,
            keys,
            None,
            DelegationConfig::EqualAmounts,
        )
        .await;

        let err = result.expect_err("should fail with insufficient balance");
        match case {
            Failure::Esp => assert_matches!(err, CreateTransactionsError::InsufficientEsp { .. }),
            Failure::Eth => assert_matches!(err, CreateTransactionsError::InsufficientEth { .. }),
        };

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn test_delegation_below_minimum() -> Result<()> {
        let system = TestSystem::deploy_version(StakeTableContractVersion::V2).await?;

        // Set min delegate amount higher than the demo amounts (100-500 ESP range)
        let high_min = parse_ether("2000")?;
        system.set_min_delegate_amount(high_min).await?;

        let mut rng = StdRng::from_seed([42u8; 32]);
        let keys = vec![TestSystem::gen_keys(&mut rng)];

        // create() only prepares transactions, it doesn't send any, so returning
        // an error here guarantees no transactions were broadcast
        let result = StakingTransactions::create(
            system.rpc_url.clone(),
            &system.provider,
            system.stake_table,
            keys,
            None,
            DelegationConfig::EqualAmounts,
        )
        .await;

        assert_matches!(
            result,
            Err(CreateTransactionsError::DelegationBelowMinimum { .. })
        );

        Ok(())
    }

    #[rstest::rstest]
    #[case::equal_amounts(DelegationConfig::EqualAmounts)]
    #[case::variable_amounts(DelegationConfig::VariableAmounts)]
    #[case::multiple_delegators(DelegationConfig::MultipleDelegators)]
    #[case::no_self_delegation(DelegationConfig::NoSelfDelegation)]
    #[test_log::test(tokio::test)]
    async fn test_setup_with_slow_blocks(#[case] config: DelegationConfig) -> Result<()> {
        let system = TestSystem::deploy().await?;
        system.provider.anvil_set_auto_mine(false).await?;
        system.provider.anvil_set_interval_mining(1).await?;

        let mut rng = StdRng::from_seed([42u8; 32]);
        let keys = vec![
            TestSystem::gen_keys(&mut rng),
            TestSystem::gen_keys(&mut rng),
        ];

        StakingTransactions::create(
            system.rpc_url.clone(),
            &system.provider,
            system.stake_table,
            keys,
            None,
            config,
        )
        .await?
        .apply_all()
        .await?;
        let l1_block_number = system.provider.get_block_number().await?;
        let st = stake_table_info(system.rpc_url, system.stake_table, l1_block_number).await?;

        assert_eq!(st.len(), 2);
        assert!(st[0].stake > U256::ZERO);
        assert!(st[1].stake > U256::ZERO);

        if let DelegationConfig::NoSelfDelegation = config {
            assert!(!st[0].delegators.contains_key(&st[0].account));
            assert!(!st[1].delegators.contains_key(&st[1].account));
        }

        Ok(())
    }
}

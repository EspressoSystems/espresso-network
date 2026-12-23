use std::{
    any::type_name,
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt::Display,
    hash::Hash,
    mem,
    ops::Deref,
};

use alloy::primitives::U256;
use hotshot_contract_adapter::light_client::check_light_client_state_update_certificate;
use hotshot_types::{
    data::{EpochNumber, ViewNumber},
    epoch::EpochLength,
    epoch_membership::{EpochMembership, EpochMembershipCoordinator, ResidentEpochReadiness},
    message::UpgradeLock,
    simple_certificate::{
        Certificate1, Certificate2, SimpleCertificate, Threshold, TimeoutCertificate2,
        TimeoutCertificate3, UpgradeCertificate2, check_qc_state_cert_correspondence,
    },
    simple_vote::{
        HasEpoch, LockView, QuorumData2, TimeoutData2, TimeoutLock, Vote2Data, Voteable,
    },
    stake_table::StakeTableEntries,
    traits::{
        node_implementation::NodeType,
        signature_key::{SignatureKey, StakeTableEntryType},
    },
    vote::{Certificate, HasViewNumber},
};
use hotshot_utils::anytrace::{Result, Wrap, bail, ensure};
use tokio_util::task::JoinMap;
use tracing::{error, warn};

use crate::{
    helpers::ViewEpoch,
    message::{
        EpochChangeMessage, ReVoteMessage, Unchecked, Validated, certificate::EpochRootCertificate1,
    },
};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ValidCert<C> {
    cert: C,
    epoch: EpochNumber,
}

impl<C> ValidCert<C> {
    pub(crate) fn new(cert: C, epoch: EpochNumber) -> Self {
        Self { cert, epoch }
    }

    pub fn cert(&self) -> &C {
        &self.cert
    }

    pub fn epoch(&self) -> EpochNumber {
        self.epoch
    }

    pub fn into_cert(self) -> C {
        self.cert
    }

    pub fn map<D, F>(self, f: F) -> ValidCert<D>
    where
        F: FnOnce(C) -> D,
    {
        ValidCert {
            cert: f(self.cert),
            epoch: self.epoch,
        }
    }
}

impl<C> Deref for ValidCert<C> {
    type Target = C;

    fn deref(&self) -> &Self::Target {
        self.cert()
    }
}

impl<C: HasViewNumber> HasViewNumber for ValidCert<C> {
    fn view_number(&self) -> ViewNumber {
        self.cert.view_number()
    }
}

pub trait Verifiable<T: NodeType>: HasViewNumber + HasEpoch + Sized {
    /// Identifies the `Verifiable`, e.g. `ViewNumber` or `EpochNumber`.
    type Key: Copy + Ord + Hash + Display + Send + Sync + 'static;

    type Output: Send + 'static;

    fn key(&self) -> Option<Self::Key>;

    /// The epochs whose committees [`Self::check`] reads.
    ///
    /// The item waits until every one of them is known.
    fn epochs(&self) -> impl Iterator<Item = EpochNumber> {
        self.epoch().into_iter()
    }

    fn check(
        self,
        stake_table: &[<T::SignatureKey as SignatureKey>::StakeTableEntry],
        threshold: U256,
        epoch_length: EpochLength,
        upgrade_lock: &UpgradeLock<T>,
        memberships: &EpochMembershipCoordinator<T>,
    ) -> Result<Self::Output>;
}

impl<T, D, V> Verifiable<T> for SimpleCertificate<T, D, V>
where
    T: NodeType,
    D: Voteable<T> + HasEpoch + Meta + 'static,
    V: Threshold<T>,
    Self: Certificate<T, D> + Send + 'static,
{
    type Key = ViewEpoch;
    type Output = Self;

    fn key(&self) -> Option<ViewEpoch> {
        Some(ViewEpoch(self.view_number(), self.epoch()?))
    }

    fn check(
        self,
        stake_table: &[<T::SignatureKey as SignatureKey>::StakeTableEntry],
        threshold: U256,
        epoch_length: EpochLength,
        upgrade_lock: &UpgradeLock<T>,
        _: &EpochMembershipCoordinator<T>,
    ) -> Result<Self> {
        ensure! {
            self.data.consistent_with(self.view_number(), epoch_length),
            "certificate data is inconsistent"
        }
        if self.view_number() == ViewNumber::genesis() && D::UNSIGNED_AT_GENESIS_ALLOWED {
            return Ok(self);
        }
        verify_signatures(&self, stake_table, threshold, upgrade_lock)?;
        Ok(self)
    }
}

/// Meta information about vote data.
trait Meta {
    const UNSIGNED_AT_GENESIS_ALLOWED: bool = false;

    /// Whether the data is consistent, internally and with the certificate's view.
    ///
    /// Checked in `check`, so a certificate failing it is never recorded as
    /// verified and cannot retire its key for other senders. It runs before the
    /// genesis exemption, which therefore cannot skip it.
    fn consistent_with(&self, view: ViewNumber, epoch_length: EpochLength) -> bool;
}

impl<T: NodeType> Meta for QuorumData2<T> {
    // A `Cert1` at the genesis view may be unsigned, because the genesis QC is.
    // Every other certificate is formed from signed votes, at the genesis view
    // as at any other, so none of them gets this exception.
    const UNSIGNED_AT_GENESIS_ALLOWED: bool = true;

    fn consistent_with(&self, _: ViewNumber, epoch_length: EpochLength) -> bool {
        self.is_well_formed(epoch_length)
    }
}

impl<T: NodeType> Meta for Vote2Data<T> {
    fn consistent_with(&self, _: ViewNumber, epoch_length: EpochLength) -> bool {
        self.is_well_formed(epoch_length)
    }
}

impl Meta for TimeoutData2 {
    fn consistent_with(&self, view: ViewNumber, _: EpochLength) -> bool {
        self.view == view
    }
}

/// Verify a certificate's signatures, at the genesis view as at any other.
///
/// TODO: Almost a duplicate of `SimpleCertificate::is_valid_cert`.
pub(crate) fn verify_signatures<T, D, V>(
    cert: &SimpleCertificate<T, D, V>,
    stake_table: &[<T::SignatureKey as SignatureKey>::StakeTableEntry],
    threshold: U256,
    upgrade_lock: &UpgradeLock<T>,
) -> Result<()>
where
    T: NodeType,
    D: Voteable<T> + 'static,
    V: Threshold<T>,
    SimpleCertificate<T, D, V>: Certificate<T, D>,
{
    let Some(signatures) = cert.signatures.as_ref() else {
        bail!("certificate has no signatures");
    };
    let params = <T::SignatureKey as SignatureKey>::public_parameter(stake_table, threshold);
    let commit = cert.data_commitment(upgrade_lock)?;
    <T::SignatureKey as SignatureKey>::check(&params, commit.as_ref(), signatures).wrap()
}

/// Verify an upgrade certificate's signatures under `membership`, the
/// membership of the epoch the certificate binds.
///
/// A certificate of an upgrade that crosses the signing version must be dual:
/// its BLS aggregate and stake are checked against the epoch's stake table at
/// the upgrade threshold, and each SLH-DSA signature against the key registered
/// for its signer. Any other upgrade certificate is checked as
/// [`verify_signatures`] checks it, so a dual one fails.
pub(crate) fn verify_upgrade_certificate<T: NodeType>(
    cert: &UpgradeCertificate2<T>,
    membership: &EpochMembership<T>,
    upgrade_lock: &UpgradeLock<T>,
) -> Result<()> {
    let stake_table = StakeTableEntries::<T>::from_iter(membership.stake_table()).0;
    let threshold = membership.upgrade_threshold();
    if !cert.data.crosses_signing_version() {
        return verify_signatures(cert, &stake_table, threshold, upgrade_lock);
    }
    let Some(signatures) = cert.signatures.as_ref() else {
        bail!("certificate has no signatures");
    };
    let registered: Vec<_> = stake_table
        .iter()
        .map(|entry| membership.registered_slh_dsa_key(&entry.public_key()))
        .collect();
    let params = <T::SignatureKey as SignatureKey>::public_parameter(&stake_table, threshold);
    let commit = cert.data_commitment(upgrade_lock)?;
    <T::SignatureKey as SignatureKey>::check_dual(&params, &registered, commit.as_ref(), signatures)
        .wrap()
}

impl<T: NodeType> Verifiable<T> for EpochChangeMessage<T, Unchecked> {
    type Key = EpochNumber;
    type Output = EpochChangeMessage<T, Validated>;

    fn key(&self) -> Option<EpochNumber> {
        self.epoch()
    }

    fn check(
        self,
        stake_table: &[<T::SignatureKey as SignatureKey>::StakeTableEntry],
        threshold: U256,
        epoch_length: EpochLength,
        upgrade_lock: &UpgradeLock<T>,
        _: &EpochMembershipCoordinator<T>,
    ) -> Result<Self::Output> {
        self.well_formed(epoch_length).wrap()?;
        verify_signatures(&self.cert1, stake_table, threshold, upgrade_lock)?;
        verify_signatures(&self.cert2, stake_table, threshold, upgrade_lock)?;
        Ok(self.into_validated())
    }
}

impl<T: NodeType> Verifiable<T> for EpochRootCertificate1<T> {
    type Key = ViewEpoch;
    type Output = Self;

    fn key(&self) -> Option<ViewEpoch> {
        Some(ViewEpoch(self.view_number(), self.epoch()?))
    }

    /// The `Certificate1` as a relayed one is checked, and the state
    /// certificate as one a proposal carries is: it must be of the block the
    /// `Certificate1` certifies, at its view and of its epoch, and signed by
    /// a quorum of that epoch's state keys. The correspondence is checked
    /// first, so no other epoch's committee is read.
    fn check(
        self,
        stake_table: &[<T::SignatureKey as SignatureKey>::StakeTableEntry],
        threshold: U256,
        epoch_length: EpochLength,
        upgrade_lock: &UpgradeLock<T>,
        memberships: &EpochMembershipCoordinator<T>,
    ) -> Result<Self> {
        ensure! {
            check_qc_state_cert_correspondence(&self.cert1, &self.state_cert, epoch_length),
            "state certificate does not correspond to the certificate"
        }
        ensure! {
            self.cert1.data.is_well_formed(epoch_length),
            "certificate data is inconsistent"
        }
        verify_signatures(&self.cert1, stake_table, threshold, upgrade_lock)?;
        check_light_client_state_update_certificate(&self.state_cert, memberships, upgrade_lock)?;
        Ok(self)
    }
}

impl<T: NodeType> Verifiable<T> for TimeoutCertificate3<T> {
    type Key = ViewNumber;
    type Output = Self;

    fn key(&self) -> Option<ViewNumber> {
        Some(self.view_number())
    }

    /// Its own epoch, and its lock's if the lock is recent: the lock
    /// certificate is verified against that epoch's committee.
    fn epochs(&self) -> impl Iterator<Item = EpochNumber> {
        std::iter::once(self.epoch).chain(self.timeout_lock().verified_in())
    }

    fn check(
        self,
        stake_table: &[<T::SignatureKey as SignatureKey>::StakeTableEntry],
        threshold: U256,
        epoch_length: EpochLength,
        upgrade_lock: &UpgradeLock<T>,
        memberships: &EpochMembershipCoordinator<T>,
    ) -> Result<Self> {
        verify_timeout3(
            &self,
            stake_table,
            threshold,
            epoch_length,
            upgrade_lock,
            memberships,
        )?;
        Ok(self)
    }
}

impl<T: NodeType> Verifiable<T> for ReVoteMessage<T, Unchecked> {
    type Key = ViewNumber;
    type Output = ReVoteMessage<T, Validated>;

    fn key(&self) -> Option<ViewNumber> {
        Some(self.view_number())
    }

    /// Its own epoch, and the lock's of its timeout certificate if that lock
    /// is recent: the lock certificate is verified against that epoch's
    /// committee.
    fn epochs(&self) -> impl Iterator<Item = EpochNumber> {
        let lock = self
            .revote
            .timeout
            .as_ref()
            .and_then(|tc| tc.timeout_lock().verified_in());
        std::iter::once(self.revote.epoch).chain(lock)
    }

    fn check(
        self,
        stake_table: &[<T::SignatureKey as SignatureKey>::StakeTableEntry],
        threshold: U256,
        epoch_length: EpochLength,
        upgrade_lock: &UpgradeLock<T>,
        memberships: &EpochMembershipCoordinator<T>,
    ) -> Result<Self::Output> {
        let revote = &self.revote;
        ensure! {
            upgrade_lock.certificate_rule(revote.view),
            "re-vote request for view {} before the certificate rule", revote.view
        }
        revote.well_formed(epoch_length).wrap()?;
        let leader = memberships
            .membership_for_epoch(revote.epoch)
            .wrap()?
            .leader(revote.view)?;
        ensure! {
            self.signed_by(&leader),
            "re-vote request not signed by its leader"
        }
        verify_signatures(&revote.cert1, stake_table, threshold, upgrade_lock)?;
        if let Some(timeout) = &revote.timeout {
            verify_timeout3(
                timeout,
                stake_table,
                threshold,
                epoch_length,
                upgrade_lock,
                memberships,
            )?;
        }
        Ok(self.into_validated())
    }
}

/// Verify a lock-carrying timeout certificate: its groups against the
/// committee given, and its lock certificate against the committee of the
/// lock's own epoch.
pub(crate) fn verify_timeout3<T: NodeType>(
    tc: &TimeoutCertificate3<T>,
    stake_table: &[<T::SignatureKey as SignatureKey>::StakeTableEntry],
    threshold: U256,
    epoch_length: EpochLength,
    upgrade_lock: &UpgradeLock<T>,
    memberships: &EpochMembershipCoordinator<T>,
) -> Result<()> {
    ensure! {
        upgrade_lock.timeout_epoch_bound(tc.view_number()),
        "timeout certificate for view {} must not bind its epoch", tc.view_number()
    }
    tc.check_signatures(stake_table, threshold, upgrade_lock)?;
    let TimeoutLock::Recent(cert) = tc.timeout_lock() else {
        return Ok(());
    };
    ensure! {
        cert.data.is_well_formed(epoch_length),
        "timeout certificate lock is not well formed"
    }
    let epoch = LockView::of(cert).epoch;
    let membership = memberships.membership_for_epoch(epoch).wrap()?;
    let entries = StakeTableEntries::from_iter(membership.stake_table()).0;
    verify_signatures(cert, &entries, membership.success_threshold(), upgrade_lock)
}

/// Verifies certificates off the main coordinator thread.
///
/// The threshold-signature check is slow (> 1ms), so running it inline would
/// stall the consensus loop. Each item's check runs in a `spawn_blocking`
/// task; `next()` yields only those that pass. An item whose epoch
/// membership isn't known yet is held in `pending_membership` and retried on
/// [`Self::retry_pending`].
///
/// Items are deduplicated per ([`Verifiable::Key`], sender) and verified one
/// at a time per key, trying the next sender's item if one proves invalid; a
/// faulty sender can neither shadow a key nor hold more than one slot per
/// key. Since intake bounds the key space, memory is bounded by (admissible
/// keys * committee size).
pub struct CertVerifier<T: NodeType, C: Verifiable<T>> {
    tasks: JoinMap<C::Key, Option<ValidCert<C::Output>>>,
    pending_task: BTreeMap<C::Key, HashMap<T::SignatureKey, C>>,
    pending_membership: BTreeMap<C::Key, HashMap<T::SignatureKey, C>>,
    completed: BTreeSet<C::Key>,
    lower_bound: Option<C::Key>,
    membership: EpochMembershipCoordinator<T>,
    upgrade_lock: UpgradeLock<T>,
    invalid_certs: u64,
}

impl<T: NodeType, C: Verifiable<T> + Send + 'static> CertVerifier<T, C> {
    pub fn new(membership: EpochMembershipCoordinator<T>, upgrade_lock: UpgradeLock<T>) -> Self {
        Self {
            tasks: JoinMap::new(),
            pending_task: BTreeMap::new(),
            pending_membership: BTreeMap::new(),
            completed: BTreeSet::new(),
            lower_bound: None,
            membership,
            upgrade_lock,
            invalid_certs: 0,
        }
    }

    /// Submit an item received from the network for verification. If the
    /// epoch's membership isn't ready the item is held and its epoch returned
    /// so the caller can drive that epoch's catchup. Duplicates are dropped.
    pub fn verify(&mut self, sender: T::SignatureKey, cert: C) -> Option<EpochNumber> {
        let Some(key) = cert.key() else {
            warn!(cert = type_name::<C>(), "certificate has no key");
            return None;
        };

        let Some(epoch) = cert.epoch() else {
            warn!(%key, cert = type_name::<C>(), "certificate has no epoch number");
            return None;
        };

        if self.is_stale(key) || self.completed.contains(&key) {
            return None;
        }

        if let Some(senders) = self.pending_task.get(&key)
            && senders.contains_key(&sender)
        {
            return None;
        }

        if let Some(senders) = self.pending_membership.get(&key)
            && senders.contains_key(&sender)
        {
            return None;
        }

        if self.tasks.contains_key(&key) {
            self.pending_task
                .entry(key)
                .or_default()
                .insert(sender, cert);
            return None;
        }

        let Ok(membership) = self.membership.membership_for_epoch(epoch) else {
            self.pending_membership
                .entry(key)
                .or_default()
                .insert(sender, cert);
            return Some(epoch);
        };
        let missing = cert
            .epochs()
            .find(|epoch| self.membership.membership_for_epoch(*epoch).is_err());
        if let Some(missing) = missing {
            self.pending_membership
                .entry(key)
                .or_default()
                .insert(sender, cert);
            return Some(missing);
        }

        let lock = self.upgrade_lock.clone();
        let epoch_length = self.membership.epoch_length();
        let memberships = self.membership.clone();

        self.tasks.spawn_blocking(key, move || {
            let entries = StakeTableEntries::from_iter(membership.stake_table()).0;
            let threshold = membership.success_threshold();
            match cert.check(&entries, threshold, epoch_length, &lock, &memberships) {
                Ok(valid) => Some(ValidCert::new(valid, epoch)),
                Err(err) => {
                    warn!(%key, %epoch, %err, cert = type_name::<C>(), "invalid certificate");
                    None
                },
            }
        });

        None
    }

    /// Record that this key's item was completed by other means.
    ///
    /// This can happen locally from votes for example.
    pub fn mark_completed(&mut self, key: C::Key) {
        if self.is_stale(key) {
            return;
        }
        self.completed.insert(key);
        self.pending_task.remove(&key);
        self.pending_membership.remove(&key);
        self.tasks.abort(&key);
    }

    /// Re-attempt any items deferred because their epoch stake table wasn't
    /// available. Called when new epoch data arrives. Returns the epochs
    /// whose stake table is still missing so the caller can keep driving their
    /// catchup.
    pub fn retry_pending(&mut self) -> Vec<EpochNumber> {
        mem::take(&mut self.pending_membership)
            .into_values()
            .flatten()
            .filter_map(|(sender, cert)| self.verify(sender, cert))
            .collect()
    }

    /// Whether an item of `key` is being checked or waits to be: behind
    /// another sender's, or for the stake table of its epoch.
    pub fn is_pending(&self, key: C::Key) -> bool {
        self.tasks.contains_key(&key)
            || self.pending_task.contains_key(&key)
            || self.pending_membership.contains_key(&key)
    }

    /// Whether the items of `key` all wait for a stake table that is still
    /// not loaded: none is being checked, and another one would wait as well.
    ///
    /// An item is tried again only on [`Self::retry_pending`], so it can
    /// still be held after its stake table has been loaded. The key awaits
    /// none then: another item of it would be checked when it comes.
    pub fn awaits_stake_table(&self, key: C::Key) -> bool {
        !self.tasks.contains_key(&key)
            && !self.pending_task.contains_key(&key)
            && self
                .pending_membership
                .get(&key)
                .is_some_and(|items| items.values().all(|item| self.lacks_stake_table(item)))
    }

    pub async fn next(&mut self) -> Option<ValidCert<C::Output>> {
        loop {
            match self.tasks.join_next().await? {
                (key, Ok(Some(cert))) => {
                    if !self.is_stale(key) {
                        self.completed.insert(key);
                        self.pending_task.remove(&key);
                        self.pending_membership.remove(&key);
                        return Some(cert);
                    }
                },
                (key, Ok(None)) => {
                    self.invalid_certs += 1;
                    if !self.is_stale(key)
                        && let Some((sender, cert)) = self.next_pending_sender(key)
                    {
                        self.verify(sender, cert);
                    }
                },
                (key, Err(err)) => {
                    if err.is_panic() {
                        error!(%key, %err, cert = type_name::<C>(), "cert verification task panic");
                    }
                    if !self.is_stale(key)
                        && let Some((sender, cert)) = self.next_pending_sender(key)
                    {
                        self.verify(sender, cert);
                    }
                },
            }
        }
    }

    pub fn gc(&mut self, key: C::Key) {
        self.completed = self.completed.split_off(&key);
        self.pending_task = self.pending_task.split_off(&key);
        self.pending_membership = self.pending_membership.split_off(&key);
        self.lower_bound = Some(key);
        self.tasks.abort_matching(|k| *k < key);
    }

    pub fn num_invalid_certs(&self) -> u64 {
        self.invalid_certs
    }

    fn next_pending_sender(&mut self, k: C::Key) -> Option<(T::SignatureKey, C)> {
        let map = self.pending_task.get_mut(&k)?;
        let sender = map.keys().next().cloned()?;
        let cert = map.remove(&sender)?;
        if map.is_empty() {
            self.pending_task.remove(&k);
        }
        Some((sender, cert))
    }

    /// Whether a stake table `item` is checked against is not loaded. Unlike
    /// [`EpochMembershipCoordinator::membership_for_epoch`], which
    /// [`Self::verify`] decides by, asking this starts no catchup.
    fn lacks_stake_table(&self, item: &C) -> bool {
        item.epoch().into_iter().chain(item.epochs()).any(|epoch| {
            self.membership.resident_readiness(epoch) != ResidentEpochReadiness::Leader
        })
    }

    fn is_stale(&self, key: C::Key) -> bool {
        self.lower_bound.is_some_and(|lb| key < lb)
    }
}

/// What a completed certificate retires: its view, or its view and epoch.
#[derive(Clone, Copy, Debug)]
pub enum Completion {
    PerView,
    PerViewAndEpoch,
}

/// What a [`CertBySenderVerifier`] retires, tracks in flight and parks by: a
/// certificate's view, plus its epoch where the [`Completion`] binds it.
type CompletionKey = (ViewNumber, EpochNumber);

/// What a verification task reports: its key, and the certificate if it held.
type VerifyOutcome<O> = (CompletionKey, Option<ValidCert<O>>);

/// Verifies certificates off the main coordinator thread.
///
/// Unlike [`CertVerifier`], these certificates are keyed by sender key
/// instead of view/epoch, helping a lagging node jump to the frontier. A
/// sender's submission is dropped while its previous one is still being
/// verified, and only one verification runs per [`CompletionKey`]: copies of
/// an in-flight certificate from other senders are parked and tried in turn
/// only if the in-flight one proves invalid.
///
/// Memory is bounded by the committee, not by the view space. A copy is only
/// parked while its key is in flight (`parked.keys() ⊆ in_flight.keys()`)
/// and `in_flight` holds at most one key per sender, so at most
/// `committee_size` keys are parked at once, each holding at most
/// `committee_size` copies. A single peer occupies its own in-flight slot
/// plus at most one parked slot per other in-flight key. The subset
/// relation holds because every path that removes an `in_flight` entry also
/// clears or re-fills the key's `parked` entry: the three arms of
/// [`Self::next`], [`Self::mark_completed`] and [`Self::gc`].
pub struct CertBySenderVerifier<T: NodeType, C: Verifiable<T>> {
    tasks: JoinMap<T::SignatureKey, VerifyOutcome<C::Output>>,
    /// The sender whose copy is being verified, per key. A sender has at
    /// most one entry at a time, since [`Self::verify`] drops its submissions
    /// while it has a task; the `Err` arm of [`Self::next`] relies on that to
    /// find a panicked task's key.
    in_flight: BTreeMap<CompletionKey, T::SignatureKey>,
    /// Copies of an in-flight certificate from other senders, waiting on it.
    parked: BTreeMap<CompletionKey, HashMap<T::SignatureKey, C>>,
    pending: HashMap<T::SignatureKey, C>,
    completed: BTreeSet<CompletionKey>,
    completion: Completion,
    lower_bound: ViewNumber,
    membership: EpochMembershipCoordinator<T>,
    upgrade_lock: UpgradeLock<T>,
    invalid_certs: u64,
}

impl<T: NodeType, C: Verifiable<T> + Send + 'static> CertBySenderVerifier<T, C>
where
    C::Output: HasViewNumber,
{
    pub fn new(
        membership: EpochMembershipCoordinator<T>,
        upgrade_lock: UpgradeLock<T>,
        completion: Completion,
    ) -> Self {
        Self {
            tasks: JoinMap::new(),
            in_flight: BTreeMap::new(),
            parked: BTreeMap::new(),
            pending: HashMap::new(),
            completed: BTreeSet::new(),
            completion,
            lower_bound: ViewNumber::genesis(),
            membership,
            upgrade_lock,
            invalid_certs: 0,
        }
    }

    /// Submit an item received from `sender` for verification.
    ///
    /// Dropped if the sender's previous submission is still being verified;
    /// parked if the same certificate is already being verified for another
    /// sender. If the epoch's membership isn't ready the item is held and its
    /// epoch returned so the caller can drive that epoch's catchup.
    pub fn verify(&mut self, sender: T::SignatureKey, cert: C) -> Option<EpochNumber> {
        let view = cert.view_number();

        if view < self.lower_bound {
            return None;
        }

        let Some(epoch) = cert.epoch() else {
            warn!(%view, cert = type_name::<C>(), "received certificate has no epoch number");
            return None;
        };

        let key = self.completion_key(view, epoch);
        if self.completed.contains(&key) {
            return None;
        }

        if let Some(in_flight_sender) = self.in_flight.get(&key) {
            if *in_flight_sender != sender {
                self.parked.entry(key).or_default().insert(sender, cert);
            }
            return None;
        }

        if self.tasks.contains_key(&sender) {
            return None;
        }

        let Ok(membership) = self.membership.membership_for_epoch(epoch) else {
            self.pending.insert(sender, cert);
            return Some(epoch);
        };
        let missing = cert
            .epochs()
            .find(|epoch| self.membership.membership_for_epoch(*epoch).is_err());
        if let Some(missing) = missing {
            self.pending.insert(sender, cert);
            return Some(missing);
        }

        let lock = self.upgrade_lock.clone();
        let epoch_length = self.membership.epoch_length();
        let memberships = self.membership.clone();

        self.in_flight.insert(key, sender.clone());
        self.tasks.spawn_blocking(sender, move || {
            let entries = StakeTableEntries::from_iter(membership.stake_table()).0;
            let threshold = membership.success_threshold();
            match cert.check(&entries, threshold, epoch_length, &lock, &memberships) {
                Ok(valid) => (key, Some(ValidCert::new(valid, epoch))),
                Err(err) => {
                    warn!(%view, %epoch, %err, cert = type_name::<C>(), "invalid certificate");
                    (key, None)
                },
            }
        });

        None
    }

    /// Record that this view's item was completed by other means, in `epoch`.
    ///
    /// This can happen locally from votes for example.
    pub fn mark_completed(&mut self, view: ViewNumber, epoch: EpochNumber) {
        if view < self.lower_bound {
            return;
        }
        let key = self.completion_key(view, epoch);
        self.completed.insert(key);
        let and_epoch = matches!(self.completion, Completion::PerViewAndEpoch);
        self.pending
            .retain(|_, c| c.view_number() != view || (and_epoch && c.epoch() != Some(epoch)));
        self.parked.remove(&key);
        if let Some(sender) = self.in_flight.remove(&key) {
            self.tasks.abort(&sender);
        }
    }

    /// Re-attempt any items deferred because their epoch stake table wasn't
    /// available. Returns the epochs whose stake table is still missing so
    /// the caller can keep driving their catchup.
    pub fn retry_pending(&mut self) -> Vec<EpochNumber> {
        mem::take(&mut self.pending)
            .into_iter()
            .filter_map(|(sender, cert)| self.verify(sender, cert))
            .collect()
    }

    pub async fn next(&mut self) -> Option<ValidCert<C::Output>> {
        loop {
            match self.tasks.join_next().await? {
                (_, Ok((key, Some(cert)))) => {
                    self.in_flight.remove(&key);
                    self.parked.remove(&key);
                    let (view, _) = key;
                    if view >= self.lower_bound && self.completed.insert(key) {
                        return Some(cert);
                    }
                },
                (_, Ok((key, None))) => {
                    self.invalid_certs += 1;
                    self.in_flight.remove(&key);
                    self.promote_parked(key);
                },
                (sender, Err(err)) => {
                    // `mark_completed` and `gc` abort a task only after
                    // removing its `in_flight` entry, so a cancellation
                    // leaves nothing to promote.
                    if err.is_cancelled() {
                        continue;
                    }
                    if err.is_panic() {
                        error!(?sender, %err, cert = type_name::<C>(), "cert verification task panic");
                    }
                    // Don't strand parked copies of the panicked sender's key.
                    let key = self
                        .in_flight
                        .iter()
                        .find_map(|(key, s)| (*s == sender).then_some(*key));
                    if let Some(key) = key {
                        self.in_flight.remove(&key);
                        self.promote_parked(key);
                    }
                },
            }
        }
    }

    pub fn gc(&mut self, view: ViewNumber) {
        let floor = (view, EpochNumber::new(0));
        self.completed = self.completed.split_off(&floor);
        self.parked = self.parked.split_off(&floor);
        self.pending.retain(|_, c| c.view_number() >= view);
        let live = self.in_flight.split_off(&floor);
        for sender in self.in_flight.values() {
            self.tasks.abort(sender);
        }
        self.in_flight = live;
        self.lower_bound = view;
    }

    /// What a completed item is remembered by.
    fn completion_key(&self, view: ViewNumber, epoch: EpochNumber) -> CompletionKey {
        match self.completion {
            Completion::PerView => (view, EpochNumber::new(0)),
            Completion::PerViewAndEpoch => (view, epoch),
        }
    }

    pub fn num_invalid_certs(&self) -> u64 {
        self.invalid_certs
    }

    /// Try `key`'s parked copies, in random order, until one spawns.
    ///
    /// The order is random so that a Byzantine sender whose copies always
    /// prove invalid can't be first in line every time and delay the honest
    /// copies behind it. A copy whose sender is now busy on another key is
    /// dropped rather than re-parked, and a copy deferred for a missing stake
    /// table lands in `pending` without its epoch being requested here: the
    /// table was available when the in-flight copy spawned, so
    /// [`Self::retry_pending`] recovers it. Either way the key stays
    /// incomplete and the next rebroadcast spawns afresh.
    fn promote_parked(&mut self, key: CompletionKey) {
        let (view, _) = key;
        if view < self.lower_bound || self.completed.contains(&key) {
            self.parked.remove(&key);
            return;
        }
        while let Some((sender, cert)) = self.next_parked_sender(key) {
            self.verify(sender, cert);
            if self.in_flight.contains_key(&key) {
                return;
            }
        }
    }

    fn next_parked_sender(&mut self, key: CompletionKey) -> Option<(T::SignatureKey, C)> {
        use rand::seq::IteratorRandom;

        let map = self.parked.get_mut(&key)?;
        let sender = map.keys().choose(&mut rand::thread_rng()).cloned()?;
        let cert = map.remove(&sender)?;
        if map.is_empty() {
            self.parked.remove(&key);
        }
        Some((sender, cert))
    }
}

/// The coordinator's network-certificate verifiers, one per certificate type.
pub struct CertVerifiers<T: NodeType> {
    pub cert1: CertVerifier<T, Certificate1<T>>,
    pub cert2: CertVerifier<T, Certificate2<T>>,
    /// Fetched `Certificate1`s of epoch roots, with their state certificates.
    pub epoch_root: CertVerifier<T, EpochRootCertificate1<T>>,
    pub timeout: CertBySenderVerifier<T, TimeoutCertificate2<T>>,
    pub timeout3: CertBySenderVerifier<T, TimeoutCertificate3<T>>,
    pub advance: CertBySenderVerifier<T, Certificate1<T>>,
    pub epoch_change: CertVerifier<T, EpochChangeMessage<T, Unchecked>>,
    pub revote: CertVerifier<T, ReVoteMessage<T, Unchecked>>,
}

impl<T: NodeType> CertVerifiers<T> {
    pub fn new(membership: EpochMembershipCoordinator<T>, upgrade_lock: UpgradeLock<T>) -> Self {
        Self {
            cert1: CertVerifier::new(membership.clone(), upgrade_lock.clone()),
            cert2: CertVerifier::new(membership.clone(), upgrade_lock.clone()),
            epoch_root: CertVerifier::new(membership.clone(), upgrade_lock.clone()),
            timeout: CertBySenderVerifier::new(
                membership.clone(),
                upgrade_lock.clone(),
                Completion::PerView,
            ),
            timeout3: CertBySenderVerifier::new(
                membership.clone(),
                upgrade_lock.clone(),
                Completion::PerViewAndEpoch,
            ),
            advance: CertBySenderVerifier::new(
                membership.clone(),
                upgrade_lock.clone(),
                Completion::PerViewAndEpoch,
            ),
            epoch_change: CertVerifier::new(membership.clone(), upgrade_lock.clone()),
            revote: CertVerifier::new(membership, upgrade_lock),
        }
    }

    pub fn retry_pending<F>(&mut self, mut request: F)
    where
        F: FnMut(EpochNumber),
    {
        for epoch in self.cert1.retry_pending() {
            request(epoch);
        }
        for epoch in self.cert2.retry_pending() {
            request(epoch);
        }
        for epoch in self.epoch_root.retry_pending() {
            request(epoch);
        }
        for epoch in self.timeout.retry_pending() {
            request(epoch);
        }
        for epoch in self.timeout3.retry_pending() {
            request(epoch);
        }
        for epoch in self.advance.retry_pending() {
            request(epoch);
        }
        for epoch in self.epoch_change.retry_pending() {
            request(epoch);
        }
        for epoch in self.revote.retry_pending() {
            request(epoch);
        }
    }

    pub fn gc(&mut self, view: ViewNumber, epoch: EpochNumber) {
        self.cert1.gc(ViewEpoch::start(view));
        self.cert2.gc(ViewEpoch::start(view));
        self.epoch_root.gc(ViewEpoch::start(view));
        self.timeout.gc(view);
        self.timeout3.gc(view);
        self.advance.gc(view);
        self.epoch_change.gc(epoch);
        self.revote.gc(view);
    }

    pub fn num_invalid_certs(&self) -> u64 {
        self.cert1
            .num_invalid_certs()
            .saturating_add(self.cert2.num_invalid_certs())
            .saturating_add(self.epoch_root.num_invalid_certs())
            .saturating_add(self.timeout.num_invalid_certs())
            .saturating_add(self.timeout3.num_invalid_certs())
            .saturating_add(self.advance.num_invalid_certs())
            .saturating_add(self.epoch_change.num_invalid_certs())
            .saturating_add(self.revote.num_invalid_certs())
    }
}

#[cfg(test)]
mod tests {
    use std::marker::PhantomData;

    use committable::Committable;
    use hotshot_example_types::{block_types::TestBlockHeader, node_types::TestTypes};
    use hotshot_types::{
        data::{EpochNumber, ViewNumber},
        signature_key::BLSPubKey,
        simple_certificate::{TimeoutCertificate2, TimeoutCertificate3, TimeoutEvidence},
        simple_vote::TimeoutData2,
        traits::signature_key::SignatureKey as _,
        vote::HasViewNumber,
    };

    use super::{CertBySenderVerifier, CertVerifier, Completion, CompletionKey, ValidCert};
    use crate::{
        helpers::{ViewEpoch, test_timeout_epoch_lock, test_upgrade_lock},
        message::certificate::EpochRootCertificate1,
        tests::common::utils::{
            TEST_DRB_RESULT, TestData, build_cert1, build_state_cert_for_test, build_timeout_cert,
            build_timeout_cert3_with_lock, mock_membership,
        },
    };

    fn sender(i: u64) -> BLSPubKey {
        BLSPubKey::generated_from_seed_indexed([0u8; 32], i).0
    }

    /// A verifier for the form that does not bind the epoch, as the tests
    /// running under [`test_upgrade_lock`] need.
    fn verifier() -> CertBySenderVerifier<TestTypes, TimeoutCertificate2<TestTypes>> {
        CertBySenderVerifier::new(mock_membership(), test_upgrade_lock(), Completion::PerView)
    }

    fn verifier3() -> CertBySenderVerifier<TestTypes, TimeoutCertificate3<TestTypes>> {
        CertBySenderVerifier::new(
            mock_membership(),
            test_timeout_epoch_lock(),
            Completion::PerViewAndEpoch,
        )
    }

    /// What [`verifier`] retires and parks `view` by.
    fn per_view(view: u64) -> CompletionKey {
        (ViewNumber::new(view), EpochNumber::new(0))
    }

    fn valid_tc(view: u64) -> TimeoutCertificate2<TestTypes> {
        let epoch = EpochNumber::genesis();
        let membership = mock_membership().membership_for_epoch(epoch).unwrap();
        let (_, priv_key) = BLSPubKey::generated_from_seed_indexed([0u8; 32], 0);
        match build_timeout_cert(ViewNumber::new(view), epoch, &membership, &priv_key) {
            TimeoutEvidence::V2(tc) => tc,
            TimeoutEvidence::V3(_) => unreachable!("build_timeout_cert forms the unbound form"),
        }
    }

    /// A certificate whose aggregate signature doesn't match its data.
    fn invalid_tc(view: u64) -> TimeoutCertificate2<TestTypes> {
        let mut tc = valid_tc(view);
        tc.signatures = valid_tc(view + 1).signatures;
        tc
    }

    /// An unsigned certificate, which verification is bound to reject: what is
    /// under test is whether it is examined at all.
    fn junk_tc(view: ViewNumber, epoch: EpochNumber) -> TimeoutCertificate2<TestTypes> {
        let data = TimeoutData2 {
            view,
            epoch: Some(epoch),
        };
        TimeoutCertificate2::new(data.clone(), data.commit(), view, None, PhantomData)
    }

    fn junk_tc3(view: ViewNumber, epoch: EpochNumber) -> TimeoutCertificate3<TestTypes> {
        // Signed by a quorum, but over another view than the one it is for.
        let membership = mock_membership().membership_for_epoch(epoch).unwrap();
        let mut cert = build_timeout_cert3_with_lock(view + 1, epoch, None, &membership);
        cert.view_number = view;
        cert
    }

    /// Certificates of two epochs at one view are both verified: the outgoing
    /// committee may certify a re-vote at a view the incoming one certifies
    /// as well.
    #[tokio::test]
    async fn certificates_of_two_epochs_at_one_view_are_both_verified() {
        let coordinator = mock_membership();
        let mut verifier = super::CertVerifier::<TestTypes, super::Certificate1<TestTypes>>::new(
            coordinator.clone(),
            test_upgrade_lock(),
        );
        let view = ViewNumber::new(12);
        let (pk, sk) = BLSPubKey::generated_from_seed_indexed([0u8; 32], 0);
        let cert = |epoch: u64, block: u64| {
            let epoch = EpochNumber::new(epoch);
            let membership = coordinator.membership_for_epoch(epoch).unwrap();
            let leaf = committable::RawCommitmentBuilder::new("leaf")
                .u64(block)
                .finalize();
            build_cert1(leaf, epoch, block, &membership, view, &sk)
        };
        let (older, newer) = (cert(1, 10), cert(2, 11));
        assert!(verifier.verify(pk, older.clone()).is_none());
        assert_eq!(verifier.next().await.map(|c| c.into_cert()), Some(older));
        assert!(verifier.verify(pk, newer.clone()).is_none());
        assert_eq!(verifier.next().await.map(|c| c.into_cert()), Some(newer));
    }

    /// A certificate whose lock is of an epoch whose committee is not known yet
    /// waits until it is, as one of an unknown epoch of its own does, and is
    /// then verified.
    #[tokio::test]
    async fn certificate_with_a_lock_of_an_unknown_epoch_waits() {
        let (lock_epoch, epoch) = (EpochNumber::new(3), EpochNumber::new(4));
        let known = mock_membership();
        for e in [lock_epoch, epoch] {
            known.membership().register_epoch(e, TEST_DRB_RESULT);
        }
        let lock_membership = known.membership_for_epoch(lock_epoch).unwrap();
        let membership = known.membership_for_epoch(epoch).unwrap();
        let (_, sk) = BLSPubKey::generated_from_seed_indexed([0u8; 32], 0);
        let leaf = committable::RawCommitmentBuilder::new("leaf")
            .u64(29)
            .finalize();
        let lock = build_cert1(
            leaf,
            lock_epoch,
            29,
            &lock_membership,
            ViewNumber::new(30),
            &sk,
        );
        let tc = build_timeout_cert3_with_lock(ViewNumber::new(31), epoch, Some(lock), &membership);

        let coordinator = mock_membership();
        coordinator
            .membership()
            .register_epoch(epoch, TEST_DRB_RESULT);
        assert!(
            coordinator.membership_for_epoch(epoch).is_ok()
                && coordinator.membership_for_epoch(lock_epoch).is_err(),
            "setup: the certificate's committee is known, the lock's is not"
        );
        let mut verifier = CertBySenderVerifier::<TestTypes, TimeoutCertificate3<TestTypes>>::new(
            coordinator.clone(),
            test_timeout_epoch_lock(),
            Completion::PerViewAndEpoch,
        );
        assert_eq!(verifier.verify(sender(1), tc.clone()), Some(lock_epoch));
        assert!(verifier.tasks.is_empty(), "nothing is checked yet");

        coordinator
            .membership()
            .register_epoch(lock_epoch, TEST_DRB_RESULT);
        assert!(verifier.retry_pending().is_empty());
        let valid = verifier
            .next()
            .await
            .expect("verified once the lock's committee is known");
        assert_eq!(valid.into_cert(), tc);
    }

    /// A certificate is pending while it waits for the stake table of its
    /// epoch and while it is checked, and no longer once it is verified or
    /// rejected.
    #[tokio::test]
    async fn a_certificate_is_pending_until_verified_or_rejected() {
        let epoch = EpochNumber::new(3);
        let known = mock_membership();
        known.membership().register_epoch(epoch, TEST_DRB_RESULT);
        let membership = known.membership_for_epoch(epoch).unwrap();
        let (pk, sk) = BLSPubKey::generated_from_seed_indexed([0u8; 32], 0);
        let cert = |block: u64| {
            let leaf = committable::RawCommitmentBuilder::new("leaf")
                .u64(block)
                .finalize();
            build_cert1(leaf, epoch, block, &membership, ViewNumber::new(block), &sk)
        };
        let (valid, mut invalid) = (cert(21), cert(22));
        invalid.signatures = cert(23).signatures;
        let key = |cert: &super::Certificate1<TestTypes>| ViewEpoch(cert.view_number(), epoch);

        let coordinator = mock_membership();
        let mut verifier = super::CertVerifier::<TestTypes, super::Certificate1<TestTypes>>::new(
            coordinator.clone(),
            test_upgrade_lock(),
        );
        assert_eq!(verifier.verify(pk, valid.clone()), Some(epoch));
        assert_eq!(verifier.verify(pk, invalid.clone()), Some(epoch));
        let both_pending = |verifier: &super::CertVerifier<_, _>| {
            verifier.is_pending(key(&valid)) && verifier.is_pending(key(&invalid))
        };
        assert!(both_pending(&verifier), "waiting for the stake table");

        coordinator
            .membership()
            .register_epoch(epoch, TEST_DRB_RESULT);
        assert!(verifier.retry_pending().is_empty());
        assert!(both_pending(&verifier), "being checked");

        let verified = verifier.next().await.map(|cert| cert.into_cert());
        assert_eq!(verified.as_ref(), Some(&valid));
        assert!(!verifier.is_pending(key(&valid)), "verified");
        assert!(verifier.next().await.is_none());
        assert!(!verifier.is_pending(key(&invalid)), "rejected");
        assert_eq!(verifier.num_invalid_certs(), 1);
    }

    /// A certificate awaits its stake table until that is loaded, not until
    /// the certificate is tried again: from then on another copy is checked
    /// when it comes.
    #[tokio::test]
    async fn a_certificate_awaits_its_stake_table_until_it_is_loaded() {
        let epoch = EpochNumber::new(3);
        let known = mock_membership();
        known.membership().register_epoch(epoch, TEST_DRB_RESULT);
        let membership = known.membership_for_epoch(epoch).unwrap();
        let (pk, sk) = BLSPubKey::generated_from_seed_indexed([0u8; 32], 0);
        let view = ViewNumber::new(21);
        let leaf = committable::RawCommitmentBuilder::new("leaf")
            .u64(21)
            .finalize();
        let cert = build_cert1(leaf, epoch, 21, &membership, view, &sk);
        let key = ViewEpoch(view, epoch);

        let coordinator = mock_membership();
        let mut verifier = super::CertVerifier::<TestTypes, super::Certificate1<TestTypes>>::new(
            coordinator.clone(),
            test_upgrade_lock(),
        );
        assert!(!verifier.awaits_stake_table(key), "nothing is held");
        assert_eq!(verifier.verify(pk, cert.clone()), Some(epoch));
        assert!(verifier.awaits_stake_table(key));

        coordinator
            .membership()
            .register_epoch(epoch, TEST_DRB_RESULT);
        assert!(verifier.is_pending(key), "not tried again yet");
        assert!(
            !verifier.awaits_stake_table(key),
            "the stake table is loaded"
        );

        assert!(verifier.verify(sender(1), cert.clone()).is_none());
        assert_eq!(verifier.next().await.map(|c| c.into_cert()), Some(cert));
        assert!(!verifier.awaits_stake_table(key), "verified");
    }

    /// A certificate that waits for a stake table does not make its key await
    /// one while another copy, which needs no missing stake table, is checked.
    #[tokio::test]
    async fn a_key_with_a_copy_being_checked_awaits_no_stake_table() {
        let (lock_epoch, epoch) = (EpochNumber::new(3), EpochNumber::new(4));
        let known = mock_membership();
        for e in [lock_epoch, epoch] {
            known.membership().register_epoch(e, TEST_DRB_RESULT);
        }
        let lock_membership = known.membership_for_epoch(lock_epoch).unwrap();
        let membership = known.membership_for_epoch(epoch).unwrap();
        let (_, sk) = BLSPubKey::generated_from_seed_indexed([0u8; 32], 0);
        let leaf = committable::RawCommitmentBuilder::new("leaf")
            .u64(29)
            .finalize();
        let lock = build_cert1(
            leaf,
            lock_epoch,
            29,
            &lock_membership,
            ViewNumber::new(30),
            &sk,
        );
        let view = ViewNumber::new(31);
        let locked = build_timeout_cert3_with_lock(view, epoch, Some(lock), &membership);
        let unlocked = build_timeout_cert3_with_lock(view, epoch, None, &membership);

        let coordinator = mock_membership();
        coordinator
            .membership()
            .register_epoch(epoch, TEST_DRB_RESULT);
        let mut verifier = super::CertVerifier::<TestTypes, TimeoutCertificate3<TestTypes>>::new(
            coordinator,
            test_timeout_epoch_lock(),
        );
        assert_eq!(verifier.verify(sender(1), locked), Some(lock_epoch));
        assert!(verifier.awaits_stake_table(view), "of the lock's epoch");

        assert!(verifier.verify(sender(2), unlocked.clone()).is_none());
        assert!(
            !verifier.awaits_stake_table(view),
            "a copy is being checked"
        );
        assert_eq!(verifier.next().await.map(|c| c.into_cert()), Some(unlocked));
        assert!(!verifier.awaits_stake_table(view), "verified");
    }

    // ==================== Epoch roots ====================

    type EpochRoot = EpochRootCertificate1<TestTypes>;

    /// The `Certificate1` of an epoch root and its state certificate, as a
    /// peer that holds them sends them, and the header of the root block.
    async fn epoch_root() -> (EpochRoot, TestBlockHeader) {
        let root = TestData::epoch_root().await;
        let pair = EpochRootCertificate1 {
            cert1: root.cert1,
            state_cert: root.state_cert.unwrap(),
        };
        (pair, root.proposal.data.block_header)
    }

    /// Verify `root` as one peer's answer, and return what the verifier
    /// yields.
    async fn verify_epoch_root(root: EpochRoot) -> Option<EpochRoot> {
        let mut verifier = CertVerifier::new(mock_membership(), test_upgrade_lock());
        assert!(verifier.verify(sender(1), root).is_none());
        verifier.next().await.map(ValidCert::into_cert)
    }

    /// The `Certificate1` of an epoch root is verified with its state
    /// certificate, and the two come out together.
    #[tokio::test]
    async fn an_epoch_root_certificate1_verifies_with_its_state_certificate() {
        let (root, _) = epoch_root().await;

        assert_eq!(verify_epoch_root(root.clone()).await, Some(root));
    }

    /// The pair is rejected if either half is not what a peer that formed
    /// them holds: a state certificate of another view, though signed by a
    /// quorum, one a signer short of a quorum, or one with a signature of
    /// another key; or a `Certificate1` without signatures.
    #[tokio::test]
    async fn an_epoch_root_certificate1_with_a_bad_half_is_rejected() {
        let (root, block_header) = epoch_root().await;
        let state_cert = &root.state_cert;

        let mut of_another_view = root.clone();
        of_another_view.state_cert = build_state_cert_for_test(
            &block_header,
            root.cert1.view_number + 1,
            state_cert.epoch,
            &state_cert.next_stake_table_state,
            state_cert.signatures.len() as u64,
        );
        let mut short_of_a_quorum = root.clone();
        short_of_a_quorum.state_cert.signatures.pop();
        let mut forged = root.clone();
        let (_, other_v3, other_v2) = state_cert.signatures[1].clone();
        forged.state_cert.signatures[0].1 = other_v3;
        forged.state_cert.signatures[0].2 = other_v2;
        let mut unsigned = root.clone();
        unsigned.cert1.signatures = None;

        for (case, bad) in [
            ("a state certificate of another view", of_another_view),
            ("a state certificate short of a quorum", short_of_a_quorum),
            ("a forged state signature", forged),
            ("an unsigned Certificate1", unsigned),
        ] {
            assert_eq!(verify_epoch_root(bad).await, None, "{case} is accepted");
        }
    }

    // ==================== Parking ====================

    /// Same-view copies park instead of spawning redundant tasks.
    #[tokio::test]
    async fn test_same_view_copies_are_parked() {
        // Tests behaviour before 0.7.
        crate::helpers::pin_test_version(versions::NEW_PROTOCOL_VERSION);
        let mut verifier = verifier();
        let view = ViewNumber::new(1);
        let tc = valid_tc(1);

        verifier.verify(sender(1), tc.clone());
        verifier.verify(sender(2), tc.clone());
        verifier.verify(sender(3), tc);
        assert_eq!(verifier.tasks.len(), 1);
        assert_eq!(verifier.parked.get(&per_view(1)).unwrap().len(), 2);

        let cert = verifier.next().await.expect("certificate should verify");
        assert_eq!(cert.view_number(), view);
        assert!(verifier.parked.is_empty());
        assert!(verifier.in_flight.is_empty());
        assert!(verifier.next().await.is_none());
    }

    /// A sender can't park a second copy behind its own in-flight one.
    #[tokio::test]
    async fn test_same_sender_resubmit_is_dropped() {
        // Tests behaviour before 0.7.
        crate::helpers::pin_test_version(versions::NEW_PROTOCOL_VERSION);
        let mut verifier = verifier();
        let view = ViewNumber::new(1);
        let tc = valid_tc(1);

        verifier.verify(sender(0), tc.clone());
        verifier.verify(sender(0), tc);
        assert_eq!(verifier.tasks.len(), 1);
        assert!(verifier.parked.is_empty());

        let cert = verifier.next().await.expect("certificate should verify");
        assert_eq!(cert.view_number(), view);
        assert!(verifier.next().await.is_none());
    }

    /// A parked copy is verified when the in-flight one proves invalid.
    #[tokio::test]
    async fn test_parked_copy_promoted_after_invalid() {
        // Tests behaviour before 0.7.
        crate::helpers::pin_test_version(versions::NEW_PROTOCOL_VERSION);
        let mut verifier = verifier();
        let view = ViewNumber::new(1);

        verifier.verify(sender(1), invalid_tc(1));
        verifier.verify(sender(2), valid_tc(1));
        assert_eq!(verifier.tasks.len(), 1);

        let cert = verifier
            .next()
            .await
            .expect("parked copy should be verified");
        assert_eq!(cert.view_number(), view);
        assert_eq!(verifier.num_invalid_certs(), 1);
    }

    /// Certificates for distinct views still verify concurrently.
    #[tokio::test]
    async fn test_distinct_views_verify_concurrently() {
        // Tests behaviour before 0.7.
        crate::helpers::pin_test_version(versions::NEW_PROTOCOL_VERSION);
        let mut verifier = verifier();

        verifier.verify(sender(1), valid_tc(1));
        verifier.verify(sender(2), valid_tc(2));
        assert_eq!(verifier.tasks.len(), 2);

        let mut views = vec![
            verifier.next().await.unwrap().view_number(),
            verifier.next().await.unwrap().view_number(),
        ];
        views.sort();
        assert_eq!(views, vec![ViewNumber::new(1), ViewNumber::new(2)]);
    }

    /// Where the epoch is not bound, a relabelled copy of an in-flight
    /// certificate is the same object and parks behind it.
    #[tokio::test]
    async fn test_relabelled_copy_parks_where_epoch_is_unbound() {
        let mut verifier = verifier();
        let view = ViewNumber::new(1);
        let (ours, theirs) = (EpochNumber::genesis(), EpochNumber::genesis() + 1);

        verifier.verify(sender(1), junk_tc(view, ours));
        verifier.verify(sender(2), junk_tc(view, theirs));
        assert_eq!(verifier.tasks.len(), 1);
        assert_eq!(verifier.parked.get(&per_view(1)).unwrap().len(), 1);

        // Neither copy verifies, so the parked one is promoted and examined.
        assert!(verifier.next().await.is_none());
        assert_eq!(verifier.num_invalid_certs(), 2);
        assert!(verifier.parked.is_empty());
        assert!(verifier.in_flight.is_empty());
    }

    /// Where the epoch is bound, the same view under two committees is two
    /// certificates, and one must not shadow the other.
    #[tokio::test]
    async fn test_distinct_epochs_verify_concurrently_where_epoch_is_bound() {
        let mut verifier = verifier3();
        let view = ViewNumber::new(1);
        let (old, new) = (EpochNumber::genesis(), EpochNumber::genesis() + 1);

        verifier.verify(sender(1), junk_tc3(view, old));
        verifier.verify(sender(2), junk_tc3(view, new));
        assert_eq!(verifier.tasks.len(), 2);
        assert!(verifier.parked.is_empty());
        assert_eq!(verifier.in_flight.len(), 2);

        assert!(verifier.next().await.is_none());
        assert_eq!(verifier.num_invalid_certs(), 2);
    }

    /// `mark_completed` drops parked copies, the in-flight result and new
    /// submissions for the view.
    #[tokio::test]
    async fn test_mark_completed_clears_view() {
        // Tests behaviour before 0.7.
        crate::helpers::pin_test_version(versions::NEW_PROTOCOL_VERSION);
        let mut verifier = verifier();
        let view = ViewNumber::new(1);

        verifier.verify(sender(1), valid_tc(1));
        verifier.verify(sender(2), valid_tc(1));
        verifier.mark_completed(view, EpochNumber::genesis());
        assert!(verifier.parked.is_empty());
        assert!(verifier.next().await.is_none());
        // Draining the aborted in-flight task through `next()`'s error arm
        // must not have promoted or respawned anything for the view.
        assert!(verifier.tasks.is_empty());
        assert!(verifier.in_flight.is_empty());

        verifier.verify(sender(3), valid_tc(1));
        assert!(verifier.tasks.is_empty());
    }

    /// `gc` drops parked and in-flight state below the cutoff, rejects
    /// stale resubmits, and leaves views at or above the cutoff live.
    #[tokio::test]
    async fn test_gc_clears_stale_state() {
        // Tests behaviour before 0.7.
        crate::helpers::pin_test_version(versions::NEW_PROTOCOL_VERSION);
        let mut verifier = verifier();
        let live = ViewNumber::new(5);

        verifier.verify(sender(1), valid_tc(1));
        verifier.verify(sender(2), valid_tc(1));
        verifier.verify(sender(3), valid_tc(5));
        verifier.gc(live);

        assert!(verifier.parked.is_empty());
        assert_eq!(
            verifier.in_flight.keys().copied().collect::<Vec<_>>(),
            [per_view(5)]
        );

        verifier.verify(sender(4), valid_tc(1));
        assert!(!verifier.in_flight.contains_key(&per_view(1)));
        assert!(!verifier.tasks.contains_key(&sender(4)));

        let cert = verifier.next().await.expect("live view should verify");
        assert_eq!(cert.view_number(), live);
        assert!(verifier.next().await.is_none());
    }

    // ==================== Completion ====================

    /// Completing a view in one epoch must not retire it in another, where the
    /// epoch is bound.
    ///
    /// A view at an epoch boundary can have a certificate from each committee.
    /// Retiring the view on the first would leave the second permanently
    /// unverified, with the one the node ends up acting on decided by arrival
    /// order.
    #[tokio::test]
    async fn completing_one_epoch_leaves_the_other_open() {
        let mut verifier = verifier3();
        let view = ViewNumber::new(1);
        let (old, new) = (EpochNumber::genesis(), EpochNumber::genesis() + 1);
        let sender = sender(0);

        verifier.mark_completed(view, old);

        // The same view under the other committee is still examined, and
        // rejected on its merits rather than dropped on the view alone.
        assert!(verifier.verify(sender, junk_tc3(view, new)).is_none());
        assert!(verifier.next().await.is_none());
        assert_eq!(verifier.num_invalid_certs(), 1);

        // The epoch that was marked stays retired, so nothing examines it.
        assert!(verifier.verify(sender, junk_tc3(view, old)).is_none());
        assert!(verifier.next().await.is_none());
        assert_eq!(verifier.num_invalid_certs(), 1);
    }

    /// Completing a view retires it under every epoch, where the epoch is not
    /// bound.
    ///
    /// The label is not covered by the signers, so a copy of the same
    /// certificate under another epoch is the same object, and verifying it
    /// again buys nothing: a second certificate for a view is dropped by
    /// `Consensus::handle_timeout_certificate` whatever it names.
    #[tokio::test]
    async fn completing_a_view_retires_every_epoch_of_it() {
        let mut verifier = verifier();
        let view = ViewNumber::new(1);
        let (ours, theirs) = (EpochNumber::genesis(), EpochNumber::genesis() + 1);
        let sender = sender(0);

        verifier.mark_completed(view, ours);

        for epoch in [ours, theirs] {
            assert!(verifier.verify(sender, junk_tc(view, epoch)).is_none());
            assert!(verifier.next().await.is_none());
            assert_eq!(
                verifier.num_invalid_certs(),
                0,
                "a retired view must not be examined again under {epoch}"
            );
        }

        // A later view is untouched.
        assert!(verifier.verify(sender, junk_tc(view + 1, theirs)).is_none());
        assert!(verifier.next().await.is_none());
        assert_eq!(verifier.num_invalid_certs(), 1);
    }
}

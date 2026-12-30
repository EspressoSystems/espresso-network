use std::{fmt::Display, ops::RangeInclusive};

use committable::{Commitment, Committable};
use hotshot_types::{
    data::{EpochNumber, Leaf2, ViewNumber},
    epoch::EpochLength,
    simple_certificate::{
        Certificate1, LightClientStateUpdateCertificateV2, check_qc_state_cert_correspondence,
    },
    traits::node_implementation::NodeType,
};

use crate::message::Proposal;

/// A view and an epoch, ordered by view first.
///
/// Votes, proposals and certificates are counted once per epoch and view: at an
/// epoch boundary the outgoing committee may vote on its last block again in the
/// view the incoming committee proposes its first block in. With the view first,
/// the keys of a range of views form a range.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ViewEpoch(pub ViewNumber, pub EpochNumber);

impl ViewEpoch {
    /// The first key at `view`.
    pub const fn start(view: ViewNumber) -> Self {
        Self(view, EpochNumber::new(0))
    }

    /// The keys at `view`, of every epoch.
    pub fn at_view(view: ViewNumber) -> RangeInclusive<Self> {
        Self::start(view)..=Self(view, EpochNumber::new(u64::MAX))
    }
}

impl Display for ViewEpoch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}@{}", self.1, self.0)
    }
}

pub fn proposal_commitment<T: NodeType>(proposal: &Proposal<T>) -> Commitment<Leaf2<T>> {
    let leaf: Leaf2<T> = proposal.clone().into();
    leaf.commit()
}

/// The proposal's `state_cert`, if `Validator::state_cert` actually checked it.
///
/// The validator skips the field unless the parent QC sits at an epoch root, and
/// the proposal signature does not cover it (`Leaf2` discards it), so anyone
/// relaying a proposal can substitute it. Every store site must gate on this, or
/// it files away a certificate nobody verified, under an epoch of the sender's
/// choosing.
///
/// Re-running the correspondence check binds the certificate's epoch and view to
/// the QC here rather than trusting that the validator did it, so the epoch the
/// store sites key by cannot be chosen by the sender. Callers must still pass a
/// validated proposal: the threshold signature check only happens there.
pub fn validated_state_cert<T: NodeType>(
    proposal: &Proposal<T>,
    epoch_length: EpochLength,
) -> Option<&LightClientStateUpdateCertificateV2<T>> {
    let state_cert = proposal.state_cert.as_ref()?;
    check_qc_state_cert_correspondence(&proposal.justify_qc, state_cert, epoch_length)
        .then_some(state_cert)
}

/// Whether `cert1` certifies an epoch's root block, whose child must carry
/// the light-client state certificate formed with it.
pub fn certifies_epoch_root<T: NodeType>(
    cert1: &Certificate1<T>,
    epoch_length: EpochLength,
) -> bool {
    cert1
        .data
        .block_number
        .is_some_and(|block| epoch_length.position(block).is_root())
}

/// The protocol version a test runs at unless it chooses one.
///
/// [`NEW_PROTOCOL_VERSION`](versions::NEW_PROTOCOL_VERSION) by default.
/// `NP_TEST_VERSION=0.7` runs the tests at
/// [`TIMEOUT_EPOCH_VERSION`](versions::TIMEOUT_EPOCH_VERSION) instead, whose
/// timeout votes and certificates sign their lock: the form the Lean
/// specification covers. `just test-lean-check` records the tests that way.
/// `NP_TEST_VERSION=0.8` runs them at
/// [`SLH_DSA_VERSION`](versions::SLH_DSA_VERSION), which signs as 0.7 does.
///
/// A test of behaviour one version has and another lacks pins its version
/// ([`pin_test_version`]), and runs at it whatever `NP_TEST_VERSION` says.
///
/// # Panics
///
/// If `NP_TEST_VERSION` names no version the suite runs at: a mistyped value
/// would otherwise run the suite at the default, and a check meant for 0.8
/// would pass having checked nothing at 0.8.
#[cfg(test)]
pub fn test_version() -> versions::Version {
    if let Some(version) = PINNED_TEST_VERSION.get() {
        return version;
    }
    match std::env::var("NP_TEST_VERSION") {
        Err(_) => versions::NEW_PROTOCOL_VERSION,
        Ok(name) => version_named(&name)
            .unwrap_or_else(|| panic!("NP_TEST_VERSION={name:?}: expected 0.6, 0.7 or 0.8")),
    }
}

/// The version `NP_TEST_VERSION` names, if it is one the suite runs at: 0.6
/// to 0.8.
#[cfg(test)]
pub(crate) fn version_named(name: &str) -> Option<versions::Version> {
    let version = versions::parse_version(name).ok()?;
    (versions::NEW_PROTOCOL_VERSION..=versions::SLH_DSA_VERSION)
        .contains(&version)
        .then_some(version)
}

#[cfg(test)]
thread_local! {
    static PINNED_TEST_VERSION: std::cell::Cell<Option<versions::Version>> =
        const { std::cell::Cell::new(None) };
}

/// Run the calling test at `version` ([`test_version`]), for the rest of it.
///
/// The pin is per thread, and a `#[tokio::test]` runs on its own: it holds for
/// everything the test builds and runs, and for no other test.
#[cfg(test)]
pub fn pin_test_version(version: versions::Version) {
    PINNED_TEST_VERSION.set(Some(version));
}

#[cfg(test)]
pub fn test_upgrade_lock<T: NodeType>() -> hotshot_types::message::UpgradeLock<T> {
    hotshot_types::message::UpgradeLock::new(versions::Upgrade::trivial(test_version()))
}

/// An upgrade lock with [`TIMEOUT_EPOCH_VERSION`] already in effect, so
/// timeout votes and certificates take the form that binds the epoch.
#[cfg(test)]
pub fn test_timeout_epoch_lock<T: NodeType>() -> hotshot_types::message::UpgradeLock<T> {
    use versions::{TIMEOUT_EPOCH_VERSION, Upgrade};

    hotshot_types::message::UpgradeLock::new(Upgrade::trivial(TIMEOUT_EPOCH_VERSION))
}

#[cfg(test)]
mod tests {
    use versions::{NEW_PROTOCOL_VERSION, SLH_DSA_VERSION, TIMEOUT_EPOCH_VERSION};

    use super::version_named;

    #[test]
    fn each_version_the_suite_runs_at_is_named_by_its_number() {
        assert_eq!(version_named("0.6"), Some(NEW_PROTOCOL_VERSION));
        assert_eq!(version_named("0.7"), Some(TIMEOUT_EPOCH_VERSION));
        assert_eq!(version_named("0.8"), Some(SLH_DSA_VERSION));
    }

    #[test]
    fn a_version_the_suite_does_not_run_at_names_none() {
        for name in ["0.5", "0.9", "1.0"] {
            assert_eq!(version_named(name), None, "{name:?}");
        }
    }

    #[test]
    fn a_name_that_is_not_exactly_a_version_number_names_none() {
        for name in ["x", "", " 0.8", "0.8 ", "v0.8"] {
            assert_eq!(version_named(name), None, "{name:?}");
        }
    }
}

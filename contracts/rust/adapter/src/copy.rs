// The bindings types are small and pure data, there is no reason they
// shouldn't be Copy. However some of them do have a bytes field which cannot be Copy.
impl Copy for crate::sol_types::G1PointSol {}
impl Copy for crate::sol_types::G2PointSol {}
impl Copy for crate::sol_types::EdOnBN254PointSol {}
impl Copy for crate::sol_types::StakeTableV4::ValidatorRegistered {}
impl Copy for crate::sol_types::StakeTableV4::ValidatorExit {}
impl Copy for crate::sol_types::StakeTableV4::ConsensusKeysUpdated {}
impl Copy for crate::sol_types::StakeTableV4::Delegated {}
impl Copy for crate::sol_types::StakeTableV4::Undelegated {}
impl Copy for crate::sol_types::stake_table_v4::BN254::G1Point {}

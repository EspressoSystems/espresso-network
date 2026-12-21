use std::{marker::PhantomData, path::Path};

use alloy::primitives::{Address, FixedBytes, U256};
use committable::{Commitment, Committable};
use consensus_store::mem::MemStore;
use espresso_types::{
    BLOCK_MERKLE_TREE_HEIGHT, BlockMerkleTree, ChainConfig, NodeState, Payload, SeqTypes,
    ValidatedState, v0_3::RewardAmount, v0_4::RewardAccountV2,
};
use hotshot_types::{
    data::ns_table::parse_ns_table,
    light_client::{CircuitField, StakeTableState},
    simple_certificate::QuorumCertificate2,
    simple_vote::Vote2Data,
    traits::{
        BlockPayload, EncodeBytes,
        block_contents::{BlockHeader, GENESIS_VID_NUM_STORAGE_NODES},
    },
    vid::avidm_gf2::{AvidmGf2Scheme, init_avidm_gf2_param},
};
use jf_merkle_tree_compat::{AppendableMerkleTreeScheme, MerkleTreeScheme};
use versions::{NEW_PROTOCOL_VERSION, Upgrade};

use super::*;

/// The bytes of the rows of the types this crate defines: a decide log entry and the anchor.
///
/// Stores of other versions hold them, so they must not change: a change adds fields at the end of
/// a type's next format, and needs a new file rather than an edited one. The consensus types inside
/// them are pinned by their own reference tests. `data/v<format>/<name>.bin` holds each in the
/// current format of its type; the files of a format no longer written stay, and must still decode.
/// A release that adds reading a format adds its files, as the later release that writes the format
/// will encode them. On a mismatch the test writes the bytes it got to
/// `data/v<format>/<name>-actual.bin`.
#[tokio::test]
async fn stored_rows_do_not_change() {
    let decided = decided().await;
    let anchor = Anchor {
        leaf: decided.leaf.clone(),
        cert1: decided.cert1.clone(),
        cert2: decided.cert2.clone(),
    };
    let changed: Vec<_> = [check("decided", &decided), check("anchor", &anchor)]
        .into_iter()
        .flatten()
        .collect();
    assert!(
        changed.is_empty(),
        "changed: {changed:?}; see data/v*/*-actual.bin"
    );
}

/// A decide log entry that does not decode is left out, without counting towards the limit, and
/// the entries after it are still read.
#[tokio::test]
async fn leaves_out_a_decide_log_entry_that_does_not_decode() {
    let store = ConsensusStore::<SeqTypes, _>::new(Arc::new(MemStore::new()));
    let entry = decided().await;
    let mut batch = Batch::new();
    batch.put(&DECIDE_LOG, key::u64(0).to_vec(), encode(&entry).unwrap());
    batch.put(
        &DECIDE_LOG,
        key::u64(1).to_vec(),
        Bytes::from_static(&[1, 2, 3]),
    );
    batch.put(&DECIDE_LOG, key::u64(2).to_vec(), encode(&entry).unwrap());
    store.store().apply(&batch).unwrap();
    assert_eq!(
        store.decided_from(1, 1).unwrap(),
        std::slice::from_ref(&entry)
    );
    assert_eq!(store.decided_from(0, 10).unwrap(), [entry.clone(), entry]);
}

/// A value of a format this node does not read is refused.
#[test]
fn refuses_a_value_of_another_format() {
    let mut bytes = encode(&ViewNumber::new(3)).unwrap().to_vec();
    bytes[0] = ViewNumber::FORMAT + 1;
    let err = decode::<ViewNumber>(&bytes).unwrap_err();
    assert!(err.to_string().contains("format"), "{err:#}");
}

/// The decide log entry of the genesis block with every part present: the leaf without its
/// payload, its certificates, its VID common data and its state.
pub(crate) async fn decided() -> Decided<SeqTypes> {
    let instance = NodeState::mock().with_current_version(NEW_PROTOCOL_VERSION);
    let state = ValidatedState {
        chain_config: instance.chain_config.into(),
        ..Default::default()
    };
    let mut leaf: Leaf2<SeqTypes> = Leaf2::genesis(&state, &instance, NEW_PROTOCOL_VERSION).await;
    leaf.unfill_block_payload();
    let cert1 =
        QuorumCertificate2::genesis(&state, &instance, Upgrade::trivial(NEW_PROTOCOL_VERSION))
            .await;
    let header = leaf.block_header();

    let payload = Payload::empty().0.encode();
    let param = init_avidm_gf2_param(GENESIS_VID_NUM_STORAGE_NODES).unwrap();
    let ns_table = parse_ns_table(payload.len(), &header.metadata().encode());
    let (_, vid_common) = AvidmGf2Scheme::commit(&param, &payload, ns_table).unwrap();

    let cert2 = Certificate2::new(
        Vote2Data {
            leaf_commit: leaf.commit(),
            epoch: EpochNumber::new(1),
            block_number: leaf.height(),
        },
        Commitment::from_raw([1; 32]),
        ViewNumber::new(7),
        None,
        PhantomData,
    );
    let state_cert = LightClientStateUpdateCertificateV2 {
        epoch: EpochNumber::new(1),
        light_client_state: header.get_light_client_state(ViewNumber::new(7)).unwrap(),
        next_stake_table_state: StakeTableState {
            bls_key_comm: CircuitField::from(1u64),
            schnorr_key_comm: CircuitField::from(2u64),
            amount_comm: CircuitField::from(3u64),
            threshold: CircuitField::from(1u64),
        },
        signatures: vec![],
        auth_root: FixedBytes([9; 32]),
    };

    let mut blocks = BlockMerkleTree::new(BLOCK_MERKLE_TREE_HEIGHT);
    blocks.push(header.commit()).unwrap();
    let frontier = blocks.lookup(0).expect_ok().unwrap().1;
    let changes = vec![(
        RewardAccountV2(Address::repeat_byte(7)),
        RewardAmount(U256::from(9)),
    )];
    let state = StateChange {
        frontier: bincode::serialize(&frontier).unwrap(),
        chain_config: bincode::serialize(&ChainConfig::default()).unwrap(),
        reward_changes: bincode::serialize(&changes).unwrap(),
    };

    Decided {
        leaf,
        cert1,
        cert2: Some(cert2),
        vid_common: Some(vid_common),
        state_cert: Some(state_cert),
        state: Some(state),
    }
}

/// Checks the bytes of `value` against `data/v<format>/<name>.bin` of its type's current format
/// and that they decode to `value`, and that the files of `name` of every format decode; `name`
/// if the bytes differ.
fn check<V: Stored + PartialEq + std::fmt::Debug>(
    name: &'static str,
    value: &V,
) -> Option<&'static str> {
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("data");
    let current = data.join(format!("v{}", V::FORMAT));
    let expected = std::fs::read(current.join(format!("{name}.bin"))).unwrap_or_default();
    let actual = encode(value).unwrap();
    if actual[..] != expected[..] {
        std::fs::create_dir_all(&current).unwrap();
        std::fs::write(current.join(format!("{name}-actual.bin")), &actual).unwrap();
        return Some(name);
    }
    assert_eq!(&decode::<V>(&expected).unwrap(), value, "{name}");
    for format in std::fs::read_dir(&data).unwrap() {
        let file = format.unwrap().path().join(format!("{name}.bin"));
        if let Ok(bytes) = std::fs::read(&file)
            && let Err(err) = decode::<V>(&bytes)
        {
            panic!("{}: {err:#}", file.display());
        }
    }
    None
}

#![cfg(test)]
use std::collections::{BTreeMap, HashSet};

use committable::{Commitment, Committable};
use hotshot_query_service::availability::{QueryablePayload, VerifiableInclusion};
use hotshot_types::{
    data::{VidCommitment, VidCommon},
    traits::{BlockPayload, EncodeBytes},
    vid::advz::advz_scheme,
};
use jf_advz::VidScheme;
use rand::RngCore;

use crate::{
    BlockSize, NamespaceId, NodeState, NsProof, Payload, Transaction, TxProof, ValidatedState,
    v0::impls::block::{MAX_NAMESPACES_PER_BLOCK, MIN_PARALLEL_BYTES, MIN_PARALLEL_TRANSACTIONS},
    v0_3::ChainConfig,
};

#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn basic_correctness() {
    // play with this
    let test_cases = vec![
        vec![vec![5, 8, 8], vec![7, 9, 11], vec![10, 5, 8]], // 3 non-empty namespaces
    ];
    let mut rng = jf_utils::test_rng();
    let valid_tests = ValidTest::many_from_tx_lengths(test_cases, &mut rng);

    const NUM_STORAGE_NODES: usize = 10;
    let mut vid = advz_scheme(NUM_STORAGE_NODES);

    for mut test in valid_tests {
        let mut all_txs = test.all_txs();
        tracing::info!("test case {} nss {} txs", test.nss.len(), all_txs.len());

        let block =
            Payload::from_transactions(&test.all_txs(), &Default::default(), &Default::default())
                .await
                .unwrap()
                .0;
        tracing::info!(
            "ns_table {:?}, payload {:?}",
            block.ns_table().encode(),
            block.encode()
        );

        // test correct number of nss, txs
        assert_eq!(block.ns_table().iter().count(), test.nss.len());
        assert_eq!(block.len(block.ns_table()), all_txs.len());
        assert_eq!(block.iter(block.ns_table()).count(), all_txs.len());

        tracing::info!("all_txs {:?}", all_txs);

        let (advz_commit, advz_common) = {
            let disperse_data = vid.disperse(block.encode()).unwrap();
            (disperse_data.commit, disperse_data.common)
        };

        let vid_commit = VidCommitment::V0(advz_commit);
        let vid_common = VidCommon::V0(advz_common);

        // test iterate over all txs
        for tx_index in block.iter(block.ns_table()) {
            let tx = block.transaction(&tx_index).unwrap();
            tracing::info!("tx {:?}, {:?}", tx_index, tx);

            // warning: linear search for a tx
            let test_tx = all_txs.remove(all_txs.iter().position(|t| t == &tx).unwrap());
            assert_eq!(tx, test_tx);

            let tx_proof2 = {
                let (tx2, tx_proof) = TxProof::new(&tx_index, &block, &vid_common).unwrap();
                assert_eq!(tx, tx2);
                tx_proof
            };
            assert!(tx_proof2.verify(
                block.ns_table(),
                &tx,
                &vid_commit,
                &vid_common,
                NUM_STORAGE_NODES
            ));
            assert!(!tx_proof2.verify(
                block.ns_table(),
                &tx,
                &vid_commit,
                &vid_common,
                NUM_STORAGE_NODES + 1
            ));
        }
        assert!(
            all_txs.is_empty(),
            "not all test txs consumed by block.iter"
        );

        // test iterate over all namespaces
        for ns_index in block.ns_table().iter() {
            let ns_id = block.ns_table().read_ns_id(&ns_index).unwrap();
            tracing::info!("test ns_id {ns_id}");

            let txs = test
                .nss
                .remove(&ns_id)
                .expect("block ns_id missing from test");

            let ns_proof = NsProof::new(&block, &ns_index, &vid_common)
                .expect("namespace_with_proof should succeed");

            let (ns_proof_txs, ns_proof_ns_id) = ns_proof
                .verify(
                    block.ns_table(),
                    &vid_commit,
                    &vid_common,
                    NUM_STORAGE_NODES,
                )
                .unwrap_or_else(|| panic!("namespace {ns_id} proof verification failure"));
            assert!(
                ns_proof
                    .verify(
                        block.ns_table(),
                        &vid_commit,
                        &vid_common,
                        NUM_STORAGE_NODES + 1
                    )
                    .is_none()
            );

            assert_eq!(ns_proof_ns_id, ns_id);
            assert_eq!(ns_proof_txs, txs);
        }
        assert!(
            test.nss.is_empty(),
            "not all test namespaces consumed by ns_iter"
        );
    }
}

#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn enforce_max_block_size() {
    let test_case = vec![vec![5, 8, 8], vec![7, 9, 11], vec![10, 5, 8]];
    let payload_byte_len_expected: usize = 119;
    let ns_table_byte_len_expected: usize = 28;

    let mut rng = jf_utils::test_rng();
    let test = ValidTest::from_tx_lengths(test_case, &mut rng);
    let tx_count_expected = test.all_txs().len();

    let chain_config = ChainConfig {
        max_block_size: BlockSize::from(payload_byte_len_expected as u64),
        ..Default::default()
    };

    // test: actual block size equals max block size
    let instance_state = NodeState::default().with_chain_config(chain_config);

    let validated_state = ValidatedState {
        chain_config: chain_config.into(),
        ..Default::default()
    };
    let block = Payload::from_transactions(&test.all_txs(), &validated_state, &instance_state)
        .await
        .unwrap()
        .0;
    assert_eq!(block.encode().len(), payload_byte_len_expected);
    assert_eq!(block.ns_table().encode().len(), ns_table_byte_len_expected);
    assert_eq!(block.len(block.ns_table()), tx_count_expected);

    // test: actual block size exceeds max block size, so 1 tx is dropped
    // WARN log should be emitted

    let chain_config = ChainConfig {
        max_block_size: BlockSize::from((payload_byte_len_expected - 1) as u64),
        ..Default::default()
    };
    let instance_state = NodeState::default().with_chain_config(chain_config);

    let validated_state = ValidatedState {
        chain_config: chain_config.into(),
        ..Default::default()
    };

    let block = Payload::from_transactions(&test.all_txs(), &validated_state, &instance_state)
        .await
        .unwrap()
        .0;
    assert!(block.encode().len() < payload_byte_len_expected);
    assert_eq!(block.ns_table().encode().len(), ns_table_byte_len_expected);
    assert_eq!(block.len(block.ns_table()), tx_count_expected - 1);
}

#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn ns_limit_exact() {
    let txs: Vec<Transaction> = (0..MAX_NAMESPACES_PER_BLOCK)
        .map(|i| Transaction::new(NamespaceId::from(i as u32), vec![]))
        .collect();

    let block = Payload::from_transactions(&txs, &Default::default(), &Default::default())
        .await
        .unwrap()
        .0;

    assert_eq!(block.ns_table().iter().count(), MAX_NAMESPACES_PER_BLOCK);
    assert_eq!(block.len(block.ns_table()), MAX_NAMESPACES_PER_BLOCK);
}

#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn ns_limit() {
    // among the first `MAX_NAMESPACES_PER_BLOCK` namespaces admitted below
    let admitted_ns = NamespaceId::from(7u32);

    let mut txs: Vec<Transaction> = (0..150)
        .map(|i| Transaction::new(NamespaceId::from(i as u32), vec![]))
        .collect();
    txs.push(Transaction::new(admitted_ns, vec![1, 2, 3]));

    let block = Payload::from_transactions(&txs, &Default::default(), &Default::default())
        .await
        .unwrap()
        .0;

    assert_eq!(block.ns_table().iter().count(), MAX_NAMESPACES_PER_BLOCK);
    // one tx per admitted namespace, plus the extra tx for `admitted_ns`
    assert_eq!(block.len(block.ns_table()), MAX_NAMESPACES_PER_BLOCK + 1);

    let has_extra_tx = block
        .iter(block.ns_table())
        .filter_map(|idx| block.transaction(&idx))
        .any(|tx| tx.namespace() == admitted_ns && tx.payload() == [1, 2, 3]);
    assert!(
        has_extra_tx,
        "tx for an already-admitted namespace must be in the block"
    );
}

/// The dedup manifest is built from these, so they must name exactly the
/// included transactions, not every transaction offered.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn ns_limit_commitments_cover_included_only() {
    let txs: Vec<Transaction> = (0..2 * MAX_NAMESPACES_PER_BLOCK)
        .map(|i| Transaction::new(NamespaceId::from(i as u32), vec![]))
        .collect();
    let (block, ns_table) =
        Payload::from_transactions(&txs, &Default::default(), &Default::default())
            .await
            .unwrap();

    let mut got = block.transaction_commitments(&ns_table);
    got.sort();
    let mut expected: Vec<_> = txs[..MAX_NAMESPACES_PER_BLOCK]
        .iter()
        .map(Committable::commit)
        .collect();
    expected.sort();
    assert_eq!(got, expected);
}

/// A deferred tx (over the namespace cap) must not consume block-byte budget,
/// or it could push out a later tx for an already-admitted namespace.
#[test]
fn ns_limit_ignores_deferred_bytes() {
    let admitted_ns = NamespaceId::from(0u32);

    let setup_txs: Vec<Transaction> = (0..MAX_NAMESPACES_PER_BLOCK as u32)
        .map(|i| Transaction::new(NamespaceId::from(i), vec![]))
        .collect();
    let setup_bytes: u64 = setup_txs.iter().map(|tx| tx.size_in_block(true)).sum();

    let final_tx = Transaction::new(admitted_ns, vec![9, 9, 9]);
    let final_bytes = final_tx.size_in_block(false);

    let max_block_size = setup_bytes + final_bytes;

    // Fits the byte budget alone, but pushes the running total over it: the
    // cumulative byte check must never see it.
    let deferred_tx = Transaction::new(
        NamespaceId::from(MAX_NAMESPACES_PER_BLOCK as u32),
        vec![0; (max_block_size / 2) as usize],
    );
    let deferred_bytes = deferred_tx.size_in_block(true);
    assert!(
        deferred_bytes <= max_block_size,
        "deferred tx must fit the byte budget on its own"
    );
    assert!(
        setup_bytes + deferred_bytes > max_block_size,
        "deferred tx must be large enough to trip the cumulative byte limit if counted"
    );

    let chain_config = ChainConfig {
        max_block_size: BlockSize::from(max_block_size),
        ..Default::default()
    };

    let mut txs = setup_txs;
    txs.push(deferred_tx);
    txs.push(final_tx);

    let block = Payload::from_transactions_sync(&txs, chain_config)
        .unwrap()
        .0;

    assert_eq!(block.ns_table().iter().count(), MAX_NAMESPACES_PER_BLOCK);
    let has_final_tx = block
        .iter(block.ns_table())
        .filter_map(|idx| block.transaction(&idx))
        .any(|tx| tx.namespace() == admitted_ns && tx.payload() == [9, 9, 9]);
    assert!(
        has_final_tx,
        "tx for an already-admitted namespace must survive a deferred tx ahead of it"
    );
}

/// The new protocol's leader takes a block's transaction hashes from its pool
/// when the payload kept as many transactions as it was given. An equal count
/// means the same set only because building drops inputs and never changes or
/// repeats one.
#[test]
fn built_payload_keeps_every_input_that_fits() {
    let txs: Vec<Transaction> = (0..12u8)
        .map(|i| Transaction::new(NamespaceId::from(u32::from(i % 3)), vec![i; 5]))
        .collect();
    let inputs: HashSet<_> = txs.iter().map(Committable::commit).collect();
    assert_eq!(kept_hashes(&txs, ChainConfig::default()), inputs);
}

#[test]
fn built_payload_drops_inputs_but_never_changes_one() {
    let max_block_size = 10_000;
    let chain_config = ChainConfig {
        max_block_size: BlockSize::from(max_block_size),
        ..Default::default()
    };
    let oversize = Transaction::new(NamespaceId::from(0u32), vec![0; max_block_size as usize]);
    let mut txs = vec![oversize];
    // Each round covers twice the namespaces a block opens: the first round
    // opens `MAX_NAMESPACES_PER_BLOCK` of them, and in both rounds the rest are
    // deferred.
    let mut expected = HashSet::new();
    for round in 1..=2u8 {
        for ns in 0..2 * MAX_NAMESPACES_PER_BLOCK as u32 {
            let tx = Transaction::new(NamespaceId::from(ns), vec![round; 3]);
            if ns < MAX_NAMESPACES_PER_BLOCK as u32 {
                expected.insert(tx.commit());
            }
            txs.push(tx);
        }
    }
    // Fits a block alone but not after the rounds, so building stops here.
    txs.push(Transaction::new(
        NamespaceId::from(1u32),
        vec![3; max_block_size as usize - 100],
    ));
    txs.push(Transaction::new(NamespaceId::from(1u32), vec![4]));

    assert_eq!(kept_hashes(&txs, chain_config), expected);
}

/// Builds a payload from `txs`, checks that it holds distinct, unchanged
/// inputs only and that `num_transactions` counts them, and returns their
/// hashes.
fn kept_hashes(txs: &[Transaction], chain_config: ChainConfig) -> HashSet<Commitment<Transaction>> {
    let (block, ns_table) = Payload::from_transactions_sync(txs, chain_config).unwrap();
    let kept: Vec<_> = block
        .transactions(&ns_table)
        .map(|tx| tx.commit())
        .collect();
    assert_eq!(block.num_transactions(&ns_table), kept.len());
    let distinct: HashSet<_> = kept.iter().copied().collect();
    assert_eq!(distinct.len(), kept.len(), "no input is kept twice");
    let inputs: HashSet<_> = txs.iter().map(Committable::commit).collect();
    assert!(
        distinct.is_subset(&inputs),
        "every kept transaction is an unchanged input"
    );
    distinct
}

// TODO lots of infra here that could be reused in other tests.
pub struct ValidTest {
    pub nss: BTreeMap<NamespaceId, Vec<Transaction>>,
}

impl ValidTest {
    pub fn from_tx_lengths<R>(tx_lengths: Vec<Vec<usize>>, rng: &mut R) -> Self
    where
        R: RngCore,
    {
        let mut nss = BTreeMap::new();
        for tx_lens in tx_lengths.into_iter() {
            let ns_id = NamespaceId::random(rng);
            for len in tx_lens {
                let ns: &mut Vec<_> = nss.entry(ns_id).or_default();
                ns.push(Transaction::new(ns_id, random_bytes(len, rng)));
            }
        }
        Self { nss }
    }

    pub fn many_from_tx_lengths<R>(test_cases: Vec<Vec<Vec<usize>>>, rng: &mut R) -> Vec<Self>
    where
        R: RngCore,
    {
        test_cases
            .into_iter()
            .map(|t| Self::from_tx_lengths(t, rng))
            .collect()
    }

    pub fn all_txs(&self) -> Vec<Transaction> {
        self.nss.values().flat_map(|txs| txs.clone()).collect()
    }
}

fn random_bytes<R: RngCore>(len: usize, rng: &mut R) -> Vec<u8> {
    let mut result = vec![0; len];
    rng.fill_bytes(&mut result);
    result
}

/// `transaction_commitments` must agree with the serial default element for
/// element, on both sides of [`MIN_PARALLEL_TRANSACTIONS`].
///
/// Callers pair a commitment index with a transaction index — the decide path in
/// `hotshot-task-impls` does exactly that — so a reordering would misattribute
/// transactions to blocks rather than fail loudly. Namespaces are the unit of
/// parallelism, so the cases that matter are several of them, non-empty and uneven.
///
/// The counts straddle the threshold deliberately: below it the override never
/// reaches rayon, so a suite built only from small fixtures would stop covering
/// the parallel branch the moment the threshold was introduced.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn transaction_commitments_match_serial() {
    let mut rng = jf_utils::test_rng();

    // (description, namespaces of transaction lengths)
    let below: Vec<Vec<usize>> = vec![vec![5, 8, 8], vec![7, 9, 11], vec![10, 5, 8]];
    let just_below: Vec<Vec<usize>> = vec![vec![3; 16], vec![4; MIN_PARALLEL_TRANSACTIONS - 17]];
    let at: Vec<Vec<usize>> = vec![vec![3; 16], vec![4; MIN_PARALLEL_TRANSACTIONS - 16]];
    let above: Vec<Vec<usize>> = vec![vec![3; 20], vec![4; 21], vec![5; 7]];

    let counts: Vec<usize> = [&below, &just_below, &at, &above]
        .iter()
        .map(|ns| ns.iter().map(Vec::len).sum())
        .collect();
    assert!(
        counts[1] == MIN_PARALLEL_TRANSACTIONS - 1
            && counts[2] == MIN_PARALLEL_TRANSACTIONS
            && counts[3] > MIN_PARALLEL_TRANSACTIONS,
        "fixtures must straddle the threshold, got {counts:?}"
    );

    let cases = vec![below, just_below, at, above];
    for (test, expected_len) in ValidTest::many_from_tx_lengths(cases, &mut rng)
        .into_iter()
        .zip(counts)
    {
        let (payload, meta) =
            Payload::from_transactions(&test.all_txs(), &Default::default(), &Default::default())
                .await
                .unwrap();

        let serial: Vec<_> = BlockPayload::<crate::SeqTypes>::transactions(&payload, &meta)
            .map(|txn| txn.commit())
            .collect();

        assert_eq!(
            serial.len(),
            expected_len,
            "fixture produced an unexpected transaction count"
        );
        assert_eq!(
            BlockPayload::<crate::SeqTypes>::transaction_commitments(&payload, &meta),
            serial,
        );
    }
}

/// A few transactions past [`MIN_PARALLEL_BYTES`] take the parallel branch and must keep the
/// serial order.
#[test]
fn transaction_commitments_match_serial_few_large() {
    let mut rng = jf_utils::test_rng();
    let test = ValidTest::from_tx_lengths(
        vec![
            vec![MIN_PARALLEL_BYTES / 2; 2],
            vec![MIN_PARALLEL_BYTES / 2],
        ],
        &mut rng,
    );
    let chain_config = ChainConfig {
        max_block_size: (4 * MIN_PARALLEL_BYTES as u64).into(),
        ..Default::default()
    };
    let (payload, meta) = Payload::from_transactions_sync(&test.all_txs(), chain_config).unwrap();
    let serial: Vec<_> = BlockPayload::<crate::SeqTypes>::transactions(&payload, &meta)
        .map(|txn| txn.commit())
        .collect();
    assert_eq!(serial.len(), 3);
    assert_eq!(
        BlockPayload::<crate::SeqTypes>::transaction_commitments(&payload, &meta),
        serial,
    );
}

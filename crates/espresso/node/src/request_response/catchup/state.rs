use std::{sync::Arc, time::Duration};

use anyhow::{Context, bail};
use async_trait::async_trait;
use committable::{Commitment, Committable};
use espresso_types::{
    BackoffParams, BlockMerkleCommitment, BlockMerkleTree, Certificate2, FeeAccount,
    FeeAccountProof, FeeMerkleCommitment, Header, LcContractFinalizedState, Leaf2, NodeState,
    SeqTypes,
    traits::{SequencerPersistence, StateCatchup},
    v0_3::{ChainConfig, RewardAccountProofV1, RewardAccountV1, RewardMerkleCommitmentV1},
    v0_4::{
        PermittedRewardMerkleTreeV2, RewardAccountV2, RewardMerkleCommitmentV2,
        forgotten_accounts_include,
    },
};
use hotshot_new_protocol::utils::verify_new_protocol_leaf_chain_parts;
use hotshot_types::{
    data::ViewNumber, epoch_membership::EpochMembershipCoordinator, message::UpgradeLock,
    simple_certificate::LightClientStateUpdateCertificateV2,
};
use jf_merkle_tree_compat::{ForgetableMerkleTreeScheme, MerkleTreeScheme};
use tokio::time::{sleep, timeout};
use versions::NEW_PROTOCOL_VERSION;

use crate::{
    api::RewardMerkleTreeV2Data,
    catchup::{leaf_chain_from, verify_legacy_leaf_chain},
    request_response::{
        RequestResponseProtocol,
        request::{Request, Response},
    },
};

#[async_trait]
impl<P: SequencerPersistence> StateCatchup for RequestResponseProtocol<P> {
    async fn try_fetch_leaf(
        &self,
        _retry: usize,
        coordinator: EpochMembershipCoordinator<SeqTypes>,
        height: u64,
    ) -> anyhow::Result<Leaf2> {
        // Each request of the attempt has its own deadline, so a chain that arrives in parts is not
        // bound by one deadline for all of them.
        let wait = self.config.request_batch_interval * 3;
        self.fetch_leaf_waiting(coordinator, height, Some(wait))
            .await
    }

    async fn try_fetch_accounts(
        &self,
        _retry: usize,
        instance: &NodeState,
        height: u64,
        view: ViewNumber,
        fee_merkle_tree_root: FeeMerkleCommitment,
        accounts: &[FeeAccount],
    ) -> anyhow::Result<Vec<FeeAccountProof>> {
        // Timeout after a few batches
        let timeout_duration = self.config.request_batch_interval * 3;

        // Fetch the accounts
        timeout(
            timeout_duration,
            self.fetch_accounts(
                instance,
                height,
                view,
                fee_merkle_tree_root,
                accounts.to_vec(),
            ),
        )
        .await
        .with_context(|| "timed out while fetching accounts")?
    }

    async fn try_remember_blocks_merkle_tree(
        &self,
        _retry: usize,
        instance: &NodeState,
        height: u64,
        view: ViewNumber,
        mt: &mut BlockMerkleTree,
    ) -> anyhow::Result<()> {
        // Timeout after a few batches
        let timeout_duration = self.config.request_batch_interval * 3;

        // Remember the blocks merkle tree
        timeout(
            timeout_duration,
            self.remember_blocks_merkle_tree(instance, height, view, mt),
        )
        .await
        .with_context(|| "timed out while remembering blocks merkle tree")?
    }

    async fn try_fetch_chain_config(
        &self,
        _retry: usize,
        commitment: Commitment<ChainConfig>,
    ) -> anyhow::Result<ChainConfig> {
        // Timeout after a few batches
        let timeout_duration = self.config.request_batch_interval * 3;

        // Fetch the chain config
        timeout(timeout_duration, self.fetch_chain_config(commitment))
            .await
            .with_context(|| "timed out while fetching chain config")?
    }

    async fn try_fetch_reward_merkle_tree_v2(
        &self,
        _retry: usize,
        height: u64,
        view: ViewNumber,
        reward_merkle_tree_root: RewardMerkleCommitmentV2,
        accounts: Arc<Vec<RewardAccountV2>>,
    ) -> anyhow::Result<PermittedRewardMerkleTreeV2> {
        // Timeout after a few batches
        let timeout_duration = self.config.request_batch_interval * 3;

        // Fetch the reward accounts
        timeout(
            timeout_duration,
            self.fetch_reward_merkle_tree_v2(height, view, reward_merkle_tree_root, accounts),
        )
        .await
        .with_context(|| "timed out while fetching reward merkle tree v2")?
    }

    async fn try_fetch_reward_accounts_v1(
        &self,
        _retry: usize,
        instance: &NodeState,
        height: u64,
        view: ViewNumber,
        reward_merkle_tree_root: RewardMerkleCommitmentV1,
        accounts: &[RewardAccountV1],
    ) -> anyhow::Result<Vec<RewardAccountProofV1>> {
        // Timeout after a few batches
        let timeout_duration = self.config.request_batch_interval * 3;

        // Fetch the reward accounts
        timeout(
            timeout_duration,
            self.fetch_reward_accounts_v1(
                instance,
                height,
                view,
                reward_merkle_tree_root,
                accounts.to_vec(),
            ),
        )
        .await
        .with_context(|| "timed out while fetching reward accounts")?
    }

    async fn try_fetch_state_cert(
        &self,
        _retry: usize,
        epoch: u64,
    ) -> anyhow::Result<LightClientStateUpdateCertificateV2<SeqTypes>> {
        let timeout_duration = self.config.request_batch_interval * 3;

        timeout(timeout_duration, self.fetch_state_cert(epoch))
            .await
            .with_context(|| "timed out while fetching state cert")?
    }

    fn backoff(&self) -> &BackoffParams {
        unreachable!()
    }

    fn name(&self) -> String {
        "request-response".to_string()
    }

    /// `Request::Leaf(height)` under `request_batch_interval * 3`; an answer
    /// `verified_lc_contract_root` rejects is skipped and the request keeps waiting.
    async fn try_fetch_lc_contract_block_merkle_root(
        &self,
        _retry: usize,
        lc_contract_state: &LcContractFinalizedState,
    ) -> anyhow::Result<BlockMerkleCommitment> {
        let timeout_duration = self.config.request_batch_interval * 3;
        let lc_contract_state = lc_contract_state.clone();
        let request = self.request_indefinitely(
            Request::Leaf(lc_contract_state.height),
            move |_: &Request, response: Response| {
                let result = verified_lc_contract_root(&lc_contract_state, response);
                async move { result }
            },
        );
        Ok(timeout(timeout_duration, request)
            .await
            .context("timed out while fetching the LC contract header")??)
    }

    /// `Request::HeaderProof { root: root_height, height }` under `request_batch_interval * 3`; an
    /// answer `verified_proven_header` rejects is skipped.
    async fn try_fetch_proven_header(
        &self,
        _retry: usize,
        root_height: u64,
        root: BlockMerkleCommitment,
        height: u64,
    ) -> anyhow::Result<Header> {
        let timeout_duration = self.config.request_batch_interval * 3;
        let request = self.request_indefinitely(
            Request::HeaderProof {
                root: root_height,
                height,
            },
            move |_: &Request, response: Response| {
                let result = verified_proven_header(root, height, response);
                async move { result }
            },
        );
        Ok(timeout(timeout_duration, request)
            .await
            .context("timed out while fetching the header proof")??)
    }

    async fn fetch_accounts(
        &self,
        _instance: &NodeState,
        height: u64,
        view: ViewNumber,
        fee_merkle_tree_root: FeeMerkleCommitment,
        accounts: Vec<FeeAccount>,
    ) -> anyhow::Result<Vec<FeeAccountProof>> {
        tracing::info!("Fetching accounts for height: {height}, view: {view}");

        // Clone things we need in the first closure
        let accounts_clone = accounts.clone();
        let response_validation_fn = move |_request: &Request, response: Response| {
            // Clone again
            let accounts_clone = accounts_clone.clone();

            async move {
                // Make sure the response is an accounts response
                let Response::Accounts(fee_merkle_tree) = response else {
                    return Err(anyhow::anyhow!("expected accounts response"));
                };
                FeeAccountProof::verify_snapshot(
                    &fee_merkle_tree,
                    &accounts_clone,
                    &fee_merkle_tree_root,
                )
            }
        };

        // Wait for the protocol to send us the accounts
        let response = self
            .request_indefinitely(
                Request::Accounts(height, *view, accounts),
                response_validation_fn,
            )
            .await
            .with_context(|| "failed to request accounts")?;

        tracing::info!("Fetched accounts for height: {height}, view: {view}");

        Ok(response)
    }

    async fn fetch_leaf(
        &self,
        coordinator: EpochMembershipCoordinator<SeqTypes>,
        height: u64,
    ) -> anyhow::Result<Leaf2> {
        // The first chain and its cert2 wait without a limit, but each part waits at most three
        // batch intervals (see `fetch_leaf_waiting`), so an attempt can fail. Like the trait's
        // default, retry until a leaf verifies; each attempt starts again from a new first chain.
        loop {
            match self
                .fetch_leaf_waiting(coordinator.clone(), height, None)
                .await
            {
                Ok(leaf) => return Ok(leaf),
                Err(err) => {
                    tracing::warn!(height, "fetching the leaf failed, will retry: {err:#}");
                    sleep(self.config.request_batch_interval).await;
                },
            }
        }
    }

    async fn fetch_chain_config(
        &self,
        commitment: Commitment<ChainConfig>,
    ) -> anyhow::Result<ChainConfig> {
        tracing::info!("Fetching chain config with commitment: {commitment}");

        // Create the response validation function
        let response_validation_fn = move |_request: &Request, response: Response| {
            async move {
                // Make sure the response is a chain config response
                let Response::ChainConfig(chain_config) = response else {
                    return Err(anyhow::anyhow!("expected chain config response"));
                };

                // Make sure the commitments match
                if commitment != chain_config.commit() {
                    return Err(anyhow::anyhow!("chain config commitment mismatch"));
                }

                Ok(chain_config)
            }
        };

        // Wait for the protocol to send us the chain config
        let response = self
            .request_indefinitely(Request::ChainConfig(commitment), response_validation_fn)
            .await
            .with_context(|| "failed to request chain config")?;

        tracing::info!("Fetched chain config with commitment: {commitment}");

        Ok(response)
    }

    async fn remember_blocks_merkle_tree(
        &self,
        _instance: &NodeState,
        height: u64,
        view: ViewNumber,
        mt: &mut BlockMerkleTree,
    ) -> anyhow::Result<()> {
        tracing::info!("Fetching blocks frontier for height: {height}, view: {view}");

        // Clone the merkle tree
        let mt_clone = mt.clone();

        // Create the response validation function
        let response_validation_fn = move |_request: &Request, response: Response| {
            // Clone the merkle tree
            let mut block_merkle_tree = mt_clone.clone();

            async move {
                // Make sure the response is a blocks frontier response
                let Response::BlocksFrontier(blocks_frontier) = response else {
                    return Err(anyhow::anyhow!("expected blocks frontier response"));
                };

                // Get the leaf element associated with the proof
                let leaf_elem = blocks_frontier
                    .elem()
                    .with_context(|| "provided frontier is missing leaf element")?;

                // Verify the block proof
                block_merkle_tree
                    .remember(
                        block_merkle_tree.num_leaves() - 1,
                        *leaf_elem,
                        blocks_frontier,
                    )
                    .with_context(|| "merkle tree verification failed")?;

                // Return the verified merkle tree
                Ok(block_merkle_tree)
            }
        };

        // Wait for the protocol to send us the blocks frontier
        let response = self
            .request_indefinitely(
                Request::BlocksFrontier(height, *view),
                response_validation_fn,
            )
            .await
            .with_context(|| "failed to request blocks frontier")?;

        // Replace the merkle tree
        *mt = response;

        tracing::info!("Fetched blocks frontier for height: {height}, view: {view}");

        Ok(())
    }

    async fn fetch_reward_merkle_tree_v2(
        &self,
        height: u64,
        view: ViewNumber,
        reward_merkle_tree_root: RewardMerkleCommitmentV2,
        accounts: Arc<Vec<RewardAccountV2>>,
    ) -> anyhow::Result<PermittedRewardMerkleTreeV2> {
        tracing::info!("Fetching RewardMerkleTreeV2 for height: {height}");

        // Create the response validation function
        let response_validation_fn = move |_request: &Request, response: Response| {
            let accounts = accounts.clone();
            async move {
                // Make sure the response is a reward accounts response
                let Response::RewardMerkleTreeV2(tree_bytes) = response else {
                    return Err(anyhow::anyhow!("expected reward accounts response"));
                };

                let tree_data = bincode::deserialize::<RewardMerkleTreeV2Data>(&tree_bytes)
                    .context(
                        "Failed to deserialize RewardMerkleTreeV2 for height {height} from remote",
                    )?;

                // Verify the tree's commitment
                let reward_merkle_tree: PermittedRewardMerkleTreeV2 =
                    PermittedRewardMerkleTreeV2::try_from_kv_set(tree_data.balances).await?;

                anyhow::ensure!(reward_merkle_tree.tree.commitment() == reward_merkle_tree_root);
                anyhow::ensure!(!forgotten_accounts_include(&reward_merkle_tree, &accounts));

                Ok(reward_merkle_tree)
            }
        };

        // Wait for the protocol to send us the reward accounts
        let response = self
            .request_indefinitely(
                Request::RewardMerkleTreeV2(height, *view),
                response_validation_fn,
            )
            .await
            .with_context(|| "failed to request reward accounts")?;

        tracing::info!("Fetched RewardMerkleTreeV2 for height: {height}");

        Ok(response)
    }

    async fn fetch_reward_accounts_v1(
        &self,
        _instance: &NodeState,
        height: u64,
        view: ViewNumber,
        reward_merkle_tree_root: RewardMerkleCommitmentV1,
        accounts: Vec<RewardAccountV1>,
    ) -> anyhow::Result<Vec<RewardAccountProofV1>> {
        tracing::info!("Fetching v1 reward accounts for height: {height}, view: {view}");

        // Clone things we need in the first closure
        let accounts_clone = accounts.clone();

        // Create the response validation function
        let response_validation_fn = move |_request: &Request, response: Response| {
            // Clone again
            let accounts_clone = accounts_clone.clone();

            async move {
                // Make sure the response is a reward accounts response
                let Response::RewardAccountsV1(reward_merkle_tree) = response else {
                    return Err(anyhow::anyhow!("expected v1 reward accounts response"));
                };
                RewardAccountProofV1::verify_snapshot(
                    &reward_merkle_tree,
                    &accounts_clone,
                    &reward_merkle_tree_root,
                )
            }
        };

        // Wait for the protocol to send us the reward accounts
        let response = self
            .request_indefinitely(
                Request::RewardAccountsV1(height, *view, accounts),
                response_validation_fn,
            )
            .await
            .with_context(|| "failed to request v1 reward accounts")?;

        tracing::info!("Fetched v1 reward accounts for height: {height}, view: {view}");

        Ok(response)
    }

    async fn fetch_state_cert(
        &self,
        epoch: u64,
    ) -> anyhow::Result<LightClientStateUpdateCertificateV2<SeqTypes>> {
        tracing::info!("Fetching state cert for epoch: {epoch}");

        // Create the response validation function
        let response_validation_fn = move |_request: &Request, response: Response| async move {
            // Make sure the response is a state cert response
            let Response::StateCert(state_cert) = response else {
                return Err(anyhow::anyhow!("expected state cert response"));
            };

            Ok(state_cert)
        };

        // Wait for the protocol to send us the state cert
        let response = self
            .request_indefinitely(Request::StateCert(epoch), response_validation_fn)
            .await
            .with_context(|| "failed to request state cert")?;

        tracing::info!("Fetched state cert for epoch: {epoch}");

        Ok(response)
    }

    fn is_local(&self) -> bool {
        false
    }
}

impl<P: SequencerPersistence> RequestResponseProtocol<P> {
    /// The leaf at `height`, where the first chain and its cert2 wait at most `wait` for an answer,
    /// or without a limit when `wait` is `None`. A part waits at most three batch intervals either
    /// way: it must link to first leaves that are not verified yet, and if those are forged, no
    /// honest answer ever links.
    async fn fetch_leaf_waiting(
        &self,
        coordinator: EpochMembershipCoordinator<SeqTypes>,
        height: u64,
        wait: Option<Duration>,
    ) -> anyhow::Result<Leaf2> {
        tracing::info!("Fetching leaf for height: {height}");

        // Fetch the leaf chain. For new-protocol heights the responder returns the leaf range
        // `[height..=cert2_height]`, which it may cut to fit one message; for legacy-protocol
        // heights, it returns a 3-chain.
        let leaf_chain = self.request_leaf_chain(height, None, wait).await?;

        let result = if leaf_chain[0].block_header().version() >= NEW_PROTOCOL_VERSION {
            // New protocol: pair the leaf range with its finalizing cert2 for verification.
            let upgrade_lock =
                UpgradeLock::<SeqTypes>::new(versions::Upgrade::trivial(NEW_PROTOCOL_VERSION));
            // The chain terminates at the leaf the cert2 finalizes, so request that cert2 by its
            // exact height
            let cert2_height = leaf_chain
                .last()
                .ok_or_else(|| anyhow::anyhow!("empty leaf chain for height {height}"))?
                .height();
            let cert2 = self.request_cert2(cert2_height, wait).await?;

            verify_new_protocol_leaf_chain_parts(
                leaf_chain,
                &coordinator,
                height,
                &upgrade_lock,
                cert2,
                |from, parent| {
                    let part_wait = self.config.request_batch_interval * 3;
                    self.request_leaf_chain(from, Some(parent), Some(part_wait))
                },
                // A part can name a leaf that no node holds a cert2 for. Wait one batch only, so the
                // fetch soon goes on without it.
                |height| self.request_cert2(height, Some(self.config.request_batch_interval)),
            )
            .await
            .with_context(|| "leaf chain verification with cert2 failed")?
        } else {
            verify_legacy_leaf_chain(leaf_chain, &coordinator, height).await?
        };

        tracing::info!("Fetched leaf for height: {height}");
        Ok(result)
    }

    /// The leaf chain from `height`, from the first peer that answers within `wait` (or at any
    /// time, given no `wait`) with one that [`leaf_chain_from`] accepts. Other answers are skipped.
    async fn request_leaf_chain(
        &self,
        height: u64,
        parent: Option<Commitment<Leaf2>>,
        wait: Option<Duration>,
    ) -> anyhow::Result<Vec<Leaf2>> {
        let request = self.request_indefinitely(
            Request::Leaf(height),
            move |_request: &Request, response: Response| async move {
                let Response::Leaf(leaves) = response else {
                    return Err(anyhow::anyhow!("expected leaf response"));
                };
                leaf_chain_from(height, parent, leaves)
            },
        );
        answer_within(wait, request)
            .await
            .with_context(|| format!("failed to request the leaf chain at height {height}"))
    }

    /// The cert2 stored at exactly `height`, from the first peer that answers with one within
    /// `wait` (or at any time, given no `wait`).
    async fn request_cert2(
        &self,
        height: u64,
        wait: Option<Duration>,
    ) -> anyhow::Result<Certificate2<SeqTypes>> {
        let request = self.request_indefinitely(
            Request::Cert2(height),
            move |_request: &Request, response: Response| async move {
                let Response::Cert2(cert2) = response else {
                    return Err(anyhow::anyhow!("expected cert2 response"));
                };
                if cert2.data.block_number != height {
                    return Err(anyhow::anyhow!(
                        "received cert2 at height {} but expected exactly {height}",
                        cert2.data.block_number
                    ));
                }
                Ok(cert2)
            },
        );
        answer_within(wait, request)
            .await
            .with_context(|| format!("failed to request cert2 at height {height}"))
    }
}

/// The answer to `request`, given up after `wait` when there is one.
async fn answer_within<O, E>(
    wait: Option<Duration>,
    request: impl Future<Output = Result<O, E>>,
) -> anyhow::Result<O>
where
    E: std::error::Error + Send + Sync + 'static,
{
    let answer = match wait {
        Some(wait) => timeout(wait, request)
            .await
            .with_context(|| format!("no answer within {wait:?}"))?,
        None => request.await,
    };
    Ok(answer?)
}

/// The block Merkle root of the header the leaf chain in `response` starts with, if
/// `lc_contract_state` accepts that header.
fn verified_lc_contract_root(
    lc_contract_state: &LcContractFinalizedState,
    response: Response,
) -> anyhow::Result<BlockMerkleCommitment> {
    let Response::Leaf(leaves) = response else {
        bail!("expected leaf response");
    };
    let header = leaves.first().context("empty leaf chain")?.block_header();
    lc_contract_state.verify_header(header)
}

/// The header in `response`, if its proof verifies against `root` and it is at `height`.
fn verified_proven_header(
    root: BlockMerkleCommitment,
    height: u64,
    response: Response,
) -> anyhow::Result<Header> {
    let Response::HeaderProof(proof) = response else {
        bail!("expected header proof response");
    };
    proof.verify_at_height(root, height)
}

#[cfg(test)]
mod tests {
    use hotshot_query_service::availability::BlockId;
    use hotshot_types::{data::ViewNumber, traits::block_contents::BlockHeader};
    use light_client::{client::Client, testing::TestClient};
    use rstest::rstest;

    use super::*;

    const LC_CONTRACT_HEIGHT: usize = 62;

    /// What a peer answers with, by height.
    enum Answer {
        /// A leaf chain starting at the leaf of this height.
        Leaf(usize),
        /// A header proof of this height against the block Merkle root at `LC_CONTRACT_HEIGHT`.
        Proof(usize),
    }

    async fn response(client: &TestClient, answer: Answer) -> Response {
        match answer {
            Answer::Leaf(height) => Response::Leaf(vec![client.leaf(height).await.leaf().clone()]),
            Answer::Proof(height) => {
                // The client builds its chain on demand; a proof needs it past the root.
                client.leaf(LC_CONTRACT_HEIGHT).await;
                let proof = client
                    .header_proof(LC_CONTRACT_HEIGHT as u64, BlockId::Number(height))
                    .await
                    .unwrap();
                Response::HeaderProof(Box::new(proof))
            },
        }
    }

    /// Accepts only the leaf at the contract height; `None` expects success.
    #[rstest]
    #[case::contract_height(Answer::Leaf(62), None)]
    #[case::other_height(Answer::Leaf(61), Some("header is at height 61, expected 62"))]
    #[case::wrong_variant(Answer::Proof(15), Some("expected leaf response"))]
    #[tokio::test]
    async fn lc_contract_root_cases(#[case] answer: Answer, #[case] error: Option<&str>) {
        let client = TestClient::with_epoch_height(10);
        let leaf = client.leaf(LC_CONTRACT_HEIGHT).await;
        let state = LcContractFinalizedState {
            height: LC_CONTRACT_HEIGHT as u64,
            block_comm_root: leaf
                .header()
                .get_light_client_state(ViewNumber::new(0))
                .unwrap()
                .block_comm_root,
        };

        let result = verified_lc_contract_root(&state, response(&client, answer).await);

        match error {
            None => assert_eq!(result.unwrap(), leaf.header().block_merkle_tree_root()),
            Some(fragment) => {
                let err = format!("{:#}", result.unwrap_err());
                assert!(err.contains(fragment), "{err}");
            },
        }
    }

    /// Accepts only a proof of height 15 against the root at `root_height`; `None` expects success.
    #[rstest]
    #[case::asked_height(62, Answer::Proof(15), None)]
    #[case::other_height(62, Answer::Proof(16), Some("is for height 16, expected 15"))]
    #[case::other_root(61, Answer::Proof(15), Some(""))]
    #[case::wrong_variant(62, Answer::Leaf(15), Some("expected header proof response"))]
    #[tokio::test]
    async fn proven_header_cases(
        #[case] root_height: usize,
        #[case] answer: Answer,
        #[case] error: Option<&str>,
    ) {
        let client = TestClient::with_epoch_height(10);
        let root = client
            .leaf(root_height)
            .await
            .header()
            .block_merkle_tree_root();

        let result = verified_proven_header(root, 15, response(&client, answer).await);

        match error {
            None => assert_eq!(result.unwrap().height(), 15),
            Some(fragment) => {
                let err = format!("{:#}", result.unwrap_err());
                assert!(err.contains(fragment), "{err}");
            },
        }
    }

    /// A request that never answers gives an error once the wait is over, not earlier.
    #[tokio::test(start_paused = true)]
    async fn answer_within_gives_up_after_the_wait() {
        let start = tokio::time::Instant::now();

        let result = answer_within(
            Some(Duration::from_secs(1)),
            std::future::pending::<Result<u8, std::io::Error>>(),
        )
        .await;

        assert!(start.elapsed() >= Duration::from_secs(1));
        let err = format!("{:#}", result.unwrap_err());
        assert!(err.contains("no answer within"), "{err}");
    }

    /// A request that answers before the wait is over gives its answer.
    #[tokio::test(start_paused = true)]
    async fn answer_within_returns_an_answer_in_time() {
        let request = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            Ok::<_, std::io::Error>(7u8)
        };

        let answer = answer_within(Some(Duration::from_secs(10)), request).await;

        assert_eq!(answer.unwrap(), 7);
    }

    /// Without a wait, a request gives its answer however long it takes; an hour is longer than
    /// any wait in these tests.
    #[tokio::test(start_paused = true)]
    async fn answer_within_without_a_wait_waits_for_a_slow_answer() {
        let request = async {
            tokio::time::sleep(Duration::from_secs(3600)).await;
            Ok::<_, std::io::Error>(7u8)
        };

        let answer = answer_within(None, request).await;

        assert_eq!(answer.unwrap(), 7);
    }

    /// The error of a request that fails is passed on, with or without a wait.
    #[rstest]
    #[case::with_wait(Some(Duration::from_secs(10)))]
    #[case::without_wait(None)]
    #[tokio::test(start_paused = true)]
    async fn answer_within_passes_on_the_request_error(#[case] wait: Option<Duration>) {
        let request = async { Err::<u8, _>(std::io::Error::other("peer refused")) };

        let err = answer_within(wait, request).await.unwrap_err();

        assert!(err.downcast_ref::<std::io::Error>().is_some(), "{err:#}");
        assert!(format!("{err:#}").contains("peer refused"), "{err:#}");
    }
}

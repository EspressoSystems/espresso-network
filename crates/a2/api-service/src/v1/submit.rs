//! The v1 submit route.

use committable::Commitment;
use espresso_api::{error::SubmitError, v1::SubmitApi};
use espresso_types::Transaction;
use tonic::Code;

use super::V1;

#[tonic::async_trait]
impl SubmitApi for V1 {
    /// Hands `tx` to the deployment's consensus node.
    ///
    /// A transaction consensus refuses is a 400 and one it has no room for a 503, as in main's API.
    /// Failing to reach consensus is a 500, as a failure of main's own consensus handle.
    async fn submit(&self, tx: Transaction) -> anyhow::Result<Commitment<Transaction>> {
        self.0.submit(&tx).await.map_err(|status| {
            let message = status.message().to_string();
            match status.code() {
                Code::InvalidArgument => SubmitError::Invalid(message).into(),
                Code::ResourceExhausted => SubmitError::Overloaded(message).into(),
                _ => anyhow::anyhow!(message),
            }
        })
    }
}

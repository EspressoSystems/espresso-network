//! The chain service: the store's records, for other API services to fill their gaps from.

use chain_api::{
    proto::{self, chain_server::Chain},
    records::{RECORD_RANGE_LIMIT, to_proto},
};
use espresso_api::error::to_status;
use futures::stream::{self, BoxStream, StreamExt};
use hotshot_types::data::BlockNumber;
use tonic::{Request, Response, Status};

use crate::ApiService;

#[tonic::async_trait]
impl Chain for ApiService {
    type GetRecordsStream = BoxStream<'static, Result<proto::Record, Status>>;

    /// Reads one height at a time as the client takes them, and covers at most
    /// [`RECORD_RANGE_LIMIT`] heights, none past the newest stored.
    async fn get_records(
        &self,
        request: Request<proto::GetRecordsRequest>,
    ) -> Result<Response<Self::GetRecordsStream>, Status> {
        let r = request.into_inner();
        let newest = self.reader.newest().await?;
        let until = r
            .until
            .min(r.from.saturating_add(RECORD_RANGE_LIMIT))
            .min(newest.map_or(0, |newest| newest + 1));
        let skip_vid_common = r.skip_vid_common;
        let store = self.reader.store().clone();
        let records = stream::iter(r.from..until)
            .then(move |height| {
                let store = store.clone();
                async move { store.record(BlockNumber::new(height)).await }
            })
            .filter_map(move |record| async move {
                match record {
                    Ok(Some(record)) => Some(Ok(to_proto(record, skip_vid_common))),
                    Ok(None) => None,
                    Err(err) => Some(Err(to_status(err))),
                }
            })
            .boxed();
        Ok(Response::new(records))
    }
}

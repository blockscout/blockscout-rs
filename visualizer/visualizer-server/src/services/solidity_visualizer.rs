// SPDX-License-Identifier: LicenseRef-Blockscout

use crate::{
    proto::{
        solidity_visualizer_server::SolidityVisualizer, VisualizeContractsRequest,
        VisualizeResponse, VisualizeStorageRequest,
    },
    settings::Sol2UmlSettings,
    types::{
        VisualizeContractsRequestWrapper, VisualizeResponseWrapper, VisualizeStorageRequestWrapper,
    },
};
use async_trait::async_trait;
use std::{future::Future, time::Duration};
use tokio::sync::Semaphore;

pub struct SolidityVisualizerService {
    /// Bounds the number of sol2uml processes running at the same time.
    sol2uml_slots: Semaphore,
    /// Bounds how long one request may wait for a slot and run sol2uml.
    timeout: Duration,
}

impl SolidityVisualizerService {
    pub fn new(settings: &Sol2UmlSettings) -> Self {
        Self {
            sol2uml_slots: Semaphore::new(settings.max_concurrent_processes),
            timeout: settings.timeout,
        }
    }

    /// Runs `visualization` once a sol2uml slot is free, giving up after `timeout`.
    ///
    /// Giving up drops `visualization`, which kills its sol2uml process
    /// (it is spawned with `kill_on_drop`) and removes its temporary directory.
    // `tonic::Status` is what the service methods return anyway.
    #[allow(clippy::result_large_err)]
    async fn limited<F: Future>(&self, visualization: F) -> Result<F::Output, tonic::Status> {
        tokio::time::timeout(self.timeout, async {
            let _permit = self
                .sol2uml_slots
                .acquire()
                .await
                .expect("the semaphore is never closed");
            visualization.await
        })
        .await
        .map_err(|_| {
            tracing::warn!(timeout = ?self.timeout, "visualization timed out");
            tonic::Status::deadline_exceeded(format!(
                "visualization did not finish within {}s",
                self.timeout.as_secs()
            ))
        })
    }
}

#[async_trait]
impl SolidityVisualizer for SolidityVisualizerService {
    #[tracing::instrument(skip(self, request), level = "info")]
    async fn visualize_contracts(
        &self,
        request: tonic::Request<VisualizeContractsRequest>,
    ) -> Result<tonic::Response<VisualizeResponse>, tonic::Status> {
        let request: VisualizeContractsRequestWrapper = request.into_inner().into();
        let result = self
            .limited(visualizer::visualize_contracts(request.try_into()?))
            .await?;
        result
            .map(|response| tonic::Response::new(VisualizeResponseWrapper::from(response).into()))
            .map_err(|error| match error {
                visualizer::VisualizeContractsError::Internal(e) => {
                    tonic::Status::internal(e.to_string())
                }
                visualizer::VisualizeContractsError::Execution(e) => {
                    tonic::Status::invalid_argument(e)
                }
            })
    }

    #[tracing::instrument(skip(self, request), level = "info")]
    async fn visualize_storage(
        &self,
        request: tonic::Request<VisualizeStorageRequest>,
    ) -> Result<tonic::Response<VisualizeResponse>, tonic::Status> {
        let request: VisualizeStorageRequestWrapper = request.into_inner().into();
        let result = self
            .limited(visualizer::visualize_storage(request.try_into()?))
            .await?;
        result
            .map(|response| tonic::Response::new(VisualizeResponseWrapper::from(response).into()))
            .map_err(|error| match error {
                visualizer::VisualizeStorageError::Internal(e) => {
                    tonic::Status::internal(e.to_string())
                }
                visualizer::VisualizeStorageError::InvalidFileName => {
                    tonic::Status::invalid_argument("Invalid file name")
                }
                visualizer::VisualizeStorageError::Execution(e) => {
                    tonic::Status::invalid_argument(e)
                }
            })
    }
}

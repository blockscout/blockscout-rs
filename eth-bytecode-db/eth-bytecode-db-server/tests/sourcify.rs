// SPDX-License-Identifier: LicenseRef-Blockscout

mod verification_test_helpers;

use eth_bytecode_db::verification;
use eth_bytecode_db_proto::blockscout::eth_bytecode_db::v2::VerifySourcifyRequest;
use rstest::{fixture, rstest};
use smart_contract_verifier_proto::http_client::mock::MockSourcifyVerifierService;
use verification_test_helpers::test_cases;

const TEST_SUITE_NAME: &str = "sourcify";

#[fixture]
fn service() -> MockSourcifyVerifierService {
    MockSourcifyVerifierService::new()
}

#[rstest]
#[tokio::test]
#[timeout(std::time::Duration::from_secs(60))]
#[ignore = "Needs database to run"]
async fn test_returns_valid_source(service: MockSourcifyVerifierService) {
    let default_request = VerifySourcifyRequest {
        address: "".to_string(),
        chain: "".to_string(),
        files: Default::default(),
        chosen_contract: None,
    };
    let source_type = verification::SourceType::Solidity;
    test_cases::test_returns_valid_source(TEST_SUITE_NAME, service, default_request, source_type)
        .await;
}

#[rstest]
#[tokio::test]
#[timeout(std::time::Duration::from_secs(60))]
#[ignore = "Needs database to run"]
async fn test_verifier_bad_request_is_returned_as_bad_request(
    mut service: MockSourcifyVerifierService,
) {
    use smart_contract_verifier_proto::http_client::mock::SmartContractVerifierServer;
    use verification_test_helpers::{init_db, init_eth_bytecode_db_server};

    let db = init_db(
        TEST_SUITE_NAME,
        "test_verifier_bad_request_is_returned_as_bad_request",
    )
    .await;

    service
        .expect_verify()
        .returning(|_| Err(tonic::Status::invalid_argument("invalid chain id 'abc'")));
    let verifier_addr = SmartContractVerifierServer::new()
        .sourcify_service(service)
        .start()
        .await;

    let eth_bytecode_db_base = init_eth_bytecode_db_server(db.db_url(), verifier_addr).await;

    let request = VerifySourcifyRequest {
        address: "0x0000000000000000000000000000000000000001".to_string(),
        chain: "abc".to_string(),
        files: Default::default(),
        chosen_contract: None,
    };
    let response = reqwest::Client::new()
        .post(
            eth_bytecode_db_base
                .join("/api/v2/verifier/sourcify/sources:verify")
                .unwrap(),
        )
        .json(&request)
        .send()
        .await
        .expect("failed to send the request");

    assert_eq!(
        reqwest::StatusCode::BAD_REQUEST,
        response.status(),
        "body: {}",
        response.text().await.unwrap_or_default()
    );
}

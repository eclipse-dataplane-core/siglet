//  Copyright (c) 2026 Metaform Systems, Inc
//
//  This program and the accompanying materials are made available under the
//  terms of the Apache License, Version 2.0 which is available at
//  https://www.apache.org/licenses/LICENSE-2.0
//
//  SPDX-License-Identifier: Apache-2.0
//
//  Contributors:
//       Metaform Systems, Inc. - initial API and implementation
//

#![allow(clippy::unwrap_used)]

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, TimeDelta, Utc};
use dataplane_sdk::core::db::memory::{MemoryContext, MemoryTransaction};
use dataplane_sdk::core::db::tx::TransactionalContext;
use dataplane_sdk::core::error::HandlerError;
use dataplane_sdk::core::handler::DataFlowHandler;
use dataplane_sdk::core::model::data_address::{DataAddress, EndpointProperty};
use dataplane_sdk::core::model::data_flow::{DataFlow, DataFlowState, DataFlowType};
use dsdk_facet_core::context::ParticipantContext;
use dsdk_facet_core::jwt::test_fixtures::{
    StaticSigningKeyResolver, StaticVerificationKeyResolver, generate_ed25519_keypair_pem,
};
use dsdk_facet_core::jwt::{JwkSet, JwkSetProvider, KeyFormat, LocalJwtGenerator, LocalJwtVerifier, SigningAlgorithm};
use dsdk_facet_core::token::TokenError;
use dsdk_facet_core::token::client::{MemoryTokenStore, TokenData, TokenStore};
use dsdk_facet_core::token::manager::{
    JwtTokenManager, MemoryRenewableTokenStore, TokenManager, ValidatedServerSecret,
};
use dsdk_facet_core::util::clock::{Clock, MockClock};
use serde_json::Value;
use siglet::config::{ClaimMapping, EndpointMapping, TokenSource, TransferType};
use siglet::handler::{
    CLAIM_AGREEMENT_ID, CLAIM_COUNTER_PARTY_ID, CLAIM_DATA_FLOW_ID, CLAIM_DATASET_ID, CLAIM_PARTICIPANT_ID,
    SigletDataFlowHandler,
};
use std::collections::HashMap;
use std::sync::Arc;

struct NoOpJwkSetProvider;

#[async_trait::async_trait]
impl JwkSetProvider for NoOpJwkSetProvider {
    async fn jwk_set(&self) -> JwkSet {
        JwkSet { keys: vec![] }
    }
}

#[tokio::test]
async fn test_on_start_creates_token() {
    let token_store = Arc::new(MemoryTokenStore::new());
    let token_manager = create_jwt_token_manager();
    let handler = SigletDataFlowHandler::builder()
        .token_store(token_store)
        .token_manager(token_manager)
        .dataplane_id("test-dataplane")
        .transfer_type_mappings(http_pull_mappings())
        .build();

    let flow = create_test_flow("flow-1", "participant-1", "http-pull");

    let context = MemoryContext;
    let mut tx = context.begin().await.unwrap();

    let result = handler.on_start(&mut tx, &flow).await;

    assert!(result.is_ok());
    let response = result.unwrap();

    // Extract the JWT token from the data address
    let data_address = response.data_address.expect("Data address should be present");
    let token = data_address
        .get_property("authorization")
        .expect("Authorization token should be present");

    // Parse the JWT structure
    let token_parts: Vec<&str> = token.split('.').collect();
    assert_eq!(
        token_parts.len(),
        3,
        "JWT should have 3 parts (header.payload.signature)"
    );

    // Decode the payload (second part) from base64
    let payload_bytes = URL_SAFE_NO_PAD
        .decode(token_parts[1])
        .expect("Failed to decode JWT payload");
    let payload_str = String::from_utf8(payload_bytes).expect("Failed to convert payload to string");
    let jwt_payload: Value = serde_json::from_str(&payload_str).expect("Failed to parse JWT payload as JSON");

    // The flow carries key1/key2 metadata; neither may reach the token without a claim mapping.
    assert!(
        jwt_payload.get("key1").is_none(),
        "flow metadata must not be copied into the JWT: {jwt_payload}"
    );
    assert!(
        jwt_payload.get("key2").is_none(),
        "flow metadata must not be copied into the JWT: {jwt_payload}"
    );

    // Verify additional flow-based claims are present in the JWT
    assert_eq!(
        jwt_payload.get(CLAIM_DATA_FLOW_ID).and_then(|v| v.as_str()),
        Some("flow-1"),
        "dataFlowId should be present in JWT with correct value"
    );
    assert_eq!(
        jwt_payload.get(CLAIM_AGREEMENT_ID).and_then(|v| v.as_str()),
        Some("agreement-1"),
        "agreementId should be present in JWT with correct value"
    );
    assert_eq!(
        jwt_payload.get(CLAIM_PARTICIPANT_ID).and_then(|v| v.as_str()),
        Some("participant-1"),
        "participantId should be present in JWT with correct value"
    );
    assert_eq!(
        jwt_payload.get(CLAIM_COUNTER_PARTY_ID).and_then(|v| v.as_str()),
        Some("counter-party-1"),
        "counterPartyId should be present in JWT with correct value"
    );
    assert_eq!(
        jwt_payload.get(CLAIM_DATASET_ID).and_then(|v| v.as_str()),
        Some("dataset-1"),
        "datasetId should be present in JWT with correct value"
    );

    let result = handler.on_suspend(&mut tx, &flow).await;
    assert!(result.is_ok());
}

/// Consumer pull: the provider issues the data address, so the DPS spec requires a data address
/// supplied with /start to be rejected with a client error.
#[tokio::test]
async fn test_on_start_rejects_data_address_for_consumer_pull() {
    let handler = SigletDataFlowHandler::builder()
        .token_store(Arc::new(MemoryTokenStore::new()))
        .token_manager(create_jwt_token_manager())
        .dataplane_id("test-dataplane")
        .transfer_type_mappings(http_pull_mappings())
        .build();

    let data_address = DataAddress::builder()
        .endpoint_type("HttpData")
        .endpoint("https://example.com/data")
        .endpoint_properties(vec![])
        .build();
    let flow = create_test_flow_with_data_address("flow-1", "participant-1", "http-pull", data_address);

    let context = MemoryContext;
    let mut tx = context.begin().await.unwrap();

    let result = handler.on_start(&mut tx, &flow).await;
    assert!(
        matches!(result, Err(HandlerError::InvalidRequest(_))),
        "expected InvalidRequest, got {result:?}"
    );
}

/// Provider push: the data address on /start is the consumer's destination and is accepted.
#[tokio::test]
async fn test_on_start_accepts_data_address_for_push() {
    let handler = SigletDataFlowHandler::builder()
        .token_store(Arc::new(MemoryTokenStore::new()))
        .token_manager(create_jwt_token_manager())
        .dataplane_id("test-dataplane")
        .transfer_type_mappings(http_push_mappings())
        .build();

    let data_address = DataAddress::builder()
        .endpoint_type("HttpData")
        .endpoint("https://consumer.example.com/inbox")
        .endpoint_properties(vec![])
        .build();
    let flow = create_test_flow_with_data_address("flow-1", "participant-1", "http-push", data_address);

    let context = MemoryContext;
    let mut tx = context.begin().await.unwrap();

    let response = handler.on_start(&mut tx, &flow).await.unwrap();
    assert_eq!(response.state, DataFlowState::Started);
    assert!(response.data_address.is_none());
}

#[tokio::test]
async fn test_on_suspend_succeeds() {
    let token_store = Arc::new(MemoryTokenStore::new());
    let token_manager = create_jwt_token_manager();
    let handler = SigletDataFlowHandler::builder()
        .token_store(token_store)
        .token_manager(token_manager)
        .dataplane_id("test-dataplane")
        .transfer_type_mappings(http_pull_mappings())
        .build();

    let flow = create_test_flow("flow-1", "participant-1", "http-pull");

    let context = MemoryContext;
    let mut tx = context.begin().await.unwrap();

    let result = handler.on_start(&mut tx, &flow).await;

    assert!(result.is_ok());
    let result = handler.on_suspend(&mut tx, &flow).await;
    assert!(result.is_ok());
}

/// Suspension removes the issued token; terminating the suspended flow must still succeed, as
/// TERMINATED is reachable from every non-terminal state.
#[tokio::test]
async fn test_on_terminate_after_suspend_succeeds() {
    let token_store = Arc::new(MemoryTokenStore::new());
    let handler = SigletDataFlowHandler::builder()
        .token_store(token_store)
        .token_manager(create_jwt_token_manager())
        .dataplane_id("test-dataplane")
        .transfer_type_mappings(http_pull_mappings())
        .build();

    let flow = create_test_flow("flow-1", "participant-1", "http-pull");

    let context = MemoryContext;
    let mut tx = context.begin().await.unwrap();

    handler.on_start(&mut tx, &flow).await.unwrap();
    handler.on_suspend(&mut tx, &flow).await.unwrap();

    let result = handler.on_terminate(&mut tx, &flow).await;
    assert!(result.is_ok(), "terminate after suspend failed: {result:?}");
}

/// A flow for which no token was ever issued or received can be terminated.
#[tokio::test]
async fn test_on_terminate_without_token_succeeds() {
    let handler = SigletDataFlowHandler::builder()
        .token_store(Arc::new(MemoryTokenStore::new()))
        .token_manager(create_jwt_token_manager())
        .dataplane_id("test-dataplane")
        .transfer_type_mappings(http_pull_mappings())
        .build();

    let flow = create_test_flow("flow-1", "participant-1", "http-pull");

    let context = MemoryContext;
    let mut tx = context.begin().await.unwrap();

    let result = handler.on_terminate(&mut tx, &flow).await;
    assert!(result.is_ok(), "terminate without token failed: {result:?}");
}

/// A received token stored by `on_started` is removed on terminate.
#[tokio::test]
async fn test_on_terminate_removes_received_token() {
    let token_store = Arc::new(MemoryTokenStore::new());
    let handler = SigletDataFlowHandler::builder()
        .token_store(token_store.clone())
        .token_manager(create_jwt_token_manager())
        .dataplane_id("test-dataplane")
        .transfer_type_mappings(http_pull_mappings())
        .build();

    let data_address = DataAddress::builder()
        .endpoint_type("HttpData")
        .endpoint("https://example.com/data")
        .endpoint_properties(vec![
            create_endpoint_property("authorization", "access-token-value"),
            create_endpoint_property("refreshToken", "refresh-token-value"),
            create_endpoint_property("refreshEndpoint", "https://example.com/refresh"),
            create_endpoint_property("expiresIn", "3600"),
        ])
        .build();
    let flow = create_test_flow_with_data_address("flow-1", "participant-1", "http-pull", data_address);

    let context = MemoryContext;
    let mut tx = context.begin().await.unwrap();

    handler.on_started(&mut tx, &flow).await.unwrap();
    handler.on_terminate(&mut tx, &flow).await.unwrap();

    let participant_ctx = ParticipantContext::builder().id("context-1").build();
    assert!(token_store.get_token(&participant_ctx, "flow-1").await.is_err());
}

/// Asserts that neither the access token nor the refresh token issued in `response` is known to the
/// token manager any more.
async fn assert_issued_tokens_revoked(
    token_manager: &JwtTokenManager,
    response: &dataplane_sdk::core::model::messages::DataFlowStatusMessage,
) {
    assert!(
        token_manager
            .validate_token(Some("context-1"), "participant-1", &authorization(response))
            .await
            .is_err(),
        "the access token must be revoked"
    );
    assert!(
        !refresh_token_is_known(token_manager, response).await,
        "the refresh token must be revoked"
    );
}

/// The refresh token is looked up before the client's bound token is verified, so an unusable bound
/// token is enough to tell a revoked refresh token from one that is still accepted.
async fn refresh_token_is_known(
    token_manager: &JwtTokenManager,
    response: &dataplane_sdk::core::model::messages::DataFlowStatusMessage,
) -> bool {
    let refresh_token = response
        .data_address
        .as_ref()
        .unwrap()
        .get_property("refreshToken")
        .unwrap();
    match token_manager.renew("not-a-jwt", refresh_token).await {
        Err(TokenError::NotAuthorized(message)) => message != "Invalid refresh token",
        _ => true,
    }
}

/// Consumer pull, provider side: completing the flow revokes the issued access and refresh tokens,
/// and a repeated completed signal succeeds.
#[tokio::test]
async fn test_on_completed_provider_revokes_issued_token() {
    let token_manager = create_jwt_token_manager();
    let handler = SigletDataFlowHandler::builder()
        .token_store(Arc::new(MemoryTokenStore::new()))
        .token_manager(token_manager.clone())
        .dataplane_id("test-dataplane")
        .transfer_type_mappings(http_pull_mappings())
        .build();

    let mut flow = create_test_flow("flow-1", "participant-1", "http-pull");

    let context = MemoryContext;
    let mut tx = context.begin().await.unwrap();

    let started = handler.on_start(&mut tx, &flow).await.unwrap();
    token_manager
        .validate_token(Some("context-1"), "participant-1", &authorization(&started))
        .await
        .expect("the token must be valid while the flow is started");
    assert!(refresh_token_is_known(&token_manager, &started).await);

    flow.state = DataFlowState::Completed;
    handler.on_completed(&mut tx, &flow).await.unwrap();
    assert_issued_tokens_revoked(&token_manager, &started).await;

    let repeated = handler.on_completed(&mut tx, &flow).await;
    assert!(repeated.is_ok(), "repeated completed failed: {repeated:?}");
}

/// Provider push, consumer side: completing the flow revokes the token issued on prepare.
#[tokio::test]
async fn test_on_completed_consumer_revokes_issued_token_for_push() {
    let token_manager = create_jwt_token_manager();
    let handler = SigletDataFlowHandler::builder()
        .token_store(Arc::new(MemoryTokenStore::new()))
        .token_manager(token_manager.clone())
        .dataplane_id("test-dataplane")
        .transfer_type_mappings(http_push_mappings())
        .build();

    let mut flow = create_test_flow("flow-1", "participant-1", "http-push");
    flow.kind = DataFlowType::Consumer;

    let context = MemoryContext;
    let mut tx = context.begin().await.unwrap();

    let prepared = handler.on_prepare(&mut tx, &flow).await.unwrap();
    token_manager
        .validate_token(Some("context-1"), "participant-1", &authorization(&prepared))
        .await
        .expect("the token must be valid before the flow is completed");

    flow.state = DataFlowState::Completed;
    handler.on_completed(&mut tx, &flow).await.unwrap();
    assert_issued_tokens_revoked(&token_manager, &prepared).await;
}

/// A received token stored by `on_started` is removed on completed.
#[tokio::test]
async fn test_on_completed_removes_received_token() {
    let token_store = Arc::new(MemoryTokenStore::new());
    let handler = consumer_handler(token_store.clone());
    let flow = flow_with_properties(&[("authorization", "access-token-value")]);

    let context = MemoryContext;
    let mut tx = context.begin().await.unwrap();

    handler.on_started(&mut tx, &flow).await.unwrap();
    let participant_ctx = ParticipantContext::builder().id("context-1").build();
    assert!(token_store.get_token(&participant_ctx, "flow-1").await.is_ok());

    handler.on_completed(&mut tx, &flow).await.unwrap();
    assert!(token_store.get_token(&participant_ctx, "flow-1").await.is_err());
}

fn authorization(response: &dataplane_sdk::core::model::messages::DataFlowStatusMessage) -> String {
    response
        .data_address
        .as_ref()
        .expect("data address should be present")
        .get_property("authorization")
        .expect("authorization should be present")
        .to_string()
}

fn http_push_mappings() -> HashMap<String, TransferType> {
    let mut mappings = HashMap::new();
    mappings.insert(
        "http-push".to_string(),
        TransferType::builder()
            .transfer_type("http-push".to_string())
            .endpoint_type("HTTP".to_string())
            .endpoint("https://push.example.com".to_string())
            .token_source(TokenSource::Client)
            .build(),
    );
    mappings
}

/// Consumer pull, provider side: resuming a suspended flow issues a new token in a new data
/// address, and only the new token is accepted.
#[tokio::test]
async fn test_on_resume_provider_issues_new_token() {
    let token_manager = create_jwt_token_manager();
    let handler = SigletDataFlowHandler::builder()
        .token_store(Arc::new(MemoryTokenStore::new()))
        .token_manager(token_manager.clone())
        .dataplane_id("test-dataplane")
        .transfer_type_mappings(http_pull_mappings())
        .build();

    let mut flow = create_test_flow("flow-1", "participant-1", "http-pull");

    let context = MemoryContext;
    let mut tx = context.begin().await.unwrap();

    let started = handler.on_start(&mut tx, &flow).await.unwrap();
    let original_token = authorization(&started);
    handler.on_suspend(&mut tx, &flow).await.unwrap();
    flow.state = DataFlowState::Suspended;

    let resumed = handler.on_resume(&mut tx, &flow).await.unwrap();
    assert_eq!(resumed.state, DataFlowState::Started);
    let data_address = resumed
        .data_address
        .as_ref()
        .expect("resume must return a data address");
    assert_eq!(data_address.endpoint, "https://pull.example.com");
    let new_token = authorization(&resumed);
    assert_ne!(new_token, original_token);

    assert!(
        token_manager
            .validate_token(Some("context-1"), "participant-1", &new_token)
            .await
            .is_ok(),
        "the token issued on resume must be valid"
    );
    assert!(
        token_manager
            .validate_token(Some("context-1"), "participant-1", &original_token)
            .await
            .is_err(),
        "the token revoked on suspend must stay invalid"
    );
}

/// A retried resume for a flow that is already STARTED and still holds an issued token replaces it
/// rather than adding a second valid token.
#[tokio::test]
async fn test_on_resume_provider_revokes_previous_token() {
    let token_manager = create_jwt_token_manager();
    let handler = SigletDataFlowHandler::builder()
        .token_store(Arc::new(MemoryTokenStore::new()))
        .token_manager(token_manager.clone())
        .dataplane_id("test-dataplane")
        .transfer_type_mappings(http_pull_mappings())
        .build();

    let mut flow = create_test_flow("flow-1", "participant-1", "http-pull");

    let context = MemoryContext;
    let mut tx = context.begin().await.unwrap();

    let original_token = authorization(&handler.on_start(&mut tx, &flow).await.unwrap());
    // A retried resume reaches a flow that is already STARTED and still holds its token.
    flow.state = DataFlowState::Started;
    let new_token = authorization(&handler.on_resume(&mut tx, &flow).await.unwrap());

    assert!(
        token_manager
            .validate_token(Some("context-1"), "participant-1", &new_token)
            .await
            .is_ok()
    );
    assert!(
        token_manager
            .validate_token(Some("context-1"), "participant-1", &original_token)
            .await
            .is_err(),
        "the previously issued token must be revoked on resume"
    );
}

/// Consumer pull, consumer side: the data address sent with the resume signal is stored, and no
/// data address is returned.
#[tokio::test]
async fn test_on_resume_consumer_stores_received_token() {
    let token_store = Arc::new(MemoryTokenStore::new());
    let handler = SigletDataFlowHandler::builder()
        .token_store(token_store.clone())
        .token_manager(create_jwt_token_manager())
        .dataplane_id("test-dataplane")
        .transfer_type_mappings(http_pull_mappings())
        .build();

    let data_address = DataAddress::builder()
        .endpoint_type("HttpData")
        .endpoint("https://example.com/data")
        .endpoint_properties(vec![
            create_endpoint_property("authorization", "resumed-access-token"),
            create_endpoint_property("refreshToken", "resumed-refresh-token"),
            create_endpoint_property("refreshEndpoint", "https://example.com/refresh"),
            create_endpoint_property("expiresIn", "3600"),
        ])
        .build();
    let mut flow = create_test_flow_with_data_address("flow-1", "participant-1", "http-pull", data_address);
    flow.kind = DataFlowType::Consumer;
    flow.state = DataFlowState::Suspended;

    let context = MemoryContext;
    let mut tx = context.begin().await.unwrap();

    let resumed = handler.on_resume(&mut tx, &flow).await.unwrap();
    assert_eq!(resumed.state, DataFlowState::Started);
    assert!(resumed.data_address.is_none());

    let participant_ctx = ParticipantContext::builder().id("context-1").build();
    let saved = token_store.get_token(&participant_ctx, "flow-1").await.unwrap();
    assert_eq!(saved.token, "resumed-access-token");
    assert_eq!(saved.refresh_token.as_deref(), Some("resumed-refresh-token"));
    assert_eq!(saved.endpoint, "https://example.com/data");
}

/// Provider push, consumer side: the consumer is the token source, so resume issues a new token
/// in a new data address, as on prepare.
#[tokio::test]
async fn test_on_resume_consumer_issues_new_token_for_push() {
    let handler = SigletDataFlowHandler::builder()
        .token_store(Arc::new(MemoryTokenStore::new()))
        .token_manager(create_jwt_token_manager())
        .dataplane_id("test-dataplane")
        .transfer_type_mappings(http_push_mappings())
        .build();

    let mut flow = create_test_flow("flow-1", "participant-1", "http-push");
    flow.kind = DataFlowType::Consumer;

    let context = MemoryContext;
    let mut tx = context.begin().await.unwrap();

    let prepared = authorization(&handler.on_prepare(&mut tx, &flow).await.unwrap());
    handler.on_suspend(&mut tx, &flow).await.unwrap();
    flow.state = DataFlowState::Suspended;

    let resumed = handler.on_resume(&mut tx, &flow).await.unwrap();
    assert_eq!(resumed.state, DataFlowState::Started);
    assert_ne!(authorization(&resumed), prepared);
}

#[tokio::test]
async fn test_on_started_saves_token_to_store() {
    let token_store = Arc::new(MemoryTokenStore::new());
    let token_manager = create_jwt_token_manager();
    let handler = SigletDataFlowHandler::builder()
        .token_store(token_store.clone())
        .token_manager(token_manager)
        .dataplane_id("test-dataplane")
        .transfer_type_mappings(http_pull_mappings())
        .build();
    let expires_at = Utc::now() + TimeDelta::hours(1);

    let expires_in_seconds = (expires_at.timestamp() - Utc::now().timestamp()).to_string();

    let data_endpoint = "https://example.com/data";
    let data_address = DataAddress::builder()
        .endpoint_type("HttpData")
        .endpoint(data_endpoint)
        .endpoint_properties(vec![
            create_endpoint_property("authorization", "access-token-value"),
            create_endpoint_property("refreshToken", "refresh-token-value"),
            create_endpoint_property("refreshEndpoint", "https://example.com/refresh"),
            create_endpoint_property("expiresIn", &expires_in_seconds),
        ])
        .build();

    let flow = create_test_flow_with_data_address("flow-1", "participant-1", "http-pull", data_address);

    let context = MemoryContext;
    let mut tx = context.begin().await.unwrap();

    let result = handler.on_started(&mut tx, &flow).await;
    assert!(result.is_ok());

    // Verify token was saved under participant_context_id ("context-1"), not participant_id
    let participant_ctx = ParticipantContext::builder().id("context-1").build();
    let saved_token = token_store.get_token(&participant_ctx, "flow-1").await;
    assert!(saved_token.is_ok());

    let token_data = saved_token.unwrap();
    assert_eq!(token_data.identifier, "flow-1");
    assert_eq!(token_data.participant_context, "context-1");
    assert_eq!(token_data.token, "access-token-value");
    assert_eq!(token_data.refresh_token.as_deref(), Some("refresh-token-value"));
    assert_eq!(
        token_data.refresh_endpoint.as_deref(),
        Some("https://example.com/refresh")
    );
    assert_eq!(token_data.endpoint, data_endpoint);
}

/// Verifies that on_started keys the saved token on participant_context_id, not participant_id.
///
/// These two fields have distinct meanings: participant_id is the DID/identity of the participant
/// (e.g. "did:web:consumer.example.com") while participant_context_id is the local tenant key
/// used for store isolation (e.g. "ctx-abc123"). Using participant_id as the store key would cause
/// every subsequent get_token lookup (which uses participant_context_id) to miss.
#[tokio::test]
async fn test_on_started_stores_token_under_participant_context_id() {
    let token_store = Arc::new(MemoryTokenStore::new());
    let token_manager = create_jwt_token_manager();
    let handler = SigletDataFlowHandler::builder()
        .token_store(token_store.clone())
        .token_manager(token_manager)
        .dataplane_id("test-dataplane")
        .transfer_type_mappings(http_pull_mappings())
        .build();

    let expires_at = Utc::now() + TimeDelta::hours(1);
    let expires_in_seconds = (expires_at.timestamp() - Utc::now().timestamp()).to_string();

    let data_address = DataAddress::builder()
        .endpoint_type("HttpData")
        .endpoint("https://example.com/data")
        .endpoint_properties(vec![
            create_endpoint_property("authorization", "token-value"),
            create_endpoint_property("refreshToken", "refresh-value"),
            create_endpoint_property("refreshEndpoint", "https://example.com/refresh"),
            create_endpoint_property("expiresIn", &expires_in_seconds),
        ])
        .build();

    // Use clearly distinct values so any mix-up is immediately visible
    let flow = DataFlow::builder()
        .id("flow-distinct")
        .participant_id("did:web:consumer.example.com") // identity DID — NOT the store key
        .participant_context_id("ctx-abc123") // local context — IS the store key
        .profile("http-pull")
        .agreement_id("agreement-1")
        .dataset_id("dataset-1")
        .dataspace_context("dataspace-1")
        .counter_party_id("did:web:provider.example.com")
        .control_plane_id("control-plane-1")
        .data_address(data_address)
        .kind(DataFlowType::Provider)
        .build();

    let context = MemoryContext;
    let mut tx = context.begin().await.unwrap();
    handler.on_started(&mut tx, &flow).await.unwrap();

    // Must be retrievable via participant_context_id
    let ctx_by_context_id = ParticipantContext::builder().id("ctx-abc123").build();
    let saved = token_store.get_token(&ctx_by_context_id, "flow-distinct").await;
    assert!(saved.is_ok(), "token should be found under participant_context_id");
    assert_eq!(saved.unwrap().participant_context, "ctx-abc123");

    // Must NOT be retrievable via participant_id
    let ctx_by_participant_id = ParticipantContext::builder().id("did:web:consumer.example.com").build();
    let missing = token_store.get_token(&ctx_by_participant_id, "flow-distinct").await;
    assert!(missing.is_err(), "token must not be stored under participant_id");
}

#[tokio::test]
async fn test_on_started_without_data_address_succeeds() {
    let token_store = Arc::new(MemoryTokenStore::new());
    let token_manager = create_jwt_token_manager();
    let handler = SigletDataFlowHandler::builder()
        .token_store(token_store)
        .token_manager(token_manager)
        .dataplane_id("test-dataplane")
        .transfer_type_mappings(http_pull_mappings())
        .build();

    let flow = create_test_flow("flow-1", "participant-1", "http-pull");

    let context = MemoryContext;
    let mut tx = context.begin().await.unwrap();

    let result = handler.on_started(&mut tx, &flow).await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn test_on_started_missing_endpoint_errors() {
    let token_store = Arc::new(MemoryTokenStore::new());
    let token_manager = create_jwt_token_manager();
    let handler = SigletDataFlowHandler::builder()
        .token_store(token_store)
        .token_manager(token_manager)
        .dataplane_id("test-dataplane")
        .transfer_type_mappings(http_pull_mappings())
        .build();

    let data_address = DataAddress::builder()
        .endpoint_type("HttpData")
        .endpoint("https://example.com/data")
        .endpoint_properties(vec![])
        .build();

    let flow = create_test_flow_with_data_address("flow-1", "participant-1", "http-pull", data_address);

    let context = MemoryContext;
    let mut tx = context.begin().await.unwrap();

    let result = handler.on_started(&mut tx, &flow).await;
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("authorization"));
}

#[tokio::test]
async fn test_on_started_missing_token_errors() {
    let token_store = Arc::new(MemoryTokenStore::new());
    let token_manager = create_jwt_token_manager();
    let handler = SigletDataFlowHandler::builder()
        .token_store(token_store)
        .token_manager(token_manager)
        .dataplane_id("test-dataplane")
        .transfer_type_mappings(http_pull_mappings())
        .build();

    let data_address = DataAddress::builder()
        .endpoint_type("HttpData")
        .endpoint("https://example.com/data")
        .endpoint_properties(vec![])
        .build();

    let flow = create_test_flow_with_data_address("flow-1", "participant-1", "http-pull", data_address);

    let context = MemoryContext;
    let mut tx = context.begin().await.unwrap();

    let result = handler.on_started(&mut tx, &flow).await;
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("authorization"));
}

// ============================================================================
// Optional Token Renewal Properties Tests (DPS Token Renewal profile)
// ============================================================================

/// Builds a consumer-side handler over `token_store` for the DPS `http-pull` transfer type.
fn consumer_handler(token_store: Arc<MemoryTokenStore>) -> SigletDataFlowHandler<MemoryTransaction> {
    SigletDataFlowHandler::builder()
        .token_store(token_store)
        .token_manager(create_jwt_token_manager())
        .dataplane_id("test-dataplane")
        .transfer_type_mappings(http_pull_mappings())
        .build()
}

/// Builds an `http-pull` flow whose data address carries the given endpoint properties.
fn flow_with_properties(properties: &[(&str, &str)]) -> DataFlow {
    let data_address = DataAddress::builder()
        .endpoint_type("HttpData")
        .endpoint("https://example.com/data")
        .endpoint_properties(
            properties
                .iter()
                .map(|(name, value)| create_endpoint_property(name, value))
                .collect(),
        )
        .build();
    create_test_flow_with_data_address("flow-1", "participant-1", "http-pull", data_address)
}

async fn stored_token(token_store: &MemoryTokenStore) -> TokenData {
    let participant_ctx = ParticipantContext::builder().id("context-1").build();
    token_store.get_token(&participant_ctx, "flow-1").await.unwrap()
}

/// The renewal properties are optional: a data address with only `authorization` is stored as is.
#[tokio::test]
async fn test_on_started_stores_token_without_renewal_properties() {
    let token_store = Arc::new(MemoryTokenStore::new());
    let handler = consumer_handler(token_store.clone());
    let flow = flow_with_properties(&[("authorization", "access-token")]);

    let mut tx = MemoryContext.begin().await.unwrap();
    handler.on_started(&mut tx, &flow).await.unwrap();

    let saved = stored_token(&token_store).await;
    assert_eq!(saved.token, "access-token");
    assert_eq!(saved.endpoint, "https://example.com/data");
    assert_eq!(saved.refresh_token, None);
    assert_eq!(saved.expires_at, None);
    assert_eq!(saved.refresh_endpoint, None);
}

/// An `expiresIn` without a `refreshToken` is kept, so the token is served until it expires.
#[tokio::test]
async fn test_on_started_stores_expires_in_without_refresh_token() {
    let token_store = Arc::new(MemoryTokenStore::new());
    let handler = consumer_handler(token_store.clone());
    let flow = flow_with_properties(&[("authorization", "access-token"), ("expiresIn", "3600")]);

    let mut tx = MemoryContext.begin().await.unwrap();
    handler.on_started(&mut tx, &flow).await.unwrap();

    let saved = stored_token(&token_store).await;
    assert!(saved.expires_at.is_some_and(|expires_at| expires_at > Utc::now()));
    assert_eq!(saved.refresh_token, None);
    assert_eq!(saved.refresh_endpoint, None);
}

/// Without a `refreshEndpoint` the token is refreshed at the data address `endpoint`.
#[tokio::test]
async fn test_on_started_defaults_refresh_endpoint_to_endpoint() {
    let token_store = Arc::new(MemoryTokenStore::new());
    let handler = consumer_handler(token_store.clone());
    let flow = flow_with_properties(&[
        ("authorization", "access-token"),
        ("refreshToken", "refresh-token"),
        ("expiresIn", "3600"),
    ]);

    let mut tx = MemoryContext.begin().await.unwrap();
    handler.on_started(&mut tx, &flow).await.unwrap();

    let saved = stored_token(&token_store).await;
    assert_eq!(saved.refresh_token.as_deref(), Some("refresh-token"));
    assert_eq!(saved.refresh_endpoint.as_deref(), Some("https://example.com/data"));
}

/// `expiresIn` is required when a `refreshToken` is present.
#[tokio::test]
async fn test_on_started_rejects_refresh_token_without_expires_in() {
    let token_store = Arc::new(MemoryTokenStore::new());
    let handler = consumer_handler(token_store.clone());
    let flow = flow_with_properties(&[("authorization", "access-token"), ("refreshToken", "refresh-token")]);

    let mut tx = MemoryContext.begin().await.unwrap();
    let result = handler.on_started(&mut tx, &flow).await;

    assert!(
        matches!(&result, Err(HandlerError::InvalidRequest(msg)) if msg.contains("expiresIn")),
        "{result:?}"
    );
    let participant_ctx = ParticipantContext::builder().id("context-1").build();
    assert!(token_store.get_token(&participant_ctx, "flow-1").await.is_err());
}

/// The defaulted refresh endpoint is called on refresh, so it is checked against the refresh
/// endpoint policy like an explicit one (HTTPS only by default).
#[tokio::test]
async fn test_on_started_checks_defaulted_refresh_endpoint_against_policy() {
    let token_store = Arc::new(MemoryTokenStore::new());
    let handler = consumer_handler(token_store.clone());
    let data_address = DataAddress::builder()
        .endpoint_type("HttpData")
        .endpoint("http://example.com/data")
        .endpoint_properties(vec![
            create_endpoint_property("authorization", "access-token"),
            create_endpoint_property("refreshToken", "refresh-token"),
            create_endpoint_property("expiresIn", "3600"),
        ])
        .build();
    let flow = create_test_flow_with_data_address("flow-1", "participant-1", "http-pull", data_address);

    let mut tx = MemoryContext.begin().await.unwrap();
    let error = handler.on_started(&mut tx, &flow).await.unwrap_err().to_string();
    assert!(error.contains("Refresh endpoint rejected by policy"), "{error}");

    let participant_ctx = ParticipantContext::builder().id("context-1").build();
    assert!(token_store.get_token(&participant_ctx, "flow-1").await.is_err());
}

/// Consumer side of resume: a data address without renewal properties is stored as on started.
#[tokio::test]
async fn test_on_resume_consumer_stores_token_without_renewal_properties() {
    let token_store = Arc::new(MemoryTokenStore::new());
    let handler = consumer_handler(token_store.clone());
    let mut flow = flow_with_properties(&[("authorization", "resumed-access-token")]);
    flow.kind = DataFlowType::Consumer;
    flow.state = DataFlowState::Suspended;

    let mut tx = MemoryContext.begin().await.unwrap();
    let resumed = handler.on_resume(&mut tx, &flow).await.unwrap();
    assert_eq!(resumed.state, DataFlowState::Started);

    let saved = stored_token(&token_store).await;
    assert_eq!(saved.token, "resumed-access-token");
    assert_eq!(saved.refresh_token, None);
}

// ============================================================================
// Endpoint Mapping Tests
// ============================================================================

#[tokio::test]
async fn test_on_start_endpoint_mapping_resolves_by_metadata() {
    let handler = SigletDataFlowHandler::builder()
        .token_store(Arc::new(MemoryTokenStore::new()))
        .token_manager(create_jwt_token_manager())
        .dataplane_id("test-dataplane")
        .transfer_type_mappings(s3_pull_mappings_with_endpoints())
        .build();

    let mut metadata = HashMap::new();
    metadata.insert("app".to_string(), Value::String("app1".to_string()));

    let flow = DataFlow::builder()
        .id("flow-1")
        .participant_id("participant-1")
        .profile("s3-pull")
        .agreement_id("agreement-1")
        .dataset_id("dataset-1")
        .dataspace_context("dataspace-1")
        .counter_party_id("counter-party-1")
        .control_plane_id("control-plane-1")
        .participant_context_id("context-1")
        .metadata(metadata)
        .kind(DataFlowType::Provider)
        .build();

    let context = MemoryContext;
    let mut tx = context.begin().await.unwrap();
    let response = handler.on_start(&mut tx, &flow).await.unwrap();

    let data_address = response.data_address.expect("Data address should be present");
    assert_eq!(
        data_address.endpoint,
        "https://s3.eu-west-1.amazonaws.com/climate-bucket"
    );
}

#[tokio::test]
async fn test_on_start_endpoint_mapping_selects_correct_entry() {
    let handler = SigletDataFlowHandler::builder()
        .token_store(Arc::new(MemoryTokenStore::new()))
        .token_manager(create_jwt_token_manager())
        .dataplane_id("test-dataplane")
        .transfer_type_mappings(s3_pull_mappings_with_endpoints())
        .build();

    let mut metadata = HashMap::new();
    metadata.insert("app".to_string(), Value::String("app2".to_string()));

    let flow = DataFlow::builder()
        .id("flow-2")
        .participant_id("participant-1")
        .profile("s3-pull")
        .agreement_id("agreement-1")
        .dataset_id("dataset-1")
        .dataspace_context("dataspace-1")
        .counter_party_id("counter-party-1")
        .control_plane_id("control-plane-1")
        .participant_context_id("context-1")
        .metadata(metadata)
        .kind(DataFlowType::Provider)
        .build();

    let context = MemoryContext;
    let mut tx = context.begin().await.unwrap();
    let response = handler.on_start(&mut tx, &flow).await.unwrap();

    let data_address = response.data_address.expect("Data address should be present");
    assert_eq!(
        data_address.endpoint,
        "https://s3.us-east-1.amazonaws.com/finance-bucket"
    );
}

#[tokio::test]
async fn test_on_start_endpoint_mapping_errors_on_no_match() {
    let handler = SigletDataFlowHandler::builder()
        .token_store(Arc::new(MemoryTokenStore::new()))
        .token_manager(create_jwt_token_manager())
        .dataplane_id("test-dataplane")
        .transfer_type_mappings(s3_pull_mappings_with_endpoints())
        .build();

    // metadata key present but value does not match any configured mapping
    let mut metadata = HashMap::new();
    metadata.insert("app".to_string(), Value::String("app-unknown".to_string()));

    let flow = DataFlow::builder()
        .id("flow-3")
        .participant_id("participant-1")
        .profile("s3-pull")
        .agreement_id("agreement-1")
        .dataset_id("dataset-1")
        .dataspace_context("dataspace-1")
        .counter_party_id("counter-party-1")
        .control_plane_id("control-plane-1")
        .participant_context_id("context-1")
        .metadata(metadata)
        .kind(DataFlowType::Provider)
        .build();

    let context = MemoryContext;
    let mut tx = context.begin().await.unwrap();
    let result = handler.on_start(&mut tx, &flow).await;

    assert!(result.is_err(), "should error when no mapping matches");
}

#[tokio::test]
async fn test_on_start_endpoint_mapping_errors_on_missing_key() {
    let handler = SigletDataFlowHandler::builder()
        .token_store(Arc::new(MemoryTokenStore::new()))
        .token_manager(create_jwt_token_manager())
        .dataplane_id("test-dataplane")
        .transfer_type_mappings(s3_pull_mappings_with_endpoints())
        .build();

    // metadata does not contain the key the mappings look for at all
    let flow = DataFlow::builder()
        .id("flow-no-meta")
        .participant_id("participant-1")
        .profile("s3-pull")
        .agreement_id("agreement-1")
        .dataset_id("dataset-1")
        .dataspace_context("dataspace-1")
        .counter_party_id("counter-party-1")
        .control_plane_id("control-plane-1")
        .participant_context_id("context-1")
        .kind(DataFlowType::Provider)
        .build();

    let context = MemoryContext;
    let mut tx = context.begin().await.unwrap();
    let result = handler.on_start(&mut tx, &flow).await;

    assert!(result.is_err(), "should error when metadata key is absent");
}

#[tokio::test]
async fn test_on_start_endpoint_mapping_arbitrary_metadata_key() {
    // Endpoint mappings can use any metadata key, not just well-known fields
    let mut transfer_type_mappings = HashMap::new();
    transfer_type_mappings.insert(
        "s3-pull".to_string(),
        TransferType::builder()
            .transfer_type("s3-pull".to_string())
            .endpoint_type("AmazonS3".to_string())
            .token_source(TokenSource::Provider)
            .endpoint_mappings(vec![
                EndpointMapping::builder()
                    .key("customBucketId".to_string())
                    .value("bucket-xyz".to_string())
                    .endpoint("https://s3.example.com/xyz-bucket".to_string())
                    .build(),
            ])
            .build(),
    );

    let handler = SigletDataFlowHandler::builder()
        .token_store(Arc::new(MemoryTokenStore::new()))
        .token_manager(create_jwt_token_manager())
        .dataplane_id("test-dataplane")
        .transfer_type_mappings(transfer_type_mappings)
        .build();

    let mut metadata = HashMap::new();
    metadata.insert("customBucketId".to_string(), Value::String("bucket-xyz".to_string()));

    let flow = DataFlow::builder()
        .id("flow-custom")
        .participant_id("participant-1")
        .profile("s3-pull")
        .agreement_id("agreement-1")
        .dataset_id("dataset-1")
        .dataspace_context("dataspace-1")
        .counter_party_id("counter-party-1")
        .control_plane_id("control-plane-1")
        .participant_context_id("context-1")
        .metadata(metadata)
        .kind(DataFlowType::Provider)
        .build();

    let context = MemoryContext;
    let mut tx = context.begin().await.unwrap();
    let response = handler.on_start(&mut tx, &flow).await.unwrap();

    let data_address = response.data_address.expect("Data address should be present");
    assert_eq!(data_address.endpoint, "https://s3.example.com/xyz-bucket");
}

#[tokio::test]
async fn test_on_start_static_endpoint_when_no_mappings() {
    // Sanity check: existing static-endpoint behavior is unchanged when no mappings are configured
    let handler = SigletDataFlowHandler::builder()
        .token_store(Arc::new(MemoryTokenStore::new()))
        .token_manager(create_jwt_token_manager())
        .dataplane_id("test-dataplane")
        .transfer_type_mappings(http_pull_mappings())
        .build();

    let flow = create_test_flow("flow-static", "participant-1", "http-pull");

    let context = MemoryContext;
    let mut tx = context.begin().await.unwrap();
    let response = handler.on_start(&mut tx, &flow).await.unwrap();

    let data_address = response.data_address.expect("Data address should be present");
    assert_eq!(data_address.endpoint, "https://pull.example.com");
}

/// Decodes the JWT payload from the authorization property of a DataFlowStatusMessage.
fn decode_jwt_payload(response: &dataplane_sdk::core::model::messages::DataFlowStatusMessage) -> Value {
    let data_address = response.data_address.as_ref().expect("Data address should be present");
    let token = data_address
        .get_property("authorization")
        .expect("Authorization token should be present");
    let parts: Vec<&str> = token.split('.').collect();
    assert_eq!(parts.len(), 3, "JWT should have 3 parts");
    let payload_bytes = URL_SAFE_NO_PAD.decode(parts[1]).expect("Failed to decode JWT payload");
    serde_json::from_slice(&payload_bytes).expect("Failed to parse JWT payload")
}

/// Helper to create a JwtTokenManager with real JWT generator/verifier for testing
fn create_jwt_token_manager() -> Arc<JwtTokenManager> {
    let fixed_time = DateTime::from_timestamp(1000000000, 0).unwrap();
    let clock = Arc::new(MockClock::new(fixed_time)) as Arc<dyn Clock>;

    let keypair = generate_ed25519_keypair_pem().expect("Failed to generate test keypair");

    let signing_resolver = Arc::new(
        StaticSigningKeyResolver::builder()
            .key(keypair.private_key.clone())
            .kid("test_kid_1")
            .key_format(KeyFormat::PEM)
            .build(),
    );

    let verification_resolver = Arc::new(
        StaticVerificationKeyResolver::builder()
            .key(keypair.public_key.clone())
            .key_format(KeyFormat::PEM)
            .build(),
    );

    let generator = Arc::new(
        LocalJwtGenerator::builder()
            .signing_key_resolver(signing_resolver)
            .signing_algorithm(SigningAlgorithm::EdDSA)
            .clock(clock.clone())
            .build(),
    );

    let verifier = Arc::new(
        LocalJwtVerifier::builder()
            .verification_key_resolver(verification_resolver)
            .signing_algorithm(SigningAlgorithm::EdDSA)
            .leeway_seconds(86400 * 365 * 30) // 30-years leeway for testing with mock times
            .build(),
    );

    let token_store = Arc::new(MemoryRenewableTokenStore::new());

    let secret = ValidatedServerSecret::try_from(b"this_is_exactly_32bytes_long!!!!".to_vec()).unwrap();
    Arc::new(
        JwtTokenManager::builder()
            .issuer("did:web:issuer.com")
            .refresh_endpoint("http://localhost:8080/refresh")
            .server_secret(secret)
            .token_duration(3600) // 1 hour
            .renewal_token_duration(86400) // 24 hours
            .clock(clock)
            .token_store(token_store)
            .token_generator(generator)
            .client_verifier(verifier.clone())
            .provider_verifier(verifier)
            .jwk_set_provider(Arc::new(NoOpJwkSetProvider))
            .build(),
    )
}

/// Helper to create endpoint properties for DataAddress
fn create_endpoint_property(name: &str, value: &str) -> EndpointProperty {
    EndpointProperty::builder().name(name).value(value).build()
}

/// Helper function to create a test DataFlow with required fields
fn create_test_flow(id: &str, participant_id: &str, transfer_type: &str) -> DataFlow {
    let mut metadata = HashMap::new();
    metadata.insert("key1".to_string(), Value::String("value1".to_string()));
    metadata.insert("key2".to_string(), Value::String("value2".to_string()));
    DataFlow::builder()
        .id(id)
        .participant_id(participant_id)
        .profile(transfer_type)
        .agreement_id("agreement-1")
        .dataset_id("dataset-1")
        .dataspace_context("dataspace-1")
        .counter_party_id("counter-party-1")
        .control_plane_id("control-plane-1")
        .participant_context_id("context-1")
        .metadata(metadata)
        .kind(DataFlowType::Provider)
        .build()
}

/// Helper function to create a test DataFlow with data address
fn create_test_flow_with_data_address(
    id: &str,
    participant_id: &str,
    transfer_type: &str,
    data_address: DataAddress,
) -> DataFlow {
    DataFlow::builder()
        .id(id)
        .participant_id(participant_id)
        .profile(transfer_type)
        .agreement_id("agreement-1")
        .dataset_id("dataset-1")
        .dataspace_context("dataspace-1")
        .counter_party_id("counter-party-1")
        .control_plane_id("control-plane-1")
        .participant_context_id("context-1")
        .data_address(data_address)
        .kind(DataFlowType::Provider)
        .build()
}

/// Helper to build transfer type mappings for http-pull tests
fn http_pull_mappings() -> HashMap<String, TransferType> {
    let mut mappings = HashMap::new();
    mappings.insert(
        "http-pull".to_string(),
        TransferType::builder()
            .transfer_type("http-pull".to_string())
            .endpoint_type("HTTP".to_string())
            .endpoint("https://pull.example.com".to_string())
            .token_source(TokenSource::Provider)
            .build(),
    );
    mappings
}

/// Helper to build s3-pull transfer type mappings keyed by a metadata field
fn s3_pull_mappings_with_endpoints() -> HashMap<String, TransferType> {
    let mut mappings = HashMap::new();
    mappings.insert(
        "s3-pull".to_string(),
        TransferType::builder()
            .transfer_type("s3-pull".to_string())
            .endpoint_type("AmazonS3".to_string())
            .token_source(TokenSource::Provider)
            .endpoint_mappings(vec![
                EndpointMapping::builder()
                    .key("app".to_string())
                    .value("app1".to_string())
                    .endpoint("https://s3.eu-west-1.amazonaws.com/climate-bucket".to_string())
                    .build(),
                EndpointMapping::builder()
                    .key("app".to_string())
                    .value("app2".to_string())
                    .endpoint("https://s3.us-east-1.amazonaws.com/finance-bucket".to_string())
                    .build(),
            ])
            .build(),
    );
    mappings
}

// ===========================================================================
// Claim Mapping Tests
// ===========================================================================

fn claim_mapping(from: &str, to: &str) -> ClaimMapping {
    ClaimMapping::builder().from(from).to(to).build()
}

/// Builds `http-pull` mappings carrying the given root claim mappings.
fn http_pull_mappings_with_claims(claim_mappings: Vec<ClaimMapping>) -> HashMap<String, TransferType> {
    let mut mappings = HashMap::new();
    mappings.insert(
        "http-pull".to_string(),
        TransferType::builder()
            .transfer_type("http-pull".to_string())
            .endpoint_type("HTTP".to_string())
            .endpoint("https://pull.example.com".to_string())
            .token_source(TokenSource::Provider)
            .claim_mappings(claim_mappings)
            .build(),
    );
    mappings
}

/// Runs `on_start` with the given transfer types and returns the decoded JWT payload.
async fn start_and_decode(mappings: HashMap<String, TransferType>, flow: &DataFlow) -> Value {
    let handler = SigletDataFlowHandler::builder()
        .token_store(Arc::new(MemoryTokenStore::new()))
        .token_manager(create_jwt_token_manager())
        .dataplane_id("test-dataplane")
        .transfer_type_mappings(mappings)
        .build();

    let context = MemoryContext;
    let mut tx = context.begin().await.unwrap();
    let response = handler.on_start(&mut tx, flow).await.expect("on_start should succeed");
    decode_jwt_payload(&response)
}

#[tokio::test]
async fn test_on_start_mapped_claim_in_jwt() {
    let mappings = http_pull_mappings_with_claims(vec![
        claim_mapping("flow.participantId", "mappedParticipant"),
        claim_mapping("'urn:asset:' + flow.datasetId", "assetUrn"),
    ]);
    let flow = create_test_flow("flow-1", "participant-1", "http-pull");

    let payload = start_and_decode(mappings, &flow).await;

    assert_eq!(payload["mappedParticipant"], Value::String("participant-1".to_string()));
    assert_eq!(payload["assetUrn"], Value::String("urn:asset:dataset-1".to_string()));
    // The built-in flow claims are untouched, and the flow's metadata still stays out.
    assert_eq!(payload[CLAIM_AGREEMENT_ID], Value::String("agreement-1".to_string()));
    assert_eq!(payload["key1"], Value::Null);
}

#[tokio::test]
async fn test_on_start_mapped_claim_preserves_json_types() {
    // Claim values are flattened into the JWT payload as real JSON, so a list stays a list rather
    // than being stringified.
    let mappings = http_pull_mappings_with_claims(vec![
        claim_mapping("['a', 'b']", "list"),
        claim_mapping("{'nested': flow.datasetId}", "object"),
        claim_mapping("size(flow.labels)", "labelCount"),
        claim_mapping("flow.suspensionReason == null", "notSuspended"),
    ]);
    let flow = create_test_flow("flow-1", "participant-1", "http-pull");

    let payload = start_and_decode(mappings, &flow).await;

    assert!(payload["list"].is_array(), "expected an array, got {}", payload["list"]);
    assert_eq!(payload["list"], serde_json::json!(["a", "b"]));
    assert_eq!(payload["object"], serde_json::json!({"nested": "dataset-1"}));
    assert_eq!(payload["labelCount"], serde_json::json!(0));
    assert_eq!(payload["notSuspended"], Value::Bool(true));
}

/// The DPS Access Token Claims profile requires `dataFlowId` on every access token, so it is also
/// set on tokens issued for push transfers, which carry no other flow claims.
#[tokio::test]
async fn test_on_prepare_token_contains_data_flow_id() {
    let handler = SigletDataFlowHandler::builder()
        .token_store(Arc::new(MemoryTokenStore::new()))
        .token_manager(create_jwt_token_manager())
        .dataplane_id("test-dataplane")
        .transfer_type_mappings(http_push_mappings())
        .build();
    let mut flow = create_test_flow("flow-1", "participant-1", "http-push");
    flow.kind = DataFlowType::Consumer;

    let mut tx = MemoryContext.begin().await.unwrap();
    let response = handler.on_prepare(&mut tx, &flow).await.unwrap();
    let payload = decode_jwt_payload(&response);

    assert_eq!(payload[CLAIM_DATA_FLOW_ID], Value::String("flow-1".to_string()));
    assert_eq!(payload[CLAIM_AGREEMENT_ID], Value::Null);
}

/// Deployments that already added `dataFlowId` through a claim mapping keep the same value.
#[tokio::test]
async fn test_on_start_data_flow_id_claim_mapping_is_compatible() {
    let mappings = http_pull_mappings_with_claims(vec![claim_mapping("flow.id", CLAIM_DATA_FLOW_ID)]);
    let flow = create_test_flow("flow-1", "participant-1", "http-pull");

    let payload = start_and_decode(mappings, &flow).await;

    assert_eq!(payload[CLAIM_DATA_FLOW_ID], Value::String("flow-1".to_string()));
}

#[tokio::test]
async fn test_on_start_mapped_claim_overrides_builtin_claim() {
    let mappings = http_pull_mappings_with_claims(vec![claim_mapping(
        "'urn:uuid:' + flow.agreementId",
        CLAIM_AGREEMENT_ID,
    )]);
    let flow = create_test_flow("flow-1", "participant-1", "http-pull");

    let payload = start_and_decode(mappings, &flow).await;

    assert_eq!(
        payload[CLAIM_AGREEMENT_ID],
        Value::String("urn:uuid:agreement-1".to_string())
    );
}

#[tokio::test]
async fn test_on_start_endpoint_claim_mapping_overrides_root_in_jwt() {
    // Root mappings apply to every endpoint; the matched endpoint mapping wins on a shared key.
    let mut mappings = HashMap::new();
    mappings.insert(
        "s3-pull".to_string(),
        TransferType::builder()
            .transfer_type("s3-pull".to_string())
            .endpoint_type("AmazonS3".to_string())
            .token_source(TokenSource::Provider)
            .claim_mappings(vec![
                claim_mapping("flow.profile", "profile"),
                claim_mapping("'eu-west-1'", "zone"),
            ])
            .endpoint_mappings(vec![
                EndpointMapping::builder()
                    .key("app".to_string())
                    .value("app1".to_string())
                    .endpoint("https://s3.eu-west-1.amazonaws.com/climate-bucket".to_string())
                    .build(),
                EndpointMapping::builder()
                    .key("app".to_string())
                    .value("app2".to_string())
                    .endpoint("https://s3.us-east-1.amazonaws.com/finance-bucket".to_string())
                    .claim_mappings(vec![claim_mapping("'us-east-1'", "zone")])
                    .build(),
            ])
            .build(),
    );

    let mut flow = create_test_flow("flow-1", "participant-1", "s3-pull");
    flow.metadata
        .insert("app".to_string(), Value::String("app2".to_string()));

    let handler = SigletDataFlowHandler::builder()
        .token_store(Arc::new(MemoryTokenStore::new()))
        .token_manager(create_jwt_token_manager())
        .dataplane_id("test-dataplane")
        .transfer_type_mappings(mappings)
        .build();

    let context = MemoryContext;
    let mut tx = context.begin().await.unwrap();
    let response = handler.on_start(&mut tx, &flow).await.unwrap();

    // The second endpoint mapping matched...
    assert_eq!(
        response.data_address.as_ref().unwrap().endpoint,
        "https://s3.us-east-1.amazonaws.com/finance-bucket"
    );

    let payload = decode_jwt_payload(&response);
    // ...so its claim mapping overrode the root one, while the other root mapping survived.
    assert_eq!(payload["zone"], Value::String("us-east-1".to_string()));
    assert_eq!(payload["profile"], Value::String("s3-pull".to_string()));
}

#[tokio::test]
async fn test_on_start_verifiable_credential_claim_in_jwt() {
    // The credential list arrives as a JSON-encoded string, as control planes commonly send it.
    let credentials = r#"[{"type":["VerifiableCredential","MembershipCredential"],
                           "credentialSubject":{"holderIdentifier":"BPNL0001"}},
                          {"type":["VerifiableCredential","DismantlerCredential"],
                           "credentialSubject":{"allowedBrands":["BMW","Audi"]}}]"#;

    let mappings = http_pull_mappings_with_claims(vec![
        claim_mapping(
            r#"flow.claims.vc.filter(c, "MembershipCredential" in c.type)[0].credentialSubject.holderIdentifier"#,
            "holderIdentifier",
        ),
        claim_mapping(
            r#"flow.claims.vc.filter(c, "DismantlerCredential" in c.type).map(c, c.credentialSubject.allowedBrands)[0]"#,
            "allowedBrands",
        ),
    ]);

    let mut flow = create_test_flow("flow-1", "participant-1", "http-pull");
    flow.claims
        .insert("vc".to_string(), Value::String(credentials.to_string()));

    let payload = start_and_decode(mappings, &flow).await;

    assert_eq!(payload["holderIdentifier"], Value::String("BPNL0001".to_string()));
    assert_eq!(payload["allowedBrands"], serde_json::json!(["BMW", "Audi"]));
}

#[tokio::test]
async fn test_on_start_credential_helper_functions_in_jwt() {
    // The array-form `credentialSubject` (a set of subjects) is what makes the naive
    // `credentialSubject.holderIdentifier` expression fail. The credential helpers normalize it, so
    // the ergonomic expression works end-to-end and produces a real claim in the signed JWT.
    let credentials = r#"[{"type":["VerifiableCredential","MembershipCredential"],
                           "credentialSubject":[{"holderIdentifier":"BPNL0001","status":"active"}]},
                          {"type":["VerifiableCredential","DismantlerCredential"],
                           "credentialSubject":[{"allowedBrands":["BMW","Audi"]}]}]"#;

    let mappings = http_pull_mappings_with_claims(vec![
        claim_mapping(
            "flow.claims.vc.withType('MembershipCredential').claim('holderIdentifier')",
            "holderIdentifier",
        ),
        claim_mapping(
            "flow.claims.vc.withType('DismantlerCredential').claim('allowedBrands')",
            "allowedBrands",
        ),
        claim_mapping("flow.claims.vc.hasClaim('status', 'active')", "membershipActive"),
    ]);

    let mut flow = create_test_flow("flow-1", "participant-1", "http-pull");
    flow.claims
        .insert("vc".to_string(), Value::String(credentials.to_string()));

    let payload = start_and_decode(mappings, &flow).await;

    assert_eq!(payload["holderIdentifier"], Value::String("BPNL0001".to_string()));
    // JSON type is preserved end-to-end through the signed JWT.
    assert_eq!(payload["allowedBrands"], serde_json::json!(["BMW", "Audi"]));
    assert_eq!(payload["membershipActive"], Value::Bool(true));
}

#[tokio::test]
async fn test_on_start_claim_mapping_error_fails_flow() {
    let mappings = http_pull_mappings_with_claims(vec![claim_mapping("flow.metadata.absent", "missing")]);
    let flow = create_test_flow("flow-1", "participant-1", "http-pull");

    let handler = SigletDataFlowHandler::builder()
        .token_store(Arc::new(MemoryTokenStore::new()))
        .token_manager(create_jwt_token_manager())
        .dataplane_id("test-dataplane")
        .transfer_type_mappings(mappings)
        .build();

    let context = MemoryContext;
    let mut tx = context.begin().await.unwrap();
    let result = handler.on_start(&mut tx, &flow).await;

    let error = result
        .expect_err("a failing required mapping must fail the flow")
        .to_string();
    assert!(error.contains("missing"), "error should name the claim: {error}");
}

#[tokio::test]
async fn test_on_start_optional_claim_mapping_is_skipped() {
    let mappings = http_pull_mappings_with_claims(vec![
        ClaimMapping::builder()
            .from("flow.metadata.absent")
            .to("missing")
            .optional(true)
            .build(),
        claim_mapping("flow.datasetId", "kept"),
    ]);
    let flow = create_test_flow("flow-1", "participant-1", "http-pull");

    let payload = start_and_decode(mappings, &flow).await;

    assert!(payload.get("missing").is_none(), "optional failure should be skipped");
    assert_eq!(payload["kept"], Value::String("dataset-1".to_string()));
}

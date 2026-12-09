use axum::{body::Body, http::Request};
use data_encoding::BASE64;
use hacienda_api::{router, ApiLimits, ApiState};
use hacienda_core::{
    auth::{authn::DevTokenResolver, AuthState},
    jobs::InMemoryJobStore,
    pii::{ModelConfig, PipelineConfig},
    redaction::{EnvKeyResolver, RedactionConfig, RedactionMode},
    HaciendaConfig, HaciendaFacade,
};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tower::ServiceExt;

const MODEL_ID: &str = "fastino/gliner2-privacy-filter-PII-multi";
const SOURCE: &str =
    "Maître Élodie Martin habite à Paris ; contact elodie.martin@example.fr ou +33 6 12 34 56 78.";
const CANARIES: [&str; 3] = [
    "Élodie Martin",
    "elodie.martin@example.fr",
    "+33 6 12 34 56 78",
];

#[tokio::test(flavor = "multi_thread")]
#[ignore = "loads the pinned GLiNER2 checkpoint; set HACIENDA_NER_MODEL_DIR"]
async fn pinned_gliner_protected_sync_and_async_routes_omit_source_pii() {
    let model_dir = std::env::var_os("HACIENDA_NER_MODEL_DIR")
        .expect("HACIENDA_NER_MODEL_DIR must point to the pinned checkpoint");
    let resolver = EnvKeyResolver::with_lookup(|name| match name {
        "HACIENDA_PSEUDONYM_ACTIVE_KEY" => Some("k1".to_owned()),
        "HACIENDA_PSEUDONYM_KEY_K1" => Some("07".repeat(64)),
        _ => None,
    });
    let config = HaciendaConfig::default().with_pii(PipelineConfig {
        redaction: RedactionConfig {
            mode: RedactionMode::Pseudonymize,
            ..Default::default()
        },
        model: ModelConfig {
            enabled: true,
            model_dir: Some(model_dir.into()),
            model_id: Some(MODEL_ID.to_owned()),
            ..Default::default()
        },
        ..Default::default()
    });
    let facade = Arc::new(
        HaciendaFacade::with_key_resolver(config, Arc::new(resolver), &[])
            .expect("the verified pinned model and pseudonym key must load"),
    );
    assert!(facade.ner_runtime_state().model_loaded);

    let jobs = InMemoryJobStore::new().into_arc();
    let auth = AuthState::new(Arc::new(DevTokenResolver)).with_enabled(false);
    let app = router(ApiState::new(facade, jobs, auth, ApiLimits::default()));
    let document = json!({
        "documents": [{
            "filename": "synthetic.txt",
            "mime_type": "text/plain",
            "content_base64": BASE64.encode(SOURCE.as_bytes())
        }]
    });

    let (status, sync_response) = send(
        &app,
        "POST",
        "/v1/documents/protected",
        document.to_string(),
    )
    .await;
    assert_eq!(status, 200);
    assert_safe_document_result(&sync_response);

    let (status, accepted) = send(
        &app,
        "POST",
        "/v1/documents/protected/async",
        document.to_string(),
    )
    .await;
    assert_eq!(status, 202);
    let job_id = accepted["job_id"].as_str().expect("accepted job id");

    let mut async_response = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(360);
    while tokio::time::Instant::now() < deadline {
        let (status, result) = send(
            &app,
            "GET",
            &format!("/v1/jobs/{job_id}/result"),
            String::new(),
        )
        .await;
        assert_eq!(status, 200);
        match result["status"].as_str() {
            Some("succeeded") => {
                async_response = Some(result["result"].clone());
                break;
            }
            Some("failed") => panic!("protected async document job failed"),
            Some("queued" | "running") => tokio::time::sleep(Duration::from_millis(250)).await,
            status => panic!("unexpected protected async job status: {status:?}"),
        }
    }
    let async_response =
        async_response.expect("protected async document job must finish within 6 minutes");
    assert_safe_document_result(&async_response);
}

async fn send(app: &axum::Router, method: &str, path: &str, body: String) -> (u16, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from(body))
                .expect("valid test request"),
        )
        .await
        .expect("router response");
    let status = response.status().as_u16();
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("bounded response body");
    let value = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body).expect("JSON response")
    };
    (status, value)
}

fn assert_safe_document_result(response: &Value) {
    let serialized = serde_json::to_string(response).expect("serializable response");
    for canary in CANARIES {
        assert!(
            !serialized.contains(canary),
            "protected response exposed synthetic PII canary {canary:?}"
        );
    }

    let document = &response["documents"][0];
    assert_ne!(document["content"], SOURCE, "content must be pseudonymized");
    let entities = document["entities"].as_array().expect("entity array");
    assert!(
        entities.iter().any(|entity| entity["source"] == "model"),
        "the loaded NER model must contribute a detected entity"
    );
    assert!(
        entities.iter().all(|entity| entity.get("text").is_none()),
        "protected entities must omit their original text"
    );
}

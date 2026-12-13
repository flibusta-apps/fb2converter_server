use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use fb2converter_server::{config::Config, get_router, AppState};
use std::path::PathBuf;
use tower::ServiceExt;

#[tokio::test]
async fn metrics_endpoint_exports_conversion_outcome() {
    let app = get_router(AppState::new(Config {
        api_key: "test-key".into(),
        sentry_dsn: None,
        fb2c_bin: PathBuf::new(),
        jobs_dir: PathBuf::new(),
        max_body_bytes: 0,
        body_read_timeout_secs: 1,
        fb2c_timeout_secs: 1,
        max_concurrent_conversions: 1,
        queue_wait_secs: 1,
        max_output_bytes: 0,
        job_max_disk_bytes: 1,
        body_idle_timeout_secs: 1,
        cleanup_max_age_secs: 60,
    }));

    let invalid_conversion = app
        .clone()
        .oneshot(
            Request::post("/invalid")
                .header("authorization", "test-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(invalid_conversion.status(), StatusCode::BAD_REQUEST);
    drop(invalid_conversion);

    let scrape = app
        .oneshot(Request::get("/metrics").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(scrape.status(), StatusCode::OK);
    let body = to_bytes(scrape.into_body(), 64 * 1024).await.unwrap();
    let output = std::str::from_utf8(&body).unwrap();

    assert!(
        output.lines().any(|line| {
            line.starts_with("fb2conversion_total{")
                && line.contains(r#"format="invalid""#)
                && line.contains(r#"outcome="bad_request""#)
                && line.ends_with(" 1")
        }),
        "missing labelled fb2conversion_total sample in /metrics:\n{output}"
    );

    for family in [
        "axum_http_requests_total",
        "axum_http_requests_duration_seconds",
        "axum_http_requests_pending",
    ] {
        assert!(
            output.contains(&format!("# TYPE {family} ")),
            "missing HTTP metric family {family} in /metrics:\n{output}"
        );
    }
}

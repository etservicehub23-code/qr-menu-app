use crate::auth::AppState;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::get;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;
use tower_sessions::SessionManagerLayer;
use tower_sessions_sqlx_store::PostgresStore;

/// Build a minimal router containing only the public menu route,
/// backed by a real Postgres pool (provided by sqlx::test) and an
/// in-memory object store (S3 not needed for the public menu path).
async fn menu_test_app(pool: PgPool) -> Router {
    let session_store = PostgresStore::new(pool.clone());
    session_store.migrate().await.unwrap();
    let session_layer = SessionManagerLayer::new(session_store);
    let s3: Arc<dyn object_store::ObjectStore> = Arc::new(object_store::memory::InMemory::new());
    let state = AppState {
        pool,
        base_url: "http://localhost:3000".to_string(),
        s3,
        s3_public_base: "http://localhost:9000/test".to_string(),
        auth_rate_limiter: Arc::new(crate::auth::AuthRateLimiter::new()),
        scan_buffer: Arc::new(Mutex::new(HashMap::new())),
    };
    Router::new()
        .route("/m/{slug}", get(crate::menu::public_menu))
        .layer(session_layer)
        .with_state(state)
}

/// A slug that was never inserted returns 404.
#[sqlx::test(migrations = "./migrations")]
async fn menu_nonexistent_slug_returns_404(pool: PgPool) {
    let app = menu_test_app(pool).await;
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/m/no-such-restaurant")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

/// An existing but unpublished restaurant is hidden from the public — 404.
#[sqlx::test(migrations = "./migrations")]
async fn menu_unpublished_restaurant_returns_404(pool: PgPool) {
    sqlx::query("INSERT INTO users (email, password_hash) VALUES ('owner@test.local', 'x')")
        .execute(&pool)
        .await
        .unwrap();
    let owner_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE email = 'owner@test.local'")
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO restaurants (owner_id, name, slug, is_published) \
         VALUES ($1, 'Draft Place', 'draft-place', false)",
    )
    .bind(owner_id)
    .execute(&pool)
    .await
    .unwrap();

    let app = menu_test_app(pool).await;
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/m/draft-place")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

/// Verifies scan_flush_bound() preserves u32 values without narrowing to i32.
/// A regression to `count as i32` produces i32::MIN at i32::MAX+1 and -1 at u32::MAX,
/// silently zeroing those generate_series calls and dropping buffered scan batches.
/// The boundary #[test] tests the production conversion; the sqlx::test runs the SQL.
#[test]
fn scan_flush_bound_boundaries() {
    // Boundary values that distinguish i64::from from the regressed `count as i32` cast.
    assert_eq!(crate::scan_flush_bound(0), 0_i64);
    assert_eq!(
        crate::scan_flush_bound(i32::MAX as u32),
        i64::from(i32::MAX)
    );
    // i32::MAX+1 would overflow to i32::MIN (-2147483648) with `count as i32`:
    assert_eq!(
        crate::scan_flush_bound(i32::MAX as u32 + 1),
        2_147_483_648_i64
    );
    // u32::MAX would become -1 with `count as i32`:
    assert_eq!(crate::scan_flush_bound(u32::MAX), 4_294_967_295_i64);
}

/// Integration test: the flush SQL runs without error and inserts the expected row count.
/// Uses the same scan_flush_bound() function as the production background task.
#[sqlx::test(migrations = "./migrations")]
async fn scan_flush_bigint_bound_does_not_overflow(pool: PgPool) {
    // Seed a user and restaurant for the FK constraint.
    sqlx::query("INSERT INTO users (email, password_hash) VALUES ('flushbig@test.local', 'x')")
        .execute(&pool)
        .await
        .unwrap();
    let owner_id: i64 =
        sqlx::query_scalar("SELECT id FROM users WHERE email = 'flushbig@test.local'")
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO restaurants (owner_id, name, slug, is_published) \
         VALUES ($1, 'Big Flush', 'big-flush', true)",
    )
    .bind(owner_id)
    .execute(&pool)
    .await
    .unwrap();
    let restaurant_id: i64 =
        sqlx::query_scalar("SELECT id FROM restaurants WHERE slug = 'big-flush'")
            .fetch_one(&pool)
            .await
            .unwrap();

    // Run the actual flush SQL (same statement as the background task) with a small count.
    // Verifies the query string, $2::bigint binding, and FK constraint all work correctly.
    let count: u32 = 3;
    let result = sqlx::query(
        "INSERT INTO menu_scans (restaurant_id) \
         SELECT $1 FROM generate_series(1, $2::bigint)",
    )
    .bind(restaurant_id)
    .bind(crate::scan_flush_bound(count))
    .execute(&pool)
    .await;
    assert!(
        result.is_ok(),
        "flush SQL must not error: {:?}",
        result.err()
    );
    assert_eq!(result.unwrap().rows_affected(), 3);
}

/// A published restaurant is visible to the public — 200 with restaurant name in body.
#[sqlx::test(migrations = "./migrations")]
async fn menu_published_restaurant_returns_200(pool: PgPool) {
    sqlx::query("INSERT INTO users (email, password_hash) VALUES ('owner2@test.local', 'x')")
        .execute(&pool)
        .await
        .unwrap();
    let owner_id: i64 =
        sqlx::query_scalar("SELECT id FROM users WHERE email = 'owner2@test.local'")
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO restaurants (owner_id, name, slug, is_published) \
         VALUES ($1, 'Open Place', 'open-place', true)",
    )
    .bind(owner_id)
    .execute(&pool)
    .await
    .unwrap();

    let app = menu_test_app(pool).await;
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/m/open-place")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body_bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let body_str = std::str::from_utf8(&body_bytes).unwrap();
    assert!(
        body_str.contains("Open Place"),
        "response body should contain the restaurant name"
    );
}

//! 口。すべて `/api/tenko-book/…` (auth-worker の `/alc-proxy` が `/api/…` のまま Service Binding で転送する)。
//!
//! - `GET /api/tenko-book/health` — **認可の外** (`{"ok":true}`)。worker は DB に繋がずに返す
//! - `GET /api/tenko-book/me` — 認可の内側 (tenant ヘッダー + AuthUser)。tenant_id と email を返す
//!   (front の雛形の疎通確認用)
//!
//! 新しい口は認可の内側 (`tenant_router`) に足す。

use alc_core_wasm::{require_tenant_header, AuthUser};
use axum::routing::get;
use axum::{middleware, Extension, Json, Router};
use serde_json::{json, Value};

use crate::auth::require_auth_user;

/// 認可の外に置く唯一の口 (worker はこの path だけ DB に繋がない)
pub const HEALTH_PATH: &str = "/api/tenko-book/health";

/// 全体の router。health は認可の外、それ以外の `/api/…` は tenant ヘッダー → AuthUser の順で確かめる
pub fn app() -> Router {
    Router::new()
        .route(HEALTH_PATH, get(health))
        .nest("/api", tenant_router())
}

/// 認可の内側。tenant の layer は nest の中の route に掛かる (当たらない path は layer を通らずに 404。データは返さない)
fn tenant_router() -> Router {
    Router::new()
        .route("/tenko-book/me", get(me))
        .route_layer(middleware::from_fn(require_auth_user))
        .layer(middleware::from_fn(require_tenant_header))
}

async fn health() -> Json<Value> {
    Json(json!({ "ok": true }))
}

async fn me(Extension(user): Extension<AuthUser>) -> Json<Value> {
    Json(json!({ "tenant_id": user.tenant_id, "email": user.email }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{to_bytes, Body};
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    const TENANT: &str = "11111111-1111-4111-8111-111111111111";
    const USER: &str = "22222222-2222-4222-8222-222222222222";

    async fn call(path: &str, headers: &[(&str, &str)]) -> (StatusCode, Value) {
        let mut req = Request::builder().uri(path);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let resp = app()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        (status, value)
    }

    fn user_headers() -> Vec<(&'static str, &'static str)> {
        vec![
            ("X-Tenant-ID", TENANT),
            ("X-User-ID", USER),
            ("X-User-Email", "a@example.com"),
            ("X-User-Role", "viewer"),
        ]
    }

    #[tokio::test]
    async fn health_is_outside_auth() {
        let (status, body) = call(HEALTH_PATH, &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({ "ok": true }));
    }

    #[tokio::test]
    async fn me_returns_tenant_and_email() {
        let (status, body) = call("/api/tenko-book/me", &user_headers()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({ "tenant_id": TENANT, "email": "a@example.com" })
        );
    }

    #[tokio::test]
    async fn me_without_auth_user_is_401() {
        let (status, body) = call("/api/tenko-book/me", &[("X-Tenant-ID", TENANT)]).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body, json!({ "error": "unauthorized" }));
        // 3 つのうち 1 つでも欠けたら AuthUser は無い
        for skip in ["X-User-ID", "X-User-Email", "X-User-Role"] {
            let headers: Vec<_> = user_headers()
                .into_iter()
                .filter(|(k, _)| *k != skip)
                .collect();
            let (status, _) = call("/api/tenko-book/me", &headers).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{skip}");
        }
    }

    #[tokio::test]
    async fn without_tenant_header_is_4xx() {
        let headers: Vec<_> = user_headers()
            .into_iter()
            .filter(|(k, _)| *k != "X-Tenant-ID")
            .collect();
        let (status, _) = call("/api/tenko-book/me", &headers).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = call("/api/tenko-book/me", &[("X-Tenant-ID", "not-a-uuid")]).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn unknown_path_under_api_is_404_with_or_without_tenant_header() {
        // route_layer はどの route にも当たらない path には掛からない。tenant ヘッダーの有無に関わらず 404 で、本文 (データ) は返さない
        for headers in [vec![], user_headers()] {
            let (status, body) = call("/api/tenko-book/nope", &headers).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert_eq!(body, Value::Null);
        }
    }
}

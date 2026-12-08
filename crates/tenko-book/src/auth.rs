//! 認可。layer を掛けるのは `routes::app` だけ。
//!
//! ヘッダーは auth-worker の `/alc-proxy` が JWT を検証したうえで付け直したもの (この Worker は JWT を検証しない)。
//! 外側の `alc_core_wasm::require_tenant_header` が `X-Tenant-ID` を確かめ (無い・UUID でない → 401)、
//! `X-User-ID` / `X-User-Email` / `X-User-Role` が揃っていれば `AuthUser` を request に入れる。
//! [`require_auth_user`] はその `AuthUser` が在ることだけを求める (無ければ 401 `unauthorized`)。
//!
//! 雛形の時点では role・権限では絞らない (運行管理者への絞り込みは本体のタスクで足す)。

use alc_core_wasm::AuthUser;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;

/// `AuthUser` が無ければ 401 `{"error":"unauthorized"}` で止める (handler に届かない)
pub async fn require_auth_user(req: Request, next: Next) -> Response {
    if req.extensions().get::<AuthUser>().is_some() {
        next.run(req).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "unauthorized" })),
        )
            .into_response()
    }
}

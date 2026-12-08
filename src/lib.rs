//! 点呼簿の API の Worker (Refs ohishi-exp/nuxt-tenko-book#1)。crates/tenko-book の口 (`app`、axum) を
//! workers-rs (`http` / `axum` feature) に載せる。下敷きは ohishi-exp/rust-leave-worker
//! (型は ippoan/alc-vein-worker・ippoan/alc-dtako-worker と同じ)。
//! DB への経路 (staging = DO の PGlite、本番 = Hyperdrive) は [`db::connect`] の 1 か所で出し分ける。
//! 口はすべて `/api/tenko-book/…` (auth-worker の `/alc-proxy` が `/api/…` のまま Service Binding で転送する)。
//!
//! **この Worker は JWT を検証せず、auth-worker が付け直した tenant / user ヘッダーを信頼する**
//! (`alc_core_wasm::require_tenant_header` と、crates/tenko-book の `auth::require_auth_user`)。本番・staging とも
//! workers.dev を開けず (`workers_dev` / `preview_urls` = false、`routes` を持たない)、入口は Service Binding だけ
//! (wrangler.toml と scripts/check-exposure.sh が保証する)。

// worker 本体は wasm32 専用。native の `cargo build` / `clippy` / `test` (workspace の root で打つもの) では空の crate にして、
// crates/tenko-book だけを検査させる
#![cfg(target_arch = "wasm32")]

mod db;

use axum::body::Body;
use axum::http::{HeaderValue, Response, StatusCode};
use tenko_book::{app, HEALTH_PATH};
use tower_service::Service;
use worker::{console_error, event, Context, Env, HttpRequest, Result, WorkerVersionMetadata};

fn error_response(status: StatusCode, code: &str) -> Response<Body> {
    let mut resp = Response::new(Body::from(format!(r#"{{"error":"{code}"}}"#)));
    *resp.status_mut() = status;
    resp
}

#[event(fetch)]
async fn fetch(req: HttpRequest, env: Env, _ctx: Context) -> Result<Response<Body>> {
    // health (認可の外) は DB に繋がずに返す。それ以外は routing の前に繋ぐ (ippoan/alc-vein-worker と同じ)。
    // 雛形の時点では口が DB を使わないので、繋がることの確かめだけ (client は本体のタスクで state に載せる)
    let _pg = if req.uri().path() == HEALTH_PATH {
        None
    } else {
        match db::connect(&env).await {
            Ok(c) => Some(c),
            Err(db::ConnectError::NotConfigured) => {
                console_error!("tenko-book: {}", db::ConnectError::NotConfigured);
                return Ok(error_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "database_not_configured",
                ));
            }
            Err(e) => {
                console_error!("tenko-book: {e}");
                return Ok(error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal_error",
                ));
            }
        }
    };
    let mut resp = match app().call(req).await {
        Ok(r) => r,
        Err(e) => match e {},
    };
    // どの版が応えたかを応答ヘッダーで分かるようにする。binding が取れなければ何も付けない
    if let Ok(meta) = env.get_binding::<WorkerVersionMetadata>("CF_VERSION_METADATA") {
        if let Ok(v) = HeaderValue::from_str(&meta.id()) {
            resp.headers_mut().insert("x-worker-version", v);
        }
        let tag = meta.tag();
        if !tag.is_empty() {
            if let Ok(v) = HeaderValue::from_str(&tag) {
                resp.headers_mut().insert("x-worker-tag", v);
            }
        }
    }
    Ok(resp)
}

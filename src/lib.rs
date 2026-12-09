//! 点呼簿の API の Worker (Refs ohishi-exp/nuxt-tenko-book#1)。crates/tenko-book の口 (`app`、axum) を
//! workers-rs (`http` / `axum` feature) に載せる。下敷きは ohishi-exp/rust-leave-worker
//! (型は ippoan/alc-vein-worker・ippoan/alc-dtako-worker と同じ)。
//! DB への経路 (staging = DO の PGlite、本番 = Hyperdrive) は [`db::connect`] の 1 か所で出し分ける。
//! 一番星 Worker は Service Binding `ICHIBAN_DB` (本番だけ。staging には無く、点呼簿は一番星なしで組み立てる)。
//! 口はすべて `/api/tenko-book/…` (auth-worker の `/alc-proxy` が `/api/…` のまま Service Binding で転送する)。
//! 定時実行 (`scheduled`、Cron Trigger は本番だけ) は毎朝 7 時 (日本時間) の点呼簿のメール (crates/tenko-book の `morning_mail`)。
//! 同じメールを口 `POST /api/tenko-book/mail-send` から今すぐ送れる (送り手は同じ `book_mailer` で作って state に差す)。
//!
//! **この Worker は JWT を検証せず、auth-worker が付け直した tenant / user ヘッダーを信頼する**
//! (`alc_core_wasm::require_tenant_header` と、crates/tenko-book の `auth::require_auth_user`)。本番・staging とも
//! workers.dev を開けず (`workers_dev` / `preview_urls` = false、`routes` を持たない)、入口は Service Binding だけ
//! (wrangler.toml と scripts/check-exposure.sh が保証する)。

// worker 本体は wasm32 専用。native の `cargo build` / `clippy` / `test` (workspace の root で打つもの) では空の crate にして、
// crates/tenko-book だけを検査させる
#![cfg(target_arch = "wasm32")]

mod bindings;
mod db;
mod mail;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderValue, Response, StatusCode};
use tenko_book::book_mail::yesterday_jst;
use tenko_book::ichiban::IchibanApi;
use tenko_book::morning_mail::{self, Mailer};
use tenko_book::pg::{NoStore, PgStore, Store};
use tenko_book::{app, BookState, LogSink, HEALTH_PATH};
use tower_service::Service;
use worker::{
    console_error, event, Context, Env, HttpRequest, Result, ScheduleContext, ScheduledEvent,
    WorkerVersionMetadata,
};

use crate::bindings::IchibanBinding;

/// 一番星 Worker の Service Binding (本番だけ。staging には置かない — 一番星 Worker に staging は無い)
const ICHIBAN_DB_BINDING: &str = "ICHIBAN_DB";

/// 点呼簿のメール (毎朝の scheduled と口 `POST /mail-send`) の `send_email` の binding (wrangler.toml の
/// `[[send_email]]`。どの env にも在る) と、差出人の変数。どちらかが無ければメールは送らない (口は 503)
const BOOK_EMAIL_BINDING: &str = "BOOK_EMAIL";
const NOTIFY_EMAIL_FROM_VAR: &str = "NOTIFY_EMAIL_FROM";

/// 送り手を作る。binding が無い・差出人が未設定なら `None`
fn book_mailer(env: &Env) -> Option<mail::EmailSender> {
    let binding = env.send_email(BOOK_EMAIL_BINDING).ok()?;
    let from = env.var(NOTIFY_EMAIL_FROM_VAR).ok()?.to_string();
    if from.is_empty() {
        return None;
    }
    Some(mail::EmailSender::new(binding, from))
}

fn log_sink() -> LogSink {
    Arc::new(|message| console_error!("tenko-book: {message}"))
}

fn error_response(status: StatusCode, code: &str) -> Response<Body> {
    let mut resp = Response::new(Body::from(format!(r#"{{"error":"{code}"}}"#)));
    *resp.status_mut() = status;
    resp
}

#[event(fetch)]
async fn fetch(req: HttpRequest, env: Env, _ctx: Context) -> Result<Response<Body>> {
    // health (認可の外) は DB に繋がずに返す (state の DB は常に失敗する NoStore)。それ以外は routing の前に繋ぐ
    // (ippoan/alc-vein-worker と同じ)
    let store: Arc<dyn Store> = if req.uri().path() == HEALTH_PATH {
        Arc::new(NoStore)
    } else {
        match db::connect(&env).await {
            Ok(c) => Arc::new(PgStore::new(c)),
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
    let ichiban = env
        .service(ICHIBAN_DB_BINDING)
        .ok()
        .map(|f| Arc::new(IchibanBinding::new(f)) as Arc<dyn IchibanApi>);
    // メールの送り手 (`POST /mail-send` が使う。無ければその口は 503)。作り方は scheduled と同じ book_mailer
    let mailer = book_mailer(&env).map(|m| Arc::new(m) as Arc<dyn Mailer>);
    let state = BookState {
        store,
        ichiban,
        mailer,
        log: log_sink(),
    };
    let mut resp = match app(state).call(req).await {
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

/// 一時の試しの Cron (00:00 UTC = 09:00 日本時間)。wrangler.toml の `[triggers]` と一緒に外す
const TEMP_TEST_CRON: &str = "0 0 * * *";

/// 定時実行 (wrangler.toml の `[triggers]`、本番だけ)。`morning_mail::CRON` (毎朝 07:00 日本時間) で、昨日 (日本時間) の
/// 点呼簿を notify のグループ「点呼簿」へ送る (crates/tenko-book の `morning_mail::run`)。送り終えるまで待つ。
/// ログは固定の語と件数だけ
#[event(scheduled)]
async fn scheduled(event: ScheduledEvent, env: Env, _ctx: ScheduleContext) {
    let log = log_sink();
    // 一時: 12/10 09:00 日本時間 (00:00 UTC) の 1 回だけ、毎朝のメールの流れを本番で試す。試し終えたら外す
    // (wrangler.toml の crons と一緒に。Refs ohishi-exp/nuxt-tenko-book#1)
    if event.cron() != morning_mail::CRON && event.cron() != TEMP_TEST_CRON {
        log("morning-mail: skipped: unknown cron");
        return;
    }
    let Some(mailer) = book_mailer(&env) else {
        log("morning-mail: skipped: no mailer");
        return;
    };
    let store = match db::connect(&env).await {
        Ok(c) => PgStore::new(c),
        Err(_) => {
            log("morning-mail: db connect failed");
            return;
        }
    };
    let ichiban = env
        .service(ICHIBAN_DB_BINDING)
        .ok()
        .map(IchibanBinding::new);
    let Some(date) = yesterday_jst(event.schedule() as i64) else {
        log("morning-mail: skipped: bad schedule time");
        return;
    };
    morning_mail::run(
        &store,
        ichiban.as_ref().map(|i| i as &dyn IchibanApi),
        &mailer,
        &log,
        date,
    )
    .await;
}

//! 口。すべて `/api/tenko-book/…` (auth-worker の `/alc-proxy` が `/api/…` のまま Service Binding で転送する)。
//!
//! - `GET /api/tenko-book/health` — **認可の外** (`{"ok":true}`)。worker は DB に繋がずに返す
//! - `GET /api/tenko-book/me` — 認可の内側 (tenant ヘッダー + AuthUser) だが**運行管理者でなくても呼べる** (画面が開けない理由を出すため)。
//!   `{tenant_id, email, allowed, employee}`。`allowed` = 運行管理者か ([`crate::auth::is_manager`])、`employee` = 結び付いた社員
//!   `{name, role}` (無ければ null)
//! - `GET /api/tenko-book/book?date=YYYY-MM-DD` — その日 (JST) の点呼簿 (点呼の営業所ごとの表と所属未確定。`book::build`)。
//!   一番星に届かなければ `ichiban.ok = false` で、点呼とデジタコだけで組み立てる (500 にしない)
//! - `GET /api/tenko-book/vehicle-book?date=YYYY-MM-DD` — その日 (JST) の車両の点呼簿 (1 行 = 車両。営業所ごとの全車両と所属未確定。
//!   `vehicle_book::build`)。一番星に届かないときの扱いは `/book` と同じ。電子車検証の登録年月日より前の日の車両は出さない
//!   (車両の数・車検証と結び付いた数・外した数を件数だけログに 1 行)
//! - `GET /api/tenko-book/office-sources` — 対応表の登録画面の材料 (営業所・一番星の部門・デジタコの営業所・対応表)
//! - `PUT /api/tenko-book/office-sources/{source}/{code}` body `{office_id}` — 対応表の upsert
//! - `DELETE /api/tenko-book/office-sources/{source}/{code}` — 対応表の 1 行を消す (無くても 204)
//! - `POST /api/tenko-book/tenko-links` body `{work_date, unko_no, employee_id, kind, tenko_record_id, reason,
//!   previous_label, changed_by_name}` — 空欄の乗務前・乗務後に別の運行の点呼を手で借りる (1 行足すだけ。
//!   `tenko_record_id: null` は借りるのをやめる)。201 で足した行
//! - `GET /api/tenko-book/tenko-links?date=YYYY-MM-DD&unko_no=…&employee_id=…` — その行の履歴 (新しい順)
//! - `POST /api/tenko-book/tenko-locations` body `{tenko_record_id, office_id, reason, previous_label, changed_by_name}` —
//!   過去の点呼の場所 (点呼の営業所) を登録する (1 行足すだけ。`office_id: null` は登録をやめる)。201 で足した行
//! - `POST /api/tenko-book/tenko-locations/bulk` body `{date, reason, changed_by_name}` — その日 (JST) の点呼のうち、
//!   記録の場所が空で、まだ登録が無く、端末の営業所が 1 つに決まるものを全部その営業所で登録する (`book::location_plan`)。
//!   `{registered, skipped_ambiguous}`
//! - `GET /api/tenko-book/tenko-locations?tenko_record_id=…` — その点呼の場所の登録の履歴 (新しい順)
//! - `POST /api/tenko-book/entries` body `{work_date, row_key, slot, entry_key, content, reason, previous_label,
//!   changed_by_name}` — 点呼簿の行の欄に手で書き足す (1 行足すだけ。`content: null` は手書きを消す。形は
//!   `entry::check_content`)。営業所の表の行 (伝達事項 `notice:`・手で足した行 `added-row:`・`added:`) は鍵の形と欄を
//!   `entry::check_row_key` が検める (違えば 400 `invalid_row_key`)。運行をまとめる鍵 `merge:<運行NO>` も同じく
//!   status だけで、content は `{text: "merge"}` か null だけ (`entry::check_merge`。違えば 400 `invalid_content`)。201 で足した行
//! - `GET /api/tenko-book/entries?date=YYYY-MM-DD&row_key=…&slot=…&entry_key=…` — その欄の手書きの履歴 (新しい順)
//!
//! - `GET /api/tenko-book/mail-preview?date=YYYY-MM-DD` — 毎朝のメール ([`crate::morning_mail`]) の確認。送らずに
//!   `{subject, html}` を返す (`book_mail::compose`。材料と組み立ては `/vehicle-book` と同じ)
//! - `POST /api/tenko-book/mail-send?date=YYYY-MM-DD` — その日の点呼簿のメールを**ログインした人の会社だけ**へ今すぐ送る。
//!   中身・宛先・送り方は毎朝のメールと同じ (`morning_mail::recipients` → `morning_mail::send_book`)。
//!   送り手が無い環境は 503 `mail_unavailable`、宛先 0 人 (グループ無しを含む) は送らずに 409 `no_recipients`。
//!   200 `{sent, failed}` (宛先ごとの成否の数。メールアドレスは返さない)。連打の防止は画面に任せる
//!
//! `/me` 以外の口 (読みも書きも) は運行管理者だけ ([`require_manager`] の 1 か所。それ以外 403 `{"error":"not_manager"}`)。
//! 運行管理者 = ログインの役割が admin / manager、または LINE WORKS で結び付いた社員の role に manager / admin を含む。
//! 書き込みの `reason` は任意 (省略・空・空白だけなら「（未記入）」で保存する)。
//! 応答とログには固定の語だけを出す (識別子・入力値・生のエラー文を出さない)。
//!
//! 新しい口は認可の内側 (`tenant_router`) に足す。

use std::sync::Arc;

use alc_core_wasm::{require_tenant_header, AuthUser};
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query, Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{middleware, Extension, Json, Router};
use chrono::NaiveDate;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::auth::{is_login_manager, is_manager, require_auth_user};
use crate::book::{self, is_source, jst_day_range, location_plan, Source};
use crate::book_mail;
use crate::entry::{check_content, check_merge, check_row_key, EntrySlot};
use crate::ichiban::{self, IchibanApi};
use crate::morning_mail::{self, Mailer, Skip};
use crate::pg::{NewEntry, NewLocation, NewTenkoLink, Store};
use crate::vehicle_book::{self, LinkKind};

/// 認可の外に置く唯一の口 (worker はこの path だけ DB に繋がない)
pub const HEALTH_PATH: &str = "/api/tenko-book/health";

/// 対応表のコードの長さの上限 (文字数)
const MAX_CODE_CHARS: usize = 64;

/// ログの出し先 (worker は console_error)。渡すのは固定の語だけ
pub type LogSink = Arc<dyn Fn(&str) + Send + Sync>;

/// 口が使うもの (worker がリクエストごとに組む)
#[derive(Clone)]
pub struct BookState {
    pub store: Arc<dyn Store>,
    /// 一番星 Worker の binding。無い環境 (staging) では `None` (一番星なしで組み立てる)
    pub ichiban: Option<Arc<dyn IchibanApi>>,
    /// メールの送り手 (`send_email` の binding と差出人)。無い環境では `None` (`/mail-send` は 503)
    pub mailer: Option<Arc<dyn Mailer>>,
    pub log: LogSink,
}

/// 全体の router。health は認可の外、それ以外の `/api/…` は tenant ヘッダー → AuthUser の順で確かめる
pub fn app(state: BookState) -> Router {
    Router::new()
        .route(HEALTH_PATH, get(health))
        .nest("/api", tenant_router(state.clone()))
        .with_state(state)
}

/// 認可の内側。tenant の layer は nest の中の route に掛かる (当たらない path は layer を通らずに 404。データは返さない)。
/// `/me` 以外は運行管理者だけ ([`require_manager`]。tenant ヘッダー → AuthUser → 運行管理者の順に確かめる)
fn tenant_router(state: BookState) -> Router<BookState> {
    let managers_only = Router::new()
        .route("/tenko-book/book", get(get_book))
        .route("/tenko-book/vehicle-book", get(get_vehicle_book))
        .route("/tenko-book/office-sources", get(get_sources))
        .route(
            "/tenko-book/office-sources/{source}/{code}",
            put(put_source).delete(delete_source),
        )
        .route("/tenko-book/tenko-links", get(get_links).post(post_link))
        .route(
            "/tenko-book/tenko-locations",
            get(get_locations).post(post_location),
        )
        .route(
            "/tenko-book/tenko-locations/bulk",
            post(post_locations_bulk),
        )
        .route("/tenko-book/entries", get(get_entries).post(post_entry))
        .route("/tenko-book/mail-preview", get(get_mail_preview))
        .route("/tenko-book/mail-send", post(post_mail_send))
        .route_layer(middleware::from_fn_with_state(state, require_manager));
    Router::new()
        .route("/tenko-book/me", get(me))
        .merge(managers_only)
        .route_layer(middleware::from_fn(require_auth_user))
        .layer(middleware::from_fn(require_tenant_header))
}

fn error(status: StatusCode, code: &str) -> Response {
    (status, Json(json!({ "error": code }))).into_response()
}

fn internal(state: &BookState, what: &str) -> Response {
    (state.log)(what);
    error(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
}

/// 運行管理者でなければ 403 `{"error":"not_manager"}` で止める (handler に届かない。本文は error の文字だけ)。
/// ログインの役割で決まらないときだけ結び付いた社員を 1 回引く。DB に届かなければ 500
async fn require_manager(
    State(state): State<BookState>,
    Extension(user): Extension<AuthUser>,
    req: Request,
    next: Next,
) -> Response {
    if !is_login_manager(&user) {
        match state
            .store
            .linked_employee(user.tenant_id, user.user_id)
            .await
        {
            Ok(employee) if is_manager(&user, employee.as_ref()) => {}
            Ok(_) => return error(StatusCode::FORBIDDEN, "not_manager"),
            Err(_) => return internal(&state, "manager: db"),
        }
    }
    next.run(req).await
}

/// パスの source と code を確かめる (source は 2 つのどちらか、code は前後の空白を除いて 1〜64 文字)
fn source_key(source: &str, code: &str) -> Result<String, &'static str> {
    if !is_source(source) {
        return Err("invalid_source");
    }
    let code = code.trim();
    if code.is_empty() || code.chars().count() > MAX_CODE_CHARS {
        return Err("invalid_code");
    }
    Ok(code.to_owned())
}

async fn health() -> Json<Value> {
    Json(json!({ "ok": true }))
}

/// 誰でも呼べる (運行管理者でなくても)。結び付いた社員を 1 回引いて、開けるか (`allowed`) と社員を返す
async fn me(State(state): State<BookState>, Extension(user): Extension<AuthUser>) -> Response {
    let employee = match state
        .store
        .linked_employee(user.tenant_id, user.user_id)
        .await
    {
        Ok(e) => e,
        Err(_) => return internal(&state, "me: db"),
    };
    Json(json!({
        "tenant_id": user.tenant_id,
        "email": user.email,
        "allowed": is_manager(&user, employee.as_ref()),
        "employee": employee,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct BookQuery {
    date: Option<String>,
}

/// `?date=YYYY-MM-DD` (無い・形が違えば `None`)
fn query_date(query: Result<Query<BookQuery>, QueryRejection>) -> Option<NaiveDate> {
    query
        .ok()
        .and_then(|Query(q)| q.date)
        .and_then(|d| NaiveDate::parse_from_str(&d, "%Y-%m-%d").ok())
}

/// 一番星の 3 本を読む。binding が在るのに届かなければ固定の語でログを出す
async fn load_ichiban(state: &BookState, date: NaiveDate, log: &str) -> Option<book::Ichiban> {
    let ichiban = ichiban::load(state.ichiban.as_deref(), date).await;
    if ichiban.is_none() && state.ichiban.is_some() {
        (state.log)(log);
    }
    ichiban
}

async fn get_book(
    State(state): State<BookState>,
    Extension(user): Extension<AuthUser>,
    query: Result<Query<BookQuery>, QueryRejection>,
) -> Response {
    let Some(date) = query_date(query) else {
        return error(StatusCode::BAD_REQUEST, "invalid_date");
    };
    let db = match state.store.book(user.tenant_id, date).await {
        Ok(db) => db,
        Err(_) => return internal(&state, "book: db"),
    };
    let ichiban = load_ichiban(&state, date, "book: ichiban unavailable").await;
    Json(book::build(date, &db, ichiban.as_ref())).into_response()
}

async fn get_vehicle_book(
    State(state): State<BookState>,
    Extension(user): Extension<AuthUser>,
    query: Result<Query<BookQuery>, QueryRejection>,
) -> Response {
    let Some(date) = query_date(query) else {
        return error(StatusCode::BAD_REQUEST, "invalid_date");
    };
    let db = match state.store.vehicle_book(user.tenant_id, date).await {
        Ok(db) => db,
        Err(_) => return internal(&state, "vehicle-book: db"),
    };
    let ichiban = load_ichiban(&state, date, "vehicle-book: ichiban unavailable").await;
    let book = vehicle_book::build(date, &db, ichiban.as_ref());
    let c = book.carins;
    (state.log)(&format!(
        "vehicle-book: carins vehicles={} linked={} hidden={}",
        c.vehicles, c.linked, c.hidden
    ));
    Json(book).into_response()
}

/// 毎朝のメールの確認 (送らずに件名と HTML を返す)。材料と組み立ては `/vehicle-book` と同じ
async fn get_mail_preview(
    State(state): State<BookState>,
    Extension(user): Extension<AuthUser>,
    query: Result<Query<BookQuery>, QueryRejection>,
) -> Response {
    let Some(date) = query_date(query) else {
        return error(StatusCode::BAD_REQUEST, "invalid_date");
    };
    let db = match state.store.vehicle_book(user.tenant_id, date).await {
        Ok(db) => db,
        Err(_) => return internal(&state, "mail-preview: db"),
    };
    let ichiban = load_ichiban(&state, date, "mail-preview: ichiban unavailable").await;
    let (subject, html) = book_mail::compose(
        &vehicle_book::build(date, &db, ichiban.as_ref()),
        &db.book.employees,
    );
    Json(json!({ "subject": subject, "html": html })).into_response()
}

/// その日の点呼簿のメールを、ログインした人の会社の宛先 (グループ「点呼簿」) へ今すぐ送る。
/// 会社 1 つぶんの処理は毎朝のメールと同じ ([`morning_mail::recipients`]・[`morning_mail::send_book`])。
/// ほかの会社には送らない (送る会社の列挙は使わない)。ログは固定の語と件数だけ
async fn post_mail_send(
    State(state): State<BookState>,
    Extension(user): Extension<AuthUser>,
    query: Result<Query<BookQuery>, QueryRejection>,
) -> Response {
    let Some(date) = query_date(query) else {
        return error(StatusCode::BAD_REQUEST, "invalid_date");
    };
    let Some(mailer) = state.mailer.clone() else {
        (state.log)("mail-send: no mailer");
        return error(StatusCode::SERVICE_UNAVAILABLE, "mail_unavailable");
    };
    let store = state.store.as_ref();
    let to = match morning_mail::recipients(store, user.tenant_id).await {
        Ok(to) => to,
        Err(Skip::NoGroup | Skip::NoRecipients) => {
            return error(StatusCode::CONFLICT, "no_recipients");
        }
        Err(Skip::Db) => return internal(&state, "mail-send: recipients: db"),
    };
    let ichiban = load_ichiban(&state, date, "mail-send: ichiban unavailable").await;
    let Some(s) = morning_mail::send_book(
        store,
        ichiban.as_ref(),
        mailer.as_ref(),
        user.tenant_id,
        date,
        to,
    )
    .await
    else {
        return internal(&state, "mail-send: book: db");
    };
    for stage in &s.failed {
        (state.log)(&format!("mail-send: send failed: {stage}"));
    }
    (state.log)(&format!(
        "mail-send: sent={} failed={}",
        s.sent,
        s.failed.len()
    ));
    Json(json!({ "sent": s.sent, "failed": s.failed.len() })).into_response()
}

async fn get_sources(
    State(state): State<BookState>,
    Extension(user): Extension<AuthUser>,
) -> Response {
    let data = match state.store.sources(user.tenant_id).await {
        Ok(d) => d,
        Err(_) => return internal(&state, "office-sources: db"),
    };
    let depts = ichiban::departments(state.ichiban.as_deref()).await;
    if depts.is_none() && state.ichiban.is_some() {
        (state.log)("office-sources: ichiban unavailable");
    }
    let code_name = |(code, name): (String, String)| json!({ "code": code, "name": name });
    Json(json!({
        "offices": data.offices,
        "ichiban_depts": depts.clone().unwrap_or_default().into_iter().map(code_name).collect::<Vec<_>>(),
        "ichiban_ok": depts.is_some(),
        "dtako_offices": data.dtako_offices.into_iter().map(code_name).collect::<Vec<_>>(),
        "sources": data.sources,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct PutBody {
    office_id: Uuid,
}

async fn put_source(
    State(state): State<BookState>,
    Extension(user): Extension<AuthUser>,
    Path((source, code)): Path<(String, String)>,
    body: Result<Json<PutBody>, JsonRejection>,
) -> Response {
    let code = match source_key(&source, &code) {
        Ok(c) => c,
        Err(code) => return error(StatusCode::BAD_REQUEST, code),
    };
    let Ok(Json(body)) = body else {
        return error(StatusCode::BAD_REQUEST, "invalid_body");
    };
    let row = Source {
        source,
        code,
        office_id: body.office_id,
    };
    match state.store.put_source(user.tenant_id, row.clone()).await {
        Ok(true) => Json(row).into_response(),
        Ok(false) => error(StatusCode::BAD_REQUEST, "invalid_office"),
        Err(_) => internal(&state, "office-sources: db"),
    }
}

async fn delete_source(
    State(state): State<BookState>,
    Extension(user): Extension<AuthUser>,
    Path((source, code)): Path<(String, String)>,
) -> Response {
    let code = match source_key(&source, &code) {
        Ok(c) => c,
        Err(code) => return error(StatusCode::BAD_REQUEST, code),
    };
    match state
        .store
        .delete_source(user.tenant_id, source, code)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(_) => internal(&state, "office-sources: db"),
    }
}

#[derive(Deserialize)]
struct LinkBody {
    work_date: NaiveDate,
    unko_no: String,
    employee_id: Uuid,
    kind: String,
    tenko_record_id: Option<Uuid>,
    #[serde(default)]
    reason: String,
    previous_label: String,
    changed_by_name: String,
}

/// 前後の空白を除いて空でなければその文字列
fn non_empty(s: &str) -> Option<String> {
    Some(s.trim()).filter(|s| !s.is_empty()).map(str::to_owned)
}

/// body を確かめて足す行にする (DB を見ない検査だけ)
fn new_link(b: LinkBody, user: &AuthUser) -> Result<NewTenkoLink, &'static str> {
    let kind = LinkKind::parse(&b.kind).ok_or("invalid_kind")?;
    let unko_no = non_empty(&b.unko_no).ok_or("invalid_unko_no")?;
    let (reason, changed_by_name) = who(&b.reason, &b.changed_by_name)?;
    Ok(NewTenkoLink {
        work_date: b.work_date,
        unko_no,
        employee_id: b.employee_id,
        kind,
        tenko_record_id: b.tenko_record_id,
        reason,
        previous_label: b.previous_label,
        changed_by_user_id: user.user_id,
        changed_by_name,
    })
}

async fn post_link(
    State(state): State<BookState>,
    Extension(user): Extension<AuthUser>,
    body: Result<Json<LinkBody>, JsonRejection>,
) -> Response {
    let Ok(Json(body)) = body else {
        return error(StatusCode::BAD_REQUEST, "invalid_body");
    };
    let link = match new_link(body, &user) {
        Ok(l) => l,
        Err(code) => return error(StatusCode::BAD_REQUEST, code),
    };
    // 借りる点呼: テナントの点呼で、乗務員が同じで、その日 (JST) のもの
    if let Some(id) = link.tenko_record_id {
        let rec = match state.store.tenko_record(user.tenant_id, id).await {
            Ok(Some(r)) => r,
            Ok(None) => return error(StatusCode::BAD_REQUEST, "invalid_tenko_record"),
            Err(_) => return internal(&state, "tenko-links: db"),
        };
        if rec.employee_id != link.employee_id {
            return error(StatusCode::BAD_REQUEST, "employee_mismatch");
        }
        let (from, to) = jst_day_range(link.work_date);
        if rec.recorded_at < from || rec.recorded_at >= to {
            return error(StatusCode::BAD_REQUEST, "date_mismatch");
        }
    }
    match state
        .store
        .add_tenko_link(user.tenant_id, link.clone())
        .await
    {
        Ok(Some(created_at)) => created(&link, created_at),
        Ok(None) => error(StatusCode::BAD_REQUEST, "invalid_employee"),
        Err(_) => internal(&state, "tenko-links: db"),
    }
}

#[derive(Deserialize)]
struct LinksQuery {
    date: Option<String>,
    unko_no: Option<String>,
    employee_id: Option<Uuid>,
}

async fn get_links(
    State(state): State<BookState>,
    Extension(user): Extension<AuthUser>,
    query: Result<Query<LinksQuery>, QueryRejection>,
) -> Response {
    let Ok(Query(q)) = query else {
        return error(StatusCode::BAD_REQUEST, "invalid_query");
    };
    let Some(date) = q
        .date
        .and_then(|d| NaiveDate::parse_from_str(&d, "%Y-%m-%d").ok())
    else {
        return error(StatusCode::BAD_REQUEST, "invalid_date");
    };
    let (Some(unko_no), Some(employee_id)) =
        (q.unko_no.as_deref().and_then(non_empty), q.employee_id)
    else {
        return error(StatusCode::BAD_REQUEST, "invalid_query");
    };
    match state
        .store
        .tenko_links(user.tenant_id, date, unko_no, employee_id)
        .await
    {
        Ok(links) => Json(json!({ "links": links })).into_response(),
        Err(_) => internal(&state, "tenko-links: db"),
    }
}

#[derive(Deserialize)]
struct LocationBody {
    tenko_record_id: Uuid,
    office_id: Option<Uuid>,
    #[serde(default)]
    reason: String,
    previous_label: String,
    changed_by_name: String,
}

/// 理由が空 (省略・空文字・空白だけ) のときに保存する値 (DB の表は空の理由を受け付けない)
const BLANK_REASON: &str = "（未記入）";

/// 書き込みの body の理由と変えた人 (前後の空白を除く)。理由は任意で、空なら [`BLANK_REASON`]。
/// 変えた人は空でないこと
fn who(reason: &str, changed_by_name: &str) -> Result<(String, String), &'static str> {
    Ok((
        non_empty(reason).unwrap_or_else(|| BLANK_REASON.to_owned()),
        non_empty(changed_by_name).ok_or("invalid_changed_by_name")?,
    ))
}

/// 201 で、足した行に created_at を足して返す
fn created<T: serde::Serialize>(row: &T, created_at: chrono::DateTime<chrono::Utc>) -> Response {
    let mut v = serde_json::to_value(row).unwrap_or_default();
    v["created_at"] = json!(created_at);
    (StatusCode::CREATED, Json(v)).into_response()
}

async fn post_location(
    State(state): State<BookState>,
    Extension(user): Extension<AuthUser>,
    body: Result<Json<LocationBody>, JsonRejection>,
) -> Response {
    let Ok(Json(b)) = body else {
        return error(StatusCode::BAD_REQUEST, "invalid_body");
    };
    let (reason, changed_by_name) = match who(&b.reason, &b.changed_by_name) {
        Ok(w) => w,
        Err(code) => return error(StatusCode::BAD_REQUEST, code),
    };
    match state
        .store
        .tenko_record(user.tenant_id, b.tenko_record_id)
        .await
    {
        Ok(Some(_)) => {}
        Ok(None) => return error(StatusCode::BAD_REQUEST, "invalid_tenko_record"),
        Err(_) => return internal(&state, "tenko-locations: db"),
    }
    let loc = NewLocation {
        tenko_record_id: b.tenko_record_id,
        office_id: b.office_id,
        reason,
        previous_label: b.previous_label,
        changed_by_user_id: user.user_id,
        changed_by_name,
    };
    match state.store.add_location(user.tenant_id, loc.clone()).await {
        Ok(Some(at)) => created(&loc, at),
        Ok(None) => error(StatusCode::BAD_REQUEST, "invalid_office"),
        Err(_) => internal(&state, "tenko-locations: db"),
    }
}

#[derive(Deserialize)]
struct BulkLocationBody {
    date: NaiveDate,
    #[serde(default)]
    reason: String,
    changed_by_name: String,
}

async fn post_locations_bulk(
    State(state): State<BookState>,
    Extension(user): Extension<AuthUser>,
    body: Result<Json<BulkLocationBody>, JsonRejection>,
) -> Response {
    let Ok(Json(b)) = body else {
        return error(StatusCode::BAD_REQUEST, "invalid_body");
    };
    let (reason, changed_by_name) = match who(&b.reason, &b.changed_by_name) {
        Ok(w) => w,
        Err(code) => return error(StatusCode::BAD_REQUEST, code),
    };
    let candidates = match state
        .store
        .location_candidates(user.tenant_id, b.date)
        .await
    {
        Ok(c) => c,
        Err(_) => return internal(&state, "tenko-locations: db"),
    };
    let plan = location_plan(&candidates);
    // 前の値は記録の場所 (空)
    let locs = plan
        .targets
        .iter()
        .map(|&(tenko_record_id, office)| NewLocation {
            tenko_record_id,
            office_id: Some(office),
            reason: reason.clone(),
            previous_label: String::new(),
            changed_by_user_id: user.user_id,
            changed_by_name: changed_by_name.clone(),
        })
        .collect();
    match state.store.add_locations(user.tenant_id, locs).await {
        Ok(n) => Json(json!({ "registered": n, "skipped_ambiguous": plan.skipped_ambiguous }))
            .into_response(),
        Err(_) => internal(&state, "tenko-locations: db"),
    }
}

#[derive(Deserialize)]
struct LocationsQuery {
    tenko_record_id: Option<Uuid>,
}

async fn get_locations(
    State(state): State<BookState>,
    Extension(user): Extension<AuthUser>,
    query: Result<Query<LocationsQuery>, QueryRejection>,
) -> Response {
    let Some(id) = query.ok().and_then(|Query(q)| q.tenko_record_id) else {
        return error(StatusCode::BAD_REQUEST, "invalid_query");
    };
    match state.store.tenko_locations(user.tenant_id, id).await {
        Ok(locations) => Json(json!({ "locations": locations })).into_response(),
        Err(_) => internal(&state, "tenko-locations: db"),
    }
}

#[derive(Deserialize)]
struct EntryBody {
    work_date: NaiveDate,
    row_key: String,
    slot: String,
    #[serde(default)]
    entry_key: String,
    content: Option<Value>,
    #[serde(default)]
    reason: String,
    previous_label: String,
    changed_by_name: String,
}

/// body を確かめて足す行にする (DB を見ない検査だけ)
fn new_entry(b: EntryBody, user: &AuthUser) -> Result<NewEntry, &'static str> {
    let row_key = non_empty(&b.row_key).ok_or("invalid_row_key")?;
    let slot = EntrySlot::parse(&b.slot).ok_or("invalid_slot")?;
    check_row_key(&row_key, slot)?;
    let entry_key = b.entry_key.trim().to_owned();
    let content = check_content(slot, &entry_key, b.content)?;
    check_merge(&row_key, content.as_ref())?;
    let (reason, changed_by_name) = who(&b.reason, &b.changed_by_name)?;
    Ok(NewEntry {
        work_date: b.work_date,
        row_key,
        slot,
        entry_key,
        content,
        reason,
        previous_label: b.previous_label,
        changed_by_user_id: user.user_id,
        changed_by_name,
    })
}

async fn post_entry(
    State(state): State<BookState>,
    Extension(user): Extension<AuthUser>,
    body: Result<Json<EntryBody>, JsonRejection>,
) -> Response {
    let Ok(Json(body)) = body else {
        return error(StatusCode::BAD_REQUEST, "invalid_body");
    };
    let entry = match new_entry(body, &user) {
        Ok(e) => e,
        Err(code) => return error(StatusCode::BAD_REQUEST, code),
    };
    match state.store.add_entry(user.tenant_id, entry.clone()).await {
        Ok(at) => created(&entry, at),
        Err(_) => internal(&state, "entries: db"),
    }
}

#[derive(Deserialize)]
struct EntriesQuery {
    date: Option<String>,
    row_key: Option<String>,
    slot: Option<String>,
    entry_key: Option<String>,
}

async fn get_entries(
    State(state): State<BookState>,
    Extension(user): Extension<AuthUser>,
    query: Result<Query<EntriesQuery>, QueryRejection>,
) -> Response {
    let Ok(Query(q)) = query else {
        return error(StatusCode::BAD_REQUEST, "invalid_query");
    };
    let Some(date) = q
        .date
        .and_then(|d| NaiveDate::parse_from_str(&d, "%Y-%m-%d").ok())
    else {
        return error(StatusCode::BAD_REQUEST, "invalid_date");
    };
    let Some(row_key) = q.row_key.as_deref().and_then(non_empty) else {
        return error(StatusCode::BAD_REQUEST, "invalid_row_key");
    };
    let Some(slot) = q.slot.as_deref().and_then(EntrySlot::parse) else {
        return error(StatusCode::BAD_REQUEST, "invalid_slot");
    };
    let entry_key = q.entry_key.unwrap_or_default().trim().to_owned();
    if let Err(code) = check_content(slot, &entry_key, None) {
        return error(StatusCode::BAD_REQUEST, code);
    }
    match state
        .store
        .entries(user.tenant_id, date, row_key, slot, entry_key)
        .await
    {
        Ok(entries) => Json(json!({ "entries": entries })).into_response(),
        Err(_) => internal(&state, "entries: db"),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::auth::LinkedEmployee;
    use crate::book::DtakoOp;
    use crate::book::LocationCandidate;
    use crate::book::{DbBook, Employee, Office, TenkoRec};
    use crate::ichiban::tests::{fake, FakeIchiban};
    use crate::morning_mail::tests::FakeMailer;
    use crate::pg::{
        EntryHistory, LocationHistory, Recipients, SourcesData, StoreError, TenkoLinkHistory,
        TenkoRecordRef,
    };
    use crate::vehicle_book::{DbVehicleBook, DtakoVehicle};
    use axum::body::{to_bytes, Body};
    use axum::http::Request;
    use chrono::{DateTime, Utc};
    use futures_util::future::BoxFuture;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use tower::ServiceExt;

    const TENANT: &str = "11111111-1111-4111-8111-111111111111";
    const USER: &str = "22222222-2222-4222-8222-222222222222";
    const OFFICE: &str = "33333333-3333-4333-8333-333333333333";
    /// 社員に結び付かない人
    const OUTSIDER: &str = "44444444-4444-4444-8444-444444444444";
    /// 結び付いた社員が driver だけの人
    const DRIVER: &str = "55555555-5555-4555-8555-555555555555";

    /// 偽物の DB。結果を差し、呼ばれた引数を記録する (毎朝のメールのテストも使う)
    pub(crate) struct FakeStore {
        book: Result<DbBook, StoreError>,
        vehicle_book: Result<DbVehicleBook, StoreError>,
        /// vehicle_book を失敗させるテナント
        pub(crate) vehicle_book_fails: Vec<Uuid>,
        sources: Result<SourcesData, StoreError>,
        put: Result<bool, StoreError>,
        delete: Result<(), StoreError>,
        tenko_record: Result<Option<TenkoRecordRef>, StoreError>,
        add_link: Result<Option<DateTime<Utc>>, StoreError>,
        links: Result<Vec<TenkoLinkHistory>, StoreError>,
        add_location: Result<Option<DateTime<Utc>>, StoreError>,
        candidates: Result<Vec<LocationCandidate>, StoreError>,
        add_locations: Result<u64, StoreError>,
        locations: Result<Vec<LocationHistory>, StoreError>,
        add_entry: Result<DateTime<Utc>, StoreError>,
        entries: Result<Vec<EntryHistory>, StoreError>,
        pub(crate) mail_tenants: Result<Vec<Uuid>, StoreError>,
        /// テナントごとの宛先 (無いテナントはグループ無し)
        pub(crate) recipients: HashMap<Uuid, Result<Recipients, StoreError>>,
        /// ログインした人ごとの結び付いた社員 (無い人は結び付き無し。削除された社員も SQL で結び付かないので同じ)
        linked: HashMap<Uuid, LinkedEmployee>,
        linked_fails: bool,
        /// linked_employee を引いた回数 (calls には入れない)
        linked_calls: Mutex<usize>,
        pub(crate) calls: Mutex<Vec<String>>,
    }

    /// USER (viewer) は運行管理者の社員に、DRIVER は driver だけの社員に結び付く
    fn linked() -> HashMap<Uuid, LinkedEmployee> {
        let employee = |name: &str, role: &[&str]| LinkedEmployee {
            name: name.into(),
            role: role.iter().map(|r| (*r).to_owned()).collect(),
        };
        HashMap::from([
            (
                USER.parse().unwrap(),
                employee("管理者甲", &["driver", "manager"]),
            ),
            (DRIVER.parse().unwrap(), employee("佐藤", &["driver"])),
        ])
    }

    impl FakeStore {
        pub(crate) fn ok() -> Self {
            let book = DbBook {
                records: vec![TenkoRec {
                    id: Uuid::from_u128(700),
                    employee_id: Uuid::from_u128(1),
                    tenko_type: "pre_operation".into(),
                    recorded_at: "2026-12-06T22:00:00Z".parse().unwrap(),
                    tenko_method: "対面点呼".into(),
                    alcohol_result: None,
                    alcohol_value: None,
                    manager_name: None,
                    self_declaration: None,
                    daily_inspection: None,
                    instruction: None,
                    report_vehicle_road_status: None,
                    report_driver_alternation: None,
                    report_no_report: None,
                    temperature: None,
                    systolic: None,
                    diastolic: None,
                    location: None,
                    device_offices: vec![],
                    registered_location: None,
                    status: "completed".into(),
                    cancel_reason: None,
                }],
                employees: vec![Employee {
                    id: Uuid::from_u128(1),
                    name: "佐藤".into(),
                    driver_cd: Some("101".into()),
                    active: true,
                    face_registered: false,
                    department: None,
                }],
                offices: vec![Office {
                    id: OFFICE.parse().unwrap(),
                    name: "本社".into(),
                    company_name: Some("甲社".into()),
                }],
                ..DbBook::default()
            };
            // 車両の点呼簿: 佐藤が車 "40" (営業所 1 → 本社) を運行
            let mut vehicle_book = DbVehicleBook {
                book: book.clone(),
                vehicles: vec![DtakoVehicle {
                    id: Uuid::from_u128(500),
                    vehicle_cd: "40".into(),
                    vehicle_name: "車40".into(),
                    office_cd: Some("1".into()),
                }],
                links: vec![],
                entries: vec![],
                // 車検証: 車 "40" の番号 (全角・空白混じり) の登録日 12/01 → 12/07 には出る
                car_registrations: vec![("車 ４０".into(), NaiveDate::from_ymd_opt(2026, 12, 1))],
            };
            vehicle_book.book.operations = vec![DtakoOp {
                driver_id: Uuid::from_u128(1),
                unko_no: "U1".into(),
                vehicle_id: Some(Uuid::from_u128(500)),
                office_cd: Some("1".into()),
                office_name: Some("本社営業所".into()),
                departure_at: None,
                return_at: None,
                garage_out_at: None,
                garage_in_at: None,
                total_distance: None,
            }];
            vehicle_book.book.sources = vec![Source {
                source: "dtako_office".into(),
                code: "1".into(),
                office_id: OFFICE.parse().unwrap(),
            }];
            Self {
                book: Ok(book),
                vehicle_book: Ok(vehicle_book),
                vehicle_book_fails: vec![],
                sources: Ok(SourcesData {
                    offices: vec![Office {
                        id: OFFICE.parse().unwrap(),
                        name: "本社".into(),
                        company_name: Some("甲社".into()),
                    }],
                    dtako_offices: vec![("1".into(), "本社営業所".into())],
                    sources: vec![Source {
                        source: "dtako_office".into(),
                        code: "1".into(),
                        office_id: OFFICE.parse().unwrap(),
                    }],
                }),
                put: Ok(true),
                delete: Ok(()),
                // 佐藤の 12/07 (JST) 07:00 の点呼
                tenko_record: Ok(Some(TenkoRecordRef {
                    employee_id: Uuid::from_u128(1),
                    recorded_at: "2026-12-06T22:00:00Z".parse().unwrap(),
                })),
                add_link: Ok(Some("2026-12-09T01:02:03Z".parse().unwrap())),
                links: Ok(vec![TenkoLinkHistory {
                    kind: "pre".into(),
                    tenko_record_id: Some(Uuid::from_u128(700)),
                    recorded_at: Some("2026-12-06T22:00:00Z".parse().unwrap()),
                    reason: "中継".into(),
                    previous_label: "空欄".into(),
                    changed_by_name: "管理者甲".into(),
                    created_at: "2026-12-09T01:02:03Z".parse().unwrap(),
                }]),
                add_location: Ok(Some("2026-12-09T01:02:03Z".parse().unwrap())),
                // 1 つに決まる 2 件・複数 1 件・既に登録あり 1 件
                candidates: Ok(vec![
                    candidate(701, &[OFFICE]),
                    candidate(702, &[OFFICE]),
                    candidate(703, &[OFFICE, USER]),
                    LocationCandidate {
                        registered: true,
                        ..candidate(704, &[OFFICE])
                    },
                ]),
                add_locations: Ok(2),
                locations: Ok(vec![LocationHistory {
                    office_id: Some(OFFICE.parse().unwrap()),
                    office_name: Some("本社".into()),
                    reason: "端末の登録漏れ".into(),
                    previous_label: "".into(),
                    changed_by_name: "管理者甲".into(),
                    created_at: "2026-12-09T01:02:03Z".parse().unwrap(),
                }]),
                add_entry: Ok("2026-12-09T01:02:03Z".parse().unwrap()),
                entries: Ok(vec![EntryHistory {
                    content: Some(json!({ "time": "07:00" })),
                    reason: "電話点呼".into(),
                    previous_label: "".into(),
                    changed_by_name: "管理者甲".into(),
                    created_at: "2026-12-09T01:02:03Z".parse().unwrap(),
                }]),
                mail_tenants: Ok(vec![]),
                recipients: HashMap::new(),
                linked: linked(),
                linked_fails: false,
                linked_calls: Mutex::new(0),
                calls: Mutex::new(vec![]),
            }
        }

        fn failing() -> Self {
            Self {
                book: Err(StoreError),
                vehicle_book: Err(StoreError),
                vehicle_book_fails: vec![],
                sources: Err(StoreError),
                put: Err(StoreError),
                delete: Err(StoreError),
                tenko_record: Err(StoreError),
                add_link: Err(StoreError),
                links: Err(StoreError),
                add_location: Err(StoreError),
                candidates: Err(StoreError),
                add_locations: Err(StoreError),
                locations: Err(StoreError),
                add_entry: Err(StoreError),
                entries: Err(StoreError),
                mail_tenants: Err(StoreError),
                recipients: HashMap::new(),
                linked: linked(),
                linked_fails: false,
                linked_calls: Mutex::new(0),
                calls: Mutex::new(vec![]),
            }
        }

        fn call(&self, s: String) {
            self.calls.lock().unwrap().push(s);
        }

        fn linked_calls(&self) -> usize {
            *self.linked_calls.lock().unwrap()
        }
    }

    impl Store for FakeStore {
        fn book(&self, t: Uuid, d: NaiveDate) -> BoxFuture<'_, Result<DbBook, StoreError>> {
            self.call(format!("book {t} {d}"));
            let r = self.book.clone();
            Box::pin(async move { r })
        }

        fn vehicle_book(
            &self,
            t: Uuid,
            d: NaiveDate,
        ) -> BoxFuture<'_, Result<DbVehicleBook, StoreError>> {
            self.call(format!("vehicle_book {t} {d}"));
            let r = if self.vehicle_book_fails.contains(&t) {
                Err(StoreError)
            } else {
                self.vehicle_book.clone()
            };
            Box::pin(async move { r })
        }

        fn sources(&self, t: Uuid) -> BoxFuture<'_, Result<SourcesData, StoreError>> {
            self.call(format!("sources {t}"));
            let r = self.sources.clone();
            Box::pin(async move { r })
        }

        fn put_source(&self, t: Uuid, s: Source) -> BoxFuture<'_, Result<bool, StoreError>> {
            self.call(format!("put {t} {} {} {}", s.source, s.code, s.office_id));
            let r = self.put;
            Box::pin(async move { r })
        }

        fn delete_source(
            &self,
            t: Uuid,
            source: String,
            code: String,
        ) -> BoxFuture<'_, Result<(), StoreError>> {
            self.call(format!("delete {t} {source} {code}"));
            let r = self.delete;
            Box::pin(async move { r })
        }

        fn tenko_record(
            &self,
            t: Uuid,
            id: Uuid,
        ) -> BoxFuture<'_, Result<Option<TenkoRecordRef>, StoreError>> {
            self.call(format!("tenko_record {t} {id}"));
            let r = self.tenko_record;
            Box::pin(async move { r })
        }

        fn add_tenko_link(
            &self,
            t: Uuid,
            l: NewTenkoLink,
        ) -> BoxFuture<'_, Result<Option<DateTime<Utc>>, StoreError>> {
            self.call(format!(
                "add_link {t} {}",
                serde_json::to_value(&l).unwrap()
            ));
            let r = self.add_link;
            Box::pin(async move { r })
        }

        fn tenko_links(
            &self,
            t: Uuid,
            d: NaiveDate,
            unko_no: String,
            employee_id: Uuid,
        ) -> BoxFuture<'_, Result<Vec<TenkoLinkHistory>, StoreError>> {
            self.call(format!("links {t} {d} {unko_no} {employee_id}"));
            let r = self.links.clone();
            Box::pin(async move { r })
        }

        fn add_location(
            &self,
            t: Uuid,
            l: NewLocation,
        ) -> BoxFuture<'_, Result<Option<DateTime<Utc>>, StoreError>> {
            self.call(format!(
                "add_location {t} {}",
                serde_json::to_value(&l).unwrap()
            ));
            let r = self.add_location;
            Box::pin(async move { r })
        }

        fn location_candidates(
            &self,
            t: Uuid,
            d: NaiveDate,
        ) -> BoxFuture<'_, Result<Vec<LocationCandidate>, StoreError>> {
            self.call(format!("candidates {t} {d}"));
            let r = self.candidates.clone();
            Box::pin(async move { r })
        }

        fn add_locations(
            &self,
            t: Uuid,
            locs: Vec<NewLocation>,
        ) -> BoxFuture<'_, Result<u64, StoreError>> {
            self.call(format!(
                "add_locations {t} {}",
                serde_json::to_value(&locs).unwrap()
            ));
            let r = self.add_locations;
            Box::pin(async move { r })
        }

        fn tenko_locations(
            &self,
            t: Uuid,
            id: Uuid,
        ) -> BoxFuture<'_, Result<Vec<LocationHistory>, StoreError>> {
            self.call(format!("locations {t} {id}"));
            let r = self.locations.clone();
            Box::pin(async move { r })
        }

        fn add_entry(
            &self,
            t: Uuid,
            e: NewEntry,
        ) -> BoxFuture<'_, Result<DateTime<Utc>, StoreError>> {
            self.call(format!(
                "add_entry {t} {}",
                serde_json::to_value(&e).unwrap()
            ));
            let r = self.add_entry;
            Box::pin(async move { r })
        }

        fn entries(
            &self,
            t: Uuid,
            d: NaiveDate,
            row_key: String,
            slot: EntrySlot,
            entry_key: String,
        ) -> BoxFuture<'_, Result<Vec<EntryHistory>, StoreError>> {
            self.call(format!(
                "entries {t} {d} {row_key} {} [{entry_key}]",
                slot.as_str()
            ));
            let r = self.entries.clone();
            Box::pin(async move { r })
        }

        fn mail_tenants(&self) -> BoxFuture<'_, Result<Vec<Uuid>, StoreError>> {
            self.call("mail_tenants".into());
            let r = self.mail_tenants.clone();
            Box::pin(async move { r })
        }

        fn mail_recipients(&self, t: Uuid) -> BoxFuture<'_, Result<Recipients, StoreError>> {
            self.call(format!("mail_recipients {t}"));
            let r = self
                .recipients
                .get(&t)
                .cloned()
                .unwrap_or(Ok(Recipients::default()));
            Box::pin(async move { r })
        }

        fn linked_employee(
            &self,
            t: Uuid,
            u: Uuid,
        ) -> BoxFuture<'_, Result<Option<LinkedEmployee>, StoreError>> {
            *self.linked_calls.lock().unwrap() += 1;
            assert_eq!(t, tenant());
            let r = if self.linked_fails {
                Err(StoreError)
            } else {
                Ok(self.linked.get(&u).cloned())
            };
            Box::pin(async move { r })
        }
    }

    fn candidate(n: u128, offices: &[&str]) -> LocationCandidate {
        LocationCandidate {
            tenko_record_id: Uuid::from_u128(n),
            location: None,
            registered: false,
            device_offices: offices.iter().map(|o| o.parse().unwrap()).collect(),
        }
    }

    struct Harness {
        store: Arc<FakeStore>,
        logs: Arc<Mutex<Vec<String>>>,
        mailer: Arc<FakeMailer>,
        state: BookState,
    }

    fn harness(store: FakeStore, ichiban: Option<FakeIchiban>) -> Harness {
        let store = Arc::new(store);
        let logs = Arc::new(Mutex::new(vec![]));
        let sink = logs.clone();
        let mailer = Arc::new(FakeMailer::default());
        let state = BookState {
            store: store.clone(),
            ichiban: ichiban.map(|i| Arc::new(i) as Arc<dyn IchibanApi>),
            mailer: Some(mailer.clone() as Arc<dyn Mailer>),
            log: Arc::new(move |m: &str| sink.lock().unwrap().push(m.to_owned())),
        };
        Harness {
            store,
            logs,
            mailer,
            state,
        }
    }

    impl Harness {
        fn calls(&self) -> Vec<String> {
            self.store.calls.lock().unwrap().clone()
        }

        fn logs(&self) -> Vec<String> {
            self.logs.lock().unwrap().clone()
        }

        /// 送ったメールの宛先 (偽物の送り手が記録したもの)
        fn sent_to(&self) -> Vec<String> {
            self.mailer
                .0
                .lock()
                .unwrap()
                .iter()
                .map(|m| m.to.clone())
                .collect()
        }

        async fn call(
            &self,
            method: &str,
            path: &str,
            headers: &[(&str, &str)],
            body: Option<&str>,
        ) -> (StatusCode, Value) {
            let mut req = Request::builder().method(method).uri(path);
            for (k, v) in headers {
                req = req.header(*k, *v);
            }
            let body = match body {
                Some(b) => {
                    req = req.header("Content-Type", "application/json");
                    Body::from(b.to_owned())
                }
                None => Body::empty(),
            };
            let resp = app(self.state.clone())
                .oneshot(req.body(body).unwrap())
                .await
                .unwrap();
            let status = resp.status();
            let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            let value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            (status, value)
        }
    }

    fn headers_as(role: &'static str) -> Vec<(&'static str, &'static str)> {
        vec![
            ("X-Tenant-ID", TENANT),
            ("X-User-ID", USER),
            ("X-User-Email", "a@example.com"),
            ("X-User-Role", role),
        ]
    }

    fn user_headers() -> Vec<(&'static str, &'static str)> {
        headers_as("viewer")
    }

    /// viewer で、user の id だけ差し替えたヘッダー
    fn viewer_as(user: &'static str) -> Vec<(&'static str, &'static str)> {
        headers_as("viewer")
            .into_iter()
            .map(|(k, v)| (k, if k == "X-User-ID" { user } else { v }))
            .collect()
    }

    /// 運行管理者でない人 (viewer で社員に結び付かない)
    fn outsider_headers() -> Vec<(&'static str, &'static str)> {
        viewer_as(OUTSIDER)
    }

    fn ok_harness() -> Harness {
        harness(FakeStore::ok(), Some(fake()))
    }

    #[tokio::test]
    async fn health_is_outside_auth() {
        let h = harness(FakeStore::failing(), None);
        let (status, body) = h.call("GET", HEALTH_PATH, &[], None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({ "ok": true }));
        assert!(h.calls().is_empty());
    }

    const ME: &str = "/api/tenko-book/me";

    #[tokio::test]
    async fn me_returns_tenant_email_allowed_and_employee() {
        let me = |allowed: bool, employee: Value| {
            json!({
                "tenant_id": TENANT, "email": "a@example.com",
                "allowed": allowed, "employee": employee,
            })
        };
        let manager = json!({ "name": "管理者甲", "role": ["driver", "manager"] });
        let driver = json!({ "name": "佐藤", "role": ["driver"] });
        for (headers, want) in [
            // viewer で結び付いた社員が manager → 開ける
            (user_headers(), me(true, manager)),
            // 社員が driver だけ → 開けない (社員は返す)
            (viewer_as(DRIVER), me(false, driver)),
            // 結び付き無し → 開けない。運行管理者でなくても /me は 200
            (outsider_headers(), me(false, Value::Null)),
            // ログインの役割が admin / manager なら結び付き無しでも開ける
            (
                headers_as("admin")
                    .into_iter()
                    .map(|(k, v)| (k, if k == "X-User-ID" { OUTSIDER } else { v }))
                    .collect(),
                me(true, Value::Null),
            ),
        ] {
            let h = ok_harness();
            let (status, body) = h.call("GET", ME, &headers, None).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body, want);
            // 結び付きの照会は 1 回だけ。点呼の中身は読まない
            assert_eq!(h.store.linked_calls(), 1);
            assert!(h.calls().is_empty());
        }
        // DB に届かなければ 500 (固定の語)
        let mut store = FakeStore::ok();
        store.linked_fails = true;
        let h = harness(store, None);
        let got = h.call("GET", ME, &user_headers(), None).await;
        assert_eq!(
            got,
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": "internal_error" })
            )
        );
        assert_eq!(h.logs(), ["me: db"]);
    }

    /// /me 以外の口 (読みも書きも) の (method, path, body)
    fn managed_routes() -> Vec<(&'static str, &'static str, Option<String>)> {
        vec![
            ("GET", "/api/tenko-book/book?date=2026-12-07", None),
            ("GET", "/api/tenko-book/vehicle-book?date=2026-12-07", None),
            ("GET", "/api/tenko-book/office-sources", None),
            (
                "PUT",
                "/api/tenko-book/office-sources/dtako_office/1",
                Some(format!(r#"{{"office_id":"{OFFICE}"}}"#)),
            ),
            ("DELETE", "/api/tenko-book/office-sources/dtako_office/1", None),
            (
                "GET",
                "/api/tenko-book/tenko-links?date=2026-12-07&unko_no=U1&employee_id=00000000-0000-0000-0000-000000000001",
                None,
            ),
            ("POST", "/api/tenko-book/tenko-links", Some("{}".into())),
            (
                "GET",
                "/api/tenko-book/tenko-locations?tenko_record_id=00000000-0000-0000-0000-0000000002bc",
                None,
            ),
            ("POST", "/api/tenko-book/tenko-locations", Some("{}".into())),
            ("POST", "/api/tenko-book/tenko-locations/bulk", Some("{}".into())),
            (
                "GET",
                "/api/tenko-book/entries?date=2026-12-07&row_key=U1&slot=pre",
                None,
            ),
            ("POST", ENTRIES, Some(entry_body(json!({})))),
            ("GET", "/api/tenko-book/mail-preview?date=2026-12-07", None),
            ("POST", MAIL_SEND, None),
        ]
    }

    #[tokio::test]
    async fn not_manager_is_403_everywhere_but_me() {
        for headers in [outsider_headers(), viewer_as(DRIVER)] {
            for (method, path, body) in managed_routes() {
                let h = ok_harness();
                let got = h.call(method, path, &headers, body.as_deref()).await;
                // 本文は error の文字だけ (点呼の中身・宛先・社員の名前を返さない)
                assert_eq!(
                    got,
                    (StatusCode::FORBIDDEN, json!({ "error": "not_manager" })),
                    "{method} {path}"
                );
                assert_eq!(h.store.linked_calls(), 1, "{method} {path}");
                assert!(h.calls().is_empty(), "{method} {path}");
                assert!(h.sent_to().is_empty());
            }
        }
    }

    #[tokio::test]
    async fn linked_manager_reads_and_writes_with_viewer_login() {
        // ログインの役割が viewer でも、結び付いた社員が manager なら読めて書ける (照会は 1 リクエストで 1 回)
        let h = ok_harness();
        let (status, _) = h
            .call(
                "GET",
                "/api/tenko-book/vehicle-book?date=2026-12-07",
                &user_headers(),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(h.store.linked_calls(), 1);
        let (status, resp) = h
            .call(
                "POST",
                ENTRIES,
                &user_headers(),
                Some(&entry_body(json!({}))),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(resp["changed_by_user_id"], json!(USER));
        assert_eq!(h.store.linked_calls(), 2);
    }

    #[tokio::test]
    async fn login_manager_skips_the_lookup_and_lookup_failure_is_500() {
        // ログインの役割が admin / manager なら結び付きを引かない
        for role in ["admin", "manager"] {
            let h = ok_harness();
            let (status, _) = h
                .call(
                    "GET",
                    "/api/tenko-book/vehicle-book?date=2026-12-07",
                    &headers_as(role),
                    None,
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{role}");
            assert_eq!(h.store.linked_calls(), 0, "{role}");
        }
        // 引く必要があって DB に届かなければ 500 (handler に届かない)
        let mut store = FakeStore::ok();
        store.linked_fails = true;
        let h = harness(store, Some(fake()));
        let mut got = vec![];
        for (method, path, body) in managed_routes() {
            let (status, resp) = h.call(method, path, &user_headers(), body.as_deref()).await;
            got.push((method, path, status, resp));
        }
        let want: Vec<_> = managed_routes()
            .into_iter()
            .map(|(method, path, _)| {
                (
                    method,
                    path,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": "internal_error" }),
                )
            })
            .collect();
        assert_eq!(got, want);
        assert!(h.calls().is_empty());
        assert_eq!(h.logs().len(), managed_routes().len());
        assert!(h.logs().iter().all(|l| l == "manager: db"));
    }

    #[tokio::test]
    async fn me_without_auth_user_is_401() {
        let h = ok_harness();
        let (status, body) = h
            .call(
                "GET",
                "/api/tenko-book/me",
                &[("X-Tenant-ID", TENANT)],
                None,
            )
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body, json!({ "error": "unauthorized" }));
        // 3 つのうち 1 つでも欠けたら AuthUser は無い
        for skip in ["X-User-ID", "X-User-Email", "X-User-Role"] {
            let headers: Vec<_> = user_headers()
                .into_iter()
                .filter(|(k, _)| *k != skip)
                .collect();
            let (status, _) = h.call("GET", "/api/tenko-book/me", &headers, None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{skip}");
        }
        // 新しい口も認可の内側
        for (method, path) in [
            ("GET", "/api/tenko-book/book?date=2026-12-07"),
            ("GET", "/api/tenko-book/vehicle-book?date=2026-12-07"),
            ("GET", "/api/tenko-book/office-sources"),
            ("DELETE", "/api/tenko-book/office-sources/dtako_office/1"),
            (
                "GET",
                "/api/tenko-book/tenko-links?date=2026-12-07&unko_no=U1",
            ),
            ("POST", "/api/tenko-book/tenko-links"),
            ("GET", "/api/tenko-book/tenko-locations?tenko_record_id=x"),
            ("POST", "/api/tenko-book/tenko-locations"),
            ("POST", "/api/tenko-book/tenko-locations/bulk"),
            ("GET", "/api/tenko-book/entries?date=2026-12-07"),
            ("POST", "/api/tenko-book/entries"),
        ] {
            let (status, _) = h.call(method, path, &[("X-Tenant-ID", TENANT)], None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        }
        assert!(h.calls().is_empty());
    }

    #[tokio::test]
    async fn without_tenant_header_is_4xx() {
        let h = ok_harness();
        let headers: Vec<_> = user_headers()
            .into_iter()
            .filter(|(k, _)| *k != "X-Tenant-ID")
            .collect();
        let (status, _) = h.call("GET", "/api/tenko-book/me", &headers, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = h
            .call(
                "GET",
                "/api/tenko-book/me",
                &[("X-Tenant-ID", "not-a-uuid")],
                None,
            )
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn unknown_path_under_api_is_404_with_or_without_tenant_header() {
        // route_layer はどの route にも当たらない path には掛からない。tenant ヘッダーの有無に関わらず 404 で、本文 (データ) は返さない
        let h = ok_harness();
        for headers in [vec![], user_headers()] {
            let (status, body) = h.call("GET", "/api/tenko-book/nope", &headers, None).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert_eq!(body, Value::Null);
        }
    }

    #[tokio::test]
    async fn book_assembles_db_and_ichiban() {
        let h = ok_harness();
        let (status, body) = h
            .call(
                "GET",
                "/api/tenko-book/book?date=2026-12-07",
                &user_headers(),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(h.calls(), [format!("book {TENANT} 2026-12-07")]);
        assert_eq!(body["date"], "2026-12-07");
        assert_eq!(body["ichiban"], json!({ "ok": true, "truncated": false }));
        assert_eq!(body["offices"][0]["office_name"], "本社");
        assert_eq!(body["offices"][0]["company_name"], "甲社");
        // 一番星の部門 10 は対応表に無い。デジタコの運行も無いので dtako_missing
        assert_eq!(body["unassigned"][0]["reason"], "dtako_missing");
        assert_eq!(body["unassigned"][0]["row"]["name"], "佐藤");
        assert_eq!(
            body["unassigned"][0]["ichiban_dept"],
            json!({ "code": "10", "name": "第一部" })
        );
        assert_eq!(
            body["unassigned"][0]["row"]["trips"][0]["customer_name"],
            "得意先甲"
        );
        assert!(h.logs().is_empty());
    }

    #[tokio::test]
    async fn book_without_ichiban_is_still_200() {
        // binding が無い (staging) → ログ無し / 在るのに届かない → ログは固定の語だけ
        for (ichiban, logs) in [
            (None, vec![]),
            (
                Some(FakeIchiban(vec![])),
                vec!["book: ichiban unavailable".to_owned()],
            ),
        ] {
            let h = harness(FakeStore::ok(), ichiban);
            let (status, body) = h
                .call(
                    "GET",
                    "/api/tenko-book/book?date=2026-12-07",
                    &user_headers(),
                    None,
                )
                .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["ichiban"], json!({ "ok": false, "truncated": false }));
            assert_eq!(body["unassigned"][0]["reason"], "ichiban_missing");
            assert_eq!(h.logs(), logs);
        }
    }

    #[tokio::test]
    async fn book_rejects_bad_date_and_hides_db_errors() {
        let h = ok_harness();
        for path in [
            "/api/tenko-book/book",
            "/api/tenko-book/book?date=",
            "/api/tenko-book/book?date=2026-13-01",
            "/api/tenko-book/book?date=20261207",
        ] {
            let (status, body) = h.call("GET", path, &user_headers(), None).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
            assert_eq!(body, json!({ "error": "invalid_date" }));
        }
        assert!(h.calls().is_empty());

        let h = harness(FakeStore::failing(), Some(fake()));
        let (status, body) = h
            .call(
                "GET",
                "/api/tenko-book/book?date=2026-12-07",
                &user_headers(),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body, json!({ "error": "internal_error" }));
        assert_eq!(h.logs(), ["book: db"]);
    }

    #[tokio::test]
    async fn vehicle_book_assembles_db_and_ichiban() {
        let h = ok_harness();
        let path = "/api/tenko-book/vehicle-book?date=2026-12-07";
        let (status, body) = h.call("GET", path, &user_headers(), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(h.calls(), [format!("vehicle_book {TENANT} 2026-12-07")]);
        assert_eq!(body["date"], "2026-12-07");
        assert_eq!(body["ichiban"], json!({ "ok": true, "truncated": false }));
        assert_eq!(body["unplaced_vehicle_count"], 0);
        assert_eq!(body["unassigned"], json!([]));
        let office = &body["offices"][0];
        assert_eq!(office["office_name"], "本社");
        assert_eq!(office["company_name"], "甲社");
        let vehicle = &office["vehicles"][0];
        assert_eq!(vehicle["vehicle_cd"], "40");
        assert_eq!(vehicle["vehicle_name"], "車40");
        assert_eq!(vehicle["operated"], true);
        // 一番星の明細 (車輌C 0040・運転手C 101) が佐藤の行に付く
        assert_eq!(vehicle["crews"][0]["name"], "佐藤");
        // その車両の運行 (選べるように全部)
        assert_eq!(
            vehicle["crews"][0]["operations"],
            json!([{ "unko_no": "U1", "garage_out_at": null, "garage_in_at": null,
                     "departure_at": null, "return_at": null }])
        );
        assert_eq!(vehicle["crews"][0]["trips"][0]["customer_name"], "得意先甲");
        // 車検証の登録年月日 (確認用)。ログは件数だけ
        assert_eq!(vehicle["registered_on"], "2026-12-01");
        assert!(body.get("carins").is_none());
        assert_eq!(
            h.logs(),
            ["vehicle-book: carins vehicles=1 linked=1 hidden=0"]
        );

        // 登録日より前の日 → その車両は出さず、乗務員は所属未確定 (一番星の binding 無し)
        let h = harness(FakeStore::ok(), None);
        let (status, body) = h
            .call(
                "GET",
                "/api/tenko-book/vehicle-book?date=2026-11-30",
                &user_headers(),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["offices"][0]["vehicles"], json!([]));
        assert_eq!(body["unplaced_vehicle_count"], 0);
        assert_eq!(body["unassigned"][0]["row"]["name"], "佐藤");
        assert_eq!(body["unassigned"][0]["reason"], "vehicle_unmapped");
        assert_eq!(
            h.logs(),
            ["vehicle-book: carins vehicles=1 linked=1 hidden=1"]
        );

        // 一番星に届かない → 200 のまま ok: false、ログは固定の語だけ
        let h = harness(FakeStore::ok(), Some(FakeIchiban(vec![])));
        let (status, body) = h.call("GET", path, &user_headers(), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["ichiban"], json!({ "ok": false, "truncated": false }));
        assert_eq!(
            body["offices"][0]["vehicles"][0]["crews"][0]["trips"],
            json!([])
        );
        assert_eq!(
            h.logs(),
            [
                "vehicle-book: ichiban unavailable",
                "vehicle-book: carins vehicles=1 linked=1 hidden=0"
            ]
        );

        // 日付が違う → 400 (DB に行かない) / DB の失敗 → 500
        let h = ok_harness();
        let (status, body) = h
            .call(
                "GET",
                "/api/tenko-book/vehicle-book?date=x",
                &user_headers(),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, json!({ "error": "invalid_date" }));
        assert!(h.calls().is_empty());
        let h = harness(FakeStore::failing(), Some(fake()));
        let (status, body) = h.call("GET", path, &user_headers(), None).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body, json!({ "error": "internal_error" }));
        assert_eq!(h.logs(), ["vehicle-book: db"]);
    }

    #[tokio::test]
    async fn office_sources_lists_everything() {
        let h = ok_harness();
        let (status, body) = h
            .call(
                "GET",
                "/api/tenko-book/office-sources",
                &user_headers(),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(h.calls(), [format!("sources {TENANT}")]);
        assert_eq!(
            body,
            json!({
                "offices": [{ "id": OFFICE, "name": "本社", "company_name": "甲社" }],
                "ichiban_depts": [{ "code": "10", "name": "第一部" }, { "code": "20", "name": "第二部" }],
                "ichiban_ok": true,
                "dtako_offices": [{ "code": "1", "name": "本社営業所" }],
                "sources": [{ "source": "dtako_office", "code": "1", "office_id": OFFICE }],
            })
        );

        // 一番星に届かなければ部門は空 + ichiban_ok: false
        let h = harness(FakeStore::ok(), Some(FakeIchiban(vec![])));
        let (status, body) = h
            .call(
                "GET",
                "/api/tenko-book/office-sources",
                &user_headers(),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["ichiban_depts"], json!([]));
        assert_eq!(body["ichiban_ok"], false);
        assert_eq!(h.logs(), ["office-sources: ichiban unavailable"]);

        let h = harness(FakeStore::ok(), None);
        let (_, body) = h
            .call(
                "GET",
                "/api/tenko-book/office-sources",
                &user_headers(),
                None,
            )
            .await;
        assert_eq!(body["ichiban_ok"], false);
        assert!(h.logs().is_empty());

        let h = harness(FakeStore::failing(), Some(fake()));
        let (status, body) = h
            .call(
                "GET",
                "/api/tenko-book/office-sources",
                &user_headers(),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body, json!({ "error": "internal_error" }));
        assert_eq!(h.logs(), ["office-sources: db"]);
    }

    #[tokio::test]
    async fn put_source_upserts_for_admin_and_manager() {
        let body = format!(r#"{{"office_id":"{OFFICE}"}}"#);
        for role in ["admin", "manager"] {
            let h = ok_harness();
            let (status, resp) = h
                .call(
                    "PUT",
                    "/api/tenko-book/office-sources/ichiban_dept/%2010%20",
                    &headers_as(role),
                    Some(&body),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{role}");
            assert_eq!(
                resp,
                json!({ "source": "ichiban_dept", "code": "10", "office_id": OFFICE })
            );
            assert_eq!(
                h.calls(),
                [format!("put {TENANT} ichiban_dept 10 {OFFICE}")]
            );
        }
    }

    #[tokio::test]
    async fn put_source_rejects() {
        let good = format!(r#"{{"office_id":"{OFFICE}"}}"#);
        let long = format!(
            "/api/tenko-book/office-sources/dtako_office/{}",
            "1".repeat(65)
        );
        type Case<'a> = (
            Vec<(&'a str, &'a str)>,
            &'a str,
            &'a str,
            StatusCode,
            &'a str,
        );
        let cases: Vec<Case> = vec![
            (
                outsider_headers(),
                "/api/tenko-book/office-sources/dtako_office/1",
                &good,
                StatusCode::FORBIDDEN,
                "not_manager",
            ),
            (
                headers_as("admin"),
                "/api/tenko-book/office-sources/other/1",
                &good,
                StatusCode::BAD_REQUEST,
                "invalid_source",
            ),
            (
                headers_as("admin"),
                "/api/tenko-book/office-sources/dtako_office/%20",
                &good,
                StatusCode::BAD_REQUEST,
                "invalid_code",
            ),
            (
                headers_as("admin"),
                &long,
                &good,
                StatusCode::BAD_REQUEST,
                "invalid_code",
            ),
            (
                headers_as("admin"),
                "/api/tenko-book/office-sources/dtako_office/1",
                "{}",
                StatusCode::BAD_REQUEST,
                "invalid_body",
            ),
            (
                headers_as("admin"),
                "/api/tenko-book/office-sources/dtako_office/1",
                r#"{"office_id":"x"}"#,
                StatusCode::BAD_REQUEST,
                "invalid_body",
            ),
        ];
        let h = ok_harness();
        for (headers, path, body, want, code) in cases {
            let (status, resp) = h.call("PUT", path, &headers, Some(body)).await;
            assert_eq!(status, want, "{path} {body}");
            assert_eq!(resp, json!({ "error": code }));
        }
        assert!(h.calls().is_empty());

        // 営業所がテナントに無い → 400 / DB の失敗 → 500
        let mut store = FakeStore::ok();
        store.put = Ok(false);
        for (h, want, code) in [
            (
                harness(store, None),
                StatusCode::BAD_REQUEST,
                "invalid_office",
            ),
            (
                harness(FakeStore::failing(), None),
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
            ),
        ] {
            let (status, resp) = h
                .call(
                    "PUT",
                    "/api/tenko-book/office-sources/dtako_office/1",
                    &headers_as("manager"),
                    Some(&good),
                )
                .await;
            assert_eq!(status, want);
            assert_eq!(resp, json!({ "error": code }));
        }
    }

    #[tokio::test]
    async fn delete_source() {
        let h = ok_harness();
        let path = "/api/tenko-book/office-sources/dtako_office/1";
        let (status, body) = h.call("DELETE", path, &headers_as("admin"), None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(body, Value::Null);
        assert_eq!(h.calls(), [format!("delete {TENANT} dtako_office 1")]);

        let (status, body) = h.call("DELETE", path, &outsider_headers(), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body, json!({ "error": "not_manager" }));
        let (status, body) = h
            .call(
                "DELETE",
                "/api/tenko-book/office-sources/x/1",
                &headers_as("admin"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, json!({ "error": "invalid_source" }));
        assert_eq!(h.calls().len(), 1);

        let h = harness(FakeStore::failing(), None);
        let (status, body) = h.call("DELETE", path, &headers_as("manager"), None).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body, json!({ "error": "internal_error" }));
        assert_eq!(h.logs(), ["office-sources: db"]);
    }

    const EMP: &str = "00000000-0000-0000-0000-000000000001";
    const REC: &str = "00000000-0000-0000-0000-0000000002bc";

    /// 手で借りる点呼の body (`patch` で欄を上書き)
    fn link_body(patch: Value) -> String {
        let mut v = json!({
            "work_date": "2026-12-07", "unko_no": " U1 ", "employee_id": EMP, "kind": "pre",
            "tenko_record_id": REC, "reason": " 中継 ", "previous_label": "空欄",
            "changed_by_name": " 管理者甲 ",
        });
        for (k, x) in patch.as_object().unwrap() {
            v[k] = x.clone();
        }
        v.to_string()
    }

    const LINKS: &str = "/api/tenko-book/tenko-links";

    /// 理由の 4 通り (空文字・省略・空白だけ → 「（未記入）」、文字あり → trim) の body と、保存される理由
    fn reason_variants(body: &str) -> Vec<(String, &'static str)> {
        let with = |reason: Option<&str>| {
            let mut v: Value = serde_json::from_str(body).unwrap();
            match reason {
                Some(r) => v["reason"] = json!(r),
                None => {
                    v.as_object_mut().unwrap().remove("reason");
                }
            }
            v.to_string()
        };
        vec![
            (with(Some("")), "（未記入）"),
            (with(None), "（未記入）"),
            (with(Some(" \u{3000}\t")), "（未記入）"),
            (with(Some(" 手入力 ")), "手入力"),
        ]
    }

    /// 書き込みが 201/200 で、最後に足した行の理由が `want` であること
    async fn assert_saved_reason(path: &str, body: &str, status: StatusCode, want: &str) {
        let h = ok_harness();
        let (got, resp) = h.call("POST", path, &headers_as("admin"), Some(body)).await;
        assert_eq!(got, status, "{body}");
        if status == StatusCode::CREATED {
            assert_eq!(resp["reason"], json!(want), "{body}");
        }
        let calls = h.calls();
        let last = calls.last().unwrap();
        assert!(last.contains(&format!("\"reason\":\"{want}\"")), "{last}");
    }

    #[tokio::test]
    async fn post_link_reason_is_optional() {
        for (body, want) in reason_variants(&link_body(json!({}))) {
            assert_saved_reason(LINKS, &body, StatusCode::CREATED, want).await;
        }
    }

    #[tokio::test]
    async fn post_link_adds_a_row_for_admin_and_manager() {
        for role in ["admin", "manager"] {
            let h = ok_harness();
            let (status, resp) = h
                .call(
                    "POST",
                    LINKS,
                    &headers_as(role),
                    Some(&link_body(json!({}))),
                )
                .await;
            assert_eq!(status, StatusCode::CREATED, "{role}");
            let want = json!({
                "work_date": "2026-12-07", "unko_no": "U1", "employee_id": EMP, "kind": "pre",
                "tenko_record_id": REC, "reason": "中継", "previous_label": "空欄",
                "changed_by_user_id": USER, "changed_by_name": "管理者甲",
            });
            let mut with_created = want.clone();
            with_created["created_at"] = json!("2026-12-09T01:02:03Z");
            assert_eq!(resp, with_created);
            assert_eq!(
                h.calls(),
                [
                    format!("tenko_record {TENANT} {REC}"),
                    format!("add_link {TENANT} {want}"),
                ]
            );
        }
        // 点呼が null (借りるのをやめる) は点呼を見ない
        let h = ok_harness();
        let body = link_body(json!({ "tenko_record_id": null, "kind": "post" }));
        let (status, resp) = h
            .call("POST", LINKS, &headers_as("admin"), Some(&body))
            .await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(
            (&resp["tenko_record_id"], &resp["kind"]),
            (&Value::Null, &json!("post"))
        );
        assert_eq!(h.calls().len(), 1);
    }

    #[tokio::test]
    async fn post_link_rejects() {
        let cases = [
            (
                outsider_headers(),
                link_body(json!({})),
                StatusCode::FORBIDDEN,
                "not_manager",
            ),
            (
                headers_as("admin"),
                "{}".to_owned(),
                StatusCode::BAD_REQUEST,
                "invalid_body",
            ),
            (
                headers_as("admin"),
                link_body(json!({ "work_date": "2026-13-01" })),
                StatusCode::BAD_REQUEST,
                "invalid_body",
            ),
            (
                headers_as("admin"),
                link_body(json!({ "kind": "normal" })),
                StatusCode::BAD_REQUEST,
                "invalid_kind",
            ),
            (
                headers_as("admin"),
                link_body(json!({ "unko_no": " " })),
                StatusCode::BAD_REQUEST,
                "invalid_unko_no",
            ),
            (
                headers_as("admin"),
                link_body(json!({ "changed_by_name": "  " })),
                StatusCode::BAD_REQUEST,
                "invalid_changed_by_name",
            ),
        ];
        let h = ok_harness();
        for (headers, body, want, code) in cases {
            let (status, resp) = h.call("POST", LINKS, &headers, Some(&body)).await;
            assert_eq!(status, want, "{body}");
            assert_eq!(resp, json!({ "error": code }));
        }
        assert!(h.calls().is_empty());

        // 乗務員が違う・日が違う (点呼は 12/07 JST。12/06 の 23:59 JST 以前・12/08 00:00 JST 以後は別の日) → 400、足さない
        for (patch, code) in [
            (json!({ "employee_id": USER }), "employee_mismatch"),
            (json!({ "work_date": "2026-12-06" }), "date_mismatch"),
            (json!({ "work_date": "2026-12-08" }), "date_mismatch"),
        ] {
            let h = ok_harness();
            let (status, resp) = h
                .call("POST", LINKS, &headers_as("admin"), Some(&link_body(patch)))
                .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(resp, json!({ "error": code }));
            assert_eq!(h.calls(), [format!("tenko_record {TENANT} {REC}")]);
        }

        // テナントの点呼でない・社員がテナントに無い → 400 / DB の失敗 → 500
        let mut no_rec = FakeStore::ok();
        no_rec.tenko_record = Ok(None);
        let mut no_emp = FakeStore::ok();
        no_emp.add_link = Ok(None);
        let null = link_body(json!({ "tenko_record_id": null }));
        for (store, body, want, code) in [
            (
                no_rec,
                link_body(json!({})),
                StatusCode::BAD_REQUEST,
                "invalid_tenko_record",
            ),
            (
                no_emp,
                link_body(json!({})),
                StatusCode::BAD_REQUEST,
                "invalid_employee",
            ),
            (
                FakeStore::failing(),
                link_body(json!({})),
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
            ),
            (
                FakeStore::failing(),
                null,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
            ),
        ] {
            let h = harness(store, None);
            let (status, resp) = h
                .call("POST", LINKS, &headers_as("manager"), Some(&body))
                .await;
            assert_eq!(status, want, "{code}");
            assert_eq!(resp, json!({ "error": code }));
            if want == StatusCode::INTERNAL_SERVER_ERROR {
                assert_eq!(h.logs(), ["tenko-links: db"]);
            }
        }
    }

    #[tokio::test]
    async fn get_links_lists_history() {
        let h = ok_harness();
        let path = format!("{LINKS}?date=2026-12-07&unko_no=U1&employee_id={EMP}");
        let (status, body) = h.call("GET", &path, &user_headers(), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(h.calls(), [format!("links {TENANT} 2026-12-07 U1 {EMP}")]);
        assert_eq!(
            body,
            json!({ "links": [{
                "kind": "pre", "tenko_record_id": REC, "recorded_at": "2026-12-06T22:00:00Z",
                "reason": "中継", "previous_label": "空欄", "changed_by_name": "管理者甲",
                "created_at": "2026-12-09T01:02:03Z",
            }] })
        );

        for (path, code) in [
            (
                format!("{LINKS}?unko_no=U1&employee_id={EMP}"),
                "invalid_date",
            ),
            (
                format!("{LINKS}?date=x&unko_no=U1&employee_id={EMP}"),
                "invalid_date",
            ),
            (
                format!("{LINKS}?date=2026-12-07&employee_id={EMP}"),
                "invalid_query",
            ),
            (
                format!("{LINKS}?date=2026-12-07&unko_no=%20&employee_id={EMP}"),
                "invalid_query",
            ),
            (
                format!("{LINKS}?date=2026-12-07&unko_no=U1"),
                "invalid_query",
            ),
            (
                format!("{LINKS}?date=2026-12-07&unko_no=U1&employee_id=x"),
                "invalid_query",
            ),
        ] {
            let h = ok_harness();
            let (status, body) = h.call("GET", &path, &user_headers(), None).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
            assert_eq!(body, json!({ "error": code }));
            assert!(h.calls().is_empty());
        }

        let h = harness(FakeStore::failing(), None);
        let (status, body) = h.call("GET", &path, &user_headers(), None).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body, json!({ "error": "internal_error" }));
        assert_eq!(h.logs(), ["tenko-links: db"]);
    }

    const LOCATIONS: &str = "/api/tenko-book/tenko-locations";

    fn location_body(patch: Value) -> String {
        let mut v = json!({
            "tenko_record_id": REC, "office_id": OFFICE, "reason": " 端末の登録漏れ ",
            "previous_label": "釧路 (補い)", "changed_by_name": " 管理者甲 ",
        });
        for (k, x) in patch.as_object().unwrap() {
            v[k] = x.clone();
        }
        v.to_string()
    }

    #[tokio::test]
    async fn post_location_adds_a_row_for_admin_and_manager() {
        for (role, patch, office) in [
            ("admin", json!({}), json!(OFFICE)),
            // null は登録をやめる
            ("manager", json!({ "office_id": null }), Value::Null),
        ] {
            let h = ok_harness();
            let (status, resp) = h
                .call(
                    "POST",
                    LOCATIONS,
                    &headers_as(role),
                    Some(&location_body(patch)),
                )
                .await;
            assert_eq!(status, StatusCode::CREATED, "{role}");
            let want = json!({
                "tenko_record_id": REC, "office_id": office, "reason": "端末の登録漏れ",
                "previous_label": "釧路 (補い)", "changed_by_user_id": USER,
                "changed_by_name": "管理者甲",
            });
            let mut with_created = want.clone();
            with_created["created_at"] = json!("2026-12-09T01:02:03Z");
            assert_eq!(resp, with_created);
            assert_eq!(
                h.calls(),
                [
                    format!("tenko_record {TENANT} {REC}"),
                    format!("add_location {TENANT} {want}"),
                ]
            );
        }
    }

    #[tokio::test]
    async fn post_location_reason_is_optional() {
        for (body, want) in reason_variants(&location_body(json!({}))) {
            assert_saved_reason(LOCATIONS, &body, StatusCode::CREATED, want).await;
        }
    }

    #[tokio::test]
    async fn bulk_location_reason_is_optional() {
        let body = r#"{"date":"2026-12-07","reason":"一括","changed_by_name":"甲"}"#;
        for (body, want) in reason_variants(body) {
            assert_saved_reason(
                "/api/tenko-book/tenko-locations/bulk",
                &body,
                StatusCode::OK,
                want,
            )
            .await;
        }
    }

    #[tokio::test]
    async fn post_location_rejects() {
        let cases = [
            (
                outsider_headers(),
                location_body(json!({})),
                StatusCode::FORBIDDEN,
                "not_manager",
            ),
            (
                headers_as("admin"),
                "{}".to_owned(),
                StatusCode::BAD_REQUEST,
                "invalid_body",
            ),
            (
                headers_as("admin"),
                location_body(json!({ "office_id": "x" })),
                StatusCode::BAD_REQUEST,
                "invalid_body",
            ),
            (
                headers_as("admin"),
                location_body(json!({ "changed_by_name": "" })),
                StatusCode::BAD_REQUEST,
                "invalid_changed_by_name",
            ),
        ];
        let h = ok_harness();
        for (headers, body, want, code) in cases {
            let (status, resp) = h.call("POST", LOCATIONS, &headers, Some(&body)).await;
            assert_eq!(status, want, "{body}");
            assert_eq!(resp, json!({ "error": code }));
        }
        assert!(h.calls().is_empty());

        // 点呼がテナントのものでない・営業所がテナントのものでない → 400 / DB の失敗 → 500
        let mut no_rec = FakeStore::ok();
        no_rec.tenko_record = Ok(None);
        let mut no_office = FakeStore::ok();
        no_office.add_location = Ok(None);
        let mut add_fails = FakeStore::ok();
        add_fails.add_location = Err(StoreError);
        for (store, want, code, calls) in [
            (no_rec, StatusCode::BAD_REQUEST, "invalid_tenko_record", 1),
            (no_office, StatusCode::BAD_REQUEST, "invalid_office", 2),
            (
                FakeStore::failing(),
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                1,
            ),
            (
                add_fails,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                2,
            ),
        ] {
            let h = harness(store, None);
            let (status, resp) = h
                .call(
                    "POST",
                    LOCATIONS,
                    &headers_as("admin"),
                    Some(&location_body(json!({}))),
                )
                .await;
            assert_eq!(status, want, "{code}");
            assert_eq!(resp, json!({ "error": code }));
            assert_eq!(h.calls().len(), calls, "{code}");
            if want == StatusCode::INTERNAL_SERVER_ERROR {
                assert_eq!(h.logs(), ["tenko-locations: db"]);
            }
        }
    }

    #[tokio::test]
    async fn bulk_registers_only_single_device_office() {
        let path = "/api/tenko-book/tenko-locations/bulk";
        let body = r#"{"date":"2026-12-07","reason":" 一括 ","changed_by_name":" 管理者甲 "}"#;
        let h = ok_harness();
        let (status, resp) = h
            .call("POST", path, &headers_as("manager"), Some(body))
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(resp, json!({ "registered": 2, "skipped_ambiguous": 1 }));
        let row = |n: u128| {
            json!({
                "tenko_record_id": Uuid::from_u128(n), "office_id": OFFICE, "reason": "一括",
                "previous_label": "", "changed_by_user_id": USER, "changed_by_name": "管理者甲",
            })
        };
        assert_eq!(
            h.calls(),
            [
                format!("candidates {TENANT} 2026-12-07"),
                format!("add_locations {TENANT} {}", json!([row(701), row(702)])),
            ]
        );

        for (headers, body, want, code) in [
            (
                outsider_headers(),
                body,
                StatusCode::FORBIDDEN,
                "not_manager",
            ),
            (
                headers_as("admin"),
                r#"{"date":"x"}"#,
                StatusCode::BAD_REQUEST,
                "invalid_body",
            ),
            (
                headers_as("admin"),
                r#"{"date":"2026-12-07","reason":"一括","changed_by_name":" "}"#,
                StatusCode::BAD_REQUEST,
                "invalid_changed_by_name",
            ),
        ] {
            let h = ok_harness();
            let (status, resp) = h.call("POST", path, &headers, Some(body)).await;
            assert_eq!(status, want, "{body}");
            assert_eq!(resp, json!({ "error": code }));
            assert!(h.calls().is_empty());
        }

        // 材料の読みの失敗・足すときの失敗 → 500
        let mut add_fails = FakeStore::ok();
        add_fails.add_locations = Err(StoreError);
        for store in [FakeStore::failing(), add_fails] {
            let h = harness(store, None);
            let (status, resp) = h.call("POST", path, &headers_as("admin"), Some(body)).await;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(resp, json!({ "error": "internal_error" }));
            assert_eq!(h.logs(), ["tenko-locations: db"]);
        }
    }

    #[tokio::test]
    async fn get_locations_lists_history() {
        let h = ok_harness();
        let path = format!("{LOCATIONS}?tenko_record_id={REC}");
        let (status, body) = h.call("GET", &path, &user_headers(), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(h.calls(), [format!("locations {TENANT} {REC}")]);
        assert_eq!(
            body,
            json!({ "locations": [{
                "office_id": OFFICE, "office_name": "本社", "reason": "端末の登録漏れ",
                "previous_label": "", "changed_by_name": "管理者甲",
                "created_at": "2026-12-09T01:02:03Z",
            }] })
        );
        for path in [
            LOCATIONS.to_owned(),
            format!("{LOCATIONS}?tenko_record_id=x"),
        ] {
            let h = ok_harness();
            let (status, body) = h.call("GET", &path, &user_headers(), None).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
            assert_eq!(body, json!({ "error": "invalid_query" }));
            assert!(h.calls().is_empty());
        }
        let h = harness(FakeStore::failing(), None);
        let (status, body) = h.call("GET", &path, &user_headers(), None).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body, json!({ "error": "internal_error" }));
        assert_eq!(h.logs(), ["tenko-locations: db"]);
    }

    const ENTRIES: &str = "/api/tenko-book/entries";

    fn entry_body(patch: Value) -> String {
        let mut v = json!({
            "work_date": "2026-12-07", "row_key": " U1 ", "slot": "pre", "entry_key": "",
            "content": { "time": "07:00", "method": 2 }, "reason": " 電話点呼 ",
            "previous_label": "", "changed_by_name": " 管理者甲 ",
        });
        for (k, x) in patch.as_object().unwrap() {
            v[k] = x.clone();
        }
        v.to_string()
    }

    #[tokio::test]
    async fn post_entry_adds_a_row_for_admin_and_manager() {
        for (role, patch, slot, key, content) in [
            (
                "admin",
                json!({}),
                "pre",
                "",
                json!({ "time": "07:00", "method": 2 }),
            ),
            (
                "manager",
                json!({ "slot": "mid", "entry_key": " m1 ", "content": null }),
                "mid",
                "m1",
                Value::Null,
            ),
            // entry_key が無ければ空
            (
                "admin",
                json!({ "slot": "crew", "content": { "name": "佐藤" } }),
                "crew",
                "",
                json!({ "name": "佐藤" }),
            ),
        ] {
            let mut v: Value = serde_json::from_str(&entry_body(patch)).unwrap();
            if slot == "crew" {
                v.as_object_mut().unwrap().remove("entry_key");
            }
            let h = ok_harness();
            let (status, resp) = h
                .call("POST", ENTRIES, &headers_as(role), Some(&v.to_string()))
                .await;
            assert_eq!(status, StatusCode::CREATED, "{role} {slot}");
            let want = json!({
                "work_date": "2026-12-07", "row_key": "U1", "slot": slot, "entry_key": key,
                "content": content, "reason": "電話点呼", "previous_label": "",
                "changed_by_user_id": USER, "changed_by_name": "管理者甲",
            });
            let mut with_created = want.clone();
            with_created["created_at"] = json!("2026-12-09T01:02:03Z");
            assert_eq!(resp, with_created);
            assert_eq!(h.calls(), [format!("add_entry {TENANT} {want}")]);
        }
    }

    #[tokio::test]
    async fn post_entry_reason_is_optional() {
        for (body, want) in reason_variants(&entry_body(json!({}))) {
            assert_saved_reason(ENTRIES, &body, StatusCode::CREATED, want).await;
        }
    }

    /// 営業所の表の行 (伝達事項・手で足した行の定義・その行の欄) は鍵の形と欄を検める
    #[tokio::test]
    async fn post_entry_checks_office_row_keys() {
        const O: &str = "00000000-0000-0000-0000-00000000000a";
        const U: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";
        let text = json!({ "text": "凍結注意" });
        let pre = json!({ "time": "07:00" });
        for (row_key, slot, content, ok) in [
            (format!("notice:{O}"), "status", &text, true),
            (format!("added-row:{O}:{U}"), "status", &text, true),
            (format!("added:{O}:{U}"), "pre", &pre, true),
            (format!("notice:{O}"), "pre", &pre, false),
            (format!("notice:{O}:{U}"), "status", &text, false),
            (format!("added-row:{O}:{U}"), "pre", &pre, false),
            (format!("added-row:{O}"), "status", &text, false),
            (format!("added:{O}:x"), "pre", &pre, false),
        ] {
            let body = entry_body(json!({ "row_key": row_key, "slot": slot, "content": content }));
            let h = ok_harness();
            let (status, resp) = h
                .call("POST", ENTRIES, &headers_as("admin"), Some(&body))
                .await;
            if ok {
                assert_eq!(status, StatusCode::CREATED, "{row_key} {slot}");
                assert_eq!(resp["row_key"], json!(row_key));
                assert_eq!(h.calls().len(), 1);
            } else {
                assert_eq!(status, StatusCode::BAD_REQUEST, "{row_key} {slot}");
                assert_eq!(resp, json!({ "error": "invalid_row_key" }));
                assert!(h.calls().is_empty());
            }
        }
    }

    /// 運行をまとめる鍵 `merge:<運行NO>`: status だけ・content は {text: "merge"} か null だけ
    #[tokio::test]
    async fn post_entry_merges_operations() {
        let merge = json!({ "text": "merge" });
        let pre = json!({ "time": "07:00" });
        for (row_key, slot, content, want) in [
            ("merge:U2", "status", merge.clone(), None),
            ("merge:U2", "status", Value::Null, None),
            (
                "merge:U2",
                "status",
                json!({ "text": "まとめる" }),
                Some("invalid_content"),
            ),
            ("merge:U2", "pre", pre.clone(), Some("invalid_row_key")),
            ("merge:", "status", merge.clone(), Some("invalid_row_key")),
            (
                "merge:U2:x",
                "status",
                merge.clone(),
                Some("invalid_row_key"),
            ),
        ] {
            let body = entry_body(json!({ "row_key": row_key, "slot": slot, "content": content }));
            let h = ok_harness();
            let (status, resp) = h
                .call("POST", ENTRIES, &headers_as("manager"), Some(&body))
                .await;
            match want {
                None => {
                    assert_eq!(status, StatusCode::CREATED, "{row_key} {content}");
                    assert_eq!(resp["row_key"], json!(row_key));
                    assert_eq!(resp["content"], content);
                    assert_eq!(h.calls().len(), 1);
                }
                Some(code) => {
                    assert_eq!(status, StatusCode::BAD_REQUEST, "{row_key} {content}");
                    assert_eq!(resp, json!({ "error": code }));
                    assert!(h.calls().is_empty());
                }
            }
        }
    }

    #[tokio::test]
    async fn post_entry_rejects() {
        let admin = headers_as("admin");
        let cases = [
            (
                outsider_headers(),
                entry_body(json!({})),
                StatusCode::FORBIDDEN,
                "not_manager",
            ),
            (
                admin.clone(),
                "{}".to_owned(),
                StatusCode::BAD_REQUEST,
                "invalid_body",
            ),
            (
                admin.clone(),
                entry_body(json!({ "work_date": "x" })),
                StatusCode::BAD_REQUEST,
                "invalid_body",
            ),
            (
                admin.clone(),
                entry_body(json!({ "row_key": " " })),
                StatusCode::BAD_REQUEST,
                "invalid_row_key",
            ),
            (
                admin.clone(),
                entry_body(json!({ "slot": "normal" })),
                StatusCode::BAD_REQUEST,
                "invalid_slot",
            ),
            (
                admin.clone(),
                entry_body(json!({ "slot": "mid", "entry_key": " " })),
                StatusCode::BAD_REQUEST,
                "invalid_entry_key",
            ),
            (
                admin.clone(),
                entry_body(json!({ "entry_key": "k" })),
                StatusCode::BAD_REQUEST,
                "invalid_entry_key",
            ),
            (
                admin.clone(),
                entry_body(json!({ "content": { "time": "7:00" } })),
                StatusCode::BAD_REQUEST,
                "invalid_content",
            ),
            (
                admin.clone(),
                entry_body(json!({ "slot": "status", "content": { "name": "x" } })),
                StatusCode::BAD_REQUEST,
                "invalid_content",
            ),
            (
                admin.clone(),
                entry_body(json!({ "changed_by_name": " " })),
                StatusCode::BAD_REQUEST,
                "invalid_changed_by_name",
            ),
        ];
        let h = ok_harness();
        for (headers, body, want, code) in cases {
            let (status, resp) = h.call("POST", ENTRIES, &headers, Some(&body)).await;
            assert_eq!(status, want, "{body}");
            assert_eq!(resp, json!({ "error": code }));
        }
        assert!(h.calls().is_empty());

        let h = harness(FakeStore::failing(), None);
        let (status, resp) = h
            .call("POST", ENTRIES, &admin, Some(&entry_body(json!({}))))
            .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(resp, json!({ "error": "internal_error" }));
        assert_eq!(h.logs(), ["entries: db"]);
    }

    #[tokio::test]
    async fn get_entries_lists_history() {
        let h = ok_harness();
        let path = format!("{ENTRIES}?date=2026-12-07&row_key=vehicle%3A7&slot=pre");
        let (status, body) = h.call("GET", &path, &user_headers(), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            h.calls(),
            [format!("entries {TENANT} 2026-12-07 vehicle:7 pre []")]
        );
        assert_eq!(
            body,
            json!({ "entries": [{
                "content": { "time": "07:00" }, "reason": "電話点呼", "previous_label": "",
                "changed_by_name": "管理者甲", "created_at": "2026-12-09T01:02:03Z",
            }] })
        );
        let h = ok_harness();
        let mid = format!("{ENTRIES}?date=2026-12-07&row_key=U1&slot=mid&entry_key=m1");
        let (status, _) = h.call("GET", &mid, &user_headers(), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            h.calls(),
            [format!("entries {TENANT} 2026-12-07 U1 mid [m1]")]
        );

        for (path, code) in [
            (format!("{ENTRIES}?row_key=U1&slot=pre"), "invalid_date"),
            (
                format!("{ENTRIES}?date=x&row_key=U1&slot=pre"),
                "invalid_date",
            ),
            (
                format!("{ENTRIES}?date=2026-12-07&slot=pre"),
                "invalid_row_key",
            ),
            (
                format!("{ENTRIES}?date=2026-12-07&row_key=%20&slot=pre"),
                "invalid_row_key",
            ),
            (
                format!("{ENTRIES}?date=2026-12-07&row_key=U1"),
                "invalid_slot",
            ),
            (
                format!("{ENTRIES}?date=2026-12-07&row_key=U1&slot=x"),
                "invalid_slot",
            ),
            (
                format!("{ENTRIES}?date=2026-12-07&row_key=U1&slot=mid"),
                "invalid_entry_key",
            ),
            (
                format!("{ENTRIES}?date=2026-12-07&row_key=U1&slot=pre&entry_key=k"),
                "invalid_entry_key",
            ),
            (
                format!("{ENTRIES}?date=2026-12-07&row_key=U1&slot=pre&date=2026-12-08"),
                "invalid_query",
            ),
        ] {
            let h = ok_harness();
            let (status, body) = h.call("GET", &path, &user_headers(), None).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
            assert_eq!(body, json!({ "error": code }));
            assert!(h.calls().is_empty());
        }

        let h = harness(FakeStore::failing(), None);
        let (status, body) = h.call("GET", &path, &user_headers(), None).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body, json!({ "error": "internal_error" }));
        assert_eq!(h.logs(), ["entries: db"]);
    }

    /// 手書きは /vehicle-book の行に row_key で付く (車両の行にも)
    #[tokio::test]
    async fn vehicle_book_carries_row_key_and_entries() {
        use crate::entry::BookEntry;
        let mut store = FakeStore::ok();
        let entry = |row: &str, slot, c: Value| BookEntry {
            row_key: row.into(),
            slot,
            entry_key: String::new(),
            content: Some(c),
            reason: "電話点呼".into(),
            changed_by_name: "管理者甲".into(),
            created_at: "2026-12-09T01:02:03Z".parse().unwrap(),
        };
        store.vehicle_book.as_mut().unwrap().entries = vec![
            entry("U1", EntrySlot::Pre, json!({ "time": "07:00" })),
            entry("vehicle:40", EntrySlot::Status, json!({ "text": "運行" })),
        ];
        let h = harness(store, None);
        let path = "/api/tenko-book/vehicle-book?date=2026-12-07";
        let (status, body) = h.call("GET", path, &user_headers(), None).await;
        assert_eq!(status, StatusCode::OK);
        let vehicle = &body["offices"][0]["vehicles"][0];
        assert_eq!(vehicle["row_key"], "vehicle:40");
        assert_eq!(
            vehicle["entries"]["status"]["content"],
            json!({ "text": "運行" })
        );
        let crew = &vehicle["crews"][0];
        assert_eq!(crew["row_key"], "U1");
        assert_eq!(
            crew["entries"]["pre"]["content"],
            json!({ "time": "07:00" })
        );
        assert_eq!(crew["entries"]["mid"], json!([]));
        // 自動の点呼はそのまま
        assert_eq!(crew["pre"]["id"], json!(Uuid::from_u128(700)));
    }

    #[tokio::test]
    async fn mail_preview_returns_subject_and_html_for_writers() {
        for role in ["admin", "manager"] {
            let h = ok_harness();
            let (status, body) = h
                .call(
                    "GET",
                    "/api/tenko-book/mail-preview?date=2026-12-07",
                    &headers_as(role),
                    None,
                )
                .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(
                body["subject"],
                "【点呼簿】2026 年 12 月 7 日 ( 月 ) の点呼簿"
            );
            let html = body["html"].as_str().unwrap();
            assert!(html.contains(">甲社 本社</h2>"));
            assert!(html.contains("<b>顔認証が未登録の乗務員 (1 名):</b><br>甲社 本社: 佐藤</p>"));
            assert!(html.contains(">佐藤</td>"));
            assert!(html.contains("?date=2026-12-07"));
            assert_eq!(h.calls(), [format!("vehicle_book {TENANT} 2026-12-07")]);
            assert!(h.logs().is_empty());
        }
    }

    #[tokio::test]
    async fn mail_preview_rejects() {
        let h = ok_harness();
        let path = "/api/tenko-book/mail-preview?date=2026-12-07";
        let got = h.call("GET", path, &outsider_headers(), None).await;
        assert_eq!(
            got,
            (StatusCode::FORBIDDEN, json!({ "error": "not_manager" }))
        );
        let got = h
            .call(
                "GET",
                "/api/tenko-book/mail-preview?date=2026-13-01",
                &headers_as("admin"),
                None,
            )
            .await;
        assert_eq!(
            got,
            (StatusCode::BAD_REQUEST, json!({ "error": "invalid_date" }))
        );
        assert!(h.calls().is_empty());
        // DB の失敗は 500 (固定の語)
        let h = harness(FakeStore::failing(), None);
        let got = h.call("GET", path, &headers_as("admin"), None).await;
        assert_eq!(
            got,
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": "internal_error" })
            )
        );
        assert_eq!(h.logs(), ["mail-preview: db"]);
        // 一番星に届かなくても 200
        let h = harness(FakeStore::ok(), Some(FakeIchiban(vec![])));
        let (status, _) = h.call("GET", path, &headers_as("admin"), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(h.logs(), ["mail-preview: ichiban unavailable"]);
    }

    const MAIL_SEND: &str = "/api/tenko-book/mail-send?date=2026-12-07";

    fn tenant() -> Uuid {
        TENANT.parse().unwrap()
    }

    fn with_recipients(store: &mut FakeStore, t: Uuid, emails: &[&str]) {
        store.recipients.insert(
            t,
            Ok(Recipients {
                group_exists: true,
                emails: emails.iter().map(|e| e.to_string()).collect(),
            }),
        );
    }

    #[tokio::test]
    async fn mail_send_sends_only_to_own_tenant() {
        for role in ["admin", "manager"] {
            let other = Uuid::from_u128(99);
            let mut store = FakeStore::ok();
            // 送る会社の列挙にほかの会社が居ても、ほかの会社の宛先が在っても使わない
            store.mail_tenants = Ok(vec![other, tenant()]);
            with_recipients(&mut store, tenant(), &["a@example.com", "fail@example.com"]);
            with_recipients(&mut store, other, &["other@example.com"]);
            let h = harness(store, Some(fake()));
            let got = h.call("POST", MAIL_SEND, &headers_as(role), None).await;
            assert_eq!(got, (StatusCode::OK, json!({ "sent": 1, "failed": 1 })));
            assert_eq!(h.sent_to(), ["a@example.com", "fail@example.com"]);
            let mails = h.mailer.0.lock().unwrap().clone();
            assert_eq!(
                mails[0].subject,
                "【点呼簿】2026 年 12 月 7 日 ( 月 ) の点呼簿"
            );
            assert!(mails[0].html.contains(">佐藤</td>"));
            assert!(mails[0].html.contains("?date=2026-12-07"));
            assert_eq!(
                h.calls(),
                [
                    format!("mail_recipients {TENANT}"),
                    format!("vehicle_book {TENANT} 2026-12-07"),
                ]
            );
            assert_eq!(
                h.logs(),
                ["mail-send: send failed: send", "mail-send: sent=1 failed=1"]
            );
        }
    }

    #[tokio::test]
    async fn mail_send_rejects_readers_and_bad_dates() {
        let mut store = FakeStore::ok();
        with_recipients(&mut store, tenant(), &["a@example.com"]);
        let h = harness(store, Some(fake()));
        let got = h.call("POST", MAIL_SEND, &outsider_headers(), None).await;
        assert_eq!(
            got,
            (StatusCode::FORBIDDEN, json!({ "error": "not_manager" }))
        );
        for path in [
            "/api/tenko-book/mail-send",
            "/api/tenko-book/mail-send?date=2026-13-01",
        ] {
            let got = h.call("POST", path, &headers_as("admin"), None).await;
            assert_eq!(
                got,
                (StatusCode::BAD_REQUEST, json!({ "error": "invalid_date" }))
            );
        }
        assert!(h.calls().is_empty());
        assert!(h.sent_to().is_empty());
    }

    #[tokio::test]
    async fn mail_send_without_mailer_is_503() {
        let mut store = FakeStore::ok();
        with_recipients(&mut store, tenant(), &["a@example.com"]);
        let mut h = harness(store, Some(fake()));
        h.state.mailer = None;
        let got = h.call("POST", MAIL_SEND, &headers_as("admin"), None).await;
        assert_eq!(
            got,
            (
                StatusCode::SERVICE_UNAVAILABLE,
                json!({ "error": "mail_unavailable" })
            )
        );
        assert!(h.calls().is_empty());
        assert_eq!(h.logs(), ["mail-send: no mailer"]);
    }

    #[tokio::test]
    async fn mail_send_without_recipients_is_409() {
        // グループ無し (FakeStore::ok の既定) と、グループは在るがメンバー 0 人
        let mut empty = FakeStore::ok();
        with_recipients(&mut empty, tenant(), &[]);
        for store in [FakeStore::ok(), empty] {
            let h = harness(store, Some(fake()));
            let got = h.call("POST", MAIL_SEND, &headers_as("admin"), None).await;
            assert_eq!(
                got,
                (StatusCode::CONFLICT, json!({ "error": "no_recipients" }))
            );
            assert_eq!(h.calls(), [format!("mail_recipients {TENANT}")]);
            assert!(h.sent_to().is_empty());
            assert!(h.logs().is_empty());
        }
    }

    #[tokio::test]
    async fn mail_send_hides_db_errors_and_goes_on_without_ichiban() {
        let internal = (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": "internal_error" }),
        );
        // 宛先の読みの失敗
        let mut store = FakeStore::ok();
        store.recipients.insert(tenant(), Err(StoreError));
        let h = harness(store, Some(fake()));
        let got = h.call("POST", MAIL_SEND, &headers_as("admin"), None).await;
        assert_eq!(got, internal);
        assert_eq!(h.logs(), ["mail-send: recipients: db"]);
        // 点呼簿の読みの失敗 (送らない)
        let mut store = FakeStore::ok();
        with_recipients(&mut store, tenant(), &["a@example.com"]);
        store.vehicle_book_fails = vec![tenant()];
        let h = harness(store, Some(fake()));
        let got = h.call("POST", MAIL_SEND, &headers_as("admin"), None).await;
        assert_eq!(got, internal);
        assert!(h.sent_to().is_empty());
        assert_eq!(h.logs(), ["mail-send: book: db"]);
        // 一番星に届かなくても送る
        let mut store = FakeStore::ok();
        with_recipients(&mut store, tenant(), &["a@example.com"]);
        let h = harness(store, Some(FakeIchiban(vec![])));
        let got = h.call("POST", MAIL_SEND, &headers_as("admin"), None).await;
        assert_eq!(got, (StatusCode::OK, json!({ "sent": 1, "failed": 0 })));
        assert_eq!(
            h.logs(),
            [
                "mail-send: ichiban unavailable",
                "mail-send: sent=1 failed=0"
            ]
        );
    }
}

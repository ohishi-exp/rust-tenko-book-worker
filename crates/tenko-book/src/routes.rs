//! 口。すべて `/api/tenko-book/…` (auth-worker の `/alc-proxy` が `/api/…` のまま Service Binding で転送する)。
//!
//! - `GET /api/tenko-book/health` — **認可の外** (`{"ok":true}`)。worker は DB に繋がずに返す
//! - `GET /api/tenko-book/me` — 認可の内側 (tenant ヘッダー + AuthUser)。tenant_id と email を返す
//!   (front の雛形の疎通確認用)
//! - `GET /api/tenko-book/book?date=YYYY-MM-DD` — その日 (JST) の点呼簿 (点呼の営業所ごとの表と所属未確定。`book::build`)。
//!   一番星に届かなければ `ichiban.ok = false` で、点呼とデジタコだけで組み立てる (500 にしない)
//! - `GET /api/tenko-book/vehicle-book?date=YYYY-MM-DD` — その日 (JST) の車両の点呼簿 (1 行 = 車両。営業所ごとの全車両と所属未確定。
//!   `vehicle_book::build`)。一番星に届かないときの扱いは `/book` と同じ
//! - `GET /api/tenko-book/office-sources` — 対応表の登録画面の材料 (営業所・一番星の部門・デジタコの営業所・対応表)
//! - `PUT /api/tenko-book/office-sources/{source}/{code}` body `{office_id}` — 対応表の upsert
//! - `DELETE /api/tenko-book/office-sources/{source}/{code}` — 対応表の 1 行を消す (無くても 204)
//! - `POST /api/tenko-book/tenko-links` body `{work_date, unko_no, employee_id, kind, tenko_record_id, reason,
//!   previous_label, changed_by_name}` — 空欄の乗務前・乗務後に別の運行の点呼を手で借りる (1 行足すだけ。
//!   `tenko_record_id: null` は借りるのをやめる)。201 で足した行
//! - `GET /api/tenko-book/tenko-links?date=YYYY-MM-DD&unko_no=…&employee_id=…` — その行の履歴 (新しい順)
//!
//! 対応表と手で借りる点呼の書き込みは role が admin か manager のときだけ (それ以外 403)。読みは認可の内側の誰でも。
//! 応答とログには固定の語だけを出す (識別子・入力値・生のエラー文を出さない)。
//!
//! 新しい口は認可の内側 (`tenant_router`) に足す。

use std::sync::Arc;

use alc_core_wasm::{require_tenant_header, AuthUser};
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use axum::{middleware, Extension, Json, Router};
use chrono::NaiveDate;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::auth::require_auth_user;
use crate::book::{self, is_source, jst_day_range, Source};
use crate::ichiban::{self, IchibanApi};
use crate::pg::{NewTenkoLink, Store};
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
    pub log: LogSink,
}

/// 全体の router。health は認可の外、それ以外の `/api/…` は tenant ヘッダー → AuthUser の順で確かめる
pub fn app(state: BookState) -> Router {
    Router::new()
        .route(HEALTH_PATH, get(health))
        .nest("/api", tenant_router())
        .with_state(state)
}

/// 認可の内側。tenant の layer は nest の中の route に掛かる (当たらない path は layer を通らずに 404。データは返さない)
fn tenant_router() -> Router<BookState> {
    Router::new()
        .route("/tenko-book/me", get(me))
        .route("/tenko-book/book", get(get_book))
        .route("/tenko-book/vehicle-book", get(get_vehicle_book))
        .route("/tenko-book/office-sources", get(get_sources))
        .route(
            "/tenko-book/office-sources/{source}/{code}",
            put(put_source).delete(delete_source),
        )
        .route("/tenko-book/tenko-links", get(get_links).post(post_link))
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

/// 対応表・手で借りる点呼を書ける人 (role が admin か manager)
fn can_write(user: &AuthUser) -> bool {
    matches!(user.role.as_str(), "admin" | "manager")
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

async fn me(Extension(user): Extension<AuthUser>) -> Json<Value> {
    Json(json!({ "tenant_id": user.tenant_id, "email": user.email }))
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
    Json(vehicle_book::build(date, &db, ichiban.as_ref())).into_response()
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
    if !can_write(&user) {
        return error(StatusCode::FORBIDDEN, "forbidden");
    }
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
    if !can_write(&user) {
        return error(StatusCode::FORBIDDEN, "forbidden");
    }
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
    let reason = non_empty(&b.reason).ok_or("invalid_reason")?;
    let changed_by_name = non_empty(&b.changed_by_name).ok_or("invalid_changed_by_name")?;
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
    if !can_write(&user) {
        return error(StatusCode::FORBIDDEN, "forbidden");
    }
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
        Ok(Some(created_at)) => {
            let mut v = serde_json::to_value(&link).unwrap_or_default();
            v["created_at"] = json!(created_at);
            (StatusCode::CREATED, Json(v)).into_response()
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::book::DtakoOp;
    use crate::book::{DbBook, Employee, Office, TenkoRec};
    use crate::ichiban::tests::{fake, FakeIchiban};
    use crate::pg::{SourcesData, StoreError, TenkoLinkHistory, TenkoRecordRef};
    use crate::vehicle_book::{DbVehicleBook, DtakoVehicle};
    use axum::body::{to_bytes, Body};
    use axum::http::Request;
    use chrono::{DateTime, Utc};
    use futures_util::future::BoxFuture;
    use std::sync::Mutex;
    use tower::ServiceExt;

    const TENANT: &str = "11111111-1111-4111-8111-111111111111";
    const USER: &str = "22222222-2222-4222-8222-222222222222";
    const OFFICE: &str = "33333333-3333-4333-8333-333333333333";

    /// 偽物の DB。結果を差し、呼ばれた引数を記録する
    struct FakeStore {
        book: Result<DbBook, StoreError>,
        vehicle_book: Result<DbVehicleBook, StoreError>,
        sources: Result<SourcesData, StoreError>,
        put: Result<bool, StoreError>,
        delete: Result<(), StoreError>,
        tenko_record: Result<Option<TenkoRecordRef>, StoreError>,
        add_link: Result<Option<DateTime<Utc>>, StoreError>,
        links: Result<Vec<TenkoLinkHistory>, StoreError>,
        calls: Mutex<Vec<String>>,
    }

    impl FakeStore {
        fn ok() -> Self {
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
                }],
                employees: vec![Employee {
                    id: Uuid::from_u128(1),
                    name: "佐藤".into(),
                    driver_cd: Some("101".into()),
                    active: true,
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
                calls: Mutex::new(vec![]),
            }
        }

        fn failing() -> Self {
            Self {
                book: Err(StoreError),
                vehicle_book: Err(StoreError),
                sources: Err(StoreError),
                put: Err(StoreError),
                delete: Err(StoreError),
                tenko_record: Err(StoreError),
                add_link: Err(StoreError),
                links: Err(StoreError),
                calls: Mutex::new(vec![]),
            }
        }

        fn call(&self, s: String) {
            self.calls.lock().unwrap().push(s);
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
            let r = self.vehicle_book.clone();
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
    }

    struct Harness {
        store: Arc<FakeStore>,
        logs: Arc<Mutex<Vec<String>>>,
        state: BookState,
    }

    fn harness(store: FakeStore, ichiban: Option<FakeIchiban>) -> Harness {
        let store = Arc::new(store);
        let logs = Arc::new(Mutex::new(vec![]));
        let sink = logs.clone();
        let state = BookState {
            store: store.clone(),
            ichiban: ichiban.map(|i| Arc::new(i) as Arc<dyn IchibanApi>),
            log: Arc::new(move |m: &str| sink.lock().unwrap().push(m.to_owned())),
        };
        Harness { store, logs, state }
    }

    impl Harness {
        fn calls(&self) -> Vec<String> {
            self.store.calls.lock().unwrap().clone()
        }

        fn logs(&self) -> Vec<String> {
            self.logs.lock().unwrap().clone()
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

    #[tokio::test]
    async fn me_returns_tenant_and_email() {
        let (status, body) = ok_harness()
            .call("GET", "/api/tenko-book/me", &user_headers(), None)
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({ "tenant_id": TENANT, "email": "a@example.com" })
        );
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
        assert!(h.logs().is_empty());

        // 一番星に届かない → 200 のまま ok: false、ログは固定の語だけ
        let h = harness(FakeStore::ok(), Some(FakeIchiban(vec![])));
        let (status, body) = h.call("GET", path, &user_headers(), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["ichiban"], json!({ "ok": false, "truncated": false }));
        assert_eq!(
            body["offices"][0]["vehicles"][0]["crews"][0]["trips"],
            json!([])
        );
        assert_eq!(h.logs(), ["vehicle-book: ichiban unavailable"]);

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
                user_headers(),
                "/api/tenko-book/office-sources/dtako_office/1",
                &good,
                StatusCode::FORBIDDEN,
                "forbidden",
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

        let (status, body) = h.call("DELETE", path, &user_headers(), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body, json!({ "error": "forbidden" }));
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
                user_headers(),
                link_body(json!({})),
                StatusCode::FORBIDDEN,
                "forbidden",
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
                link_body(json!({ "reason": "" })),
                StatusCode::BAD_REQUEST,
                "invalid_reason",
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
}

//! 一番星 Worker (Service Binding `ICHIBAN_DB`、認可なし・binding 専用) への口の抽象と、応答の解釈。
//! 下敷きは ohishi-exp/rust-leave-worker の `crates/leave/src/ichiban.rs`。
//!
//! Worker での実装 (binding の `fetch` とタイムアウト) は直下の `src/bindings.rs`。テストは偽物を差す。
//! 呼ぶ口は 3 本 (応答の形は rust-ichibanboshi の `workers/ichiban/logic` に合わせる。どれも `{"source_table", "data": [...]}`):
//! - [`vehicle_daily_path`] — 運転日報明細 (`driver_code`・`vehicle_number` (車輌C)・`customer_name`・`origin`・`dest`・
//!   `sale_date` (売上年月日 = 積んだ日)・`delivery_date` (納入年月日 = 卸日、null あり))。絞り込み無しは 1 日分だけ許される。
//!   その日の分に加えて前の [`CARRIED_DAYS`] 日を 1 日ずつ (同時に) 引き、その日以後に降ろす行を走行中・降しにする
//! - [`EMPLOYEES_PATH`] — 社員C → 部門C (`employee_code`・`dept_code`)
//! - [`DEPARTMENTS_PATH`] — 部門C → 部門名 (`department_code`・`department_name`)
//!
//! 届かない (binding が無い・呼び出しの失敗・タイムアウト・200 以外・形が違う) ときは `None` にし、
//! 呼び手は一番星なしで組み立てる (500 にしない)。

use std::collections::HashMap;

use chrono::{Days, NaiveDate};
use futures_util::future::BoxFuture;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::Value;

use crate::book::{Ichiban, IchibanTrip, TripKind};

pub const DEPARTMENTS_PATH: &str = "/api/sales/departments";
pub const EMPLOYEES_PATH: &str = "/api/leave/employees";
/// 運転日報明細の 1 回の上限。返った件数がこれと同じなら取りこぼしがありうる (`truncated`)
pub const VEHICLE_DAILY_LIMIT: usize = 5000;

/// 前の何日に積んだ明細まで見るか (何日もかかる運行の途中の日・降ろした日を出すため)
pub const CARRIED_DAYS: u64 = 7;

/// 一番星 Worker の応答 (状態コードと本文のバイト列)
#[derive(Debug, Clone, PartialEq)]
pub struct IchibanResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

/// 呼び出しそのものの失敗 (binding の例外・タイムアウトなど)。中身は持たない (ログに識別子を出さない)
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IchibanError;

/// `GET <path>` を 1 回打つ。`Send` な future を返す (axum の state と handler が要求する)
pub trait IchibanApi: Send + Sync {
    fn get<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<IchibanResponse, IchibanError>>;
}

/// その日 1 日分の運転日報明細 (`to` は翌日。半開区間)
pub fn vehicle_daily_path(date: NaiveDate) -> String {
    let to = date + Days::new(1);
    format!("/api/sales/vehicle-daily?from={date}&to={to}&limit={VEHICLE_DAILY_LIMIT}")
}

#[derive(Deserialize)]
struct Envelope<T> {
    data: Vec<T>,
}

/// 文字列でも数でも文字列で受ける (コードが数値で来ても文字列で比べる)。null・欠けは空
fn code<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(match Option::<Value>::deserialize(d)? {
        Some(Value::String(s)) => s.trim().to_owned(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    })
}

#[derive(Deserialize)]
struct TripRow {
    #[serde(default, deserialize_with = "code")]
    driver_code: String,
    #[serde(default, deserialize_with = "code")]
    vehicle_number: String,
    #[serde(default)]
    customer_name: String,
    #[serde(default)]
    origin: String,
    #[serde(default)]
    dest: String,
    /// 売上年月日 (積んだ日、`yyyy-mm-dd`)
    #[serde(default)]
    sale_date: Option<String>,
    /// 納入年月日 (卸日、`yyyy-mm-dd`)
    #[serde(default)]
    delivery_date: Option<String>,
}

/// `yyyy-mm-dd` (頭の 10 文字) を日付に。読めなければ `None`
fn ymd(s: Option<&str>) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(s?.get(..10)?, "%Y-%m-%d").ok()
}

impl TripRow {
    /// `date` の点呼簿での種類。その日の分の行は積み。前の日の分の行は、その日に降ろせば降し・その日より後に降ろせば走行中、
    /// それ以外 (その日より前に降ろした・卸日が無い/読めない・積んだ日がその日以後) は `None` (捨てる)
    fn carried_kind(&self, date: NaiveDate) -> Option<TripKind> {
        if ymd(self.sale_date.as_deref()).is_some_and(|s| s >= date) {
            return None;
        }
        let delivered = ymd(self.delivery_date.as_deref())?;
        match delivered.cmp(&date) {
            std::cmp::Ordering::Less => None,
            std::cmp::Ordering::Equal => Some(TripKind::Unload),
            std::cmp::Ordering::Greater => Some(TripKind::Transit),
        }
    }

    fn into_trip(self, kind: TripKind) -> IchibanTrip {
        IchibanTrip {
            driver_code: self.driver_code,
            vehicle_code: self.vehicle_number,
            customer_name: self.customer_name,
            origin: self.origin,
            dest: self.dest,
            kind,
        }
    }
}

#[derive(Deserialize)]
struct EmployeeRow {
    #[serde(default, deserialize_with = "code")]
    employee_code: String,
    #[serde(default, deserialize_with = "code")]
    dept_code: String,
}

#[derive(Deserialize)]
struct DepartmentRow {
    #[serde(default, deserialize_with = "code")]
    department_code: String,
    #[serde(default)]
    department_name: String,
}

/// 1 本打って `data` を読む。届かない・200 以外・形が違うは `None`
async fn fetch<T: DeserializeOwned>(api: &dyn IchibanApi, path: &str) -> Option<Vec<T>> {
    let resp = api.get(path).await.ok()?;
    if resp.status != 200 {
        return None;
    }
    let env: Envelope<T> = serde_json::from_slice(&resp.body).ok()?;
    Some(env.data)
}

/// 部門の一覧 (コードと名前。コードが空の行は捨てる)。届かなければ `None`
pub async fn departments(api: Option<&dyn IchibanApi>) -> Option<Vec<(String, String)>> {
    let rows: Vec<DepartmentRow> = fetch(api?, DEPARTMENTS_PATH).await?;
    Some(
        rows.into_iter()
            .filter(|r| !r.department_code.is_empty())
            .map(|r| (r.department_code, r.department_name))
            .collect(),
    )
}

/// 点呼簿に要る 3 本 (運転日報明細・社員・部門) と、前の [`CARRIED_DAYS`] 日の運転日報明細 (1 日ずつ、全部同時に引く)。
/// その日の 3 本が届いたときだけ `Some`。前の日の分は届かなかった日だけ無しで続ける
pub async fn load(api: Option<&dyn IchibanApi>, date: NaiveDate) -> Option<Ichiban> {
    let api = api?;
    let trips_path = vehicle_daily_path(date);
    let carried_paths: Vec<String> = (1..=CARRIED_DAYS)
        .map(|n| vehicle_daily_path(date - Days::new(n)))
        .collect();
    let ((trips, employees, depts), carried) = futures_util::future::join(
        futures_util::future::join3(
            fetch::<TripRow>(api, &trips_path),
            fetch::<EmployeeRow>(api, EMPLOYEES_PATH),
            departments(Some(api)),
        ),
        futures_util::future::join_all(carried_paths.iter().map(|p| fetch::<TripRow>(api, p))),
    )
    .await;
    let (trips, employees, depts) = (trips?, employees?, depts?);
    let carried: Vec<Vec<TripRow>> = carried.into_iter().flatten().collect();
    let truncated = std::iter::once(&trips)
        .chain(&carried)
        .any(|t| t.len() >= VEHICLE_DAILY_LIMIT);
    let loaded = trips.into_iter().map(|t| (TripKind::Load, t));
    let carried = carried
        .into_iter()
        .flatten()
        .filter_map(|t| Some((t.carried_kind(date)?, t)));
    Some(Ichiban {
        truncated,
        trips: loaded
            .chain(carried)
            .filter(|(_, t)| !t.driver_code.is_empty())
            .map(|(kind, t)| t.into_trip(kind))
            .collect(),
        employee_depts: employees
            .into_iter()
            .filter(|e| !e.employee_code.is_empty() && !e.dept_code.is_empty())
            .map(|e| (e.employee_code, e.dept_code))
            .collect::<HashMap<_, _>>(),
        dept_names: depts.into_iter().collect(),
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    /// 偽物の一番星。path の頭で応答を引く (無い path は呼び出しの失敗)
    pub(crate) struct FakeIchiban(pub Vec<(&'static str, Result<IchibanResponse, IchibanError>)>);

    impl IchibanApi for FakeIchiban {
        fn get<'a>(
            &'a self,
            path: &'a str,
        ) -> BoxFuture<'a, Result<IchibanResponse, IchibanError>> {
            let found = self
                .0
                .iter()
                .find(|(p, _)| path.starts_with(p))
                .map(|(_, r)| r.clone())
                .unwrap_or(Err(IchibanError));
            Box::pin(async move { found })
        }
    }

    pub(crate) fn ok(v: Value) -> Result<IchibanResponse, IchibanError> {
        Ok(IchibanResponse {
            status: 200,
            body: serde_json::to_vec(&v).unwrap(),
        })
    }

    pub(crate) fn departments_body() -> Value {
        json!({ "source_table": "部門ﾏｽﾀ", "data": [
            { "department_code": "10", "department_name": "第一部" },
            { "department_code": 20, "department_name": "第二部" },
            { "department_code": null, "department_name": "空" },
        ]})
    }

    pub(crate) fn fake() -> FakeIchiban {
        FakeIchiban(vec![
            (
                "/api/sales/vehicle-daily?from=2026-12-07&to=2026-12-08&limit=5000",
                ok(json!({ "source_table": "運転日報明細", "data": [
                    { "driver_code": "101", "vehicle_number": "0040", "customer_name": "得意先甲", "origin": "釧路", "dest": "帯広", "amount": 1 },
                    { "driver_code": 102, "customer_name": "得意先乙" },
                    { "driver_code": "", "customer_name": "運転手なし" },
                ]})),
            ),
            (
                EMPLOYEES_PATH,
                ok(json!({ "data": [
                    { "employee_code": "101", "dept_code": "10" },
                    { "employee_code": 102, "dept_code": 20 },
                    { "employee_code": "103", "dept_code": "" },
                    { "employee_code": "", "dept_code": "10" },
                ]})),
            ),
            (DEPARTMENTS_PATH, ok(departments_body())),
        ])
    }

    fn day() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 7).unwrap()
    }

    #[tokio::test]
    async fn loads_three_endpoints() {
        let api = fake();
        let got = load(Some(&api), day()).await.unwrap();
        assert_eq!(
            got.trips,
            vec![
                IchibanTrip {
                    driver_code: "101".into(),
                    vehicle_code: "0040".into(),
                    customer_name: "得意先甲".into(),
                    origin: "釧路".into(),
                    dest: "帯広".into(),
                    kind: TripKind::Load,
                },
                IchibanTrip {
                    driver_code: "102".into(),
                    vehicle_code: String::new(),
                    customer_name: "得意先乙".into(),
                    origin: String::new(),
                    dest: String::new(),
                    kind: TripKind::Load,
                },
            ]
        );
        assert_eq!(got.employee_depts.len(), 2);
        assert_eq!(got.employee_depts["102"], "20");
        assert_eq!(got.dept_names.len(), 2);
        assert_eq!(got.dept_names["20"], "第二部");
        assert!(!got.truncated);
        assert_eq!(
            departments(Some(&api)).await.unwrap(),
            vec![
                ("10".into(), "第一部".into()),
                ("20".into(), "第二部".into())
            ]
        );
    }

    #[tokio::test]
    async fn full_page_is_truncated() {
        let rows: Vec<Value> = (0..VEHICLE_DAILY_LIMIT)
            .map(|_| json!({ "driver_code": "101" }))
            .collect();
        let mut api = fake();
        api.0[0].1 = ok(json!({ "data": rows }));
        assert!(load(Some(&api), day()).await.unwrap().truncated);
    }

    /// その日の運転日報明細の path の頭 (偽物は頭で引く)
    const D09: &str = "/api/sales/vehicle-daily?from=2026-12-09&";
    const D08: &str = "/api/sales/vehicle-daily?from=2026-12-08&";
    const D07: &str = "/api/sales/vehicle-daily?from=2026-12-07&";
    const D06: &str = "/api/sales/vehicle-daily?from=2026-12-06&";
    const D02: &str = "/api/sales/vehicle-daily?from=2026-12-02&";
    const D01: &str = "/api/sales/vehicle-daily?from=2026-12-01&";

    /// 7 日に積み 9 日に降ろす明細: 8 日は走行中・9 日は降し。前の 7 日を 1 日ずつ引き、その日より前に降ろした・卸日の無い行は捨てる
    #[tokio::test]
    async fn carried_trips_from_previous_days() {
        let api = FakeIchiban(vec![
            (
                D09,
                ok(json!({ "data": [
                    { "driver_code": "101", "vehicle_number": "40", "origin": "甲", "dest": "乙", "sale_date": "2026-12-09", "delivery_date": "2026-12-09" },
                ]})),
            ),
            (
                D08,
                ok(json!({ "data": [
                    // 前の日に積み、その日 (9 日) より前に降ろした
                    { "driver_code": "101", "dest": "早", "sale_date": "2026-12-08", "delivery_date": "2026-12-08" },
                    // 卸日が無い・読めない
                    { "driver_code": "101", "dest": "無", "sale_date": "2026-12-08", "delivery_date": null },
                    { "driver_code": "101", "dest": "壊", "sale_date": "2026-12-08", "delivery_date": "12/10" },
                    // 運転手C が空
                    { "driver_code": "", "dest": "空", "sale_date": "2026-12-08", "delivery_date": "2026-12-10" },
                ]})),
            ),
            (
                D07,
                ok(json!({ "data": [
                    { "driver_code": "101", "vehicle_number": "40", "customer_name": "得意先甲", "origin": "札幌", "dest": "福岡",
                      "sale_date": "2026-12-07", "delivery_date": "2026-12-09" },
                    // 時刻の付いた卸日も頭の 10 文字で読む
                    { "driver_code": 102, "dest": "大阪", "sale_date": "2026-12-07", "delivery_date": "2026-12-10 00:00:00" },
                ]})),
            ),
            // 6 日の分は届かない (その日の分は無しで続ける)
            (D06, Err(IchibanError)),
            (
                D02,
                ok(json!({ "data": [
                    // 積んだ日がその日以後の行は前の日の分として扱わない
                    { "driver_code": "101", "dest": "後", "sale_date": "2026-12-09", "delivery_date": "2026-12-09" },
                    // 積んだ日が無くても卸日で決める
                    { "driver_code": "103", "dest": "那覇", "delivery_date": "2026-12-09" },
                ]})),
            ),
            // 8 日前 (12/01) は引かない
            (
                D01,
                ok(json!({ "data": [
                    { "driver_code": "101", "dest": "古", "sale_date": "2026-12-01", "delivery_date": "2026-12-09" },
                ]})),
            ),
            (EMPLOYEES_PATH, ok(json!({ "data": [] }))),
            (DEPARTMENTS_PATH, ok(departments_body())),
        ]);
        let got = load(Some(&api), NaiveDate::from_ymd_opt(2026, 12, 9).unwrap())
            .await
            .unwrap();
        let kinds: Vec<_> = got
            .trips
            .iter()
            .map(|t| (t.driver_code.as_str(), t.dest.as_str(), t.kind))
            .collect();
        assert_eq!(
            kinds,
            [
                ("101", "乙", TripKind::Load),
                ("101", "福岡", TripKind::Unload),
                ("102", "大阪", TripKind::Transit),
                ("103", "那覇", TripKind::Unload),
            ]
        );
        assert_eq!(got.trips[1].customer_name, "得意先甲");
        assert_eq!(got.trips[1].origin, "札幌");
        assert_eq!(got.trips[1].vehicle_code, "40");
        assert!(!got.truncated);

        // 同じ明細を 8 日に見ると走行中
        let got = load(Some(&api), NaiveDate::from_ymd_opt(2026, 12, 8).unwrap())
            .await
            .unwrap();
        assert!(got
            .trips
            .iter()
            .any(|t| t.dest == "福岡" && t.kind == TripKind::Transit));
    }

    /// 前の日の分が上限ちょうどでも truncated。前の日の分が全部届かなくても、その日の分があれば Some
    #[tokio::test]
    async fn carried_full_page_is_truncated() {
        let rows: Vec<Value> = (0..VEHICLE_DAILY_LIMIT)
            .map(|_| json!({ "driver_code": "101" }))
            .collect();
        let mut api = fake();
        api.0.insert(0, (D06, ok(json!({ "data": rows }))));
        let got = load(Some(&api), day()).await.unwrap();
        assert!(got.truncated);
        // 卸日の無い前の日の行は捨てる
        assert_eq!(got.trips.len(), 2);
    }

    #[tokio::test]
    async fn any_failure_is_none() {
        assert_eq!(load(None, day()).await, None);
        assert_eq!(departments(None).await, None);
        for i in 0..3 {
            for bad in [
                Err(IchibanError),
                Ok(IchibanResponse {
                    status: 500,
                    body: b"{\"data\":[]}".to_vec(),
                }),
                Ok(IchibanResponse {
                    status: 200,
                    body: b"not json".to_vec(),
                }),
                ok(json!({ "source_table": "x" })),
            ] {
                let mut api = fake();
                api.0[i].1 = bad;
                assert_eq!(load(Some(&api), day()).await, None, "{i}");
            }
        }
        // 当たらない path は呼び出しの失敗
        assert_eq!(departments(Some(&FakeIchiban(vec![]))).await, None);
    }
}

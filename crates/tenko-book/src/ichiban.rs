//! 一番星 Worker (Service Binding `ICHIBAN_DB`、認可なし・binding 専用) への口の抽象と、応答の解釈。
//! 下敷きは ohishi-exp/rust-leave-worker の `crates/leave/src/ichiban.rs`。
//!
//! Worker での実装 (binding の `fetch` とタイムアウト) は直下の `src/bindings.rs`。テストは偽物を差す。
//! 呼ぶ口は 3 本 (応答の形は rust-ichibanboshi の `workers/ichiban/logic` に合わせる。どれも `{"source_table", "data": [...]}`):
//! - [`vehicle_daily_path`] — 運転日報明細 (`driver_code`・`vehicle_number` (車輌C)・`customer_name`・`origin`・`dest`)。絞り込み無しは 1 日分だけ許される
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

use crate::book::{Ichiban, IchibanTrip};

pub const DEPARTMENTS_PATH: &str = "/api/sales/departments";
pub const EMPLOYEES_PATH: &str = "/api/leave/employees";
/// 運転日報明細の 1 回の上限。返った件数がこれと同じなら取りこぼしがありうる (`truncated`)
pub const VEHICLE_DAILY_LIMIT: usize = 5000;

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

/// 点呼簿に要る 3 本 (運転日報明細・社員・部門)。3 本とも届いたときだけ `Some`
pub async fn load(api: Option<&dyn IchibanApi>, date: NaiveDate) -> Option<Ichiban> {
    let api = api?;
    let trips_path = vehicle_daily_path(date);
    let (trips, employees, depts) = futures_util::future::join3(
        fetch::<TripRow>(api, &trips_path),
        fetch::<EmployeeRow>(api, EMPLOYEES_PATH),
        departments(Some(api)),
    )
    .await;
    let (trips, employees, depts) = (trips?, employees?, depts?);
    Some(Ichiban {
        truncated: trips.len() >= VEHICLE_DAILY_LIMIT,
        trips: trips
            .into_iter()
            .filter(|t| !t.driver_code.is_empty())
            .map(|t| IchibanTrip {
                driver_code: t.driver_code,
                vehicle_code: t.vehicle_number,
                customer_name: t.customer_name,
                origin: t.origin,
                dest: t.dest,
            })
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
                },
                IchibanTrip {
                    driver_code: "102".into(),
                    vehicle_code: String::new(),
                    customer_name: "得意先乙".into(),
                    origin: String::new(),
                    dest: String::new(),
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

//! 車両の点呼簿の組み立て (純関数。DB にも binding にも触らない)。`GET /api/tenko-book/vehicle-book` の応答を作る。
//!
//! `/book` (1 行 = 乗務員) と違い、1 行 = 車両で、運行の無い車両も並べる。行 (乗務員) の中身は `/book` と同じ部品で作る
//! ([`crate::book::make_row`]。点呼は乗務前が出庫以前で最も遅い・乗務後が帰庫以後で最も早い (残りは `others`。出庫・帰庫はその車両の運行のもの)、出庫は最も早い・帰庫は最も遅い)。
//!
//! - 載せる車両: date までの 90 日以内に運行がある車両 ([`DtakoVehicle`]。SQL で絞る)。営業所は**直近の運行の営業所**
//!   (`office_cd`) を対応表 (`dtako_office`) で点呼の営業所に変換したもの。対応表に無い車両はどこにも載せず、
//!   件数だけ `unplaced_vehicle_count` に出す
//! - その日の運行を車両ごとに集め、乗務員 (`driver_id`) ごとに 1 行にする。点呼は乗務員で結ぶ
//! - 一番星の運転日報明細は **車輌C ([`ichiban_vehicle_code`]) と運転手C (= driver_cd) の両方**で行に結ぶ。
//!   運転手C がその車両の乗務員に居ない明細は捨てる
//! - 所属未確定: その日に点呼の記録・一番星の明細・デジタコの運行のどれかがある乗務員のうち、どの車両の乗務員にも
//!   入らなかった人。運行が無い → `no_vehicle`、運行はあるが車両が営業所に載らない (車両の無い運行も) → `vehicle_unmapped`

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use uuid::Uuid;

use crate::book::{
    by_name, dtako_affiliations, ichiban_affiliation, make_row, mapping, sorted_offices, to_trip,
    ByEmployee, DbBook, DtakoOp, Ichiban, IchibanStatus, Row, Trip, Unassigned,
    SOURCE_DTAKO_OFFICE,
};

/// 載せる車両 1 台 (dtako_vehicles と、直近の運行の営業所の dtako_offices.office_cd)
#[derive(Debug, Clone, PartialEq)]
pub struct DtakoVehicle {
    pub id: Uuid,
    pub vehicle_cd: String,
    pub vehicle_name: String,
    /// 直近の運行の営業所 (運行に営業所が無ければ `None`)
    pub office_cd: Option<String>,
}

/// DB から読んだ、車両の点呼簿の材料 (`/book` の材料 + 車両)
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DbVehicleBook {
    pub book: DbBook,
    pub vehicles: Vec<DtakoVehicle>,
}

/// 一番星の車輌C の形にする: 前後の空白と先頭の 0 を除いて 4 桁にゼロ埋め (全部 0 なら "0000")。
/// nuxt-dtako-admin の `app/utils/allowance-ichiban.ts` と同じ規則
pub fn ichiban_vehicle_code(cd: &str) -> String {
    format!("{:0>4}", cd.trim().trim_start_matches('0'))
}

/// 運行 1 件の時刻 (デジタコの値をそのまま。画面で出庫・帰庫を選ぶ材料)
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Operation {
    pub unko_no: String,
    pub garage_out_at: Option<DateTime<Utc>>,
    pub garage_in_at: Option<DateTime<Utc>>,
    pub departure_at: Option<DateTime<Utc>>,
    pub return_at: Option<DateTime<Utc>>,
}

/// 車両の乗務員 1 人の行: `/book` と同じ [`Row`] (出庫・帰庫は最も早い・最も遅いものを既定値として) に、
/// その日のその車両の運行を出庫の早い順 (出庫が無ければ出発。どちらも無ければ最後、同じなら運行NO 順) に並べたもの
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CrewRow {
    #[serde(flatten)]
    pub row: Row,
    pub operations: Vec<Operation>,
}

fn operations(ops: &[&DtakoOp]) -> Vec<Operation> {
    let mut ops = ops.to_vec();
    ops.sort_by(|a, b| {
        let key = |o: &DtakoOp| {
            let out = o.garage_out_at.or(o.departure_at);
            (out.is_none(), out)
        };
        key(a).cmp(&key(b)).then(a.unko_no.cmp(&b.unko_no))
    });
    ops.into_iter()
        .map(|o| Operation {
            unko_no: o.unko_no.clone(),
            garage_out_at: o.garage_out_at,
            garage_in_at: o.garage_in_at,
            departure_at: o.departure_at,
            return_at: o.return_at,
        })
        .collect()
}

/// 車両 1 台の行
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct VehicleRow {
    pub vehicle_cd: String,
    pub vehicle_name: String,
    /// その日に運行がある
    pub operated: bool,
    /// その日にこの車両を運行した乗務員 (名前順)
    pub crews: Vec<CrewRow>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OfficeVehicles {
    pub office_id: Uuid,
    pub office_name: String,
    pub company_name: Option<String>,
    /// vehicle_cd 順
    pub vehicles: Vec<VehicleRow>,
}

/// 車両の点呼簿で所属未確定の理由
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VehicleReason {
    /// その日のデジタコの運行が無い
    NoVehicle,
    /// 運行はあるが、車両が営業所に載らなかった (直近の運行の営業所が対応表に無い・運行に車両が無い)
    VehicleUnmapped,
}

/// `GET /api/tenko-book/vehicle-book` の応答
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct VehicleBook {
    pub date: NaiveDate,
    pub offices: Vec<OfficeVehicles>,
    pub unassigned: Vec<Unassigned<VehicleReason>>,
    /// 直近の運行の営業所が対応表に無いため、どの営業所にも載せなかった車両の数
    pub unplaced_vehicle_count: usize,
    pub ichiban: IchibanStatus,
}

/// 車両の点呼簿を組み立てる
pub fn build(date: NaiveDate, db: &DbVehicleBook, ichiban: Option<&Ichiban>) -> VehicleBook {
    let ByEmployee {
        employees,
        by_driver_cd,
        records,
        ops,
    } = ByEmployee::new(&db.book);
    let mapping = mapping(&db.book.sources);

    // 車両を営業所に載せる (直近の運行の営業所 → 対応表)
    let mut by_office: HashMap<Uuid, Vec<&_>> = HashMap::new();
    let mut unplaced_vehicle_count = 0;
    for v in &db.vehicles {
        match v
            .office_cd
            .as_deref()
            .and_then(|cd| mapping.get(&(SOURCE_DTAKO_OFFICE, cd)))
        {
            Some(office) => by_office.entry(*office).or_default().push(v),
            None => unplaced_vehicle_count += 1,
        }
    }

    // その日の運行を車両ごと・乗務員ごとに (employees に居ない乗務員の運行は ByEmployee が捨てている)
    let mut vehicle_ops: HashMap<Uuid, BTreeMap<Uuid, Vec<&DtakoOp>>> = HashMap::new();
    for o in ops.values().flatten() {
        if let Some(vid) = o.vehicle_id {
            vehicle_ops
                .entry(vid)
                .or_default()
                .entry(o.driver_id)
                .or_default()
                .push(o);
        }
    }
    // 一番星の明細を (車輌C, 運転手C) ごとに
    let mut trips: HashMap<(String, &str), Vec<Trip>> = HashMap::new();
    for t in ichiban.map(|i| i.trips.as_slice()).unwrap_or_default() {
        trips
            .entry((ichiban_vehicle_code(&t.vehicle_code), t.driver_code.trim()))
            .or_default()
            .push(to_trip(t));
    }

    let mut crewed: HashSet<Uuid> = HashSet::new();
    let offices = sorted_offices(&db.book.offices)
        .into_iter()
        .map(|o| {
            let mut vehicles = by_office.remove(&o.id).unwrap_or_default();
            vehicles.sort_by(|a, b| (&a.vehicle_cd, a.id).cmp(&(&b.vehicle_cd, b.id)));
            let vehicles = vehicles
                .into_iter()
                .map(|v| {
                    let drivers = vehicle_ops.remove(&v.id).unwrap_or_default();
                    let code = ichiban_vehicle_code(&v.vehicle_cd);
                    let mut crews: Vec<CrewRow> = drivers
                        .iter()
                        .map(|(driver_id, my_ops)| {
                            crewed.insert(*driver_id);
                            let e = employees[driver_id];
                            let my_trips = e
                                .driver_cd
                                .as_deref()
                                .and_then(|cd| trips.get(&(code.clone(), cd.trim())))
                                .cloned()
                                .unwrap_or_default();
                            let recs = records.get(driver_id).cloned().unwrap_or_default();
                            CrewRow {
                                row: make_row(e, &recs, my_ops, my_trips),
                                operations: operations(my_ops),
                            }
                        })
                        .collect();
                    crews.sort_by(|a, b| by_name(&a.row, &b.row));
                    VehicleRow {
                        vehicle_cd: v.vehicle_cd.clone(),
                        vehicle_name: v.vehicle_name.clone(),
                        operated: !drivers.is_empty(),
                        crews,
                    }
                })
                .collect();
            OfficeVehicles {
                office_id: o.id,
                office_name: o.name.clone(),
                company_name: o.company_name.clone(),
                vehicles,
            }
        })
        .collect();

    // 所属未確定: 点呼・デジタコ・一番星のどれかがあって、どの車両にも入らなかった人
    let mut driver_trips: HashMap<Uuid, Vec<Trip>> = HashMap::new();
    for t in ichiban.map(|i| i.trips.as_slice()).unwrap_or_default() {
        // employees に居ない driver_code は捨てる
        if let Some(e) = by_driver_cd.get(t.driver_code.trim()) {
            driver_trips.entry(e.id).or_default().push(to_trip(t));
        }
    }
    let members: BTreeSet<Uuid> = records
        .keys()
        .chain(ops.keys())
        .chain(driver_trips.keys())
        .filter(|id| !crewed.contains(id))
        .copied()
        .collect();
    let mut unassigned: Vec<Unassigned<VehicleReason>> = members
        .into_iter()
        .map(|id| {
            let e = employees[&id];
            let recs = records.get(&id).cloned().unwrap_or_default();
            let my_ops = ops.get(&id).cloned().unwrap_or_default();
            let (_, dtako_office) = dtako_affiliations(&my_ops);
            Unassigned {
                row: make_row(
                    e,
                    &recs,
                    &my_ops,
                    driver_trips.remove(&id).unwrap_or_default(),
                ),
                ichiban_dept: ichiban_affiliation(e, ichiban),
                dtako_office,
                reason: if my_ops.is_empty() {
                    VehicleReason::NoVehicle
                } else {
                    VehicleReason::VehicleUnmapped
                },
            }
        })
        .collect();
    unassigned.sort_by(|a, b| by_name(&a.row, &b.row));

    VehicleBook {
        date,
        offices,
        unassigned,
        unplaced_vehicle_count,
        ichiban: IchibanStatus::of(ichiban),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::book::{Employee, IchibanTrip, Office, Source, TenkoRec, SOURCE_ICHIBAN_DEPT};
    use serde_json::{json, Value};

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn day() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 8).unwrap()
    }

    fn emp(n: u128, name: &str, cd: Option<&str>) -> Employee {
        Employee {
            id: id(n),
            name: name.into(),
            driver_cd: cd.map(Into::into),
            active: true,
        }
    }

    fn rec(n: u128, ty: &str, t: &str) -> TenkoRec {
        TenkoRec {
            employee_id: id(n),
            tenko_type: ty.into(),
            recorded_at: at(t),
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
        }
    }

    fn op(driver: u128, vehicle: Option<u128>, office: Option<&str>, out: Option<&str>) -> DtakoOp {
        DtakoOp {
            driver_id: id(driver),
            unko_no: format!("U{driver}-{}", out.unwrap_or("")),
            vehicle_id: vehicle.map(id),
            office_cd: office.map(Into::into),
            office_name: office.map(|o| format!("営業所{o}")),
            departure_at: None,
            return_at: None,
            garage_out_at: out.map(at),
            garage_in_at: None,
        }
    }

    fn vehicle(n: u128, cd: &str, office: Option<&str>) -> DtakoVehicle {
        DtakoVehicle {
            id: id(n),
            vehicle_cd: cd.into(),
            vehicle_name: format!("車{cd}"),
            office_cd: office.map(Into::into),
        }
    }

    fn office(n: u128, name: &str) -> Office {
        Office {
            id: id(n),
            name: name.into(),
            company_name: Some("甲社".into()),
        }
    }

    fn src(source: &str, code: &str, office: u128) -> Source {
        Source {
            source: source.into(),
            code: code.into(),
            office_id: id(office),
        }
    }

    fn trip(driver: &str, vehicle: &str, customer: &str) -> IchibanTrip {
        IchibanTrip {
            driver_code: driver.into(),
            vehicle_code: vehicle.into(),
            customer_name: customer.into(),
            origin: "釧路".into(),
            dest: "帯広".into(),
        }
    }

    /// 営業所 A (900)・B (901、車両なし)。対応表: デジタコ 1→A (2 は対応表に無い)、部門 10→A
    /// 車両: 501 "040" (A)・502 "0012" (A)・503 "7" (A、運行なし)・504 "9" (営業所 2 → 載らない)・505 "8" (営業所なし → 載らない)
    fn db() -> DbVehicleBook {
        DbVehicleBook {
            book: DbBook {
                records: vec![
                    rec(1, "pre_operation", "2026-12-07T21:00:00Z"),
                    rec(1, "post_operation", "2026-12-08T09:00:00Z"),
                    // 4: 点呼だけ (運行なし → no_vehicle)
                    rec(4, "normal", "2026-12-08T01:00:00Z"),
                    // employees に居ない人は捨てる
                    rec(99, "pre_operation", "2026-12-08T01:00:00Z"),
                ],
                operations: vec![
                    // 車 501 に 1 と 2 (2 は運行 2 件。出庫は早い方)。1 は車 502 にも乗る
                    op(1, Some(501), Some("1"), Some("2026-12-07T22:00:00Z")),
                    op(2, Some(501), Some("1"), Some("2026-12-07T23:00:00Z")),
                    op(2, Some(501), Some("1"), Some("2026-12-07T22:30:00Z")),
                    op(1, Some(502), Some("1"), None),
                    // 3: 載らない車 504 だけ → vehicle_unmapped
                    op(3, Some(504), Some("2"), None),
                    // 6: 車両の無い運行だけ → vehicle_unmapped (営業所も無い)
                    op(6, None, None, None),
                    // employees に居ない運転者の運行は捨てる (車 502 の乗務員にならない)
                    op(98, Some(502), Some("1"), None),
                ],
                employees: vec![
                    emp(1, "佐藤", Some("101")),
                    emp(2, "鈴木", Some("102")),
                    emp(3, "高橋", Some("103")),
                    emp(4, "田中", Some("104")),
                    emp(5, "伊藤", Some("105")),
                    emp(6, "渡辺", None),
                ],
                offices: vec![office(901, "B"), office(900, "A")],
                sources: vec![
                    src(SOURCE_DTAKO_OFFICE, "1", 900),
                    src(SOURCE_ICHIBAN_DEPT, "10", 900),
                ],
            },
            vehicles: vec![
                vehicle(503, "7", Some("1")),
                vehicle(501, "040", Some("1")),
                vehicle(504, "9", Some("2")),
                vehicle(502, "0012", Some("1")),
                vehicle(505, "8", None),
            ],
        }
    }

    fn ichiban() -> Ichiban {
        Ichiban {
            trips: vec![
                // 車輌C 0040 = 車 "040"。1 に 2 件、2 に 1 件
                trip("101", "0040", "得意先甲"),
                trip(" 101 ", "40", "得意先乙"),
                trip("102", "0040", "得意先丙"),
                // 1 は車 0012 の明細も (車 502 の行に)
                trip("101", "0012", "得意先丁"),
                // 運転手C が車 0040 の乗務員に居ない (3 は別の車) → 車の行からは捨てる。3 の未確定の行には付く
                trip("103", "0040", "得意先戊"),
                // 5: 一番星だけ (運行なし → no_vehicle)
                trip("105", "0099", "得意先己"),
                // employees に居ない運転手C は捨てる
                trip("555", "0040", "得意先庚"),
            ],
            employee_depts: [("101", "10"), ("105", "20")]
                .into_iter()
                .map(|(a, b)| (a.to_owned(), b.to_owned()))
                .collect(),
            dept_names: [("10", "第一部")]
                .into_iter()
                .map(|(a, b)| (a.to_owned(), b.to_owned()))
                .collect(),
            truncated: false,
        }
    }

    fn customers(row: &Row) -> Vec<&str> {
        row.trips.iter().map(|t| t.customer_name.as_str()).collect()
    }

    #[test]
    fn vehicle_code_is_four_digits_without_leading_zeros() {
        assert_eq!(ichiban_vehicle_code("40"), "0040");
        assert_eq!(ichiban_vehicle_code("00040"), "0040");
        assert_eq!(ichiban_vehicle_code(" 1318 "), "1318");
        assert_eq!(ichiban_vehicle_code("12345"), "12345");
        assert_eq!(ichiban_vehicle_code("000"), "0000");
        assert_eq!(ichiban_vehicle_code(""), "0000");
    }

    #[test]
    fn builds_vehicles_per_office() {
        let book = build(day(), &db(), Some(&ichiban()));
        assert_eq!(book.date, day());
        assert_eq!(
            book.ichiban,
            IchibanStatus {
                ok: true,
                truncated: false
            }
        );
        // 504 (営業所が対応表に無い)・505 (営業所なし)
        assert_eq!(book.unplaced_vehicle_count, 2);

        // 営業所は A・B の順。車両の無い B も空で返す
        let names: Vec<_> = book
            .offices
            .iter()
            .map(|o| o.office_name.as_str())
            .collect();
        assert_eq!(names, ["A", "B"]);
        assert!(book.offices[1].vehicles.is_empty());

        // A の車両は vehicle_cd 順。運行の無い 7 も operated: false で
        let a = &book.offices[0].vehicles;
        let cds: Vec<_> = a
            .iter()
            .map(|v| (v.vehicle_cd.as_str(), v.operated, v.crews.len()))
            .collect();
        assert_eq!(cds, [("0012", true, 1), ("040", true, 2), ("7", false, 0)]);

        // 車 0012: 佐藤 (明細は車 0012 のものだけ。点呼は乗務員で結ぶ)
        let row = &a[0].crews[0].row;
        assert_eq!(row.name, "佐藤");
        assert_eq!(customers(row), ["得意先丁"]);
        assert!(row.pre.is_some() && row.post.is_some());
        assert_eq!(row.garage_out_at, None);

        // 車 040: 佐藤・鈴木 (名前順)。明細は車輌C と運転手C の両方で結ぶ
        let crews = &a[1].crews;
        assert_eq!(crews[0].row.name, "佐藤");
        assert_eq!(customers(&crews[0].row), ["得意先甲", "得意先乙"]);
        assert_eq!(crews[0].row.garage_out_at, Some(at("2026-12-07T22:00:00Z")));
        assert_eq!(crews[1].row.name, "鈴木");
        assert_eq!(customers(&crews[1].row), ["得意先丙"]);
        assert_eq!(crews[1].row.garage_out_at, Some(at("2026-12-07T22:30:00Z")));
        assert!(crews[1].row.pre.is_none());
        // 鈴木の運行は 2 件とも、出庫の早い順に
        let unko: Vec<_> = crews[1]
            .operations
            .iter()
            .map(|o| o.unko_no.as_str())
            .collect();
        assert_eq!(unko, ["U2-2026-12-07T22:30:00Z", "U2-2026-12-07T23:00:00Z"]);
        // 応答では Row の欄と operations が同じ階層に並ぶ
        let crew = serde_json::to_value(&crews[1]).unwrap();
        assert_eq!(crew["name"], "鈴木");
        assert_eq!(
            crew["operations"][0],
            json!({ "unko_no": "U2-2026-12-07T22:30:00Z", "garage_out_at": "2026-12-07T22:30:00Z",
                    "garage_in_at": null, "departure_at": null, "return_at": null })
        );

        // 応答の形
        let v = serde_json::to_value(&book).unwrap();
        assert_eq!(v["date"], "2026-12-08");
        assert_eq!(v["unplaced_vehicle_count"], 2);
        assert_eq!(v["offices"][0]["company_name"], "甲社");
        assert_eq!(
            v["offices"][0]["vehicles"][2],
            json!({ "vehicle_cd": "7", "vehicle_name": "車7", "operated": false, "crews": [] })
        );
        assert_eq!(v["offices"][1]["vehicles"], json!([]));

        // 所属未確定は名前順
        let un: Vec<_> = book
            .unassigned
            .iter()
            .map(|u| {
                (
                    u.row.name.as_str(),
                    serde_json::to_value(u.reason).unwrap(),
                    u.ichiban_dept
                        .as_ref()
                        .map(|a| (a.code.as_str(), a.name.as_str())),
                    u.dtako_office
                        .as_ref()
                        .map(|a| (a.code.as_str(), a.name.as_str())),
                    customers(&u.row),
                )
            })
            .collect();
        assert_eq!(
            un,
            vec![
                (
                    "伊藤",
                    json!("no_vehicle"),
                    Some(("20", "")),
                    None,
                    vec!["得意先己"]
                ),
                ("渡辺", json!("vehicle_unmapped"), None, None, vec![]),
                ("田中", json!("no_vehicle"), None, None, vec![]),
                (
                    "高橋",
                    json!("vehicle_unmapped"),
                    None,
                    Some(("2", "営業所2")),
                    vec!["得意先戊"]
                ),
            ]
        );
        assert!(book.unassigned[2].row.normal.is_some());
        assert_eq!(v["unassigned"][0]["reason"], "no_vehicle");
        assert_eq!(v["unassigned"][0]["row"]["name"], "伊藤");
        assert_eq!(v["unassigned"][1]["dtako_office"], Value::Null);
    }

    #[test]
    fn operations_are_ordered_by_garage_out() {
        let mk = |unko: &str, out: Option<&str>, dep: Option<&str>| DtakoOp {
            unko_no: unko.into(),
            departure_at: dep.map(at),
            ..op(1, Some(501), None, out)
        };
        let ops = [
            mk("U5", None, None),
            mk("U4", None, Some("2026-12-08T03:00:00Z")),
            mk(
                "U3",
                Some("2026-12-08T05:00:00Z"),
                Some("2026-12-08T01:00:00Z"),
            ),
            mk("U2", Some("2026-12-08T02:00:00Z"), None),
            mk("U1", Some("2026-12-08T02:00:00Z"), None),
            mk("U0", None, None),
        ];
        let refs: Vec<&DtakoOp> = ops.iter().collect();
        let got: Vec<_> = operations(&refs).into_iter().map(|o| o.unko_no).collect();
        // 出庫 (無ければ出発) の早い順・同じなら運行NO 順・どちらも無いものは最後
        assert_eq!(got, ["U1", "U2", "U4", "U3", "U0", "U5"]);
    }

    #[test]
    fn without_ichiban_vehicles_have_no_trips() {
        let book = build(day(), &db(), None);
        assert_eq!(
            book.ichiban,
            IchibanStatus {
                ok: false,
                truncated: false
            }
        );
        let a = &book.offices[0].vehicles;
        assert!(a
            .iter()
            .flat_map(|v| &v.crews)
            .all(|c| c.row.trips.is_empty()));
        assert_eq!(a[1].crews.len(), 2);
        // 一番星にしか居ない 伊藤 は出ない
        let names: Vec<_> = book
            .unassigned
            .iter()
            .map(|u| u.row.name.as_str())
            .collect();
        assert_eq!(names, ["渡辺", "田中", "高橋"]);
        assert!(book.unassigned.iter().all(|u| u.ichiban_dept.is_none()));

        let truncated = Ichiban {
            truncated: true,
            ..Ichiban::default()
        };
        let book = build(day(), &DbVehicleBook::default(), Some(&truncated));
        assert_eq!(
            book.ichiban,
            IchibanStatus {
                ok: true,
                truncated: true
            }
        );
        assert!(book.offices.is_empty() && book.unassigned.is_empty());
        assert_eq!(book.unplaced_vehicle_count, 0);
    }
}

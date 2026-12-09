//! 点呼簿の組み立て (純関数。DB にも binding にも触らない)。
//!
//! 入力は 3 つ: DB から読んだもの ([`DbBook`] = 点呼の記録・デジタコの運行・社員・営業所・対応表)、
//! 一番星から読んだもの ([`Ichiban`]。届かなければ `None`)、日付。出力は応答の形 ([`Book`])。
//!
//! - 乗務員は 3 つの和 (点呼の記録の employee_id・デジタコの運行の driver_id・一番星の運転手C を employees.driver_cd に結んだもの)。
//!   社員 1 人 1 行
//! - 所属は一番星 (社員C → 部門C) とデジタコ (その日の運行の営業所) の 2 つを対応表で点呼の営業所に変換し、
//!   **両方そろって・両方とも対応表にあって・同じ営業所**のときだけその営業所の行にする。それ以外はすべて所属未確定
//!   (理由は [`Reason`]。複数当たるなら mismatch → ichiban_missing → dtako_missing → unmapped の順で先のもの)

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, Duration, NaiveDate, NaiveTime, Utc};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

/// 対応表の source: 一番星の部門C
pub const SOURCE_ICHIBAN_DEPT: &str = "ichiban_dept";
/// 対応表の source: dtako_offices.office_cd
pub const SOURCE_DTAKO_OFFICE: &str = "dtako_office";

/// 点呼の種別 (tenko_records.tenko_type)
const TYPE_PRE: &str = "pre_operation";
const TYPE_POST: &str = "post_operation";
const TYPE_NORMAL: &str = "normal";

/// 対応表の source として受け付ける値か
pub fn is_source(s: &str) -> bool {
    s == SOURCE_ICHIBAN_DEPT || s == SOURCE_DTAKO_OFFICE
}

/// JST のその日の範囲 (UTC、半開区間)。前日 15:00Z 〜 当日 15:00Z
pub fn jst_day_range(date: NaiveDate) -> (DateTime<Utc>, DateTime<Utc>) {
    let end = date.and_time(NaiveTime::MIN).and_utc() + Duration::hours(15);
    (end - Duration::days(1), end)
}

/// 点呼の記録 1 件 (tenko_records。manager_name は SQL で 責任者名 → 判定者 の順に寄せたもの)
#[derive(Debug, Clone, PartialEq)]
pub struct TenkoRec {
    pub employee_id: Uuid,
    pub tenko_type: String,
    pub recorded_at: DateTime<Utc>,
    pub tenko_method: String,
    pub alcohol_result: Option<String>,
    pub alcohol_value: Option<f64>,
    pub manager_name: Option<String>,
    /// 自己申告 (tenko_records.self_declaration の JSON)
    pub self_declaration: Option<Value>,
    /// 日常点検 (tenko_records.daily_inspection の JSON)
    pub daily_inspection: Option<Value>,
    pub instruction: Option<String>,
    pub report_vehicle_road_status: Option<String>,
    pub report_driver_alternation: Option<String>,
    pub report_no_report: Option<bool>,
    pub temperature: Option<f64>,
    pub systolic: Option<i32>,
    pub diastolic: Option<i32>,
    pub location: Option<String>,
}

/// デジタコの運行 1 件 (dtako_operations と、その営業所の dtako_offices)
#[derive(Debug, Clone, PartialEq)]
pub struct DtakoOp {
    pub driver_id: Uuid,
    /// 運行NO (`/book` は使わない)
    pub unko_no: String,
    /// dtako_vehicles.id (運行に車両が無ければ `None`。`/book` は使わない)
    pub vehicle_id: Option<Uuid>,
    pub office_cd: Option<String>,
    pub office_name: Option<String>,
    pub departure_at: Option<DateTime<Utc>>,
    pub return_at: Option<DateTime<Utc>>,
    pub garage_out_at: Option<DateTime<Utc>>,
    pub garage_in_at: Option<DateTime<Utc>>,
}

/// 社員 (employees)。`active` = 削除されていない
#[derive(Debug, Clone, PartialEq)]
pub struct Employee {
    pub id: Uuid,
    pub name: String,
    pub driver_cd: Option<String>,
    pub active: bool,
}

/// 点呼の営業所 (tenko_offices)。`company_name` は事業者 (tenko_companies) の名前 → 営業所の company_name
/// (空白だけは無いもの扱い) → テナントの既定の事業者 (is_self) の名前の順で、どれも無ければ `None` (SQL で決める)
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Office {
    pub id: Uuid,
    pub name: String,
    pub company_name: Option<String>,
}

/// 営業所の並び: 会社名 (無いものは最後)・営業所名・id の順
pub fn office_order(a: &Office, b: &Office) -> Ordering {
    (a.company_name.is_none(), &a.company_name, &a.name, a.id).cmp(&(
        b.company_name.is_none(),
        &b.company_name,
        &b.name,
        b.id,
    ))
}

/// 対応表の 1 行 (tenko_office_sources)
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Source {
    pub source: String,
    pub code: String,
    pub office_id: Uuid,
}

/// DB から読んだ、点呼簿の材料
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DbBook {
    pub records: Vec<TenkoRec>,
    pub operations: Vec<DtakoOp>,
    pub employees: Vec<Employee>,
    /// 並びは問わない (`build` が [`office_order`] で並べる)
    pub offices: Vec<Office>,
    pub sources: Vec<Source>,
}

/// 一番星の運転日報明細の 1 行 (運行の様子)
#[derive(Debug, Clone, PartialEq)]
pub struct IchibanTrip {
    pub driver_code: String,
    /// 車輌C (`vehicle_number`。`/book` は使わない)
    pub vehicle_code: String,
    pub customer_name: String,
    pub origin: String,
    pub dest: String,
}

/// 一番星から読んだもの (3 本とも届いたときだけ在る)
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Ichiban {
    pub trips: Vec<IchibanTrip>,
    /// 社員C → 部門C (部門C が空の社員は入れない)
    pub employee_depts: HashMap<String, String>,
    /// 部門C → 部門名
    pub dept_names: HashMap<String, String>,
    /// 運転日報明細が上限の件数ちょうどで返った (取りこぼしがありうる)
    pub truncated: bool,
}

/// 自己申告の 3 項目 (記録に無い・bool でなければ null)
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct SelfDeclaration {
    pub illness: Option<bool>,
    pub fatigue: Option<bool>,
    pub sleep_deprivation: Option<bool>,
}

impl SelfDeclaration {
    /// alc-tenko-worker の records.rs の `declaration` と同じ読み方
    fn of(v: Option<&Value>) -> Self {
        let flag = |key: &str| v.and_then(|v| v.get(key)).and_then(Value::as_bool);
        Self {
            illness: flag("illness"),
            fatigue: flag("fatigue"),
            sleep_deprivation: flag("sleep_deprivation"),
        }
    }
}

/// 日常点検の結果: 8 項目のどれかが "ng" なら "ng"、それ以外は "ok"、記録に無ければ `None`
/// (alc-tenko-worker の records.rs の `inspection` と同じ判定)
fn inspection(v: Option<&Value>) -> Option<&'static str> {
    const ITEMS: [&str; 8] = [
        "brakes",
        "tires",
        "lights",
        "steering",
        "wipers",
        "mirrors",
        "horn",
        "seatbelts",
    ];
    v.map(|v| {
        if ITEMS
            .iter()
            .any(|k| v.get(k).and_then(Value::as_str) == Some("ng"))
        {
            "ng"
        } else {
            "ok"
        }
    })
}

/// 点呼 1 件の中身
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Tenko {
    pub recorded_at: DateTime<Utc>,
    pub tenko_method: String,
    pub alcohol_result: Option<String>,
    pub alcohol_value: Option<f64>,
    pub manager_name: Option<String>,
    pub self_declaration: SelfDeclaration,
    /// "ok" | "ng" | null
    pub daily_inspection: Option<&'static str>,
    pub instruction: Option<String>,
    pub report_vehicle_road_status: Option<String>,
    pub report_driver_alternation: Option<String>,
    pub report_no_report: Option<bool>,
    pub temperature: Option<f64>,
    pub systolic: Option<i32>,
    pub diastolic: Option<i32>,
    pub location: Option<String>,
}

/// 一番星の運行の様子 1 件
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Trip {
    pub customer_name: String,
    pub origin: String,
    pub dest: String,
}

/// 点呼簿の 1 行 (乗務員 1 人)
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Row {
    pub employee_id: Uuid,
    pub name: String,
    pub driver_cd: Option<String>,
    pub pre: Option<Tenko>,
    pub post: Option<Tenko>,
    pub normal: Option<Tenko>,
    /// pre・post に選ばれなかった点呼 (2 件目以降の乗務前・乗務後と、区別なしの全部)。時刻順
    pub others: Vec<Tenko>,
    pub garage_out_at: Option<DateTime<Utc>>,
    pub garage_in_at: Option<DateTime<Utc>>,
    pub trips: Vec<Trip>,
}

/// 所属 (一番星の部門・デジタコの営業所) のコードと名前
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Affiliation {
    pub code: String,
    pub name: String,
}

/// 所属未確定の理由
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// 両方あって営業所が違う (デジタコの運行が複数の営業所にまたがる場合も)
    Mismatch,
    /// 一番星の所属が無い
    IchibanMissing,
    /// デジタコの所属が無い
    DtakoMissing,
    /// 所属はあるが対応表に無い
    Unmapped,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OfficeBook {
    pub office_id: Uuid,
    pub office_name: String,
    pub company_name: Option<String>,
    pub rows: Vec<Row>,
}

/// 所属未確定の 1 行。理由の型は口ごとに違う (`/book` は [`Reason`])
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Unassigned<R = Reason> {
    pub row: Row,
    pub ichiban_dept: Option<Affiliation>,
    pub dtako_office: Option<Affiliation>,
    pub reason: R,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct IchibanStatus {
    pub ok: bool,
    pub truncated: bool,
}

/// `GET /api/tenko-book/book` の応答
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Book {
    pub date: NaiveDate,
    pub offices: Vec<OfficeBook>,
    pub unassigned: Vec<Unassigned>,
    pub ichiban: IchibanStatus,
}

fn tenko(r: &TenkoRec) -> Tenko {
    Tenko {
        recorded_at: r.recorded_at,
        tenko_method: r.tenko_method.clone(),
        alcohol_result: r.alcohol_result.clone(),
        alcohol_value: r.alcohol_value,
        manager_name: r.manager_name.clone(),
        self_declaration: SelfDeclaration::of(r.self_declaration.as_ref()),
        daily_inspection: inspection(r.daily_inspection.as_ref()),
        instruction: r.instruction.clone(),
        report_vehicle_road_status: r.report_vehicle_road_status.clone(),
        report_driver_alternation: r.report_driver_alternation.clone(),
        report_no_report: r.report_no_report,
        temperature: r.temperature,
        systolic: r.systolic,
        diastolic: r.diastolic,
        location: r.location.clone(),
    }
}

/// 行に載せる点呼
struct Picked {
    pre: Option<Tenko>,
    post: Option<Tenko>,
    normal: Option<Tenko>,
    others: Vec<Tenko>,
}

/// 出庫の後でも乗務前点呼とみなす幅
const PRE_AFTER_GARAGE_OUT: Duration = Duration::minutes(30);

/// デジタコの時刻 (中身は JST の壁時計で、末尾 Z が付いているだけ) を本物の UTC に直す
fn dtako_wall_to_utc(t: DateTime<Utc>) -> DateTime<Utc> {
    t - Duration::hours(9)
}

/// 行に載せる点呼を選ぶ。`start` は始業 (出庫)・`end` は終業 (帰庫) で、どちらも本物の UTC に直したもの。
/// tenko_type は当てにならない (乗務前の記録が帰庫の後にある等) ので、始業・終業が分かれば時刻で決める。
/// 同じ時刻なら先に来たもの。
/// - post: 終業以後に記録された点呼のうち最も早い 1 件 (種別は問わない)。
///   終業が分からなければ乗務後のうち最も早い 1 件
/// - pre: 始業以前に記録された点呼のうち最も遅い (始業に最も近い) 1 件 (種別は問わない)。
///   始業以前に無ければ、始業より後・始業 + 30 分以内の点呼のうち最も早い 1 件 (それも無ければ無し)。始業が分からなければ乗務前のうち最も早い 1 件。どちらも post に選んだ記録は使わない
/// - normal: 区別なしの最新 1 件 (others にも載る)
/// - others: pre・post に選ばれなかった全部 (始業と終業の間の点呼など)。時刻順 (同じ時刻なら来た順)
///
/// 種別が乗務前・乗務後・区別なしのどれでもない記録は載せない
fn pick(records: &[&TenkoRec], start: Option<DateTime<Utc>>, end: Option<DateTime<Utc>>) -> Picked {
    let mut sorted: Vec<&TenkoRec> = records
        .iter()
        .copied()
        .filter(|r| [TYPE_PRE, TYPE_POST, TYPE_NORMAL].contains(&r.tenko_type.as_str()))
        .collect();
    // 安定な並べ替え (同じ時刻は来た順のまま)。position =「最も早い中で先に来たもの」
    sorted.sort_by_key(|r| r.recorded_at);
    // 条件に合う最も遅いもの。逆順で max_by_key (同値なら最後 = 正順で最初) を取ると、最も遅い中で先に来たもの
    let last = |ok: &dyn Fn(usize, &TenkoRec) -> bool| {
        sorted
            .iter()
            .enumerate()
            .rev()
            .filter(|(i, r)| ok(*i, r))
            .max_by_key(|(_, r)| r.recorded_at)
            .map(|(i, _)| i)
    };
    let post = match end {
        Some(end) => sorted.iter().position(|r| r.recorded_at >= end),
        None => sorted.iter().position(|r| r.tenko_type == TYPE_POST),
    };
    let pre = match start {
        // 乗務前点呼が出庫より少し後に記録されることがある (出庫 04:52 → 点呼 05:01)。
        // 始業以前に無ければ、始業より後・始業 + 30 分以内で最も早いもの (中間点呼を乗務前にしない)
        Some(start) => last(&|i, r| r.recorded_at <= start && Some(i) != post).or_else(|| {
            (0..sorted.len())
                .find(|&i| Some(i) != post && sorted[i].recorded_at <= start + PRE_AFTER_GARAGE_OUT)
        }),
        None => (0..sorted.len()).find(|&i| sorted[i].tenko_type == TYPE_PRE && Some(i) != post),
    };
    let normal = last(&|_, r| r.tenko_type == TYPE_NORMAL);
    let at = |i: Option<usize>| i.map(|i| tenko(sorted[i]));
    Picked {
        pre: at(pre),
        post: at(post),
        normal: at(normal),
        others: sorted
            .iter()
            .enumerate()
            .filter(|(i, _)| Some(*i) != pre && Some(*i) != post)
            .map(|(_, r)| tenko(r))
            .collect(),
    }
}

/// driver_cd → 社員。削除されていない社員を先に (同じ driver_cd が複数なら入力の順で先のもの)
pub(crate) fn driver_index(employees: &[Employee]) -> HashMap<&str, &Employee> {
    let mut by_driver_cd: HashMap<&str, &Employee> = HashMap::new();
    for active in [true, false] {
        for e in employees.iter().filter(|e| e.active == active) {
            if let Some(cd) = e
                .driver_cd
                .as_deref()
                .map(str::trim)
                .filter(|c| !c.is_empty())
            {
                by_driver_cd.entry(cd).or_insert(e);
            }
        }
    }
    by_driver_cd
}

pub(crate) fn to_trip(t: &IchibanTrip) -> Trip {
    Trip {
        customer_name: t.customer_name.clone(),
        origin: t.origin.clone(),
        dest: t.dest.clone(),
    }
}

/// 乗務員 1 人の行。出庫は最も早い・帰庫は最も遅い (garage が無ければ departure / return)。
/// 点呼は [`pick`] (乗務前は出庫以前で最も遅い (無ければ出庫 + 30 分以内で最も早い)・乗務後は帰庫以後で最も早い・残りは others)
pub(crate) fn make_row(
    e: &Employee,
    recs: &[&TenkoRec],
    ops: &[&DtakoOp],
    trips: Vec<Trip>,
) -> Row {
    let garage_out_at = ops
        .iter()
        .filter_map(|o| o.garage_out_at.or(o.departure_at))
        .min();
    let garage_in_at = ops
        .iter()
        .filter_map(|o| o.garage_in_at.or(o.return_at))
        .max();
    let Picked {
        pre,
        post,
        normal,
        others,
    } = pick(
        recs,
        garage_out_at.map(dtako_wall_to_utc),
        garage_in_at.map(dtako_wall_to_utc),
    );
    Row {
        employee_id: e.id,
        name: e.name.clone(),
        driver_cd: e.driver_cd.clone(),
        pre,
        post,
        normal,
        others,
        garage_out_at,
        garage_in_at,
        trips,
    }
}

/// 一番星の所属 (driver_cd → 部門C)
pub(crate) fn ichiban_affiliation(e: &Employee, ichiban: Option<&Ichiban>) -> Option<Affiliation> {
    ichiban.and_then(|i| {
        let cd = e.driver_cd.as_deref()?.trim();
        let code = i.employee_depts.get(cd)?;
        Some(Affiliation {
            code: code.clone(),
            name: i.dept_names.get(code).cloned().unwrap_or_default(),
        })
    })
}

/// デジタコの所属 (その日の運行の営業所。コード順) と、その先頭
pub(crate) fn dtako_affiliations<'a>(
    ops: &[&'a DtakoOp],
) -> (BTreeMap<&'a str, &'a str>, Option<Affiliation>) {
    let dtako: BTreeMap<&str, &str> = ops
        .iter()
        .filter_map(|o| {
            let cd = o.office_cd.as_deref()?;
            Some((cd, o.office_name.as_deref().unwrap_or_default()))
        })
        .collect();
    let first = dtako.iter().next().map(|(code, name)| Affiliation {
        code: (*code).to_owned(),
        name: (*name).to_owned(),
    });
    (dtako, first)
}

/// 行の並び: 名前・社員 id の順
pub(crate) fn by_name(a: &Row, b: &Row) -> Ordering {
    a.name.cmp(&b.name).then(a.employee_id.cmp(&b.employee_id))
}

/// 対応表を (source, code) → 営業所 に引けるようにする
pub(crate) fn mapping(sources: &[Source]) -> HashMap<(&str, &str), Uuid> {
    sources
        .iter()
        .map(|s| ((s.source.as_str(), s.code.as_str()), s.office_id))
        .collect()
}

/// [`office_order`] の順に並べた営業所
pub(crate) fn sorted_offices(offices: &[Office]) -> Vec<&Office> {
    let mut sorted: Vec<&Office> = offices.iter().collect();
    sorted.sort_by(|a, b| office_order(a, b));
    sorted
}

/// その日の材料を社員ごとに束ねたもの (employees に居ない社員の記録・運行は捨てる)
pub(crate) struct ByEmployee<'a> {
    pub employees: HashMap<Uuid, &'a Employee>,
    pub by_driver_cd: HashMap<&'a str, &'a Employee>,
    pub records: HashMap<Uuid, Vec<&'a TenkoRec>>,
    pub ops: HashMap<Uuid, Vec<&'a DtakoOp>>,
}

impl<'a> ByEmployee<'a> {
    pub(crate) fn new(db: &'a DbBook) -> Self {
        let employees: HashMap<Uuid, &Employee> = db.employees.iter().map(|e| (e.id, e)).collect();
        let mut records: HashMap<Uuid, Vec<&TenkoRec>> = HashMap::new();
        for r in db
            .records
            .iter()
            .filter(|r| employees.contains_key(&r.employee_id))
        {
            records.entry(r.employee_id).or_default().push(r);
        }
        let mut ops: HashMap<Uuid, Vec<&DtakoOp>> = HashMap::new();
        for o in db
            .operations
            .iter()
            .filter(|o| employees.contains_key(&o.driver_id))
        {
            ops.entry(o.driver_id).or_default().push(o);
        }
        Self {
            by_driver_cd: driver_index(&db.employees),
            employees,
            records,
            ops,
        }
    }
}

/// 点呼簿を組み立てる
pub fn build(date: NaiveDate, db: &DbBook, ichiban: Option<&Ichiban>) -> Book {
    let ByEmployee {
        employees,
        by_driver_cd,
        mut records,
        mut ops,
    } = ByEmployee::new(db);

    // 乗務員 (3 つの和) と、運行の様子
    let mut members: BTreeSet<Uuid> = records.keys().chain(ops.keys()).copied().collect();
    let mut trips: HashMap<Uuid, Vec<Trip>> = HashMap::new();
    for t in ichiban.map(|i| i.trips.as_slice()).unwrap_or_default() {
        // employees に居ない driver_code は捨てる
        if let Some(e) = by_driver_cd.get(t.driver_code.trim()) {
            members.insert(e.id);
            trips.entry(e.id).or_default().push(to_trip(t));
        }
    }

    let mapping = mapping(&db.sources);
    let mut by_office: HashMap<Uuid, Vec<Row>> = HashMap::new();
    let mut unassigned: Vec<Unassigned> = Vec::new();

    for id in members {
        let e = employees[&id];
        let recs = records.remove(&id).unwrap_or_default();
        let my_ops = ops.remove(&id).unwrap_or_default();
        let row = make_row(e, &recs, &my_ops, trips.remove(&id).unwrap_or_default());

        let ichiban_dept = ichiban_affiliation(e, ichiban);
        let (dtako, dtako_office) = dtako_affiliations(&my_ops);

        let ichiban_to = ichiban_dept
            .as_ref()
            .and_then(|a| mapping.get(&(SOURCE_ICHIBAN_DEPT, a.code.as_str())));
        let dtako_to = dtako_office
            .as_ref()
            .and_then(|a| mapping.get(&(SOURCE_DTAKO_OFFICE, a.code.as_str())));
        // 複数当たるなら mismatch → ichiban_missing → dtako_missing → unmapped の順で先のもの
        let placed: Result<Uuid, Reason> = match (ichiban_to, dtako_to) {
            // デジタコの運行が複数の営業所にまたがる
            _ if dtako.len() > 1 => Err(Reason::Mismatch),
            (Some(a), Some(b)) if a == b => Ok(*a),
            (Some(_), Some(_)) => Err(Reason::Mismatch),
            _ if ichiban_dept.is_none() => Err(Reason::IchibanMissing),
            _ if dtako_office.is_none() => Err(Reason::DtakoMissing),
            _ => Err(Reason::Unmapped),
        };
        match placed {
            Ok(office) => by_office.entry(office).or_default().push(row),
            Err(reason) => unassigned.push(Unassigned {
                row,
                ichiban_dept,
                dtako_office,
                reason,
            }),
        }
    }

    let offices = sorted_offices(&db.offices)
        .into_iter()
        .map(|o| {
            let mut rows = by_office.remove(&o.id).unwrap_or_default();
            rows.sort_by(by_name);
            OfficeBook {
                office_id: o.id,
                office_name: o.name.clone(),
                company_name: o.company_name.clone(),
                rows,
            }
        })
        .collect();
    unassigned.sort_by(|a, b| by_name(&a.row, &b.row));

    Book {
        date,
        offices,
        unassigned,
        ichiban: IchibanStatus::of(ichiban),
    }
}

impl IchibanStatus {
    pub(crate) fn of(ichiban: Option<&Ichiban>) -> Self {
        Self {
            ok: ichiban.is_some(),
            truncated: ichiban.is_some_and(|i| i.truncated),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn day() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 7).unwrap()
    }

    fn emp(n: u128, name: &str, cd: Option<&str>, active: bool) -> Employee {
        Employee {
            id: id(n),
            name: name.into(),
            driver_cd: cd.map(Into::into),
            active,
        }
    }

    fn rec(n: u128, ty: &str, t: &str, manager: Option<&str>) -> TenkoRec {
        TenkoRec {
            employee_id: id(n),
            tenko_type: ty.into(),
            recorded_at: at(t),
            tenko_method: "対面点呼".into(),
            alcohol_result: Some("pass".into()),
            alcohol_value: Some(0.0),
            manager_name: manager.map(Into::into),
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

    fn op(n: u128, office: Option<(&str, Option<&str>)>, times: [Option<&str>; 4]) -> DtakoOp {
        let t = |i: usize| times[i].map(at);
        DtakoOp {
            driver_id: id(n),
            unko_no: String::new(),
            vehicle_id: None,
            office_cd: office.map(|o| o.0.into()),
            office_name: office.and_then(|o| o.1.map(Into::into)),
            departure_at: t(0),
            return_at: t(1),
            garage_out_at: t(2),
            garage_in_at: t(3),
        }
    }

    fn src(source: &str, code: &str, office: u128) -> Source {
        Source {
            source: source.into(),
            code: code.into(),
            office_id: id(office),
        }
    }

    fn trip(cd: &str, customer: &str) -> IchibanTrip {
        IchibanTrip {
            driver_code: cd.into(),
            vehicle_code: String::new(),
            customer_name: customer.into(),
            origin: "釧路".into(),
            dest: "帯広".into(),
        }
    }

    /// 営業所 A (900)・B (901)・C (902、行なし)。対応表: 部門 10→A, 20→B / デジタコ 1→A, 2→B (3 は対応表に無い、部門 30 も無い)
    fn db() -> DbBook {
        DbBook {
            records: vec![
                // 1: 乗務前が 3 件 (出庫 (07:30 JST = 22:30Z) 以前で最も遅い 22:00Z が pre、残りは others。順が逆でも)・
                // 乗務後 1 件 (帰庫 19:00 JST = 10:00Z の後)
                rec(1, "pre_operation", "2026-12-06T21:00:00Z", Some("管理者甲")),
                rec(1, "pre_operation", "2026-12-06T22:00:00Z", None),
                rec(1, "pre_operation", "2026-12-06T20:00:00Z", None),
                rec(
                    1,
                    "post_operation",
                    "2026-12-07T10:30:00Z",
                    Some("管理者乙"),
                ),
                // 5: 区別なしの点呼だけ (一番星・デジタコなし → ichiban_missing)
                rec(5, "normal", "2026-12-07T01:00:00Z", None),
                // employees に居ない人の記録は捨てる
                rec(99, "pre_operation", "2026-12-07T01:00:00Z", None),
            ],
            operations: vec![
                // 1: 営業所 1 の運行が 2 件 (出庫は最も早い、帰庫は最も遅い。garage が無ければ departure / return。
                // 中身は JST の壁時計)
                op(
                    1,
                    Some(("1", Some("本社"))),
                    [
                        Some("2026-12-07T07:30:00Z"),
                        Some("2026-12-07T17:00:00Z"),
                        None,
                        None,
                    ],
                ),
                op(
                    1,
                    Some(("1", Some("本社"))),
                    [
                        Some("2026-12-07T08:00:00Z"),
                        Some("2026-12-07T14:00:00Z"),
                        Some("2026-12-07T08:10:00Z"),
                        Some("2026-12-07T19:00:00Z"),
                    ],
                ),
                // 2: デジタコ 2 (B)、一番星は部門 10 (A) → mismatch
                op(2, Some(("2", Some("支店"))), [None; 4]),
                // 3: デジタコの営業所が 2 つ (どちらも A) → mismatch (コード順で先の 1 を出す)
                op(3, Some(("1", Some("本社"))), [None; 4]),
                op(3, Some(("4", None)), [None; 4]),
                // 4: 運行はあるが営業所が無い → dtako_missing
                op(4, None, [None; 4]),
                // 6: デジタコ 3 (対応表に無い)、一番星は部門 10 → unmapped
                op(6, Some(("3", Some("出張所"))), [None; 4]),
                // 7: デジタコ 2 (B)、一番星は部門 20 (B) → B
                op(7, Some(("2", Some("支店"))), [None; 4]),
                // employees に居ない運転者の運行は捨てる
                op(98, Some(("1", None)), [None; 4]),
            ],
            employees: vec![
                emp(1, "佐藤", Some("101"), true),
                emp(2, "鈴木", Some("102"), true),
                emp(3, "高橋", Some("103"), true),
                emp(4, "田中", Some("104"), true),
                emp(5, "伊藤", None, true),
                emp(6, "渡辺", Some("106"), true),
                emp(7, "山本", Some("107"), true),
                // 同じ driver_cd の削除済みの社員 (削除されていない 8 が先)
                emp(9, "削除済み", Some("108"), false),
                emp(8, "中村", Some("108"), true),
            ],
            offices: vec![
                Office {
                    id: id(900),
                    name: "A".into(),
                    company_name: None,
                },
                Office {
                    id: id(901),
                    name: "B".into(),
                    company_name: None,
                },
                Office {
                    id: id(902),
                    name: "C".into(),
                    company_name: None,
                },
            ],
            sources: vec![
                src(SOURCE_ICHIBAN_DEPT, "10", 900),
                src(SOURCE_ICHIBAN_DEPT, "20", 901),
                src(SOURCE_DTAKO_OFFICE, "1", 900),
                src(SOURCE_DTAKO_OFFICE, "2", 901),
                src(SOURCE_DTAKO_OFFICE, "4", 900),
            ],
        }
    }

    fn ichiban() -> Ichiban {
        Ichiban {
            trips: vec![
                trip("101", "得意先甲"),
                trip(" 101 ", "得意先乙"),
                // 8 だけ (一番星だけ。デジタコなし → dtako_missing)。削除済みの 9 ではなく 8 に結ぶ
                trip("108", "得意先丙"),
                // employees に居ない driver_code は捨てる
                trip("555", "得意先丁"),
            ],
            employee_depts: [
                ("101", "10"),
                ("102", "10"),
                ("103", "10"),
                ("104", "10"),
                ("106", "10"),
                ("107", "20"),
                ("108", "30"),
            ]
            .into_iter()
            .map(|(a, b)| (a.to_owned(), b.to_owned()))
            .collect(),
            dept_names: [("10", "第一部"), ("20", "第二部")]
                .into_iter()
                .map(|(a, b)| (a.to_owned(), b.to_owned()))
                .collect(),
            truncated: false,
        }
    }

    #[test]
    fn day_range_and_sources() {
        let (from, to) = jst_day_range(day());
        assert_eq!(from, at("2026-12-06T15:00:00Z"));
        assert_eq!(to, at("2026-12-07T15:00:00Z"));
        assert!(is_source("ichiban_dept") && is_source("dtako_office"));
        assert!(!is_source("other") && !is_source(""));
    }

    #[test]
    fn tenko_carries_record_columns() {
        let full = TenkoRec {
            self_declaration: Some(
                json!({ "illness": false, "fatigue": true, "sleep_deprivation": "x" }),
            ),
            daily_inspection: Some(json!({ "brakes": "ok", "horn": "ng" })),
            instruction: Some("安全運転".into()),
            report_vehicle_road_status: Some("異常なし".into()),
            report_driver_alternation: Some("なし".into()),
            report_no_report: Some(true),
            temperature: Some(36.4),
            systolic: Some(120),
            diastolic: Some(80),
            location: Some("本社".into()),
            ..rec(1, "pre_operation", "2026-12-06T21:00:00Z", None)
        };
        let v = serde_json::to_value(tenko(&full)).unwrap();
        assert_eq!(
            v,
            json!({
                "recorded_at": "2026-12-06T21:00:00Z",
                "tenko_method": "対面点呼",
                "alcohol_result": "pass",
                "alcohol_value": 0.0,
                "manager_name": null,
                "self_declaration": { "illness": false, "fatigue": true, "sleep_deprivation": null },
                "daily_inspection": "ng",
                "instruction": "安全運転",
                "report_vehicle_road_status": "異常なし",
                "report_driver_alternation": "なし",
                "report_no_report": true,
                "temperature": 36.4,
                "systolic": 120,
                "diastolic": 80,
                "location": "本社",
            })
        );
        // 点検に ng が無ければ ok、記録が無ければ null。自己申告が無ければ 3 つとも null
        let ok = TenkoRec {
            daily_inspection: Some(json!({ "brakes": "ok", "tires": null })),
            ..rec(1, "pre_operation", "2026-12-06T21:00:00Z", None)
        };
        assert_eq!(tenko(&ok).daily_inspection, Some("ok"));
        let none = tenko(&rec(1, "pre_operation", "2026-12-06T21:00:00Z", None));
        assert_eq!(none.daily_inspection, None);
        let v = serde_json::to_value(&none).unwrap();
        assert_eq!(
            v["self_declaration"],
            json!({ "illness": null, "fatigue": null, "sleep_deprivation": null })
        );
        assert_eq!(v["daily_inspection"], Value::Null);
        assert_eq!(v["location"], Value::Null);
    }

    #[test]
    fn builds_offices_and_unassigned() {
        let book = build(day(), &db(), Some(&ichiban()));
        let v = serde_json::to_value(&book).unwrap();
        assert_eq!(v["date"], "2026-12-07");
        assert_eq!(v["ichiban"], json!({ "ok": true, "truncated": false }));

        // 営業所は (会社名・) name 順。行の無い C も空の rows で
        let names: Vec<_> = book
            .offices
            .iter()
            .map(|o| o.office_name.as_str())
            .collect();
        assert_eq!(names, ["A", "B", "C"]);
        assert!(book.offices[2].rows.is_empty());

        // A: 佐藤 (1)。乗務前は出庫以前で最も遅い・乗務後は帰庫以後で最も早い (残りは others)、出庫は最も早い・帰庫は最も遅い、運行の様子は 2 件
        let a = &book.offices[0].rows;
        assert_eq!(a.len(), 1);
        let row = serde_json::to_value(&a[0]).unwrap();
        assert_eq!(row["name"], "佐藤");
        assert_eq!(row["driver_cd"], "101");
        assert_eq!(row["pre"]["recorded_at"], "2026-12-06T22:00:00Z");
        assert_eq!(row["pre"]["manager_name"], Value::Null);
        assert_eq!(row["others"][0]["recorded_at"], "2026-12-06T20:00:00Z");
        assert_eq!(row["others"][1]["manager_name"], "管理者甲");
        assert_eq!(row["others"].as_array().unwrap().len(), 2);
        assert_eq!(row["post"]["manager_name"], "管理者乙");
        assert_eq!(row["post"]["tenko_method"], "対面点呼");
        assert_eq!(row["post"]["alcohol_result"], "pass");
        assert_eq!(row["post"]["alcohol_value"], 0.0);
        assert_eq!(row["normal"], Value::Null);
        assert_eq!(row["garage_out_at"], "2026-12-07T07:30:00Z");
        assert_eq!(row["garage_in_at"], "2026-12-07T19:00:00Z");
        assert_eq!(
            row["trips"],
            json!([
                { "customer_name": "得意先甲", "origin": "釧路", "dest": "帯広" },
                { "customer_name": "得意先乙", "origin": "釧路", "dest": "帯広" },
            ])
        );

        // B: 山本 (7)
        assert_eq!(book.offices[1].rows.len(), 1);
        assert_eq!(book.offices[1].rows[0].name, "山本");

        // 所属未確定は name 順 (Unicode の順)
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
                )
            })
            .collect();
        assert_eq!(
            un,
            vec![
                ("中村", json!("dtako_missing"), Some(("30", "")), None),
                ("伊藤", json!("ichiban_missing"), None, None),
                (
                    "渡辺",
                    json!("unmapped"),
                    Some(("10", "第一部")),
                    Some(("3", "出張所"))
                ),
                ("田中", json!("dtako_missing"), Some(("10", "第一部")), None),
                (
                    "鈴木",
                    json!("mismatch"),
                    Some(("10", "第一部")),
                    Some(("2", "支店"))
                ),
                (
                    "高橋",
                    json!("mismatch"),
                    Some(("10", "第一部")),
                    Some(("1", "本社"))
                ),
            ]
        );
        // 中村の運行の様子は一番星から
        assert_eq!(book.unassigned[0].row.trips.len(), 1);
        assert_eq!(book.unassigned[0].row.employee_id, id(8));
        // 伊藤は区別なしの点呼だけ
        assert!(book.unassigned[1].row.normal.is_some());
    }

    #[test]
    fn offices_are_ordered_by_company_then_name() {
        let office = |n: u128, name: &str, company: Option<&str>| Office {
            id: id(n),
            name: name.into(),
            company_name: company.map(Into::into),
        };
        // 同じ名前の営業所が会社違いで並ぶ。会社の無いものは最後、同じ会社・同じ名前なら id 順
        let db = DbBook {
            offices: vec![
                office(905, "本社営業所", None),
                office(904, "本社営業所", Some("乙社")),
                office(903, "支店", Some("甲社")),
                office(902, "本社営業所", Some("甲社")),
                office(901, "出張所", None),
                office(900, "本社営業所", Some("甲社")),
            ],
            employees: vec![emp(1, "佐藤", None, true)],
            records: vec![rec(1, "pre_operation", "2026-12-06T21:00:00Z", None)],
            ..DbBook::default()
        };
        let book = build(day(), &db, None);
        let got: Vec<_> = book
            .offices
            .iter()
            .map(|o| {
                (
                    o.office_id,
                    o.company_name.as_deref(),
                    o.office_name.as_str(),
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                (id(904), Some("乙社"), "本社営業所"),
                (id(903), Some("甲社"), "支店"),
                (id(900), Some("甲社"), "本社営業所"),
                (id(902), Some("甲社"), "本社営業所"),
                (id(901), None, "出張所"),
                (id(905), None, "本社営業所"),
            ]
        );
        // 応答の形: 会社名は string か null
        let v = serde_json::to_value(&book).unwrap();
        assert_eq!(v["offices"][0]["company_name"], "乙社");
        assert_eq!(v["offices"][5]["company_name"], Value::Null);
        assert!(v["offices"]
            .as_array()
            .unwrap()
            .iter()
            .all(|o| o["rows"] == json!([])));
        assert_eq!(book.unassigned.len(), 1);
    }

    #[test]
    fn without_ichiban_everyone_is_unassigned() {
        let book = build(day(), &db(), None);
        assert_eq!(
            book.ichiban,
            IchibanStatus {
                ok: false,
                truncated: false
            }
        );
        assert!(book.offices.iter().all(|o| o.rows.is_empty()));
        // 一番星にしか居ない 中村 は出ない。残りは全員 一番星の所属が無い
        assert_eq!(book.unassigned.len(), 7);
        assert!(book
            .unassigned
            .iter()
            .all(|u| u.ichiban_dept.is_none() && u.row.trips.is_empty()));
        // デジタコが複数の営業所にまたがる高橋だけは mismatch が先
        let reasons: Vec<_> = book.unassigned.iter().map(|u| u.reason).collect();
        assert_eq!(
            reasons.iter().filter(|r| **r == Reason::Mismatch).count(),
            1
        );
        assert_eq!(
            reasons
                .iter()
                .filter(|r| **r == Reason::IchibanMissing)
                .count(),
            6
        );

        let truncated = Ichiban {
            truncated: true,
            ..Ichiban::default()
        };
        let book = build(day(), &DbBook::default(), Some(&truncated));
        assert_eq!(
            book.ichiban,
            IchibanStatus {
                ok: true,
                truncated: true
            }
        );
        assert!(book.offices.is_empty() && book.unassigned.is_empty());
    }

    /// 1 人分の点呼を make_row で選び、(pre, post, normal, others) の時刻で返す。
    /// `garage` は (出庫, 帰庫) で JST の壁時計 (末尾 Z)
    fn picked(
        recs: &[TenkoRec],
        garage: [Option<&str>; 2],
    ) -> (Option<String>, Option<String>, Option<String>, Vec<String>) {
        let refs: Vec<&TenkoRec> = recs.iter().collect();
        let ops = [op(1, None, [None, None, garage[0], garage[1]])];
        let ops: Vec<&DtakoOp> = ops.iter().filter(|_| garage != [None; 2]).collect();
        let row = make_row(&emp(1, "岸上", Some("101"), true), &refs, &ops, vec![]);
        let t = |x: &Tenko| x.recorded_at.to_rfc3339();
        (
            row.pre.as_ref().map(t),
            row.post.as_ref().map(t),
            row.normal.as_ref().map(t),
            row.others.iter().map(t).collect(),
        )
    }

    #[test]
    fn pre_and_post_follow_garage_times_whatever_the_type() {
        // 花田さんの形: 区別なしが 2 件。出庫 13:22・帰庫 13:41 (JST の壁時計)。11:36 JST が乗務前・16:45 JST が乗務後
        let (pre, post, normal, others) = picked(
            &[
                rec(1, "normal", "2026-12-08T07:45:00Z", None),
                rec(1, "normal", "2026-12-08T02:36:00Z", None),
            ],
            [Some("2026-12-08T13:22:00Z"), Some("2026-12-08T13:41:00Z")],
        );
        assert_eq!(pre.as_deref(), Some("2026-12-08T02:36:00+00:00"));
        assert_eq!(post.as_deref(), Some("2026-12-08T07:45:00+00:00"));
        assert_eq!(normal.as_deref(), Some("2026-12-08T07:45:00+00:00"));
        assert!(others.is_empty());

        // 岸上さんの形: 出庫 04:52 → 乗務前 05:01 JST (出庫の少し後)、帰庫 13:40 → 13:56 JST も乗務前で記録された。
        // 入力は新しい順。始業以前に無いので、出庫の 9 分後の 05:01 が pre
        let recs = [
            rec(1, "pre_operation", "2026-12-08T04:56:28Z", None),
            rec(1, "pre_operation", "2026-12-07T20:01:39Z", None),
        ];
        let (pre, post, normal, others) = picked(
            &recs,
            [Some("2026-12-08T04:52:00Z"), Some("2026-12-08T13:40:00Z")],
        );
        assert_eq!(pre.as_deref(), Some("2026-12-07T20:01:39+00:00"));
        assert_eq!(post.as_deref(), Some("2026-12-08T04:56:28+00:00"));
        assert_eq!(normal, None);
        assert!(others.is_empty());

        // 運行が無ければ種別で: 乗務前の早い方が pre・遅い方は others (post は無し)
        let (pre, post, _, others) = picked(&recs, [None; 2]);
        assert_eq!(pre.as_deref(), Some("2026-12-07T20:01:39+00:00"));
        assert_eq!(post, None);
        assert_eq!(others, ["2026-12-08T04:56:28+00:00"]);
    }

    #[test]
    fn pre_is_the_latest_before_garage_out_and_between_goes_to_others() {
        let recs = [
            rec(1, "normal", "2026-12-08T02:00:00Z", None),
            rec(1, "pre_operation", "2026-12-07T20:00:00Z", None),
            rec(1, "pre_operation", "2026-12-07T21:00:00Z", None),
            rec(1, "post_operation", "2026-12-08T09:00:00Z", None),
        ];
        // 出庫 06:30 JST (= 21:30Z) 以前で最も遅い 21:00Z が pre。間の 02:00Z (中間点呼) は others
        let (pre, post, _, others) = picked(
            &recs,
            [Some("2026-12-08T06:30:00Z"), Some("2026-12-08T17:00:00Z")],
        );
        assert_eq!(pre.as_deref(), Some("2026-12-07T21:00:00+00:00"));
        assert_eq!(post.as_deref(), Some("2026-12-08T09:00:00+00:00"));
        assert_eq!(
            others,
            ["2026-12-07T20:00:00+00:00", "2026-12-08T02:00:00+00:00"]
        );

        // 出庫だけ分かる (帰庫が無い): 乗務後は種別で。出庫 04:40 JST (= 19:40Z) 以前に無く、20 分後の 20:00Z が pre
        let (pre, post, _, others) = picked(&recs, [Some("2026-12-08T04:40:00Z"), None]);
        assert_eq!(pre.as_deref(), Some("2026-12-07T20:00:00+00:00"));
        assert_eq!(post.as_deref(), Some("2026-12-08T09:00:00+00:00"));
        assert_eq!(others.len(), 2);

        // 始業以前にも始業 + 30 分以内にも無ければ pre は無し
        let (pre, post, _, others) = picked(
            &recs[3..],
            [Some("2026-12-08T06:30:00Z"), Some("2026-12-08T17:00:00Z")],
        );
        assert_eq!((pre, others.len()), (None, 0));
        assert_eq!(post.as_deref(), Some("2026-12-08T09:00:00+00:00"));
    }

    #[test]
    fn pre_after_garage_out_is_cut_at_30_minutes() {
        // 出庫 04:52 JST (= 19:52Z)。30 分後 (20:22Z) までは pre、31 分後は others
        let garage = [Some("2026-12-08T04:52:00Z"), Some("2026-12-08T13:40:00Z")];
        let (pre, _, _, others) = picked(
            &[
                rec(1, "pre_operation", "2026-12-07T20:30:00Z", None),
                rec(1, "pre_operation", "2026-12-07T20:22:00Z", None),
            ],
            garage,
        );
        assert_eq!(pre.as_deref(), Some("2026-12-07T20:22:00+00:00"));
        assert_eq!(others, ["2026-12-07T20:30:00+00:00"]);

        // 出庫の 31 分後の点呼 (中間点呼を含む) は pre にならない
        let (pre, post, _, others) = picked(
            &[
                rec(1, "pre_operation", "2026-12-07T20:23:00Z", None),
                rec(1, "normal", "2026-12-08T01:00:00Z", None),
            ],
            garage,
        );
        assert_eq!((pre, post), (None, None));
        assert_eq!(
            others,
            ["2026-12-07T20:23:00+00:00", "2026-12-08T01:00:00+00:00"]
        );
    }

    #[test]
    fn post_is_the_earliest_after_garage_in_or_the_earliest_post_operation() {
        let recs = [
            rec(1, "post_operation", "2026-12-08T09:00:00Z", None),
            rec(1, "post_operation", "2026-12-08T04:00:00Z", None),
            rec(1, "normal", "2026-12-08T06:00:00Z", None),
        ];
        // 運行が無ければ乗務後のうち最も早い 1 件。区別なしは others に (normal は最新 1 件)
        let (pre, post, normal, others) = picked(&recs, [None; 2]);
        assert_eq!(pre, None);
        assert_eq!(post.as_deref(), Some("2026-12-08T04:00:00+00:00"));
        assert_eq!(normal.as_deref(), Some("2026-12-08T06:00:00+00:00"));
        assert_eq!(
            others,
            ["2026-12-08T06:00:00+00:00", "2026-12-08T09:00:00+00:00"]
        );

        // 帰庫だけ分かる: 帰庫 14:30 JST (= 05:30Z) 以後で最も早いもの (区別なしでも)。乗務前は種別で (無し)
        let (pre, post, _, others) = picked(&recs, [None, Some("2026-12-08T14:30:00Z")]);
        assert_eq!(pre, None);
        assert_eq!(post.as_deref(), Some("2026-12-08T06:00:00+00:00"));
        assert_eq!(
            others,
            ["2026-12-08T04:00:00+00:00", "2026-12-08T09:00:00+00:00"]
        );

        // 帰庫以後に点呼が無ければ post は無し
        let (_, post, _, others) = picked(&recs, [None, Some("2026-12-08T20:00:00Z")]);
        assert_eq!(post, None);
        assert_eq!(others.len(), 3);
    }

    #[test]
    fn others_are_in_time_order_and_ties_keep_input_order() {
        let recs = [
            rec(1, "normal", "2026-12-08T10:00:00Z", Some("区別なし先")),
            rec(1, "post_operation", "2026-12-08T05:00:00Z", None),
            // 帰庫 (09:00Z) と同じ時刻の点呼が 2 件: 先に来た方が post、後の方は others
            rec(1, "post_operation", "2026-12-08T09:00:00Z", Some("先")),
            rec(1, "normal", "2026-12-08T09:00:00Z", Some("後")),
            // 出庫 (22:00Z) と同じ時刻の点呼が 2 件: 先に来た方が pre
            rec(1, "pre_operation", "2026-12-07T22:00:00Z", Some("出庫先")),
            rec(1, "pre_operation", "2026-12-07T22:00:00Z", Some("出庫後")),
            rec(1, "normal", "2026-12-07T23:00:00Z", None),
            // 種別が分からない記録はどこにも載せない
            rec(1, "unknown", "2026-12-08T02:00:00Z", None),
            // 区別なしの最新が同じ時刻で 2 件: 先に来た方が normal
            rec(1, "normal", "2026-12-08T10:00:00Z", Some("区別なし後")),
        ];
        let refs: Vec<&TenkoRec> = recs.iter().collect();
        let ops = [op(
            1,
            None,
            [
                None,
                None,
                Some("2026-12-08T07:00:00Z"),
                Some("2026-12-08T18:00:00Z"),
            ],
        )];
        let ops: Vec<&DtakoOp> = ops.iter().collect();
        let row = make_row(&emp(1, "岸上", None, true), &refs, &ops, vec![]);
        assert_eq!(row.pre.unwrap().manager_name.as_deref(), Some("出庫先"));
        assert_eq!(row.post.unwrap().manager_name.as_deref(), Some("先"));
        let normal = row.normal.unwrap();
        assert_eq!(normal.recorded_at, at("2026-12-08T10:00:00Z"));
        assert_eq!(normal.manager_name.as_deref(), Some("区別なし先"));
        let others: Vec<_> = row
            .others
            .iter()
            .map(|t| (t.recorded_at.to_rfc3339(), t.manager_name.as_deref()))
            .collect();
        assert_eq!(
            others,
            [
                ("2026-12-07T22:00:00+00:00".to_owned(), Some("出庫後")),
                ("2026-12-07T23:00:00+00:00".to_owned(), None),
                ("2026-12-08T05:00:00+00:00".to_owned(), None),
                ("2026-12-08T09:00:00+00:00".to_owned(), Some("後")),
                ("2026-12-08T10:00:00+00:00".to_owned(), Some("区別なし先")),
                ("2026-12-08T10:00:00+00:00".to_owned(), Some("区別なし後")),
            ]
        );
    }
}

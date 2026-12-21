//! 車両の点呼簿の組み立て (純関数。DB にも binding にも触らない)。`GET /api/tenko-book/vehicle-book` の応答を作る。
//!
//! `/book` (1 行 = 乗務員) と違い、1 行 = 車両で、運行の無い車両も並べる。車両の中の行 (crews) は**デジタコの運行 1 件 = 1 行**
//! (同じ乗務員が A → B → A と乗れば 3 行)。行の中身は `/book` と同じ部品で作る ([`crate::book::make_rows`]。
//! 点呼は行ごとに、その行の出庫・帰庫で選ぶ。どの行にも使われなかった点呼は乗務員の最初の行の `others`)。
//!
//! - 載せる車両: date までの 90 日以内に運行がある車両 ([`DtakoVehicle`]。SQL で絞る)。営業所は**直近の運行の営業所**
//!   (`office_cd`) を対応表 (`dtako_office`) で点呼の営業所に変換したもの。対応表に無い車両はどこにも載せず、
//!   件数だけ `unplaced_vehicle_count` に出す
//! - その日に掛かる運行 ([`runs_on`]。始業〜終業がその日に少しでも重なる。何日もかかる運行は途中の日にも出る) を
//!   車両ごとに集め、運行 1 件を 1 行にする (`source: "dtako"`。並びは出庫の早い順)。点呼は乗務員で結ぶ。
//!   空の運行 ([`crate::book::is_tiny`]。5 分未満かつ 1 km 未満) は無かったものとし、件数だけ `ignored_operation_count` に出す
//! - 一番星の運転日報明細は **車輌C ([`ichiban_vehicle_code`]) と運転手C (= driver_cd) の両方**で行に結ぶ。
//!   同じ車両の同じ乗務員のデジタコの行があれば、そのうち最初の行に付ける。無ければ (車両・乗務員) ごとに 1 行を足す
//!   (`source: "ichiban"`。出庫・帰庫は無く `operations` は空。まだカードを読み取っていない運行。並びは最後)
//! - 前の日に積んだ明細 (`kind` が `transit` = 走行中 / `unload` = その日に降ろす) は行を作らず、所属未確定の判定にも使わない。
//!   同じ車輌C の同じ乗務員の最初の行、居なければその車両の最初の行の `trips` に足す (車両に行が無ければ捨てる)。
//!   行の `trips` は降し → 積み → 走行中の順で、降し・走行中の同じ着地はまとめる
//! - 点呼の乗務前・乗務後は、その行の出庫・帰庫がその日の外 (何日もかかる運行の途中の日) か無い (一番星だけの行) なら種別で決める
//! - 所属未確定: その日に点呼の記録・一番星の明細・デジタコの運行のどれかがある乗務員のうち、どの車両の乗務員にも
//!   入らなかった人。運行が無い → `no_vehicle`、運行はあるが車両が営業所に載らない (車両の無い運行も) → `vehicle_unmapped`
//! - 手で借りた点呼 ([`TenkoLink`]、migration 234 `tenko_book_tenko_links`): その日の (運行NO, 乗務員, 乗務前/乗務後) ごとの
//!   最新の行が効く ([`apply_links`])。点呼があればその欄を置き換え (自動より手が優先)、`pre_link` / `post_link` を付ける。
//!   点呼が NULL の行は借りるのをやめる (自動のまま)
//! - 手書き ([`BookEntry`]、migration 236 `tenko_book_entries`): 行ごとの `row_key` (デジタコの行 = 運行NO /
//!   一番星だけの行 = `ichiban:<vehicle_cd>:<driver_cd>` / 車両の行 = `vehicle:<vehicle_cd>`) で結び、効いている手書きを
//!   `entries` に付ける ([`apply_entries`])。自動の値は消さずにそのまま返す (画面が手書きを優先して出す)
//! - 営業所ごとの手書き (同じ表・同じ [`apply_entries`]): 本日の伝達事項 (`notice:<office_id>` の status → `notice`) と、
//!   手で足した車両の行 (`added-row:<office_id>:<uuid>` の status が定義 = 車番。欄は `added:<office_id>:<uuid>` →
//!   `added_rows`)。どちらもその日の手書きなので翌日には出ない。定義の最新が NULL なら消した行として出さない
//! - 電子車検証の登録年月日 ([`crate::carins`]): 車両の名前と登録番号が結び付き、登録日が読める車両は、date が登録日より前なら
//!   どこにも載せない (営業所の表にも `unplaced_vehicle_count` にも。その日の運行は前の車のものなので、乗務員は所属未確定へ)。
//!   結び付かない・日が読めない車両は今どおり載せる。車両の行に `registered_on` を付ける
//! - 運行をまとめる (手書き `merge:<運行NO>` の status が `{text: "merge"}`、[`group_ops`]): その運行 B を、同じ車両・同じ乗務員の
//!   直前の運行 A の行にまとめる (3 つ以上も連鎖する)。直前 = 車両の運行の並びで B の前の運行で、かつ乗務員の運行の並び
//!   (どの車両でも) で B の前の運行。どちらかが違えばまとめない。まとめた行は `operations` = [A, B, …]、出庫 = A、
//!   帰庫 = 最後の運行、明細は合わせ、乗務前・乗務後は A の出庫〜最後の帰庫で選び直す (間の点呼は他へ)。`row_key` = A なので
//!   B の行の手書きは出ない。借りた点呼は乗務前 = A、乗務後 = 最後の運行の運行NO のものが効く

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use chrono::{DateTime, Days, NaiveDate, Utc};
use serde::Serialize;
use uuid::Uuid;

use crate::book::{
    by_name, dtako_affiliations, dtako_day, ichiban_affiliation, localize, make_row, make_rows,
    mapping, op_end, op_start, order_trips, sorted_offices, split_trips, tenko, to_trip,
    ByEmployee, DbBook, DtakoOp, Ichiban, IchibanStatus, Row, Slot, TenkoRec, Trip, Unassigned,
    SOURCE_DTAKO_OFFICE,
};
use crate::carins::{shown_on, Registrations};
use crate::entry::{
    latest, BookEntry, EntryValue, RowEntries, ADDED_PREFIX, ADDED_ROW_PREFIX, MERGE_PREFIX,
    MERGE_TEXT, NOTICE_PREFIX,
};

/// 運行を拾う幅 (日): 始業が date の この日数前の 00:00 以降の運行だけを見る
pub const RUNNING_DAYS: u64 = 14;

/// SQL で前もって絞る始業の範囲 (デジタコの壁時計 = 末尾 Z の JST、半開区間): date の [`RUNNING_DAYS`] 日前 00:00 〜 date の翌日 00:00
pub fn running_range(date: NaiveDate) -> (DateTime<Utc>, DateTime<Utc>) {
    (
        dtako_day(date - Days::new(RUNNING_DAYS)).0,
        dtako_day(date).1,
    )
}

/// 運行がその日 (JST) に掛かるか: 始業 (出庫、無ければ出発) 〜 終業 (帰庫、無ければ帰着) がその日に少しでも重なる。
/// 終業が無ければ始業からその日まで続いているとみなす。始業が [`running_range`] の外なら掛からない。
/// 始業の無い運行は SQL が運行日 (無ければ読取日) = date で拾ったものなので、掛かるとみなす
pub fn runs_on(o: &DtakoOp, date: NaiveDate) -> bool {
    let Some(start) = op_start(o) else {
        return true;
    };
    let (from, to) = running_range(date);
    let (day_from, _) = dtako_day(date);
    from <= start && start < to && op_end(o).is_none_or(|end| end > day_from)
}

/// 載せる車両 1 台 (dtako_vehicles と、直近の運行の営業所の dtako_offices.office_cd)
#[derive(Debug, Clone, PartialEq)]
pub struct DtakoVehicle {
    pub id: Uuid,
    pub vehicle_cd: String,
    pub vehicle_name: String,
    /// 直近の運行の営業所 (運行に営業所が無ければ `None`)
    pub office_cd: Option<String>,
}

/// DB から読んだ、車両の点呼簿の材料 (`/book` の材料 + 車両 + その日の手で借りた点呼)
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DbVehicleBook {
    pub book: DbBook,
    pub vehicles: Vec<DtakoVehicle>,
    /// その日 (work_date) の tenko_book_tenko_links (並びは問わない。キーごとの最新は [`apply_links`] が選ぶ)
    pub links: Vec<TenkoLink>,
    /// その日 (work_date) の tenko_book_entries (並びは問わない。キーごとの最新は [`crate::entry::latest`] が選ぶ)
    pub entries: Vec<BookEntry>,
    /// 電子車検証の (登録番号 `EntryNoCarNo`, 登録年月日 (読めなければ `None`))。1 台に複数の行がありうる
    pub car_registrations: Vec<(String, Option<NaiveDate>)>,
}

/// 手で借りる欄 (tenko_book_tenko_links.kind)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkKind {
    Pre,
    Post,
}

impl LinkKind {
    /// "pre" | "post" (それ以外は `None`)
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "pre" => Some(Self::Pre),
            "post" => Some(Self::Post),
            _ => None,
        }
    }
}

/// 手で借りた点呼 1 行 (tenko_book_tenko_links のうち、車両の点呼簿に要る列)
#[derive(Debug, Clone, PartialEq)]
pub struct TenkoLink {
    pub unko_no: String,
    pub employee_id: Uuid,
    pub kind: LinkKind,
    /// `None` = 借りるのをやめる
    pub tenko_record_id: Option<Uuid>,
    pub reason: String,
    pub changed_by_name: String,
    pub created_at: DateTime<Utc>,
}

/// 置き換えた欄に付ける、借りた点呼の出どころと記録
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LinkInfo {
    /// その点呼が自動で入っていた行 (乗務前・乗務後の欄) の車両。どこにも入っていなければ null
    pub source_vehicle_cd: Option<String>,
    /// その行の運行NO (一番星だけの行・どこにも入っていなければ null)
    pub source_unko_no: Option<String>,
    pub reason: String,
    pub changed_by_name: String,
    pub created_at: DateTime<Utc>,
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

/// 車両の乗務員の行の出どころ
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CrewSource {
    /// デジタコの運行
    Dtako,
    /// 一番星の運転日報明細だけ (デジタコにまだ運行が無い = 未読取)
    Ichiban,
}

/// 車両の行 1 つ (デジタコの運行 1 件 (まとめた運行は複数件)、または一番星だけの乗務員 1 人): `/book` と同じ [`Row`]
/// (出庫・帰庫はその運行のもの。まとめた行は最初の出庫〜最後の帰庫) に、行の出どころと、その行の運行
/// (デジタコの行は 1 件・まとめた行は 2 件以上 (出庫の順)・一番星だけの行は空) を付けたもの
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CrewRow {
    #[serde(flatten)]
    pub row: Row,
    pub source: CrewSource,
    pub operations: Vec<Operation>,
    /// pre を手で借りた点呼に置き換えたとき
    pub pre_link: Option<LinkInfo>,
    /// post を手で借りた点呼に置き換えたとき
    pub post_link: Option<LinkInfo>,
    /// 手書きの行の鍵: デジタコの行 = 運行NO / 一番星だけの行 = `ichiban:<vehicle_cd>:<driver_cd>`
    pub row_key: String,
    /// この行の手書き ([`apply_entries`])
    pub entries: RowEntries,
}

/// 運行の並び: 出庫 (無ければ出発) の早い順。どちらも無ければ最後、同じなら運行NO 順
fn op_key(o: &DtakoOp) -> (bool, Option<DateTime<Utc>>, &str) {
    let out = op_start(o);
    (out.is_none(), out, &o.unko_no)
}

fn operation(o: &DtakoOp) -> Operation {
    Operation {
        unko_no: o.unko_no.clone(),
        garage_out_at: o.garage_out_at,
        garage_in_at: o.garage_in_at,
        departure_at: o.departure_at,
        return_at: o.return_at,
    }
}

/// 車両の中の行の並び: デジタコの行 (運行の順) → 一番星だけの行。同じなら名前順
fn crew_order(a: &CrewRow, b: &CrewRow) -> Ordering {
    fn key(c: &CrewRow) -> (CrewSource, bool, Option<DateTime<Utc>>, Option<&str>) {
        let first = c.operations.first();
        let out = first.and_then(|o| o.garage_out_at.or(o.departure_at));
        (
            c.source,
            out.is_none(),
            out,
            first.map(|o| o.unko_no.as_str()),
        )
    }
    key(a).cmp(&key(b)).then_with(|| by_name(&a.row, &b.row))
}

/// 車両 1 台の行
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct VehicleRow {
    pub vehicle_cd: String,
    pub vehicle_name: String,
    /// その日に掛かる運行がある (デジタコに無くても、一番星にこの車両の明細があれば)
    pub operated: bool,
    /// その日にこの車両に掛かる運行 (1 件 = 1 行。出庫の早い順) と、一番星だけの乗務員 (最後)
    pub crews: Vec<CrewRow>,
    /// 電子車検証の登録年月日 (結び付かない・読めなければ null。確認用)
    pub registered_on: Option<NaiveDate>,
    /// 手書きの行の鍵 `vehicle:<vehicle_cd>` (運行の無い車両にも書けるように)
    pub row_key: String,
    /// 車両の行の手書き ([`apply_entries`])
    pub entries: RowEntries,
}

/// 営業所の表に手で足した車両の行 (その日だけ)
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AddedRow {
    /// 欄の手書きの鍵 `added:<office_id>:<uuid>`
    pub row_key: String,
    /// 定義 (`added-row:<office_id>:<uuid>` の status) の text = 車番
    pub vehicle_label: String,
    /// 定義の手書き (履歴を引く・消すときの元)
    pub definition: EntryValue,
    /// この行の欄の手書き
    pub entries: RowEntries,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OfficeVehicles {
    pub office_id: Uuid,
    pub office_name: String,
    pub company_name: Option<String>,
    /// vehicle_cd 順
    pub vehicles: Vec<VehicleRow>,
    /// 本日の伝達事項 (`notice:<office_id>` の status。無ければ出さない)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notice: Option<EntryValue>,
    /// 手で足した車両の行 (定義の created_at → row_key 順)
    pub added_rows: Vec<AddedRow>,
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
    /// その日に掛かる運行のうち、空の運行 ([`crate::book::is_tiny`]) として除いた件数
    pub ignored_operation_count: usize,
    pub ichiban: IchibanStatus,
    /// 車検証との結び付き (ログ用。応答には出さない)
    #[serde(skip)]
    pub carins: CarinsStats,
}

/// 車検証との結び付きの件数 (1 回の vehicle-book の車両について)
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CarinsStats {
    /// 材料の車両の数
    pub vehicles: usize,
    /// 車検証と番号が結び付いた数 (日が読めないものも)
    pub linked: usize,
    /// 登録日より前の日なので外した数
    pub hidden: usize,
}

/// 車両の行 1 つの材料: (乗務員, 運行 (出庫の順。まとめた行は複数・一番星だけの行は空), 一番星の明細)
type Entry<'a> = (Uuid, Vec<&'a DtakoOp>, Vec<Trip>);

/// まとめる運行の運行NO (`merge:<運行NO>` の最新の status の text が [`MERGE_TEXT`] のもの)
fn merged_unko_nos(entries: &[BookEntry]) -> HashSet<String> {
    latest(entries)
        .into_iter()
        .filter_map(|(key, r)| {
            let text = r.status?.content.get("text")?.as_str()? == MERGE_TEXT;
            key.strip_prefix(MERGE_PREFIX)
                .filter(|_| text)
                .map(str::to_owned)
        })
        .collect()
}

/// 乗務員ごとの運行の並び (どの車両でも、出庫の順) で、(乗務員, 運行NO) → その前の運行の運行NO
fn driver_prev<'a>(ops: &HashMap<Uuid, Vec<&'a DtakoOp>>) -> HashMap<(Uuid, &'a str), &'a str> {
    let mut prev = HashMap::new();
    for (driver, mine) in ops {
        let mut mine = mine.clone();
        mine.sort_by(|a, b| op_key(a).cmp(&op_key(b)));
        for w in mine.windows(2) {
            prev.insert((*driver, w[1].unko_no.as_str()), w[0].unko_no.as_str());
        }
    }
    prev
}

/// 車両の運行 (出庫の順) を行に分ける: 1 件 = 1 行。ただし `merged` に在る運行 B は、車両の並びで B の前の運行
/// (運行NO が B と違うもののうち最後。2 人乗務の相方は飛ばす) を同じ乗務員が持ち、かつその乗務員の並びでも B の前の運行が
/// それなら、その運行の行 (もうまとめた行ならその行) に足す
fn group_ops<'a>(
    mine: &[&'a DtakoOp],
    merged: &HashSet<String>,
    prev: &HashMap<(Uuid, &str), &str>,
) -> Vec<(Uuid, Vec<&'a DtakoOp>)> {
    let mut rows: Vec<(Uuid, Vec<&DtakoOp>)> = vec![];
    let mut row_of: HashMap<(Uuid, &str), usize> = HashMap::new();
    for (i, o) in mine.iter().enumerate() {
        let before = mine[..i]
            .iter()
            .rev()
            .find(|p| p.unko_no != o.unko_no)
            .map(|p| p.unko_no.as_str());
        let into = before
            .filter(|b| {
                merged.contains(&o.unko_no) && prev.get(&(o.driver_id, &*o.unko_no)) == Some(b)
            })
            .and_then(|b| row_of.get(&(o.driver_id, b)).copied());
        let at = match into {
            Some(at) => {
                rows[at].1.push(o);
                at
            }
            None => {
                rows.push((o.driver_id, vec![o]));
                rows.len() - 1
            }
        };
        row_of.insert((o.driver_id, &o.unko_no), at);
    }
    rows
}

/// 車両の点呼簿を組み立てる
pub fn build(date: NaiveDate, db: &DbVehicleBook, ichiban: Option<&Ichiban>) -> VehicleBook {
    let ByEmployee {
        employees,
        by_driver_cd,
        records,
        ops,
        ignored,
    } = ByEmployee::new(&db.book, |o| runs_on(o, date));
    let mapping = mapping(&db.book.sources);

    // 車両を営業所に載せる (直近の運行の営業所 → 対応表)。登録日より前の日の車両は載せない
    let registrations = Registrations::new(&db.car_registrations);
    let mut registered_on: HashMap<Uuid, NaiveDate> = HashMap::new();
    let mut carins = CarinsStats {
        vehicles: db.vehicles.len(),
        ..CarinsStats::default()
    };
    let mut by_office: HashMap<Uuid, Vec<&_>> = HashMap::new();
    let mut unplaced_vehicle_count = 0;
    for v in &db.vehicles {
        if let Some(reg) = registrations.registered_on(&v.vehicle_name) {
            carins.linked += 1;
            if !shown_on(date, reg) {
                carins.hidden += 1;
                continue;
            }
            if let Some(r) = reg {
                registered_on.insert(v.id, r);
            }
        }
        match v
            .office_cd
            .as_deref()
            .and_then(|cd| mapping.get(&(SOURCE_DTAKO_OFFICE, cd)))
        {
            Some(office) => by_office.entry(*office).or_default().push(v),
            None => unplaced_vehicle_count += 1,
        }
    }

    // 運行をまとめる材料 (手書きの merge: と、乗務員ごとの運行の並び)
    let merged = merged_unko_nos(&db.entries);
    let prev = driver_prev(&ops);
    // その日に掛かる運行を車両ごとに (employees に居ない乗務員の運行は ByEmployee が捨てている)
    let mut vehicle_ops: HashMap<Uuid, Vec<&DtakoOp>> = HashMap::new();
    for o in ops.values().flatten() {
        if let Some(vid) = o.vehicle_id {
            vehicle_ops.entry(vid).or_default().push(o);
        }
    }
    // 一番星の明細を車輌C ごと・乗務員ごとに (employees に居ない運転手C は捨てる)
    // (前の日の明細 = 走行中・降しは、行を作らずにすでにある行へ足す)
    let (loaded, carried) = split_trips(ichiban);
    let mut vehicle_trips: HashMap<String, BTreeMap<Uuid, Vec<Trip>>> = HashMap::new();
    for t in &loaded {
        if let Some(e) = by_driver_cd.get(t.driver_code.trim()) {
            vehicle_trips
                .entry(ichiban_vehicle_code(&t.vehicle_code))
                .or_default()
                .entry(e.id)
                .or_default()
                .push(to_trip(t));
        }
    }

    // 載せる車両 (営業所の順、営業所の中は vehicle_cd 順)
    let placed: Vec<_> = sorted_offices(&db.book.offices)
        .into_iter()
        .map(|o| {
            let mut vehicles = by_office.remove(&o.id).unwrap_or_default();
            vehicles.sort_by(|a, b| (&a.vehicle_cd, a.id).cmp(&(&b.vehicle_cd, b.id)));
            (o, vehicles)
        })
        .collect();

    // 車両ごとの行の材料: (乗務員, 運行 (一番星だけの行は空), 明細)。運行 1 件 = 1 行 (まとめた運行は 1 行に)
    let mut entries: Vec<Vec<Entry>> = placed
        .iter()
        .flat_map(|(_, vehicles)| vehicles)
        .map(|v| {
            let mut mine = vehicle_ops.remove(&v.id).unwrap_or_default();
            mine.sort_by(|a, b| op_key(a).cmp(&op_key(b)));
            let mut rows: Vec<Entry> = group_ops(&mine, &merged, &prev)
                .into_iter()
                .map(|(d, ops)| (d, ops, vec![]))
                .collect();
            // 明細は同じ乗務員の最初の行へ。デジタコの行が無ければ一番星だけの行
            let trips = vehicle_trips.get(&ichiban_vehicle_code(&v.vehicle_cd));
            for (driver_id, t) in trips.cloned().unwrap_or_default() {
                match rows.iter_mut().find(|(d, _, _)| *d == driver_id) {
                    Some(row) => row.2 = t,
                    None => rows.push((driver_id, vec![], t)),
                }
            }
            // 前の日の明細: 同じ乗務員の最初の行、居なければ車両の最初の行へ。車両に行が無ければ捨てる
            let code = ichiban_vehicle_code(&v.vehicle_cd);
            for t in carried
                .iter()
                .filter(|t| ichiban_vehicle_code(&t.vehicle_code) == code)
            {
                let driver = by_driver_cd.get(t.driver_code.trim()).map(|e| e.id);
                let at = rows
                    .iter()
                    .position(|(d, _, _)| Some(*d) == driver)
                    .or((!rows.is_empty()).then_some(0));
                if let Some(at) = at {
                    rows[at].2.push(to_trip(t));
                }
            }
            for row in &mut rows {
                order_trips(&mut row.2);
            }
            rows
        })
        .collect();

    // 乗務員ごとに行を作る (点呼は行ごとに選ぶので、その乗務員の行をまとめて渡す。
    // 順は出庫の早い順 (車両をまたいで)、一番星だけの行は最後)
    let mut by_driver: BTreeMap<Uuid, Vec<(usize, usize)>> = BTreeMap::new();
    for (vi, rows) in entries.iter().enumerate() {
        for (ri, (driver_id, _, _)) in rows.iter().enumerate() {
            by_driver.entry(*driver_id).or_default().push((vi, ri));
        }
    }
    let crewed: HashSet<Uuid> = by_driver.keys().copied().collect();
    let mut made: HashMap<(usize, usize), Row> = HashMap::new();
    for (driver_id, mut at) in by_driver {
        at.sort_by_key(|&(vi, ri)| {
            let op = entries[vi][ri].1.first().copied();
            (op.is_none(), op.map(op_key), vi)
        });
        let slots = at
            .iter()
            .map(|&(vi, ri)| {
                let (_, op, trips) = &mut entries[vi][ri];
                Slot {
                    garage_out_at: op.first().and_then(|o| op_start(o)),
                    garage_in_at: op.last().and_then(|o| op_end(o)),
                    trips: std::mem::take(trips),
                }
            })
            .collect();
        let recs = records.get(&driver_id).cloned().unwrap_or_default();
        let rows = make_rows(employees[&driver_id], &recs, Some(date), slots);
        made.extend(at.into_iter().zip(rows));
    }

    let mut crews_of = entries.into_iter().enumerate().map(|(vi, rows)| {
        let mut crews: Vec<CrewRow> = rows
            .into_iter()
            .enumerate()
            .filter_map(|(ri, (_, op, _))| {
                Some(CrewRow {
                    row: made.remove(&(vi, ri))?,
                    source: if op.is_empty() {
                        CrewSource::Ichiban
                    } else {
                        CrewSource::Dtako
                    },
                    operations: op.into_iter().map(operation).collect(),
                    pre_link: None,
                    post_link: None,
                    row_key: String::new(),
                    entries: RowEntries::default(),
                })
            })
            .collect();
        crews.sort_by(crew_order);
        crews
    });
    let mut offices: Vec<OfficeVehicles> = placed
        .into_iter()
        .map(|(o, vehicles)| OfficeVehicles {
            office_id: o.id,
            office_name: o.name.clone(),
            company_name: o.company_name.clone(),
            vehicles: vehicles
                .into_iter()
                .zip(crews_of.by_ref())
                .map(|(v, crews)| VehicleRow {
                    vehicle_cd: v.vehicle_cd.clone(),
                    vehicle_name: v.vehicle_name.clone(),
                    operated: !crews.is_empty(),
                    crews,
                    registered_on: registered_on.get(&v.id).copied(),
                    row_key: String::new(),
                    entries: RowEntries::default(),
                })
                .collect(),
            notice: None,
            added_rows: vec![],
        })
        .collect();
    apply_links(&mut offices, &db.links, &db.book.records);
    apply_entries(&mut offices, &db.entries);
    for o in &mut offices {
        for c in o.vehicles.iter_mut().flat_map(|v| v.crews.iter_mut()) {
            localize(&mut c.row, o.office_id);
        }
    }

    // 所属未確定: 点呼・デジタコ・一番星のどれかがあって、どの車両にも入らなかった人
    let mut driver_trips: HashMap<Uuid, Vec<Trip>> = HashMap::new();
    for t in loaded {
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
                    Some(date),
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
        ignored_operation_count: ignored,
        ichiban: IchibanStatus::of(ichiban),
        carins,
    }
}

/// 手で借りた点呼を行に当てる。(運行NO, 乗務員, 欄) ごとに `created_at` が最新の 1 行だけが効く
/// (同じ時刻なら入力の後のもの)。当てるのはデジタコの行 (運行NO がある行) だけ。まとめた行は、乗務前 = 最初の運行・
/// 乗務後 = 最後の運行の運行NO で引く。
/// - 点呼があり、その乗務員のその日の記録に在る → その欄を置き換えて `*_link` を付ける。元の自動の点呼は
///   その行の `others` へ (時刻順)。出どころ (`source_*`) は置き換える前に、その点呼が pre・post に入っていた行
/// - 点呼が NULL・その日の記録に無い → 自動のまま
/// - 借りた点呼は元の行にも出たまま (二重に出す)。どの行の `others` からも消す
pub fn apply_links(offices: &mut [OfficeVehicles], links: &[TenkoLink], records: &[TenkoRec]) {
    let mut latest: HashMap<(&str, Uuid, LinkKind), &TenkoLink> = HashMap::new();
    for l in links {
        let key = (l.unko_no.as_str(), l.employee_id, l.kind);
        if latest
            .get(&key)
            .is_none_or(|p| l.created_at >= p.created_at)
        {
            latest.insert(key, l);
        }
    }
    // 自動で pre・post に入っていた点呼 → (車両, 運行NO (乗務前 = 最初の運行・乗務後 = 最後の運行))
    let mut auto: HashMap<Uuid, (Option<String>, Option<String>)> = HashMap::new();
    for v in offices.iter().flat_map(|o| &o.vehicles) {
        for c in &v.crews {
            let unko = |o: Option<&Operation>| o.map(|o| o.unko_no.clone());
            for (t, unko) in [
                (&c.row.pre, unko(c.operations.first())),
                (&c.row.post, unko(c.operations.last())),
            ] {
                if let Some(t) = t {
                    auto.entry(t.id)
                        .or_insert_with(|| (Some(v.vehicle_cd.clone()), unko));
                }
            }
        }
    }
    let mut borrowed: HashSet<Uuid> = HashSet::new();
    for c in offices
        .iter_mut()
        .flat_map(|o| o.vehicles.iter_mut())
        .flat_map(|v| v.crews.iter_mut())
    {
        let (Some(first), Some(last)) = (c.operations.first(), c.operations.last()) else {
            continue;
        };
        let (first, last) = (first.unko_no.clone(), last.unko_no.clone());
        for (kind, unko) in [(LinkKind::Pre, &first), (LinkKind::Post, &last)] {
            let Some(l) = latest.get(&(unko.as_str(), c.row.employee_id, kind)) else {
                continue;
            };
            let Some(rec) = l.tenko_record_id.and_then(|id| {
                records
                    .iter()
                    .find(|r| r.id == id && r.employee_id == c.row.employee_id)
            }) else {
                continue;
            };
            let (source_vehicle_cd, source_unko_no) =
                auto.get(&rec.id).cloned().unwrap_or_default();
            let info = LinkInfo {
                source_vehicle_cd,
                source_unko_no,
                reason: l.reason.clone(),
                changed_by_name: l.changed_by_name.clone(),
                created_at: l.created_at,
            };
            let (slot, link) = match kind {
                LinkKind::Pre => (&mut c.row.pre, &mut c.pre_link),
                LinkKind::Post => (&mut c.row.post, &mut c.post_link),
            };
            if let Some(old) = slot.replace(tenko(rec)).filter(|old| old.id != rec.id) {
                c.row.others.push(old);
            }
            *link = Some(info);
            borrowed.insert(rec.id);
        }
        c.row.others.sort_by_key(|t| t.recorded_at);
    }
    for c in offices
        .iter_mut()
        .flat_map(|o| o.vehicles.iter_mut())
        .flat_map(|v| v.crews.iter_mut())
    {
        c.row.others.retain(|t| !borrowed.contains(&t.id));
    }
}

/// 行に `row_key` を付け、その行の効いている手書きを `entries` に付ける (車両の行と、その中の乗務員の行)。
/// 営業所ごとに伝達事項 (`notice`) と手で足した車両の行 (`added_rows`) も付ける
pub fn apply_entries(offices: &mut [OfficeVehicles], entries: &[BookEntry]) {
    // 同じ運行NO の行 (2 人乗務) は同じ手書きを見るので、取り出さずに写す
    let rows = latest(entries);
    let take = |key: &str| rows.get(key).cloned().unwrap_or_default();
    for o in offices.iter_mut() {
        let id = o.office_id;
        o.notice = rows
            .get(&format!("{NOTICE_PREFIX}{id}"))
            .and_then(|r| r.status.clone());
        let def_prefix = format!("{ADDED_ROW_PREFIX}{id}:");
        let mut added: Vec<AddedRow> = rows
            .iter()
            .filter_map(|(key, r)| {
                let uuid = key.strip_prefix(&def_prefix)?;
                let definition = r.status.clone()?;
                let row_key = format!("{ADDED_PREFIX}{id}:{uuid}");
                Some(AddedRow {
                    vehicle_label: definition
                        .content
                        .get("text")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    entries: take(&row_key),
                    row_key,
                    definition,
                })
            })
            .collect();
        added.sort_by(|a, b| {
            (a.definition.created_at, &a.row_key).cmp(&(b.definition.created_at, &b.row_key))
        });
        o.added_rows = added;
    }
    for v in offices.iter_mut().flat_map(|o| o.vehicles.iter_mut()) {
        v.row_key = format!("vehicle:{}", v.vehicle_cd);
        v.entries = take(&v.row_key);
        for c in &mut v.crews {
            c.row_key = match c.operations.first() {
                Some(o) => o.unko_no.clone(),
                None => format!(
                    "ichiban:{}:{}",
                    v.vehicle_cd,
                    c.row.driver_cd.as_deref().unwrap_or_default()
                ),
            };
            c.entries = take(&c.row_key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::book::{
        Employee, IchibanTrip, Office, Source, Tenko, TenkoRec, TripKind, SOURCE_ICHIBAN_DEPT,
    };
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
            face_registered: true,
            department: None,
        }
    }

    fn rec(n: u128, ty: &str, t: &str) -> TenkoRec {
        TenkoRec {
            id: Uuid::nil(),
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
            device_offices: vec![],
            registered_location: None,
            status: "completed".into(),
            cancel_reason: None,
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
            total_distance: None,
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
            kind: TripKind::Load,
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
            links: vec![],
            entries: vec![],
            car_registrations: vec![],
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
                // 運転手C が車 0040 のデジタコの乗務員に居ない (3 は載らない車 504 の運行だけ) → 車 040 に一番星の行を足す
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

    /// 場所が空の点呼は、端末の営業所のうち車両の営業所と同じものがあればそれ、無ければ営業所名の昇順で最初で補う
    #[test]
    fn blank_location_prefers_vehicle_office() {
        let mut db = db();
        for r in &mut db.book.records {
            r.device_offices = vec![(id(899), "0共用".into()), (id(900), "A".into())];
        }
        let book = build(day(), &db, Some(&ichiban()));
        let a = &book.offices[0];
        assert_eq!(a.office_id, id(900));
        let crew = &a.vehicles[1].crews[0];
        assert_eq!(crew.row.employee_id, id(1));
        assert_eq!(crew.row.pre.iter().chain(&crew.row.post).count(), 2);
        for t in crew.row.pre.iter().chain(&crew.row.post) {
            assert_eq!(
                (t.location.as_deref(), t.location_derived),
                (Some("A"), true)
            );
        }
        // 所属未確定 (車両が無い) → 最初の営業所
        let u = book
            .unassigned
            .iter()
            .find(|u| u.row.employee_id == id(4))
            .unwrap();
        let normal = u.row.normal.as_ref().unwrap();
        assert_eq!(normal.location.as_deref(), Some("0共用"));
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
        assert_eq!(cds, [("0012", true, 1), ("040", true, 4), ("7", false, 0)]);

        // 車 0012: 佐藤 (明細は車 0012 のものだけ。点呼は乗務員で結ぶ)。出庫の無い運行の行は乗務員の行の最後で、点呼は先の行が使う
        let row = &a[0].crews[0].row;
        assert_eq!(row.name, "佐藤");
        assert_eq!(customers(row), ["得意先丁"]);
        assert!(row.pre.is_none() && row.post.is_none() && row.others.is_empty());
        assert_eq!(row.garage_out_at, None);

        // 車 040: 運行 1 件 = 1 行で出庫の早い順 (佐藤 22:00・鈴木 22:30・鈴木 23:00)、一番星だけの高橋は最後。
        // 明細は車輌C と運転手C の両方で結び、同じ乗務員の最初の行に付ける。佐藤はデジタコと一番星の両方に居るが 1 行
        let crews = &a[1].crews;
        let got: Vec<_> = crews
            .iter()
            .map(|c| (c.row.name.as_str(), c.source, customers(&c.row)))
            .collect();
        assert_eq!(
            got,
            [
                ("佐藤", CrewSource::Dtako, vec!["得意先甲", "得意先乙"]),
                ("鈴木", CrewSource::Dtako, vec!["得意先丙"]),
                ("鈴木", CrewSource::Dtako, vec![]),
                ("高橋", CrewSource::Ichiban, vec!["得意先戊"]),
            ]
        );
        // 佐藤の出庫は 12/07 (その日より前) で帰庫も無い: 乗務前・乗務後は種別で
        assert_eq!(crews[0].row.garage_out_at, Some(at("2026-12-07T22:00:00Z")));
        assert!(crews[0].row.pre.is_some() && crews[0].row.post.is_some());
        assert_eq!(crews[1].row.garage_out_at, Some(at("2026-12-07T22:30:00Z")));
        assert_eq!(crews[2].row.garage_out_at, Some(at("2026-12-07T23:00:00Z")));
        assert!(crews[1].row.pre.is_none());
        assert_eq!(crews[3].row.garage_out_at, None);
        assert!(crews[3].operations.is_empty());
        // 行の運行はその 1 件
        let unko: Vec<_> = crews[..3]
            .iter()
            .map(|c| {
                let ops: Vec<_> = c.operations.iter().map(|o| o.unko_no.as_str()).collect();
                ops
            })
            .collect();
        assert_eq!(
            unko,
            [
                vec!["U1-2026-12-07T22:00:00Z"],
                vec!["U2-2026-12-07T22:30:00Z"],
                vec!["U2-2026-12-07T23:00:00Z"]
            ]
        );
        // 応答では Row の欄と operations が同じ階層に並ぶ
        let crew = serde_json::to_value(&crews[1]).unwrap();
        assert_eq!(crew["name"], "鈴木");
        assert_eq!(
            (&crew["source"], &crew["operations"]),
            (
                &json!("dtako"),
                &json!([{ "unko_no": "U2-2026-12-07T22:30:00Z", "garage_out_at": "2026-12-07T22:30:00Z",
                        "garage_in_at": null, "departure_at": null, "return_at": null }])
            )
        );
        assert_eq!(
            serde_json::to_value(&crews[3]).unwrap()["source"],
            "ichiban"
        );

        // 応答の形
        let v = serde_json::to_value(&book).unwrap();
        assert_eq!(v["date"], "2026-12-08");
        assert_eq!(v["unplaced_vehicle_count"], 2);
        assert_eq!(v["offices"][0]["company_name"], "甲社");
        assert_eq!(
            v["offices"][0]["vehicles"][2],
            json!({ "vehicle_cd": "7", "vehicle_name": "車7", "operated": false, "crews": [],
                    "registered_on": null, "row_key": "vehicle:7", "entries": { "mid": [] } })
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
        let mut refs: Vec<&DtakoOp> = ops.iter().collect();
        refs.sort_by(|a, b| op_key(a).cmp(&op_key(b)));
        let got: Vec<_> = refs.iter().map(|o| operation(o).unko_no).collect();
        // 出庫 (無ければ出発) の早い順・同じなら運行NO 順・どちらも無いものは最後
        assert_eq!(got, ["U1", "U2", "U4", "U3", "U0", "U5"]);
    }

    fn carried(driver: &str, vehicle: &str, dest: &str, kind: TripKind) -> IchibanTrip {
        IchibanTrip {
            dest: dest.into(),
            kind,
            ..trip(driver, vehicle, "")
        }
    }

    /// 行の trips を空にした車両の点呼簿 (前の日の明細で trips 以外が変わらないことを見る)
    fn without_trips(mut book: VehicleBook) -> VehicleBook {
        for c in book
            .offices
            .iter_mut()
            .flat_map(|o| o.vehicles.iter_mut())
            .flat_map(|v| v.crews.iter_mut())
        {
            c.row.trips.clear();
        }
        for u in &mut book.unassigned {
            u.row.trips.clear();
        }
        book
    }

    /// 前の日に積んだ明細 (走行中・降し) は、同じ車両の同じ乗務員の最初の行、居なければ車両の最初の行へ足すだけ
    #[test]
    fn carried_trips_join_existing_vehicle_rows() {
        let base = build(day(), &db(), Some(&ichiban()));
        let mut ich = ichiban();
        ich.trips.extend([
            // 鈴木 (102) は車 040 の 2 行目と 3 行目: 最初の行 (2 行目) へ。同じ着地の降しはまとめる
            carried("102", "0040", "大阪", TripKind::Unload),
            carried("102", "40", "大阪", TripKind::Unload),
            carried("102", "0040", "福岡", TripKind::Transit),
            // 田中 (104) は車 040 に乗っていない: 車両の最初の行 (佐藤) へ。田中は所属未確定のまま
            carried("104", "0040", "福岡", TripKind::Transit),
            // employees に居ない運転手C も車両の最初の行へ
            carried("555", "0012", "札幌", TripKind::Unload),
            // 行の無い車 7・載らない車 0099 の明細は捨てる (運行にも一番星だけの行にもならない)
            carried("101", "0007", "福岡", TripKind::Transit),
            carried("105", "0099", "福岡", TripKind::Unload),
        ]);
        let book = build(day(), &db(), Some(&ich));
        let kinds = |row: &Row| -> Vec<(TripKind, String)> {
            row.trips
                .iter()
                .map(|t| (t.kind, format!("{}{}", t.customer_name, t.dest)))
                .collect()
        };
        let a = &book.offices[0].vehicles;
        assert_eq!(
            kinds(&a[0].crews[0].row),
            [
                (TripKind::Unload, "札幌".into()),
                (TripKind::Load, "得意先丁帯広".into()),
            ]
        );
        let crews = &a[1].crews;
        assert_eq!(
            kinds(&crews[0].row),
            [
                (TripKind::Load, "得意先甲帯広".into()),
                (TripKind::Load, "得意先乙帯広".into()),
                (TripKind::Transit, "福岡".into()),
            ]
        );
        assert_eq!(
            kinds(&crews[1].row),
            [
                (TripKind::Unload, "大阪".into()),
                (TripKind::Load, "得意先丙帯広".into()),
                (TripKind::Transit, "福岡".into()),
            ]
        );
        assert!(crews[2].row.trips.is_empty());
        assert!(!a[2].operated);
        // 応答の kind
        assert_eq!(
            serde_json::to_value(&crews[1].row).unwrap()["trips"],
            json!([
                { "customer_name": "", "origin": "釧路", "dest": "大阪", "kind": "unload" },
                { "customer_name": "得意先丙", "origin": "釧路", "dest": "帯広", "kind": "load" },
                { "customer_name": "", "origin": "釧路", "dest": "福岡", "kind": "transit" },
            ])
        );
        // 行・乗務員・所属未確定 (その中の明細も) は変わらない
        assert_eq!(book.unassigned, base.unassigned);
        assert_eq!(without_trips(book), without_trips(base));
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
        assert_eq!(a[1].crews.len(), 3);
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

    fn d(y: i32, m: u32, dd: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, dd).unwrap()
    }

    /// 運行 1 件 (始業・終業はデジタコの壁時計)
    fn run(driver: u128, vehicle: u128, out: Option<&str>, back: Option<&str>) -> DtakoOp {
        DtakoOp {
            garage_in_at: back.map(at),
            ..op(driver, Some(vehicle), Some("1"), out)
        }
    }

    #[test]
    fn operations_run_on_every_day_they_overlap() {
        assert_eq!(
            running_range(d(2026, 12, 8)),
            (at("2026-11-24T00:00:00Z"), at("2026-12-09T00:00:00Z"))
        );
        // 11/25 出庫・12/05 帰庫: 11/25〜12/05 の各日に掛かる
        let long = run(
            1,
            501,
            Some("2026-11-25T08:00:00Z"),
            Some("2026-12-05T18:00:00Z"),
        );
        let on = |o: &DtakoOp, days: &[NaiveDate]| -> Vec<bool> {
            days.iter().map(|day| runs_on(o, *day)).collect()
        };
        assert_eq!(
            on(
                &long,
                &[
                    d(2026, 11, 24),
                    d(2026, 11, 25),
                    d(2026, 12, 1),
                    d(2026, 12, 5),
                    d(2026, 12, 6)
                ]
            ),
            [false, true, true, true, false]
        );
        // 帰庫が無ければ出発で代える。帰庫ちょうど 00:00 は次の日に掛からない
        let edge = DtakoOp {
            departure_at: Some(at("2026-12-04T08:00:00Z")),
            return_at: Some(at("2026-12-06T00:00:00Z")),
            ..run(1, 501, None, None)
        };
        assert_eq!(on(&edge, &[d(2026, 12, 5), d(2026, 12, 6)]), [true, false]);
        // 12/04 出庫・帰庫なし: 12/08 に掛かる。始業の 14 日後の日 (12/18) まで、15 日後は見ない
        let open = run(1, 501, Some("2026-12-04T08:00:00Z"), None);
        assert_eq!(
            on(
                &open,
                &[
                    d(2026, 12, 3),
                    d(2026, 12, 8),
                    d(2026, 12, 18),
                    d(2026, 12, 19)
                ]
            ),
            [false, true, true, false]
        );
        // 始業の無い運行は SQL が運行日で拾ったもの
        assert!(runs_on(&run(1, 501, None, None), d(2026, 12, 8)));
    }

    /// 営業所 A (900)。車両 501 "040"・503 "7"。佐藤 (101)・田中 (104)
    fn multi_day_db(ops: Vec<DtakoOp>, records: Vec<TenkoRec>) -> DbVehicleBook {
        DbVehicleBook {
            book: DbBook {
                records,
                operations: ops,
                employees: vec![emp(1, "佐藤", Some("101")), emp(4, "田中", Some("104"))],
                offices: vec![office(900, "A")],
                sources: vec![src(SOURCE_DTAKO_OFFICE, "1", 900)],
            },
            vehicles: vec![vehicle(501, "040", Some("1")), vehicle(503, "7", Some("1"))],
            links: vec![],
            entries: vec![],
            car_registrations: vec![],
        }
    }

    /// 車検証の登録年月日より前の日は、その車両を載せない (運行があっても。乗務員は所属未確定へ)
    #[test]
    fn vehicles_are_hidden_before_registration() {
        let mut db = multi_day_db(
            vec![run(1, 501, Some("2026-12-08T08:00:00Z"), None)],
            vec![],
        );
        db.vehicles.push(vehicle(502, "12", Some("1")));
        db.vehicles.push(vehicle(504, "9", Some("2")));
        db.car_registrations = vec![
            // 501 "車040": 全角・空白混じりの番号。登録日 12/09 (別の行の読めない日は除く)
            ("車　０４０".into(), Some(d(2026, 12, 9))),
            ("車040".into(), None),
            // 503 "車7": 登録日 12/08 (古い方)
            ("車7".into(), Some(d(2026, 12, 8))),
            ("車 7".into(), Some(d(2027, 1, 1))),
            // 502 "車12": 日が読めない → 今どおり
            ("車12".into(), None),
            // 504 "車9" (載らない営業所): 登録日前なら件数にも数えない
            ("車9".into(), Some(d(2026, 12, 9))),
            // どの車両にも結び付かない
            ("車99".into(), Some(d(2026, 12, 9))),
        ];

        // 12/08: 501 は登録日の前日 → 出さない。503 は当日 → 出す
        let book = build(d(2026, 12, 8), &db, None);
        let shown: Vec<_> = book.offices[0]
            .vehicles
            .iter()
            .map(|v| (v.vehicle_cd.as_str(), v.registered_on))
            .collect();
        assert_eq!(shown, [("12", None), ("7", Some(d(2026, 12, 8)))]);
        assert_eq!(book.unplaced_vehicle_count, 0);
        // 501 の運行の乗務員は所属未確定 (車両が載らない)
        assert_eq!(book.unassigned.len(), 1);
        assert_eq!(book.unassigned[0].reason, VehicleReason::VehicleUnmapped);
        assert_eq!(
            book.carins,
            CarinsStats {
                vehicles: 4,
                linked: 4,
                hidden: 2
            }
        );
        let v = serde_json::to_value(&book).unwrap();
        assert_eq!(
            v["offices"][0]["vehicles"][1]["registered_on"],
            "2026-12-08"
        );
        assert_eq!(v["offices"][0]["vehicles"][0]["registered_on"], Value::Null);
        assert!(v.get("carins").is_none());

        // 12/09: 登録日の当日 → 出す
        db.book.operations = vec![run(1, 501, Some("2026-12-09T08:00:00Z"), None)];
        let book = build(d(2026, 12, 9), &db, None);
        let shown: Vec<_> = book.offices[0]
            .vehicles
            .iter()
            .map(|v| (v.vehicle_cd.as_str(), v.operated))
            .collect();
        assert_eq!(shown, [("040", true), ("12", false), ("7", false)]);
        assert_eq!(book.unplaced_vehicle_count, 1);
        assert!(book.unassigned.is_empty());
        assert_eq!(book.carins.hidden, 0);
    }

    #[test]
    fn multi_day_operation_is_on_the_days_between() {
        // 11/25 出庫・12/05 帰庫。12/01 (JST) の点呼: 乗務前 2 件・区別なし・乗務後
        let db = multi_day_db(
            vec![run(
                1,
                501,
                Some("2026-11-25T08:00:00Z"),
                Some("2026-12-05T18:00:00Z"),
            )],
            vec![
                rec(1, "normal", "2026-12-01T03:00:00Z"),
                rec(1, "pre_operation", "2026-12-01T10:00:00Z"),
                rec(1, "post_operation", "2026-12-01T09:00:00Z"),
                rec(1, "pre_operation", "2026-11-30T22:00:00Z"),
            ],
        );
        let book = build(d(2026, 12, 1), &db, None);
        let v = &book.offices[0].vehicles;
        assert_eq!((v[0].vehicle_cd.as_str(), v[0].operated), ("040", true));
        assert!(!v[1].operated);
        let crew = &v[0].crews[0];
        assert_eq!(
            (crew.row.name.as_str(), crew.source, crew.operations.len()),
            ("佐藤", CrewSource::Dtako, 1)
        );
        // 出庫・帰庫はその日の外: 乗務前・乗務後は種別で (どちらも最も早い 1 件)。残りは others
        let t = |x: &Tenko| x.recorded_at;
        assert_eq!(
            crew.row.pre.as_ref().map(t),
            Some(at("2026-11-30T22:00:00Z"))
        );
        assert_eq!(
            crew.row.post.as_ref().map(t),
            Some(at("2026-12-01T09:00:00Z"))
        );
        let others: Vec<_> = crew.row.others.iter().map(t).collect();
        assert_eq!(
            others,
            [at("2026-12-01T03:00:00Z"), at("2026-12-01T10:00:00Z")]
        );
        assert_eq!(crew.row.garage_out_at, Some(at("2026-11-25T08:00:00Z")));
        assert!(book.unassigned.is_empty());

        // 12/06 は帰庫の後: 運行なし (点呼だけの佐藤は所属未確定)
        let book = build(d(2026, 12, 6), &db, None);
        assert!(book.offices[0].vehicles.iter().all(|v| !v.operated));
        assert_eq!(book.unassigned.len(), 1);
        assert_eq!(
            serde_json::to_value(book.unassigned[0].reason).unwrap(),
            "no_vehicle"
        );
    }

    #[test]
    fn ichiban_only_vehicle_is_operated() {
        // 佐藤: 12/04 出庫・帰庫なし (車 040)。田中: デジタコに無く、一番星に車輌C 0007 の明細だけ
        let db = multi_day_db(
            vec![run(1, 501, Some("2026-12-04T08:00:00Z"), None)],
            vec![
                rec(4, "pre_operation", "2026-12-07T22:00:00Z"),
                rec(4, "post_operation", "2026-12-08T10:00:00Z"),
            ],
        );
        let ichiban = Ichiban {
            trips: vec![
                trip("101", "0040", "得意先甲"),
                trip("104", "7", "得意先乙"),
            ],
            ..Ichiban::default()
        };
        let book = build(day(), &db, Some(&ichiban));
        let v = &book.offices[0].vehicles;
        // 車 040: 佐藤は 1 行 (デジタコ)。明細も付く
        assert_eq!(v[0].crews.len(), 1);
        assert_eq!(v[0].crews[0].source, CrewSource::Dtako);
        assert_eq!(customers(&v[0].crews[0].row), ["得意先甲"]);
        // 帰庫が無い: 乗務前・乗務後は種別で (佐藤は点呼なし)
        assert!(v[0].crews[0].row.pre.is_none() && v[0].crews[0].row.post.is_none());
        // 車 7: 一番星だけで運行あり。点呼は乗務員で結ぶ
        assert!(v[1].operated);
        let crew = &v[1].crews[0];
        assert_eq!(
            (crew.row.name.as_str(), crew.source),
            ("田中", CrewSource::Ichiban)
        );
        assert!(crew.operations.is_empty() && crew.row.garage_in_at.is_none());
        assert_eq!(
            crew.row.pre.as_ref().map(|x| x.recorded_at),
            Some(at("2026-12-07T22:00:00Z"))
        );
        assert_eq!(
            crew.row.post.as_ref().map(|x| x.recorded_at),
            Some(at("2026-12-08T10:00:00Z"))
        );
        assert_eq!(customers(&crew.row), ["得意先乙"]);
        let json = serde_json::to_value(&book).unwrap();
        assert_eq!(json["offices"][0]["vehicles"][1]["operated"], true);
        assert_eq!(
            json["offices"][0]["vehicles"][1]["crews"][0]["source"],
            "ichiban"
        );
        assert_eq!(
            json["offices"][0]["vehicles"][1]["crews"][0]["operations"],
            json!([])
        );
        assert!(book.unassigned.is_empty());
    }

    /// 点呼 (時刻は JST の壁時計で書き、本物の UTC に直して入れる)
    fn jst(n: u128, ty: &str, wall: &str) -> TenkoRec {
        TenkoRec {
            recorded_at: at(wall) - chrono::Duration::hours(9),
            ..rec(n, ty, wall)
        }
    }

    /// 取り消した点呼は載せない (乗務後の欄にも others にも。取り消した点呼だけの人は所属未確定にもしない)。
    /// 中止 (アルコール検知) は載せる
    #[test]
    fn cancelled_tenko_is_left_out() {
        let cancel = |r: TenkoRec, reason: &str| TenkoRec {
            status: "cancelled".into(),
            cancel_reason: Some(reason.into()),
            ..r
        };
        // 佐藤: 12/18 出庫 (その日の外)・12/19 09:00 帰庫。12:50 の乗務前は取消 (帰庫の後でも乗務後に入れない)
        let mut db = multi_day_db(
            vec![run(
                1,
                501,
                Some("2026-12-18T08:00:00Z"),
                Some("2026-12-19T09:00:00Z"),
            )],
            vec![
                cancel(
                    jst(1, "pre_operation", "2026-12-19T12:50:00Z"),
                    "運行管理者が通話に出なかったため乗務員が中止",
                ),
                cancel(
                    jst(4, "pre_operation", "2026-12-19T15:08:00Z"),
                    "点呼でれず",
                ),
            ],
        );
        let book = build(d(2026, 12, 19), &db, None);
        let crew = &book.offices[0].vehicles[0].crews[0];
        assert_eq!(crew.row.name, "佐藤");
        assert_eq!(
            (crew.row.pre.as_ref(), crew.row.post.as_ref()),
            (None, None)
        );
        assert!(crew.row.others.is_empty());
        assert!(book.unassigned.is_empty());

        // 乗務後 (09:10) は載り、アルコール検知の中止 (15:00) は乗務前に載る
        db.book.records.extend([
            jst(1, "post_operation", "2026-12-19T09:10:00Z"),
            cancel(
                jst(1, "pre_operation", "2026-12-19T15:00:00Z"),
                "アルコール検知",
            ),
        ]);
        let book = build(d(2026, 12, 19), &db, None);
        let row = &book.offices[0].vehicles[0].crews[0].row;
        let t = |x: &Tenko| x.recorded_at;
        assert_eq!(row.post.as_ref().map(t), Some(at("2026-12-19T00:10:00Z")));
        assert_eq!(row.pre.as_ref().map(t), Some(at("2026-12-19T06:00:00Z")));
        assert!(row.others.is_empty());
    }

    #[test]
    fn one_row_per_operation_with_tenko_per_row() {
        let t = |h: &str| Some(format!("2026-12-08T{h}:00Z"));
        let r = |driver: u128, vehicle: u128, out: &str, back: &str| {
            run(driver, vehicle, t(out).as_deref(), t(back).as_deref())
        };
        let mut db = multi_day_db(
            vec![
                // 佐藤: 始業点呼 → A (06:00〜10:00) → B (10:20〜13:00) → 終業点呼
                r(1, 503, "10:20", "13:00"),
                r(1, 501, "06:00", "10:00"),
                // 田中: A (14:00〜15:00) → 点呼 1 件 → B (15:20〜16:00)
                r(4, 501, "14:00", "15:00"),
                r(4, 503, "15:20", "16:00"),
                // 山田: A (16:30〜17:00) → 点呼 2 件 → B (17:20〜18:00)
                r(7, 501, "16:30", "17:00"),
                r(7, 503, "17:20", "18:00"),
                // 伊藤: B の遠隔地 (05:00〜07:00、点呼なし) → A (08:00〜09:00)
                r(8, 503, "05:00", "07:00"),
                r(8, 501, "08:00", "09:00"),
            ],
            vec![
                jst(1, "pre_operation", "2026-12-08T05:50:00Z"),
                jst(1, "post_operation", "2026-12-08T13:30:00Z"),
                jst(4, "pre_operation", "2026-12-08T15:05:00Z"),
                jst(7, "post_operation", "2026-12-08T17:03:00Z"),
                jst(7, "pre_operation", "2026-12-08T17:10:00Z"),
                jst(8, "pre_operation", "2026-12-08T07:50:00Z"),
                jst(8, "post_operation", "2026-12-08T09:10:00Z"),
            ],
        );
        db.book.employees.extend([
            emp(7, "山田", Some("107")),
            emp(8, "伊藤", Some("108")),
            emp(9, "小林", Some("109")),
            emp(10, "加藤", Some("110")),
        ]);
        let ichiban = Ichiban {
            trips: vec![
                // 車 7 に一番星だけの乗務員が 2 人 (名前順で最後に並ぶ)
                trip("109", "7", "得意先甲"),
                trip("110", "7", "得意先乙"),
                // 佐藤の車 040 の明細は、佐藤の車 040 の最初の行にだけ
                trip("101", "40", "得意先丙"),
            ],
            ..Ichiban::default()
        };
        let book = build(day(), &db, Some(&ichiban));
        let v = &book.offices[0].vehicles;
        let wall = |x: &Option<Tenko>| {
            x.as_ref().map(|x| {
                (x.recorded_at + chrono::Duration::hours(9))
                    .format("%H:%M")
                    .to_string()
            })
        };
        let rows = |n: usize| -> Vec<_> {
            v[n].crews
                .iter()
                .map(|c| {
                    (
                        c.row.name.as_str(),
                        c.source,
                        c.row.garage_out_at.map(|o| o.format("%H:%M").to_string()),
                        wall(&c.row.pre),
                        wall(&c.row.post),
                        c.row.others.len(),
                        customers(&c.row),
                    )
                })
                .collect()
        };
        let s = |x: &str| Some(x.to_owned());
        let dt = CrewSource::Dtako;
        // 車 040 (A): 運行 1 件 = 1 行で出庫の早い順
        assert_eq!(
            rows(0),
            [
                // 始業点呼 → A → B → 終業点呼: A の pre だけ (post は空)
                (
                    "佐藤",
                    dt,
                    s("06:00"),
                    s("05:50"),
                    None,
                    0,
                    vec!["得意先丙"]
                ),
                // 伊藤: 遠隔地の運行の後。運行の間の 07:50 はこの行の pre
                ("伊藤", dt, s("08:00"), s("07:50"), s("09:10"), 0, vec![]),
                // 田中: 運行の間の点呼が 1 件なら次の行の pre (この行の post は空)
                ("田中", dt, s("14:00"), None, None, 0, vec![]),
                // 山田: 運行の間に 2 件。最も早いものがこの行の post (最も遅いものは次の行の pre)
                ("山田", dt, s("16:30"), None, s("17:03"), 0, vec![]),
            ]
        );
        // 車 7 (B)
        assert_eq!(
            rows(1),
            [
                // 遠隔地の運行 (点呼なし) は隣の行から借りない
                ("伊藤", dt, s("05:00"), None, None, 0, vec![]),
                // B の post = 終業点呼、pre は空
                ("佐藤", dt, s("10:20"), None, s("13:30"), 0, vec![]),
                ("田中", dt, s("15:20"), s("15:05"), None, 0, vec![]),
                // 運行の間の最も遅いものが pre
                ("山田", dt, s("17:20"), s("17:10"), None, 0, vec![]),
                (
                    "加藤",
                    CrewSource::Ichiban,
                    None,
                    None,
                    None,
                    0,
                    vec!["得意先乙"]
                ),
                (
                    "小林",
                    CrewSource::Ichiban,
                    None,
                    None,
                    None,
                    0,
                    vec!["得意先甲"]
                ),
            ]
        );
        assert!(book.unassigned.is_empty());
    }

    #[test]
    fn link_kind_parses_two_values() {
        assert_eq!(LinkKind::parse("pre"), Some(LinkKind::Pre));
        assert_eq!(LinkKind::parse("post"), Some(LinkKind::Post));
        assert_eq!(LinkKind::parse("normal"), None);
        assert_eq!(serde_json::to_value(LinkKind::Post).unwrap(), "post");
    }

    const UNKO_A: &str = "U1-2026-12-08T06:00:00Z";
    const UNKO_B: &str = "U1-2026-12-08T10:20:00Z";

    /// 佐藤: 始業点呼 P (05:50) → A (車 040、06:00〜10:00) → B (車 7、10:20〜13:00、中に区別なし N 12:00) → 終業点呼 Q (13:30)。
    /// 自動では A の pre = P・B の post = Q で、A の post・B の pre は空 (N は A の others)。車 7 には一番星だけの小林も
    fn link_db(links: Vec<TenkoLink>) -> (DbVehicleBook, Ichiban) {
        let t = |h: &str| Some(format!("2026-12-08T{h}:00Z"));
        let with_id = |n: u128, r: TenkoRec| TenkoRec { id: id(n), ..r };
        let mut db = multi_day_db(
            vec![
                run(1, 503, t("10:20").as_deref(), t("13:00").as_deref()),
                run(1, 501, t("06:00").as_deref(), t("10:00").as_deref()),
            ],
            vec![
                with_id(11, jst(1, "pre_operation", "2026-12-08T05:50:00Z")),
                with_id(12, jst(1, "post_operation", "2026-12-08T13:30:00Z")),
                with_id(13, jst(1, "normal", "2026-12-08T12:00:00Z")),
            ],
        );
        db.book.employees.push(emp(9, "小林", Some("109")));
        db.links = links;
        let ichiban = Ichiban {
            trips: vec![trip("109", "7", "得意先甲")],
            ..Ichiban::default()
        };
        (db, ichiban)
    }

    fn link(unko: &str, kind: LinkKind, rec: Option<u128>, created: &str) -> TenkoLink {
        TenkoLink {
            unko_no: unko.into(),
            employee_id: id(1),
            kind,
            tenko_record_id: rec.map(id),
            reason: "中継".into(),
            changed_by_name: "管理者甲".into(),
            created_at: at(created),
        }
    }

    fn ids(t: &[Tenko]) -> Vec<Uuid> {
        t.iter().map(|x| x.id).collect()
    }

    #[test]
    fn borrowed_tenko_replaces_the_slot_and_stays_in_its_row() {
        let (db, ichiban) = link_db(vec![
            // B の pre: 古い行は NULL、最新の行で A の始業点呼 P を借りる
            link(UNKO_B, LinkKind::Pre, None, "2026-12-08T05:00:00Z"),
            link(UNKO_B, LinkKind::Pre, Some(11), "2026-12-08T06:00:00Z"),
            // B の post: 自動の Q を、どの pre・post にも入っていない N に置き換える (Q は B の others へ)
            link(UNKO_B, LinkKind::Post, Some(13), "2026-12-08T06:00:00Z"),
            // A の post: その日の記録に無い点呼 → 自動のまま
            link(UNKO_A, LinkKind::Post, Some(99), "2026-12-08T06:00:00Z"),
        ]);
        let book = build(day(), &db, Some(&ichiban));
        let v = &book.offices[0].vehicles;
        let a = &v[0].crews[0];
        let b = &v[1].crews[0];
        assert_eq!(v[1].crews[1].row.name, "小林");
        let pre_id = |c: &CrewRow| c.row.pre.as_ref().map(|t| t.id);
        let post_id = |c: &CrewRow| c.row.post.as_ref().map(|t| t.id);

        // A: pre の P はそのまま (二重に出す)。借りられた N は others から消える
        assert_eq!((pre_id(a), post_id(a)), (Some(id(11)), None));
        assert!(a.row.others.is_empty());
        assert!(a.pre_link.is_none() && a.post_link.is_none());

        // B: pre = P (出どころは A の車両と運行NO)・post = N (どこにも入っていなかった → null)。元の Q は others
        assert_eq!((pre_id(b), post_id(b)), (Some(id(11)), Some(id(13))));
        assert_eq!(ids(&b.row.others), [id(12)]);
        assert_eq!(
            b.pre_link,
            Some(LinkInfo {
                source_vehicle_cd: Some("040".into()),
                source_unko_no: Some(UNKO_A.into()),
                reason: "中継".into(),
                changed_by_name: "管理者甲".into(),
                created_at: at("2026-12-08T06:00:00Z"),
            })
        );
        let post = b.post_link.as_ref().unwrap();
        assert_eq!(
            (&post.source_vehicle_cd, &post.source_unko_no),
            (&None, &None)
        );

        // 応答では Row の欄と同じ階層に pre_link / post_link
        let crew = serde_json::to_value(b).unwrap();
        assert_eq!(crew["pre"]["id"], json!(id(11)));
        assert_eq!(
            crew["pre_link"],
            json!({ "source_vehicle_cd": "040", "source_unko_no": UNKO_A, "reason": "中継",
                    "changed_by_name": "管理者甲", "created_at": "2026-12-08T06:00:00Z" })
        );
        assert_eq!(serde_json::to_value(a).unwrap()["pre_link"], Value::Null);
    }

    #[test]
    fn latest_null_link_stops_borrowing() {
        let (db, ichiban) = link_db(vec![
            link(UNKO_B, LinkKind::Pre, None, "2026-12-08T07:00:00Z"),
            link(UNKO_B, LinkKind::Pre, Some(11), "2026-12-08T06:00:00Z"),
            // 同じ時刻なら後の行
            link(UNKO_A, LinkKind::Post, Some(13), "2026-12-08T06:00:00Z"),
            link(UNKO_A, LinkKind::Post, None, "2026-12-08T06:00:00Z"),
        ]);
        let book = build(day(), &db, Some(&ichiban));
        let v = &book.offices[0].vehicles;
        let (a, b) = (&v[0].crews[0], &v[1].crews[0]);
        // 自動の結果のまま
        assert_eq!(a.row.pre.as_ref().map(|t| t.id), Some(id(11)));
        assert!(a.row.post.is_none() && a.post_link.is_none());
        assert_eq!(ids(&a.row.others), [id(13)]);
        assert!(b.row.pre.is_none() && b.pre_link.is_none());
        assert_eq!(b.row.post.as_ref().map(|t| t.id), Some(id(12)));
    }

    #[test]
    fn tiny_operations_are_not_rows() {
        let with_km = |o: DtakoOp, km: Option<f64>| DtakoOp {
            total_distance: km,
            ..o
        };
        let db = multi_day_db(
            vec![
                // 佐藤: 04:18 → 16:49 の運行と、帰庫の直後の 39 秒・0 km の運行 (行にしない)
                with_km(
                    run(
                        1,
                        501,
                        Some("2026-12-07T04:18:39Z"),
                        Some("2026-12-07T16:49:30Z"),
                    ),
                    Some(250.0),
                ),
                with_km(
                    run(
                        1,
                        501,
                        Some("2026-12-07T16:50:47Z"),
                        Some("2026-12-07T16:51:26Z"),
                    ),
                    Some(0.0),
                ),
                // 距離が無い 1 分の運行も除く
                run(
                    1,
                    501,
                    Some("2026-12-07T17:30:00Z"),
                    Some("2026-12-07T17:31:00Z"),
                ),
                // 田中: 4 分でも 3 km 走った運行・6 分で 0 km の運行は行にする
                with_km(
                    run(
                        4,
                        503,
                        Some("2026-12-07T08:00:00Z"),
                        Some("2026-12-07T08:04:00Z"),
                    ),
                    Some(3.0),
                ),
                with_km(
                    run(
                        4,
                        503,
                        Some("2026-12-07T09:00:00Z"),
                        Some("2026-12-07T09:06:00Z"),
                    ),
                    Some(0.0),
                ),
            ],
            // 佐藤の乗務後は 16:55 (JST)。除いた運行の帰庫 (17:31) の後ではなく、本当の運行の乗務後
            vec![rec(1, "post_operation", "2026-12-07T07:55:00Z")],
        );
        let book = build(d(2026, 12, 7), &db, None);
        assert_eq!(book.ignored_operation_count, 2);
        let v = &book.offices[0].vehicles;
        let units: Vec<Vec<&str>> = v
            .iter()
            .map(|v| {
                v.crews
                    .iter()
                    .flat_map(|c| c.operations.iter().map(|o| o.unko_no.as_str()))
                    .collect()
            })
            .collect();
        assert_eq!(
            units,
            [
                vec!["U1-2026-12-07T04:18:39Z"],
                vec!["U4-2026-12-07T08:00:00Z", "U4-2026-12-07T09:00:00Z"]
            ]
        );
        let crew = &v[0].crews[0];
        assert_eq!(crew.row.garage_in_at, Some(at("2026-12-07T16:49:30Z")));
        assert_eq!(
            crew.row.post.as_ref().map(|t| t.recorded_at),
            Some(at("2026-12-07T07:55:00Z"))
        );
        assert!(book.unassigned.is_empty());
        let json = serde_json::to_value(&book).unwrap();
        assert_eq!(json["ignored_operation_count"], 2);

        // 空の運行だけの日: 車両は運行なし、乗務員は所属未確定にも出ない
        let db = multi_day_db(
            vec![run(
                1,
                501,
                Some("2026-12-07T16:50:47Z"),
                Some("2026-12-07T16:51:26Z"),
            )],
            vec![],
        );
        let book = build(d(2026, 12, 7), &db, None);
        assert_eq!(book.ignored_operation_count, 1);
        assert!(book.offices[0].vehicles.iter().all(|v| !v.operated));
        assert!(book.unassigned.is_empty());
    }

    /// 手書き: 行ごとの row_key で結ぶ (デジタコの行 = 運行NO / 一番星だけの行 / 車両の行。運行の無い車両にも付く)。
    /// 自動の値はそのまま
    #[test]
    fn entries_attach_by_row_key() {
        use crate::entry::EntrySlot;
        let (mut db, ichiban) = link_db(vec![]);
        db.vehicles.push(vehicle(506, "5", Some("1")));
        let e = |row: &str, slot, key: &str, c: Option<Value>| BookEntry {
            row_key: row.into(),
            slot,
            entry_key: key.into(),
            content: c,
            reason: "電話点呼".into(),
            changed_by_name: "管理者甲".into(),
            created_at: at("2026-12-09T01:00:00Z"),
        };
        db.entries = vec![
            e(
                UNKO_A,
                EntrySlot::Crew,
                "",
                Some(json!({ "name": "佐藤 (代)" })),
            ),
            e(
                UNKO_A,
                EntrySlot::Mid,
                "m1",
                Some(json!({ "time": "08:00" })),
            ),
            e(
                "ichiban:7:109",
                EntrySlot::Pre,
                "",
                Some(json!({ "time": "07:00" })),
            ),
            e(
                "vehicle:5",
                EntrySlot::Status,
                "",
                Some(json!({ "text": "車検" })),
            ),
            // 消した手書きは出ない
            e(UNKO_B, EntrySlot::Post, "", None),
            // どの行にも当たらない鍵は捨てる
            e(
                "vehicle:404",
                EntrySlot::Status,
                "",
                Some(json!({ "text": "x" })),
            ),
        ];
        let book = build(day(), &db, Some(&ichiban));
        let v = &book.offices[0].vehicles;
        let keys: Vec<_> = v.iter().map(|v| v.row_key.as_str()).collect();
        assert_eq!(keys, ["vehicle:040", "vehicle:5", "vehicle:7"]);
        let a = &v[0].crews[0];
        assert_eq!(a.row_key, UNKO_A);
        assert_eq!(
            a.entries.crew.as_ref().unwrap().content,
            json!({ "name": "佐藤 (代)" })
        );
        assert_eq!(a.entries.mid.len(), 1);
        // 自動の値は消さない
        assert_eq!(a.row.name, "佐藤");
        assert!(a.row.pre.is_some());
        // 運行の無い車両の行
        assert!(!v[1].operated && v[1].crews.is_empty());
        assert_eq!(
            v[1].entries.status.as_ref().unwrap().content,
            json!({ "text": "車検" })
        );
        let b = &v[2].crews[0];
        assert_eq!(b.row_key, UNKO_B);
        assert_eq!(b.entries, RowEntries::default());
        let kobayashi = &v[2].crews[1];
        assert_eq!(kobayashi.row_key, "ichiban:7:109");
        assert_eq!(
            kobayashi.entries.pre.as_ref().unwrap().content,
            json!({ "time": "07:00" })
        );
        assert_eq!(v[0].entries, RowEntries::default());
        let json = serde_json::to_value(&book).unwrap();
        let crew = &json["offices"][0]["vehicles"][0]["crews"][0];
        assert_eq!(crew["row_key"], UNKO_A);
        assert_eq!(crew["entries"]["crew"]["changed_by_name"], "管理者甲");
        assert_eq!(crew["entries"]["mid"][0]["entry_key"], "m1");

        // driver_cd の無い一番星だけの行は起きない (運転手C で結ぶ) が、鍵は空の driver_cd でも作れる
        let mut offices = book.offices.clone();
        offices[0].vehicles[2].crews[1].row.driver_cd = None;
        apply_entries(&mut offices, &[]);
        assert_eq!(offices[0].vehicles[2].crews[1].row_key, "ichiban:7:");
    }

    /// 営業所ごとの手書き: 伝達事項 (`notice:`) と手で足した車両の行 (`added-row:` の定義 + `added:` の欄)
    #[test]
    fn office_notice_and_added_rows() {
        use crate::entry::EntrySlot::{self, *};
        let office = |n: u128, cd: &str| OfficeVehicles {
            office_id: id(n),
            office_name: format!("営業所{n}"),
            company_name: None,
            vehicles: vec![VehicleRow {
                vehicle_cd: cd.into(),
                vehicle_name: String::new(),
                operated: false,
                crews: vec![],
                registered_on: None,
                row_key: String::new(),
                entries: RowEntries::default(),
            }],
            notice: None,
            added_rows: vec![],
        };
        let mut offices = vec![office(1, "5"), office(2, "6")];
        let (a, b) = (id(1), id(2));
        let (u1, u2, u3, u4) = (id(11), id(12), id(13), id(14));
        let e = |row: String, slot: EntrySlot, c: Option<Value>, t: &str| BookEntry {
            row_key: row,
            slot,
            entry_key: String::new(),
            content: c,
            reason: "電話".into(),
            changed_by_name: "管理者甲".into(),
            created_at: at(t),
        };
        let text = |s: &str| Some(json!({ "text": s }));
        let entries = vec![
            e(
                format!("notice:{a}"),
                Status,
                text("凍結注意"),
                "2026-12-08T00:00:00Z",
            ),
            e(
                format!("notice:{a}"),
                Status,
                text("路面凍結"),
                "2026-12-08T01:00:00Z",
            ),
            // B の伝達事項は消した
            e(
                format!("notice:{b}"),
                Status,
                text("x"),
                "2026-12-08T00:00:00Z",
            ),
            e(format!("notice:{b}"), Status, None, "2026-12-08T01:00:00Z"),
            // A に足した行: u2 → u1 (定義の時刻順。同じ時刻は row_key 順で u3 が u2 の後)
            e(
                format!("added-row:{a}:{u1}"),
                Status,
                text("釧路 100 あ 1"),
                "2026-12-08T03:00:00Z",
            ),
            e(
                format!("added-row:{a}:{u2}"),
                Status,
                text("札幌 200 い 2"),
                "2026-12-08T02:00:00Z",
            ),
            e(
                format!("added-row:{a}:{u3}"),
                Status,
                text("帯広 300 う 3"),
                "2026-12-08T02:00:00Z",
            ),
            // 消した行は出ない (欄が残っていても)
            e(
                format!("added-row:{a}:{u4}"),
                Status,
                text("消"),
                "2026-12-08T01:00:00Z",
            ),
            e(
                format!("added-row:{a}:{u4}"),
                Status,
                None,
                "2026-12-08T02:00:00Z",
            ),
            e(
                format!("added:{a}:{u4}"),
                Crew,
                Some(json!({ "name": "乙" })),
                "2026-12-08T01:00:00Z",
            ),
            // 足した行の欄
            e(
                format!("added:{a}:{u1}"),
                Crew,
                Some(json!({ "name": "佐藤" })),
                "2026-12-08T03:00:00Z",
            ),
            e(
                format!("added:{a}:{u1}"),
                Pre,
                Some(json!({ "time": "07:00" })),
                "2026-12-08T03:00:00Z",
            ),
            // 車両の行の手書きは今どおり
            e(
                "vehicle:5".into(),
                Status,
                text("車検"),
                "2026-12-08T00:00:00Z",
            ),
        ];
        apply_entries(&mut offices, &entries);
        let (oa, ob) = (&offices[0], &offices[1]);
        assert_eq!(
            oa.notice.as_ref().unwrap().content,
            json!({ "text": "路面凍結" })
        );
        assert!(ob.notice.is_none() && ob.added_rows.is_empty());
        let labels: Vec<_> = oa
            .added_rows
            .iter()
            .map(|r| r.vehicle_label.as_str())
            .collect();
        assert_eq!(labels, ["札幌 200 い 2", "帯広 300 う 3", "釧路 100 あ 1"]);
        let r1 = &oa.added_rows[2];
        assert_eq!(r1.row_key, format!("added:{a}:{u1}"));
        assert_eq!(r1.definition.content, json!({ "text": "釧路 100 あ 1" }));
        assert_eq!(
            r1.entries.crew.as_ref().unwrap().content,
            json!({ "name": "佐藤" })
        );
        assert_eq!(
            r1.entries.pre.as_ref().unwrap().content,
            json!({ "time": "07:00" })
        );
        assert_eq!(oa.added_rows[0].entries, RowEntries::default());
        assert_eq!(
            oa.vehicles[0].entries.status.as_ref().unwrap().content,
            json!({ "text": "車検" })
        );
        assert_eq!(ob.vehicles[0].entries, RowEntries::default());
        // 応答の形: notice は無ければ出さず、added_rows は空でも配列
        let ja = serde_json::to_value(oa).unwrap();
        assert_eq!(ja["notice"]["content"]["text"], "路面凍結");
        assert_eq!(ja["added_rows"][2]["vehicle_label"], "釧路 100 あ 1");
        assert_eq!(
            ja["added_rows"][2]["definition"]["changed_by_name"],
            "管理者甲"
        );
        assert_eq!(
            ja["added_rows"][2]["entries"]["crew"]["content"]["name"],
            "佐藤"
        );
        let jb = serde_json::to_value(ob).unwrap();
        assert!(jb.get("notice").is_none());
        assert_eq!(jb["added_rows"], json!([]));

        // 定義の content に text が無くても (検査を通らない形) 落ちずに空の車番
        apply_entries(
            &mut offices,
            &[e(
                format!("added-row:{b}:{u1}"),
                Status,
                Some(json!({})),
                "2026-12-08T00:00:00Z",
            )],
        );
        assert_eq!(offices[1].added_rows[0].vehicle_label, "");
        assert!(offices[0].notice.is_none() && offices[0].added_rows.is_empty());
    }

    /// 手書き 1 行 (`created_at` は時刻だけ変える)
    fn book_entry(
        row: &str,
        slot: crate::entry::EntrySlot,
        c: Option<Value>,
        created: &str,
    ) -> BookEntry {
        BookEntry {
            row_key: row.into(),
            slot,
            entry_key: String::new(),
            content: c,
            reason: "分けない運行".into(),
            changed_by_name: "管理者甲".into(),
            created_at: at(created),
        }
    }

    fn merge(unko: &str, on: bool, created: &str) -> BookEntry {
        book_entry(
            &format!("merge:{unko}"),
            crate::entry::EntrySlot::Status,
            on.then(|| json!({ "text": "merge" })),
            created,
        )
    }

    fn unko_nos(c: &CrewRow) -> Vec<&str> {
        c.operations.iter().map(|o| o.unko_no.as_str()).collect()
    }

    const M_A: &str = "U1-2026-12-08T06:00:00Z";
    const M_B: &str = "U1-2026-12-08T10:20:00Z";
    const M_C: &str = "U1-2026-12-08T13:30:00Z";

    /// 佐藤 (車 040): 始業点呼 11 (05:50) → A (06:00〜10:00) → 14 乗務後 (10:05)・13 区別なし (10:10)・15 乗務前 (10:15) →
    /// B (10:20〜13:00) → 16 乗務後 (13:10)・17 乗務前 (13:20) → C (13:30〜15:00) → 終業点呼 12 (15:10)。
    /// 一番星の明細 1 件。A と B に手書きの乗務員
    fn merge_db(merges: Vec<BookEntry>) -> DbVehicleBook {
        use crate::entry::EntrySlot;
        let t = |h: &str| Some(format!("2026-12-08T{h}:00Z"));
        let r = |out: &str, back: &str| run(1, 501, t(out).as_deref(), t(back).as_deref());
        let with_id = |n: u128, r: TenkoRec| TenkoRec { id: id(n), ..r };
        let mut db = multi_day_db(
            vec![
                r("13:30", "15:00"),
                r("06:00", "10:00"),
                r("10:20", "13:00"),
            ],
            vec![
                with_id(11, jst(1, "pre_operation", "2026-12-08T05:50:00Z")),
                with_id(14, jst(1, "post_operation", "2026-12-08T10:05:00Z")),
                with_id(13, jst(1, "normal", "2026-12-08T10:10:00Z")),
                with_id(15, jst(1, "pre_operation", "2026-12-08T10:15:00Z")),
                with_id(16, jst(1, "post_operation", "2026-12-08T13:10:00Z")),
                with_id(17, jst(1, "pre_operation", "2026-12-08T13:20:00Z")),
                with_id(12, jst(1, "post_operation", "2026-12-08T15:10:00Z")),
            ],
        );
        db.entries = merges;
        for (unko, name) in [(M_A, "佐藤 (A)"), (M_B, "佐藤 (B)")] {
            db.entries.push(book_entry(
                unko,
                EntrySlot::Crew,
                Some(json!({ "name": name })),
                "2026-12-08T00:00:00Z",
            ));
        }
        db
    }

    fn pre_post(c: &CrewRow) -> (Option<Uuid>, Option<Uuid>) {
        (
            c.row.pre.as_ref().map(|t| t.id),
            c.row.post.as_ref().map(|t| t.id),
        )
    }

    /// merge: で同じ乗務員・同じ車両の続く運行を 1 行にまとめる (3 つも連鎖)。出庫 = 最初・帰庫 = 最後・
    /// 乗務前・乗務後は選び直し、間の点呼は他へ。row_key は最初の運行で、後ろの運行の手書きは出ない
    #[test]
    fn merged_operations_make_one_row() {
        let ichiban = Ichiban {
            trips: vec![trip("101", "40", "得意先甲")],
            ..Ichiban::default()
        };
        // 既定は分ける (merge: が無い・最新が NULL・text が merge でない)
        let db = merge_db(vec![
            merge(M_B, true, "2026-12-08T01:00:00Z"),
            merge(M_B, false, "2026-12-08T02:00:00Z"),
            book_entry(
                &format!("merge:{M_C}"),
                crate::entry::EntrySlot::Status,
                Some(json!({ "text": "休車" })),
                "2026-12-08T01:00:00Z",
            ),
        ]);
        let book = build(day(), &db, Some(&ichiban));
        let crews = &book.offices[0].vehicles[0].crews;
        let got: Vec<_> = crews.iter().map(unko_nos).collect();
        assert_eq!(got, [vec![M_A], vec![M_B], vec![M_C]]);

        // A・B・C をまとめる
        let db = merge_db(vec![
            merge(M_B, true, "2026-12-08T01:00:00Z"),
            merge(M_C, true, "2026-12-08T01:00:00Z"),
        ]);
        let book = build(day(), &db, Some(&ichiban));
        let crews = &book.offices[0].vehicles[0].crews;
        assert_eq!(crews.len(), 1);
        let c = &crews[0];
        assert_eq!(unko_nos(c), [M_A, M_B, M_C]);
        assert_eq!(c.source, CrewSource::Dtako);
        assert_eq!(
            (c.row.garage_out_at, c.row.garage_in_at),
            (
                Some(at("2026-12-08T06:00:00Z")),
                Some(at("2026-12-08T15:00:00Z"))
            )
        );
        assert_eq!(pre_post(c), (Some(id(11)), Some(id(12))));
        assert_eq!(ids(&c.row.others), [id(14), id(13), id(15), id(16), id(17)]);
        assert_eq!(customers(&c.row), ["得意先甲"]);
        assert_eq!(c.row_key, M_A);
        assert_eq!(
            c.entries.crew.as_ref().map(|e| &e.content),
            Some(&json!({ "name": "佐藤 (A)" }))
        );
        assert!(book.unassigned.is_empty());
        // 応答: operations は出庫の順に 3 件
        let crew = serde_json::to_value(c).unwrap();
        assert_eq!(crew["operations"].as_array().unwrap().len(), 3);
        assert_eq!(crew["operations"][2]["unko_no"], M_C);
        assert_eq!(crew["garage_in_at"], "2026-12-08T15:00:00Z");

        // B だけまとめる: [A+B] と [C]。点呼は行ごとに選び直す
        let db = merge_db(vec![merge(M_B, true, "2026-12-08T01:00:00Z")]);
        let book = build(day(), &db, Some(&ichiban));
        let crews = &book.offices[0].vehicles[0].crews;
        let got: Vec<_> = crews.iter().map(unko_nos).collect();
        assert_eq!(got, [vec![M_A, M_B], vec![M_C]]);
        assert_eq!(crews[0].row.garage_in_at, Some(at("2026-12-08T13:00:00Z")));
        assert_eq!(pre_post(&crews[0]), (Some(id(11)), Some(id(16))));
        assert_eq!(ids(&crews[0].row.others), [id(14), id(13), id(15)]);
        assert_eq!(pre_post(&crews[1]), (Some(id(17)), Some(id(12))));
        assert_eq!(crews[1].row_key, M_C);
    }

    /// まとめた行の借りた点呼: 乗務前は最初の運行・乗務後は最後の運行の運行NO のものが効く (間の運行のものは効かない)
    #[test]
    fn merged_row_borrows_by_first_and_last_operation() {
        let mut db = merge_db(vec![
            merge(M_B, true, "2026-12-08T01:00:00Z"),
            merge(M_C, true, "2026-12-08T01:00:00Z"),
        ]);
        db.links = vec![
            link(M_A, LinkKind::Pre, Some(15), "2026-12-08T06:00:00Z"),
            link(M_B, LinkKind::Pre, Some(17), "2026-12-08T06:00:00Z"),
            link(M_B, LinkKind::Post, Some(16), "2026-12-08T06:00:00Z"),
            link(M_C, LinkKind::Post, Some(14), "2026-12-08T06:00:00Z"),
        ];
        let book = build(day(), &db, None);
        let c = &book.offices[0].vehicles[0].crews[0];
        assert_eq!(pre_post(c), (Some(id(15)), Some(id(14))));
        // 元の自動の点呼 (11・12) は他へ、借りた点呼 (15・14) は他から消える
        assert_eq!(ids(&c.row.others), [id(11), id(13), id(16), id(17), id(12)]);
        assert_eq!(
            c.pre_link.as_ref().map(|l| l.source_unko_no.clone()),
            Some(None)
        );
        assert!(c.post_link.is_some());

        // 自動の乗務後の出どころは最後の運行の運行NO
        let mut db = merge_db(vec![merge(M_B, true, "2026-12-08T01:00:00Z")]);
        db.links = vec![link(M_C, LinkKind::Pre, Some(16), "2026-12-08T06:00:00Z")];
        let book = build(day(), &db, None);
        let crews = &book.offices[0].vehicles[0].crews;
        assert_eq!(pre_post(&crews[1]).0, Some(id(16)));
        let l = crews[1].pre_link.as_ref().unwrap();
        assert_eq!(
            (l.source_vehicle_cd.as_deref(), l.source_unko_no.as_deref()),
            (Some("040"), Some(M_B))
        );
    }

    /// 直前の運行が別の乗務員 (車両の並び)・別の車両 (乗務員の並び)・無いときは、merge: があってもまとめない
    #[test]
    fn merge_needs_the_same_driver_and_vehicle_just_before() {
        let t = |h: &str| Some(format!("2026-12-08T{h}:00Z"));
        let r = |driver, vehicle, out: &str, back: &str| {
            run(driver, vehicle, t(out).as_deref(), t(back).as_deref())
        };
        let db = DbVehicleBook {
            entries: [
                // 佐藤 B: 車 040 の前は佐藤 A だが、佐藤の前は車 7 の Y
                "U1-2026-12-08T10:00:00Z",
                // 田中 X: 車 040 の前は佐藤 B
                "U4-2026-12-08T11:10:00Z",
                // 佐藤 C: 佐藤の前は B だが、車 040 の前は田中 X
                "U1-2026-12-08T12:00:00Z",
                // 佐藤 A: 前の運行が無い
                "U1-2026-12-08T06:00:00Z",
            ]
            .into_iter()
            .map(|u| merge(u, true, "2026-12-08T01:00:00Z"))
            .collect(),
            ..multi_day_db(
                vec![
                    r(1, 501, "06:00", "08:00"),
                    r(1, 503, "08:30", "09:00"),
                    r(1, 501, "10:00", "11:00"),
                    r(4, 501, "11:10", "11:50"),
                    r(1, 501, "12:00", "13:00"),
                ],
                vec![],
            )
        };
        let book = build(day(), &db, None);
        let v = &book.offices[0].vehicles;
        let rows = |n: usize| -> Vec<Vec<&str>> { v[n].crews.iter().map(unko_nos).collect() };
        assert_eq!(rows(0).len(), 4);
        assert!(rows(0).iter().all(|r| r.len() == 1));
        assert_eq!(rows(1), [vec!["U1-2026-12-08T08:30:00Z"]]);
    }

    /// 2 人乗務 (同じ運行NO を 2 人が持つ): 相方の同じ運行は飛ばして直前を見るので、2 人ともまとまる
    #[test]
    fn two_crew_operations_merge_for_both() {
        let t = |h: &str| Some(format!("2026-12-08T{h}:00Z"));
        let r = |driver, unko: &str, out: &str, back: &str| DtakoOp {
            unko_no: unko.into(),
            ..run(driver, 501, t(out).as_deref(), t(back).as_deref())
        };
        let db = DbVehicleBook {
            entries: vec![merge("Q", true, "2026-12-08T01:00:00Z")],
            ..multi_day_db(
                vec![
                    r(1, "P", "06:00", "10:00"),
                    r(4, "P", "06:00", "10:00"),
                    r(1, "Q", "10:20", "12:00"),
                    r(4, "Q", "10:20", "12:00"),
                ],
                vec![],
            )
        };
        let book = build(day(), &db, None);
        let crews = &book.offices[0].vehicles[0].crews;
        let got: Vec<_> = crews
            .iter()
            .map(|c| (c.row.name.as_str(), unko_nos(c)))
            .collect();
        assert_eq!(got, [("佐藤", vec!["P", "Q"]), ("田中", vec!["P", "Q"])]);
        assert!(crews.iter().all(|c| c.row_key == "P"));
    }
}

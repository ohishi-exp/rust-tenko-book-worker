//! 毎朝のメールの件名と本文 (HTML) を、車両の点呼簿 ([`VehicleBook`]) から組み立てる (純関数。DB にも binding にも触らない)。
//! 送るのは [`crate::morning_mail`]、確認用の口は `GET /api/tenko-book/mail-preview` (Refs ohishi-exp/nuxt-tenko-book#1)。
//!
//! 列は 車番 | 乗務員 | 運行状況 | 乗務前 (時刻・場所・方法・点呼者) | 中間 (時刻・方法) | 乗務後 (時刻・場所・方法・点呼者)。
//! 画面 (nuxt-tenko-book の `app/utils/tenko-book-table.ts` の `bookRow`・`buildBookView`) の判定のうち、
//! メールに要る分だけを写している:
//!
//! - 行の並び: 営業所ごとに、車両 (乗務員ごとに 1 行。乗務員が居なければ車両だけの 1 行) → 手で足した行。所属未確定は載せない
//! - 手書き (`entries`) がある欄は手書きを優先 (乗務員・運行状況・乗務前・乗務後。中間は自動と手書きを時刻順に並べる)
//! - 中間に入れる自動の点呼は、乗務前・乗務後に入らなかった点呼 (`others`) のうち電話点呼だけ
//! - 運行状況は一番星の「発地→着地」を重ねずに 1 行ずつ (発地も着地も空の明細は出さない)
//! - 点呼の時刻は本物の UTC を日本時間の「H:MM」に (日が違えば「MM/DD H:MM」)。手書きの時刻は「HH:MM」の時の先頭の 0 を落とす
//! - IT 点呼の点呼者は空 (画面と同じ)
//!
//! 画面と違うところ: 方法は丸の番号ではなく文字 ([`method_label`]。IT 点呼は「対面」にまとめず「IT」と出す)。
//! 乗務前・乗務後が空の欄は、乗務員がいる行だけ背景色と「—」で目立たせる (乗務員の無い車両だけの行は色なしの「—」)。
//! 借りた点呼 (`pre_link`・`post_link`) は時刻の横に「(借)」(手書きの欄には付けない)。
//!
//! 表の前に、載っている乗務員のうち顔認証の顔が未登録の人を営業所ごとに出す ([`face_unregistered`]。居なければ出さない)。
//!
//! 値はすべて [`esc`] でエスケープしてから HTML に入れる。

use std::collections::HashMap;

use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc};
use serde_json::Value;
use uuid::Uuid;

use crate::book::{Employee, Row, Tenko, Trip, TripKind};
use crate::entry::{EntryValue, RowEntries};
use crate::vehicle_book::{OfficeVehicles, VehicleBook};

/// 件名の接頭辞
pub const SUBJECT_PREFIX: &str = "【点呼簿】";
/// 点呼簿の画面 (`?date=YYYY-MM-DD` を付ける)
pub const BOOK_URL: &str = "https://tenko-book.ippoan.org/";
/// 無い欄の表示
const EMPTY: &str = "—";
/// 乗務員がいる行の、空の乗務前・乗務後の欄の背景色
const BLANK_BG: &str = "#fde2e2";
/// 表の枠
const CELL: &str = "border:1px solid #999;padding:2px 6px;vertical-align:top";

/// HTML に入れる文字列のエスケープ (改行は `<br>`)
pub fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            '\n' => out.push_str("<br>"),
            '\r' => {}
            c => out.push(c),
        }
    }
    out
}

const WEEKDAYS: [&str; 7] = ["月", "火", "水", "木", "金", "土", "日"];

/// 様式の日付 (「2026 年 12 月 8 日 ( 火 )」。画面の `bookDateLabel` と同じ)
pub fn date_label(date: NaiveDate) -> String {
    format!(
        "{} 年 {} 月 {} 日 ( {} )",
        date.year(),
        date.month(),
        date.day(),
        WEEKDAYS[date.weekday().num_days_from_monday() as usize]
    )
}

/// now (UNIX 時刻のミリ秒。Cron の予定の時刻) の日本時間での前日 (毎朝のメールの対象の日)。読めない時刻は `None`
pub fn yesterday_jst(now_ms: i64) -> Option<NaiveDate> {
    DateTime::<Utc>::from_timestamp_millis(now_ms)
        .map(|now| (now + Duration::hours(9)).date_naive() - Duration::days(1))
}

/// 点呼の方法の文字 (対面 / IT / 遠隔 / 電話。知らない値はそのまま)
pub fn method_label(method: &str) -> &str {
    match method {
        "通常点呼" | "対面点呼" => "対面",
        "IT点呼" => "IT",
        "電話点呼" => "電話",
        "遠隔点呼" => "遠隔",
        other => other,
    }
}

/// 手書きの方法 (様式の番号 1 対面 / 2 電話 / 3 遠隔。無ければ空)
fn manual_method(n: Option<u64>) -> &'static str {
    match n {
        Some(1) => "対面",
        Some(2) => "電話",
        Some(3) => "遠隔",
        _ => "",
    }
}

/// 「04:18」「12/08 03:10」の時の先頭の 0 を落とす
fn drop_leading_zero(time: &str) -> String {
    let (head, clock) = match time.rsplit_once(' ') {
        Some((d, c)) => (format!("{d} "), c),
        None => (String::new(), time),
    };
    let clock = match clock.strip_prefix('0') {
        Some(rest) if rest.len() == 4 => rest,
        _ => clock,
    };
    format!("{head}{clock}")
}

/// 点呼の時刻 (UTC → 日本時間の「H:MM」。日本時間の日付が date と違えば「MM/DD H:MM」)
fn tenko_time(at: DateTime<Utc>, date: NaiveDate) -> String {
    let jst = (at + Duration::hours(9)).naive_utc();
    let text = if jst.date() == date {
        jst.format("%H:%M").to_string()
    } else {
        jst.format("%m/%d %H:%M").to_string()
    };
    drop_leading_zero(&text)
}

/// content の文字列の項目 (無ければ空)
fn text<'a>(e: &'a EntryValue, key: &str) -> &'a str {
    e.content.get(key).and_then(Value::as_str).unwrap_or("")
}

/// 欄 1 つ (乗務前・中間・乗務後の点呼 1 件)
#[derive(Debug, Clone, PartialEq)]
struct Cell {
    time: String,
    location: String,
    method: String,
    manager: String,
    /// 並べる鍵 (日本時間の「YYYY-MM-DDTHH:MM」)
    at: String,
}

fn auto_cell(t: &Tenko, date: NaiveDate, borrowed: bool) -> Cell {
    let mut time = tenko_time(t.recorded_at, date);
    if borrowed {
        time.push_str(" (借)");
    }
    Cell {
        time,
        location: t.location.clone().unwrap_or_default(),
        method: method_label(&t.tenko_method).to_owned(),
        // IT 点呼の点呼者は空 (画面と同じ)
        manager: if t.tenko_method == "IT点呼" {
            String::new()
        } else {
            t.manager_name.clone().unwrap_or_default()
        },
        at: (t.recorded_at + Duration::hours(9))
            .naive_utc()
            .format("%Y-%m-%dT%H:%M")
            .to_string(),
    }
}

fn manual_cell(e: &EntryValue, date: NaiveDate) -> Cell {
    let time = text(e, "time");
    Cell {
        time: drop_leading_zero(time),
        location: text(e, "location").to_owned(),
        method: manual_method(e.content.get("method").and_then(Value::as_u64)).to_owned(),
        manager: text(e, "manager_name").to_owned(),
        at: format!("{date}T{time}"),
    }
}

/// 乗務前・乗務後の欄 (手書きがあれば手書き、無ければ点呼。どちらも無ければ `None`)
fn phase(
    t: Option<&Tenko>,
    manual: Option<&EntryValue>,
    borrowed: bool,
    date: NaiveDate,
) -> Option<Cell> {
    match manual {
        Some(e) => Some(manual_cell(e, date)),
        None => t.map(|t| auto_cell(t, date, borrowed)),
    }
}

/// 運行状況 (画面と同じ文言)。積み = 「発地→着地」(発地も着地も空の明細は出さない)、走行中 = 「<着地>向走行中」、
/// 降し = 「<着地>降し」(着地が空なら「走行中」・「降し」)。同じ文言は重ねない。
/// 並びは降し → 積み → 走行中で、降しと積みが両方あれば最初の降しと最初の積みを全角空白でつないで 1 行にする
fn trips(trips: &[Trip]) -> Vec<String> {
    let or = |s: &str| {
        if s.is_empty() {
            EMPTY.to_owned()
        } else {
            s.to_owned()
        }
    };
    let mut unload: Vec<String> = vec![];
    let mut load: Vec<String> = vec![];
    let mut transit: Vec<String> = vec![];
    for t in trips {
        let (line, out) = match t.kind {
            TripKind::Load if t.origin.is_empty() && t.dest.is_empty() => continue,
            TripKind::Load => (format!("{}→{}", or(&t.origin), or(&t.dest)), &mut load),
            TripKind::Unload => (format!("{}降し", t.dest), &mut unload),
            // 着地が空なら「走行中」だけ (「向」を付けない)
            TripKind::Transit if t.dest.is_empty() => ("走行中".to_owned(), &mut transit),
            TripKind::Transit => (format!("{}向走行中", t.dest), &mut transit),
        };
        if !out.contains(&line) {
            out.push(line);
        }
    }
    if !unload.is_empty() && !load.is_empty() {
        let first = load.remove(0);
        unload[0] = format!("{}\u{3000}{first}", unload[0]);
    }
    unload.into_iter().chain(load).chain(transit).collect()
}

/// 表の 1 行
#[derive(Debug, Clone, PartialEq)]
struct MailRow {
    vehicle: String,
    crew: String,
    trips: Vec<String>,
    pre: Option<Cell>,
    mid: Vec<Cell>,
    post: Option<Cell>,
}

/// 行の材料から表の 1 行 (画面の `bookRow`)。`links` は (乗務前を借りた, 乗務後を借りた)
fn mail_row(
    vehicle: &str,
    row: Option<&Row>,
    e: &RowEntries,
    links: (bool, bool),
    date: NaiveDate,
) -> MailRow {
    let mut mid: Vec<Cell> = row
        .map(|r| r.others.as_slice())
        .unwrap_or_default()
        .iter()
        .filter(|t| t.tenko_method == "電話点呼")
        .map(|t| auto_cell(t, date, false))
        .chain(e.mid.iter().map(|m| manual_cell(m, date)))
        .collect();
    mid.sort_by(|a, b| a.at.cmp(&b.at));
    MailRow {
        vehicle: vehicle.to_owned(),
        crew: match &e.crew {
            Some(c) => text(c, "name").to_owned(),
            None => row.map(|r| r.name.clone()).unwrap_or_default(),
        },
        trips: match &e.status {
            Some(s) => vec![text(s, "text").to_owned()],
            None => trips(row.map(|r| r.trips.as_slice()).unwrap_or_default()),
        },
        pre: phase(
            row.and_then(|r| r.pre.as_ref()),
            e.pre.as_ref(),
            links.0,
            date,
        ),
        mid,
        post: phase(
            row.and_then(|r| r.post.as_ref()),
            e.post.as_ref(),
            links.1,
            date,
        ),
    }
}

fn td(out: &mut String, text: &str, style: &str) {
    out.push_str(&format!("<td style=\"{CELL}{style}\">{text}</td>"));
}

/// 乗務前・乗務後の 4 列 (時刻・場所・方法・点呼者)。空なら乗務員がいる行だけ目立たせる
fn phase_tds(out: &mut String, cell: &Option<Cell>, staffed: bool) {
    match cell {
        Some(c) => {
            for v in [&c.time, &c.location, &c.method, &c.manager] {
                td(out, &esc(v), "");
            }
        }
        None => {
            let style = if staffed {
                format!(";background:{BLANK_BG}")
            } else {
                String::new()
            };
            for _ in 0..4 {
                td(out, EMPTY, &style);
            }
        }
    }
}

fn lines(values: impl Iterator<Item = String>) -> String {
    values.map(|v| esc(&v)).collect::<Vec<_>>().join("<br>")
}

fn table(out: &mut String, rows: &[MailRow]) {
    let th = |s: &str, attr: &str| format!("<th style=\"{CELL};background:#eee\"{attr}>{s}</th>");
    out.push_str("<table style=\"border-collapse:collapse;font-size:13px\"><thead><tr>");
    for h in ["車番", "乗務員", "運行状況"] {
        out.push_str(&th(h, " rowspan=\"2\""));
    }
    out.push_str(&th("乗務前", " colspan=\"4\""));
    out.push_str(&th("中間", " colspan=\"2\""));
    out.push_str(&th("乗務後", " colspan=\"4\""));
    out.push_str("</tr><tr>");
    for h in [
        "時刻",
        "場所",
        "方法",
        "点呼者",
        "時刻",
        "方法",
        "時刻",
        "場所",
        "方法",
        "点呼者",
    ] {
        out.push_str(&th(h, ""));
    }
    out.push_str("</tr></thead><tbody>");
    for r in rows {
        let staffed = !r.crew.is_empty();
        out.push_str("<tr>");
        td(out, &esc(&r.vehicle), "");
        td(out, &esc(&r.crew), "");
        td(out, &lines(r.trips.iter().cloned()), "");
        phase_tds(out, &r.pre, staffed);
        td(out, &lines(r.mid.iter().map(|c| c.time.clone())), "");
        td(out, &lines(r.mid.iter().map(|c| c.method.clone())), "");
        phase_tds(out, &r.post, staffed);
        out.push_str("</tr>");
    }
    out.push_str("</tbody></table>");
}

/// 営業所の見出し (「会社名 営業所名」)
fn office_heading(o: &OfficeVehicles) -> String {
    match &o.company_name {
        Some(c) => format!("{c} {}", o.office_name),
        None => o.office_name.clone(),
    }
}

/// 本人の部門 (一番星の部門名) が、載っている営業所と違うか。部門名の頭 (空白・括弧の前。「本社(サムコ)」→「本社」) が
/// 営業所の見出しに含まれなければ違う。部門が分からない人は違うとは言えないので `false`
fn other_office(department: Option<&str>, heading: &str) -> bool {
    department
        .and_then(|d| {
            d.split(['(', '（', ' ', '\u{3000}'])
                .find(|s| !s.is_empty())
        })
        .is_some_and(|head| !heading.contains(head))
}

/// メールに載る乗務員のうち、顔認証の顔が未登録の人 (営業所の見出し, 氏名)。1 人は最初に出た営業所に 1 回だけ。
/// 他の営業所の人 ([`other_office`]。応援で乗っただけ) は出さない。
/// 乗務員を手書きで直した行は、元の社員が乗ったとは限らないので数えない。削除された社員も出さない
fn face_unregistered(book: &VehicleBook, employees: &[Employee]) -> Vec<(String, Vec<String>)> {
    let mut rest: HashMap<Uuid, Option<&str>> = employees
        .iter()
        .filter(|e| e.active && !e.face_registered)
        .map(|e| (e.id, e.department.as_deref()))
        .collect();
    let mut out = vec![];
    for o in &book.offices {
        let heading = office_heading(o);
        let names: Vec<String> = o
            .vehicles
            .iter()
            .flat_map(|v| &v.crews)
            .filter(|c| {
                let id = &c.row.employee_id;
                c.entries.crew.is_none()
                    && rest.get(id).is_some_and(|d| !other_office(*d, &heading))
                    && rest.remove(id).is_some()
            })
            .map(|c| c.row.name.clone())
            .collect();
        if !names.is_empty() {
            out.push((heading, names));
        }
    }
    out
}

/// 件名と本文 (HTML)。`employees` は顔認証の登録の有無を見るための社員の一覧
pub fn compose(book: &VehicleBook, employees: &[Employee]) -> (String, String) {
    let date = book.date;
    let label = date_label(date);
    let subject = format!("{SUBJECT_PREFIX}{label} の点呼簿");
    let mut out = String::from(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"></head>\
         <body style=\"font-family:sans-serif\">",
    );
    out.push_str(&format!("<p>{} の点呼簿です。</p>", esc(&label)));
    out.push_str(&format!(
        "<p><a href=\"{BOOK_URL}?date={date}\">点呼簿の画面で開く</a></p>"
    ));
    if !book.ichiban.ok {
        out.push_str("<p>一番星を読めなかったため、運行状況は手書きの分だけです。</p>");
    }
    let faceless = face_unregistered(book, employees);
    if !faceless.is_empty() {
        out.push_str(&format!(
            "<p><b>顔認証が未登録の乗務員 ({} 名):</b><br>{}</p>",
            faceless.iter().map(|(_, names)| names.len()).sum::<usize>(),
            lines(
                faceless
                    .iter()
                    .map(|(office, names)| format!("{office}: {}", names.join("、")))
            )
        ));
    }
    // 所属未確定 (`book.unassigned`) はメールに載せない (画面だけ)
    if book.offices.is_empty() {
        out.push_str("<p>この日の点呼簿に載る車両はありません。</p>");
    }
    for o in &book.offices {
        out.push_str(&format!(
            "<h2 style=\"font-size:16px\">{}</h2>",
            esc(&office_heading(o))
        ));
        if let Some(n) = &o.notice {
            out.push_str(&format!(
                "<p><b>本日の伝達事項:</b><br>{}</p>",
                esc(text(n, "text"))
            ));
        }
        let mut rows = vec![];
        for v in &o.vehicles {
            if v.crews.is_empty() {
                rows.push(mail_row(
                    &v.vehicle_name,
                    None,
                    &v.entries,
                    (false, false),
                    date,
                ));
            }
            for c in &v.crews {
                let links = (c.pre_link.is_some(), c.post_link.is_some());
                rows.push(mail_row(
                    &v.vehicle_name,
                    Some(&c.row),
                    &c.entries,
                    links,
                    date,
                ));
            }
        }
        for a in &o.added_rows {
            rows.push(mail_row(
                &a.vehicle_label,
                None,
                &a.entries,
                (false, false),
                date,
            ));
        }
        table(&mut out, &rows);
    }
    out.push_str(
        "<p style=\"color:#666\">このメールは点呼簿から毎朝自動で送っています。</p></body></html>",
    );
    (subject, out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::book::{IchibanStatus, SelfDeclaration, Unassigned};
    use crate::vehicle_book::{
        AddedRow, CrewRow, CrewSource, LinkInfo, OfficeVehicles, VehicleReason, VehicleRow,
    };
    use serde_json::json;

    const DATE: &str = "2026-12-08";

    fn date() -> NaiveDate {
        DATE.parse().unwrap()
    }

    fn at(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    fn tenko(recorded_at: &str, method: &str, manager: Option<&str>) -> Tenko {
        Tenko {
            id: Uuid::from_u128(1),
            recorded_at: at(recorded_at),
            tenko_method: method.into(),
            alcohol_result: None,
            alcohol_value: None,
            manager_name: manager.map(Into::into),
            self_declaration: SelfDeclaration {
                illness: None,
                fatigue: None,
                sleep_deprivation: None,
            },
            daily_inspection: None,
            instruction: None,
            report_vehicle_road_status: None,
            report_driver_alternation: None,
            report_no_report: None,
            temperature: None,
            systolic: None,
            diastolic: None,
            location: Some("本社".into()),
            location_registered: false,
            location_derived: false,
            device_offices: vec![],
        }
    }

    fn row(name: &str) -> Row {
        Row {
            employee_id: Uuid::from_u128(9),
            name: name.into(),
            driver_cd: None,
            pre: None,
            post: None,
            normal: None,
            others: vec![],
            garage_out_at: None,
            garage_in_at: None,
            trips: vec![],
        }
    }

    fn entry(content: Value) -> EntryValue {
        EntryValue {
            entry_key: String::new(),
            content,
            reason: "理由".into(),
            changed_by_name: "管理者".into(),
            created_at: at("2026-12-08T01:00:00Z"),
        }
    }

    fn crew(r: Row) -> CrewRow {
        CrewRow {
            row: r,
            source: CrewSource::Dtako,
            operations: vec![],
            pre_link: None,
            post_link: None,
            row_key: "U1".into(),
            entries: RowEntries::default(),
        }
    }

    fn vehicle(name: &str, crews: Vec<CrewRow>) -> VehicleRow {
        VehicleRow {
            vehicle_cd: "1".into(),
            vehicle_name: name.into(),
            operated: !crews.is_empty(),
            crews,
            registered_on: None,
            row_key: "vehicle:1".into(),
            entries: RowEntries::default(),
        }
    }

    fn office(company: Option<&str>, vehicles: Vec<VehicleRow>) -> OfficeVehicles {
        OfficeVehicles {
            office_id: Uuid::from_u128(3),
            office_name: "第一営業所".into(),
            company_name: company.map(Into::into),
            vehicles,
            notice: None,
            added_rows: vec![],
        }
    }

    fn book(
        offices: Vec<OfficeVehicles>,
        unassigned: Vec<Unassigned<VehicleReason>>,
    ) -> VehicleBook {
        VehicleBook {
            date: date(),
            offices,
            unassigned,
            unplaced_vehicle_count: 0,
            ignored_operation_count: 0,
            ichiban: IchibanStatus {
                ok: true,
                truncated: false,
            },
            carins: Default::default(),
        }
    }

    fn link() -> LinkInfo {
        LinkInfo {
            source_vehicle_cd: None,
            source_unko_no: None,
            reason: "中継".into(),
            changed_by_name: "管理者".into(),
            created_at: at("2026-12-08T01:00:00Z"),
        }
    }

    /// `<td …>中身</td>` の中身を順に
    fn cells(html: &str) -> Vec<String> {
        html.split("<td ")
            .skip(1)
            .map(|s| {
                let s = &s[s.find('>').unwrap() + 1..];
                s[..s.find("</td>").unwrap()].to_owned()
            })
            .collect()
    }

    fn blank_cells(html: &str) -> usize {
        html.matches(&format!("background:{BLANK_BG}\">{EMPTY}</td>"))
            .count()
    }

    #[test]
    fn escapes_html_and_breaks_lines() {
        assert_eq!(
            esc("<a href=\"x\">'&'</a>\r\nb"),
            "&lt;a href=&quot;x&quot;&gt;&#39;&amp;&#39;&lt;/a&gt;<br>b"
        );
    }

    #[test]
    fn dates_and_times() {
        assert_eq!(date_label(date()), "2026 年 12 月 8 日 ( 火 )");
        assert_eq!(
            date_label("2026-12-13".parse().unwrap()),
            "2026 年 12 月 13 日 ( 日 )"
        );
        // 22:00 UTC (= 07:00 日本時間) に走ると、日本時間の前日
        let ms = |s: &str| at(s).timestamp_millis();
        assert_eq!(
            yesterday_jst(ms("2026-12-08T22:00:00Z")),
            "2026-12-08".parse().ok()
        );
        assert_eq!(
            yesterday_jst(ms("2026-12-08T14:59:00Z")),
            "2026-12-07".parse().ok()
        );
        assert_eq!(yesterday_jst(i64::MAX), None);
        // 時刻: 同じ日は H:MM、違う日は MM/DD H:MM
        assert_eq!(tenko_time(at("2026-12-07T22:05:00Z"), date()), "7:05");
        assert_eq!(tenko_time(at("2026-12-08T03:30:00Z"), date()), "12:30");
        assert_eq!(tenko_time(at("2026-12-08T18:10:00Z"), date()), "12/09 3:10");
        assert_eq!(drop_leading_zero("07:05"), "7:05");
        assert_eq!(drop_leading_zero(""), "");
    }

    #[test]
    fn methods_are_words() {
        for (m, want) in [
            ("通常点呼", "対面"),
            ("対面点呼", "対面"),
            ("IT点呼", "IT"),
            ("電話点呼", "電話"),
            ("遠隔点呼", "遠隔"),
            ("その他", "その他"),
        ] {
            assert_eq!(method_label(m), want);
        }
        for (n, want) in [
            (Some(1), "対面"),
            (Some(2), "電話"),
            (Some(3), "遠隔"),
            (Some(4), ""),
            (None, ""),
        ] {
            assert_eq!(manual_method(n), want);
        }
    }

    #[test]
    fn subject_link_heading_notice_and_columns() {
        let mut r = row("佐藤 一郎");
        r.pre = Some(tenko("2026-12-07T22:05:00Z", "IT点呼", Some("判定者")));
        r.post = Some(tenko("2026-12-08T09:00:00Z", "遠隔点呼", Some("運行 管理")));
        r.others = vec![
            tenko("2026-12-08T05:00:00Z", "電話点呼", Some("甲")),
            // 電話点呼でないものは中間に入れない
            tenko("2026-12-08T04:00:00Z", "対面点呼", Some("乙")),
        ];
        r.trips = vec![
            Trip {
                customer_name: "得意先".into(),
                origin: "札幌".into(),
                dest: "苫小牧".into(),
                kind: TripKind::Load,
            },
            Trip {
                customer_name: "".into(),
                origin: "札幌".into(),
                dest: "苫小牧".into(),
                kind: TripKind::Load,
            },
            Trip {
                customer_name: "".into(),
                origin: "".into(),
                dest: "".into(),
                kind: TripKind::Load,
            },
            Trip {
                customer_name: "".into(),
                origin: "千歳".into(),
                dest: "".into(),
                kind: TripKind::Load,
            },
        ];
        let mut o = office(Some("甲<社>"), vec![vehicle("車 12-34", vec![crew(r)])]);
        o.notice = Some(entry(json!({ "text": "凍結注意\n速度を落とす" })));
        let (subject, html) = compose(&book(vec![o], vec![]), &[]);
        assert_eq!(subject, "【点呼簿】2026 年 12 月 8 日 ( 火 ) の点呼簿");
        assert!(html.contains("<a href=\"https://tenko-book.ippoan.org/?date=2026-12-08\">"));
        assert!(html.contains(">甲&lt;社&gt; 第一営業所</h2>"));
        assert!(html.contains("<b>本日の伝達事項:</b><br>凍結注意<br>速度を落とす</p>"));
        assert!(html.contains("<th style=\"border:1px solid #999;padding:2px 6px;vertical-align:top;background:#eee\" colspan=\"4\">乗務前</th>"));
        assert!(!html.contains("一番星を読めなかった"));
        assert!(!html.contains("所属未確定"));
        assert_eq!(
            cells(&html),
            [
                "車 12-34",
                "佐藤 一郎",
                "札幌→苫小牧<br>千歳→—",
                // 乗務前: IT 点呼の点呼者は空
                "7:05",
                "本社",
                "IT",
                "",
                // 中間: 電話点呼だけ
                "14:00",
                "電話",
                "18:00",
                "本社",
                "遠隔",
                "運行 管理",
            ]
        );
        assert_eq!(blank_cells(&html), 0);
    }

    fn t(kind: TripKind, origin: &str, dest: &str) -> Trip {
        Trip {
            customer_name: "".into(),
            origin: origin.into(),
            dest: dest.into(),
            kind,
        }
    }

    /// 運行状況の 3 種類の文言: 積み「発地→着地」・走行中「<着地>向走行中」・降し「<着地>降し」。
    /// 降しと積みが両方あれば最初どうしを全角空白で 1 行に。並びは降し → 積み → 走行中
    #[test]
    fn trip_lines_by_kind() {
        use TripKind::{Load, Transit, Unload};
        assert_eq!(
            trips(&[t(Transit, "札幌", "福岡"), t(Transit, "", "")]),
            ["福岡向走行中", "走行中"]
        );
        assert_eq!(
            trips(&[t(Unload, "札幌", "福岡"), t(Unload, "", "")]),
            ["福岡降し", "降し"]
        );
        assert_eq!(
            trips(&[
                t(Transit, "", "大阪"),
                t(Load, "博多", "広島"),
                t(Unload, "", "福岡"),
                t(Load, "広島", "岡山"),
                t(Unload, "", "福岡"),
                t(Unload, "", "門司"),
                t(Load, "", ""),
            ]),
            [
                "福岡降し\u{3000}博多→広島",
                "門司降し",
                "広島→岡山",
                "大阪向走行中"
            ]
        );
        // 積みだけなら今どおり
        assert_eq!(trips(&[t(Load, "", "苫小牧")]), ["—→苫小牧"]);
    }

    #[test]
    fn manual_entries_win_and_borrowed_is_marked() {
        let mut r = row("自動の名前");
        r.pre = Some(tenko("2026-12-07T21:00:00Z", "対面点呼", Some("自動")));
        r.post = Some(tenko("2026-12-08T10:00:00Z", "対面点呼", Some("借りた人")));
        r.others = vec![tenko("2026-12-08T03:00:00Z", "電話点呼", None)];
        r.trips = vec![Trip {
            customer_name: "".into(),
            origin: "a".into(),
            dest: "b".into(),
            kind: TripKind::Load,
        }];
        let mut c = crew(r);
        c.pre_link = Some(link());
        c.post_link = Some(link());
        c.entries = RowEntries {
            crew: Some(entry(json!({ "name": "手書きの名前" }))),
            status: Some(entry(json!({ "text": "休車<点検>" }))),
            pre: Some(entry(
                json!({ "time": "06:30", "location": "車庫", "method": 2, "manager_name": "電話の人" }),
            )),
            post: None,
            mid: vec![
                EntryValue {
                    entry_key: "m2".into(),
                    ..entry(json!({ "time": "13:00", "method": 3 }))
                },
                EntryValue {
                    entry_key: "m1".into(),
                    ..entry(json!({ "time": "08:00" }))
                },
            ],
        };
        let (_, html) = compose(
            &book(vec![office(None, vec![vehicle("車1", vec![c])])], vec![]),
            &[],
        );
        assert!(html.contains(">第一営業所</h2>"));
        assert_eq!(
            cells(&html),
            [
                "車1",
                "手書きの名前",
                "休車&lt;点検&gt;",
                // 乗務前は手書き (借りた印は付けない)
                "6:30",
                "車庫",
                "電話",
                "電話の人",
                // 中間: 手書き 8:00 → 自動 12:00 → 手書き 13:00
                "8:00<br>12:00<br>13:00",
                "<br>電話<br>遠隔",
                // 乗務後は借りた点呼
                "19:00 (借)",
                "本社",
                "対面",
                "借りた人",
            ]
        );
    }

    #[test]
    fn blank_phases_stand_out_only_on_crewed_rows() {
        // 乗務員の居ない車両の行・手で足した行 (乗務員なし) は色なし、乗務員の居る行は乗務前・乗務後の 8 欄を目立たせる
        let mut o = office(
            Some("甲社"),
            vec![
                vehicle("空車", vec![]),
                vehicle("車2", vec![crew(row("鈴木"))]),
            ],
        );
        o.added_rows = vec![AddedRow {
            row_key: "added:x".into(),
            vehicle_label: "臨時 99".into(),
            definition: entry(json!({ "text": "臨時 99" })),
            entries: RowEntries {
                crew: Some(entry(json!({ "name": "代走" }))),
                ..RowEntries::default()
            },
        }];
        let (_, html) = compose(&book(vec![o], vec![]), &[]);
        let c = cells(&html);
        assert_eq!(c.len(), 13 * 3);
        assert_eq!(&c[..3], ["空車", "", ""]);
        assert_eq!(c[13], "車2");
        assert_eq!(&c[26..28], ["臨時 99", "代走"]);
        // 鈴木の行と代走の行 (手書きの乗務員) の 8 欄ずつ
        assert_eq!(blank_cells(&html), 16);
        assert_eq!(html.matches(&format!(">{EMPTY}</td>")).count(), 24);
    }

    #[test]
    fn unassigned_is_left_out() {
        let mut r = row("未確定 太郎");
        r.pre = Some(tenko("2026-12-07T22:00:00Z", "対面点呼", None));
        let unassigned = vec![
            Unassigned {
                row: r,
                ichiban_dept: None,
                dtako_office: None,
                reason: VehicleReason::NoVehicle,
            },
            Unassigned {
                row: row("未確定 花子"),
                ichiban_dept: None,
                dtako_office: None,
                reason: VehicleReason::VehicleUnmapped,
            },
        ];
        // 所属未確定しか無い日は「載る車両はありません」で、表も氏名も出さない
        let mut b = book(vec![], unassigned.clone());
        b.ichiban.ok = false;
        let (_, html) = compose(&b, &[]);
        assert!(html.contains("一番星を読めなかったため"));
        assert!(html.contains("<p>この日の点呼簿に載る車両はありません。</p>"));
        assert!(!html.contains("所属未確定"));
        assert!(!html.contains("<table"));
        assert!(!html.contains("未確定 太郎"));
        assert!(!html.contains("理由"));
        // 営業所があれば営業所の表だけ (所属未確定の行は足さない)
        let (_, html) = compose(
            &book(
                vec![office(None, vec![vehicle("車1", vec![crew(row("鈴木"))])])],
                unassigned,
            ),
            &[],
        );
        assert!(!html.contains("載る車両はありません"));
        assert!(!html.contains("所属未確定"));
        assert!(!html.contains("未確定 花子"));
        assert_eq!(html.matches("<table").count(), 1);
        assert_eq!(cells(&html).len(), 13);
    }

    #[test]
    fn face_unregistered_crews_are_listed_once_per_person() {
        let emp = |n: u128, active: bool, face_registered: bool| Employee {
            id: Uuid::from_u128(n),
            name: String::new(),
            driver_cd: None,
            active,
            face_registered,
            department: None,
        };
        let who = |n: u128, name: &str| {
            crew(Row {
                employee_id: Uuid::from_u128(n),
                ..row(name)
            })
        };
        // 手書きで乗務員を直した行は数えない
        let mut fixed = who(5, "直す前");
        fixed.entries.crew = Some(entry(json!({ "name": "代走" })));
        let offices = vec![
            office(
                Some("甲社"),
                vec![
                    vehicle("車1", vec![who(1, "未登録<一>"), who(2, "登録済み")]),
                    vehicle("車2", vec![who(1, "未登録<一>"), who(3, "未登録二")]),
                    vehicle("車3", vec![who(4, "退職者"), fixed]),
                ],
            ),
            office(None, vec![vehicle("車4", vec![who(1, "未登録<一>")])]),
            office(Some("乙社"), vec![vehicle("車5", vec![who(6, "未登録三")])]),
        ];
        let employees = [
            emp(1, true, false),
            emp(2, true, true),
            emp(3, true, false),
            emp(4, false, false),
            emp(5, true, false),
            emp(6, true, false),
            // その日の点呼簿に居ない人は出さない
            emp(7, true, false),
        ];
        let (_, html) = compose(&book(offices.clone(), vec![]), &employees);
        assert!(html.contains(
            "<p><b>顔認証が未登録の乗務員 (3 名):</b><br>\
             甲社 第一営業所: 未登録&lt;一&gt;、未登録二<br>乙社 第一営業所: 未登録三</p>"
        ));
        // 全員登録済みなら見出しごと出さない
        let (_, html) = compose(&book(offices, vec![]), &[emp(1, true, true)]);
        assert!(!html.contains("顔認証が未登録"));
    }

    #[test]
    fn face_unregistered_skips_people_of_other_offices() {
        let osaka = "甲社 大阪営業所";
        for (dept, heading, want) in [
            (Some("大阪"), osaka, false),
            (Some("諸富"), osaka, true),
            (Some("本社(支部)"), "甲社 本社営業所", false),
            (Some("本社　乙社"), "乙社 本社営業所", false),
            // 部門が分からない人は出す側に残す
            (Some("　"), osaka, false),
            (None, osaka, false),
        ] {
            assert_eq!(other_office(dept, heading), want, "{dept:?} {heading}");
        }
        // 先に他の営業所の車に乗っていても、自分の営業所の側に出る
        let office_named = |name: &str, crews| OfficeVehicles {
            office_name: name.into(),
            ..office(Some("甲社"), vec![vehicle("車", crews)])
        };
        let who = |n: u128, name: &str| {
            crew(Row {
                employee_id: Uuid::from_u128(n),
                ..row(name)
            })
        };
        let emp = |n: u128, department: &str| Employee {
            id: Uuid::from_u128(n),
            name: String::new(),
            driver_cd: None,
            active: true,
            face_registered: false,
            department: Some(department.into()),
        };
        let b = book(
            vec![
                office_named("北九州営業所", vec![who(1, "大阪の人"), who(2, "諸富の人")]),
                office_named("大阪営業所", vec![who(1, "大阪の人")]),
            ],
            vec![],
        );
        assert_eq!(
            face_unregistered(&b, &[emp(1, "大阪"), emp(2, "諸富")]),
            [(osaka.to_owned(), vec!["大阪の人".to_owned()])]
        );
    }

    #[test]
    fn empty_book_says_so() {
        let (_, html) = compose(&book(vec![], vec![]), &[]);
        assert!(html.contains("<p>この日の点呼簿に載る車両はありません。</p>"));
        assert!(html.ends_with("</body></html>"));
    }
}

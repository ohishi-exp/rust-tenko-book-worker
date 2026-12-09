//! 電子車検証 (`alc_api.car_inspection`、alc-migrations 048) の登録年月日を、デジタコの車両に結ぶ (純関数)。
//!
//! 車検証の日付は元号・年・月・日の 4 列の TEXT (`令和`/`平成`/`昭和`、`令 和` のような空白混じり、年の「元」、全角数字がありうる)。
//! 番号は `EntryNoCarNo` (登録番号。`CarNo` は車台番号なので使わない)。1 台に複数の行 (更新・変更のたび) がある。
//!
//! 結び方: 正規化した ([`normalize_plate`]) デジタコの `vehicle_name` と `EntryNoCarNo` が丸ごと一致する行の、
//! 読める登録年月日のうち最も古い日をその車両の登録日にする ([`Registrations::registered_on`])。

use std::collections::HashMap;

use chrono::NaiveDate;

/// 番号の正規化: 空白 (半角・全角) を除き、全角の数字・英字・ダッシュを半角にする。
/// ippoan/alc-carins-worker `crates/carins/src/maintenance/vehicles.rs` の `normalize_registration_number`
/// (全角の数字・ダッシュ) に、空白の除去と全角の英字を足したもの
pub fn normalize_plate(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| match c {
            '０'..='９' | 'Ａ'..='Ｚ' | 'ａ'..='ｚ' => {
                char::from_u32(c as u32 - 0xFEE0).unwrap_or(c)
            }
            '－' | 'ー' | '‐' | '−' => '-',
            other => other,
        })
        .collect()
}

/// 元号の日付を西暦にする。読めなければ `None`。
/// ippoan/alc-carins-worker `crates/carins/src/plate_history.rs` の `grant_date` の写し
/// (kit に無いため。数字の正規化は [`normalize_plate`] を使う)
pub fn grant_date(era: &str, y: &str, m: &str, d: &str) -> Option<NaiveDate> {
    let base = match normalize_plate(era).as_str() {
        "令和" => 2018,
        "平成" => 1988,
        "昭和" => 1925,
        _ => return None,
    };
    let num = |s: &str| -> Option<u32> {
        let s = normalize_plate(s);
        if s == "元" {
            return Some(1);
        }
        s.parse().ok()
    };
    NaiveDate::from_ymd_opt(base + num(y)? as i32, num(m)?, num(d)?)
}

/// 正規化した番号 → 読める登録年月日のうち最も古い日 (車検証はあるが日が読めなければ `None`)
#[derive(Debug, Default)]
pub struct Registrations(HashMap<String, Option<NaiveDate>>);

impl Registrations {
    /// 車検証の行 (番号, 登録年月日) から作る。番号が空 (正規化して空) の行は捨てる
    pub fn new(rows: &[(String, Option<NaiveDate>)]) -> Self {
        let mut map: HashMap<String, Option<NaiveDate>> = HashMap::new();
        for (plate, date) in rows {
            let key = normalize_plate(plate);
            if key.is_empty() {
                continue;
            }
            let slot = map.entry(key).or_default();
            *slot = match (*slot, *date) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
        }
        Self(map)
    }

    /// 車両の名前 (= 登録番号) の車検証: 一致が無い → `None`、一致はあるが日が読めない → `Some(None)`
    pub fn registered_on(&self, vehicle_name: &str) -> Option<Option<NaiveDate>> {
        self.0.get(&normalize_plate(vehicle_name)).copied()
    }
}

/// 載せるか: 登録日がある車両は、その日より前には出さない (登録日の当日からは出す)
pub fn shown_on(date: NaiveDate, registered_on: Option<NaiveDate>) -> bool {
    registered_on.is_none_or(|r| date >= r)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(y: i32, m: u32, dd: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, dd).unwrap()
    }

    #[test]
    fn era_dates() {
        assert_eq!(grant_date("令和", "6", "4", "1"), Some(d(2024, 4, 1)));
        assert_eq!(grant_date("平成", "31", "4", "30"), Some(d(2019, 4, 30)));
        assert_eq!(grant_date("昭和", "64", "1", "7"), Some(d(1989, 1, 7)));
        // 空白混じりの元号・元年・全角数字・前後の空白
        assert_eq!(grant_date("令 和", "元", "５", "１"), Some(d(2019, 5, 1)));
        assert_eq!(
            grant_date("令　和", " ７", "１２ ", "　９"),
            Some(d(2025, 12, 9))
        );
        // 読めない: 知らない元号・空・数字でない・ありえない日
        assert_eq!(grant_date("大正", "1", "1", "1"), None);
        assert_eq!(grant_date("", "", "", ""), None);
        assert_eq!(grant_date("令和", "x", "1", "1"), None);
        assert_eq!(grant_date("令和", "1", "", "1"), None);
        assert_eq!(grant_date("令和", "1", "1", "-"), None);
        assert_eq!(grant_date("令和", "5", "2", "30"), None);
    }

    #[test]
    fn plates_are_normalized() {
        assert_eq!(normalize_plate("帯広 100 あ 12-34"), "帯広100あ12-34");
        assert_eq!(
            normalize_plate("帯広　１００　あ　１２－３４"),
            "帯広100あ12-34"
        );
        assert_eq!(normalize_plate("ＡＢｃ‐1−2ー3"), "ABc-1-2-3");
        assert_eq!(normalize_plate("   "), "");
    }

    #[test]
    fn registrations_take_the_oldest_readable_date() {
        let regs = Registrations::new(&[
            ("帯広100あ1234".into(), Some(d(2024, 6, 1))),
            // 同じ車の別の行 (全角・空白混じり): 古い方を取る
            ("帯広　１００　あ　１２３４".into(), Some(d(2023, 3, 1))),
            // 読めない日は除く
            ("帯広100あ1234".into(), None),
            ("帯広100あ1234".into(), Some(d(2025, 1, 1))),
            // 読めない日だけの車
            ("帯広100い5678".into(), None),
            // 番号が空の行は捨てる
            (" ".into(), Some(d(2020, 1, 1))),
        ]);
        assert_eq!(
            regs.registered_on("帯広 100 あ 1234"),
            Some(Some(d(2023, 3, 1)))
        );
        assert_eq!(regs.registered_on("帯広100い5678"), Some(None));
        // 丸ごと一致だけ (一部の一致・不一致は結ばない)
        assert_eq!(regs.registered_on("1234"), None);
        assert_eq!(regs.registered_on("帯広100う9999"), None);
        assert_eq!(regs.registered_on(""), None);
    }

    #[test]
    fn hidden_before_registration() {
        let r = Some(d(2026, 12, 8));
        assert!(!shown_on(d(2026, 12, 7), r));
        assert!(shown_on(d(2026, 12, 8), r));
        assert!(shown_on(d(2026, 12, 9), r));
        assert!(shown_on(d(2000, 1, 1), None));
    }
}

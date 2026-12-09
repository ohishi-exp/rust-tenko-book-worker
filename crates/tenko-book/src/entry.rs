//! 点呼簿に手で書き足す欄 (migration 236 `tenko_book_entries`) の検査と組み立て (純関数。DB にも binding にも触らない)。
//!
//! - 行 (row_key) はデジタコの運行NO / `vehicle:<vehicle_cd>` (車両の行) / `ichiban:<vehicle_cd>:<driver_cd>` (一番星だけの行)
//! - 欄 (slot) は crew = 乗務員 / status = 運行状況 / pre = 乗務前 / mid = 中間 / post = 乗務後。中間だけ entry_key で
//!   1 行に複数書ける (ほかの欄の entry_key は空)
//! - 効くのは (row_key, slot, entry_key) ごとの最新の行 ([`latest`])。content が NULL の行は手書きを消す
//! - content の形は [`check_content`] が検める (違えば 400)
//! - 営業所の表の行 ([`check_row_key`] が鍵の形を検める): 本日の伝達事項 = `notice:<office_id>` の status /
//!   手で足した車両の行の定義 = `added-row:<office_id>:<uuid>` の status (`{text: 車番}`。消す = NULL) /
//!   その行の欄 = `added:<office_id>:<uuid>`。uuid は画面が振る。どちらもハイフン付き小文字の UUID
//! - 運行をまとめる ([`MERGE_PREFIX`]): `merge:<運行NO>` の status に `{text: "merge"}` = その運行を、同じ車両・同じ乗務員の
//!   直前の運行の行にまとめる。NULL = 分ける (既定)。content の形は [`check_merge`] も検める

use std::collections::HashMap;

use chrono::{DateTime, NaiveTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

/// 欄 (tenko_book_entries.slot)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EntrySlot {
    Crew,
    Status,
    Pre,
    Mid,
    Post,
}

impl EntrySlot {
    /// "crew" | "status" | "pre" | "mid" | "post" (それ以外は `None`)
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "crew" => Some(Self::Crew),
            "status" => Some(Self::Status),
            "pre" => Some(Self::Pre),
            "mid" => Some(Self::Mid),
            "post" => Some(Self::Post),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Crew => "crew",
            Self::Status => "status",
            Self::Pre => "pre",
            Self::Mid => "mid",
            Self::Post => "post",
        }
    }
}

/// 伝達事項の行の鍵の接頭辞 (`notice:<office_id>`)
pub const NOTICE_PREFIX: &str = "notice:";
/// 手で足した行の定義の鍵の接頭辞 (`added-row:<office_id>:<uuid>`)
pub const ADDED_ROW_PREFIX: &str = "added-row:";
/// 手で足した行の欄の鍵の接頭辞 (`added:<office_id>:<uuid>`)
pub const ADDED_PREFIX: &str = "added:";

/// 運行をまとめる鍵の接頭辞 (`merge:<運行NO>`)
pub const MERGE_PREFIX: &str = "merge:";
/// 運行をまとめる鍵の status の text
pub const MERGE_TEXT: &str = "merge";

/// ハイフン付き小文字の UUID 1 つ (`Uuid` の表示と同じ形。営業所の id と突き合わせるため、ほかの書き方は通さない)
fn is_uuid(s: &str) -> bool {
    Uuid::try_parse(s).is_ok_and(|u| u.to_string() == s)
}

/// `<UUID>:<UUID>`
fn is_uuid_pair(s: &str) -> bool {
    s.split_once(':')
        .is_some_and(|(a, b)| is_uuid(a) && is_uuid(b))
}

/// 営業所の表の行の鍵 (`notice:`・`added-row:`・`added:` で始まるもの) の形と欄を確かめる (違えば "invalid_row_key")。
/// `notice:<UUID>` と `added-row:<UUID>:<UUID>` は status だけ、`added:<UUID>:<UUID>` はどの欄でも。
/// `merge:<運行NO>` は status だけで、運行NO は空でなくコロンを含まない。
/// それ以外の鍵 (運行NO・`vehicle:`・`ichiban:`) は検めない
pub fn check_row_key(row_key: &str, slot: EntrySlot) -> Result<(), &'static str> {
    let ok = if let Some(rest) = row_key.strip_prefix(NOTICE_PREFIX) {
        slot == EntrySlot::Status && is_uuid(rest)
    } else if let Some(rest) = row_key.strip_prefix(ADDED_ROW_PREFIX) {
        slot == EntrySlot::Status && is_uuid_pair(rest)
    } else if let Some(rest) = row_key.strip_prefix(ADDED_PREFIX) {
        is_uuid_pair(rest)
    } else if let Some(rest) = row_key.strip_prefix(MERGE_PREFIX) {
        slot == EntrySlot::Status && !rest.is_empty() && !rest.contains(':')
    } else {
        true
    };
    if ok {
        Ok(())
    } else {
        Err("invalid_row_key")
    }
}

/// `merge:` の鍵の content は NULL か `{text: "merge"}` だけ (違えば "invalid_content")。ほかの鍵は検めない。
/// [`check_content`] で整えた後の content を渡す
pub fn check_merge(row_key: &str, content: Option<&Value>) -> Result<(), &'static str> {
    let ok = !row_key.starts_with(MERGE_PREFIX)
        || content.is_none_or(|c| c.get("text").and_then(Value::as_str) == Some(MERGE_TEXT));
    if ok {
        Ok(())
    } else {
        Err("invalid_content")
    }
}

/// crew の content
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CrewContent {
    name: String,
}

/// status の content
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StatusContent {
    text: String,
}

/// pre・mid・post の content (time だけ必須)
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TenkoContent {
    time: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    location: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    method: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detector_used: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    drunk: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    checks: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    manager_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

/// "HH:MM" (00:00〜23:59、2 桁ずつ)
fn is_hh_mm(s: &str) -> bool {
    s.len() == 5 && NaiveTime::parse_from_str(s, "%H:%M").is_ok()
}

/// 前後の空白を除いて空でなければその文字列
fn trimmed(s: &str) -> Option<String> {
    Some(s.trim()).filter(|s| !s.is_empty()).map(str::to_owned)
}

/// entry_key と content を確かめる。mid は entry_key が空でないこと、ほかは空であること (違えば "invalid_entry_key")。
/// content は NULL (手書きを消す) か、欄ごとの形のオブジェクト (知らない項目・型違い・必須の空は "invalid_content")。
/// 返すのは足す content (文字列の必須項目は前後の空白を除き、無い任意項目は出さない)
pub fn check_content(
    slot: EntrySlot,
    entry_key: &str,
    content: Option<Value>,
) -> Result<Option<Value>, &'static str> {
    if (slot == EntrySlot::Mid) == entry_key.is_empty() {
        return Err("invalid_entry_key");
    }
    let Some(content) = content else {
        return Ok(None);
    };
    let bad = |_| "invalid_content";
    let v = match slot {
        EntrySlot::Crew => {
            let c: CrewContent = serde_json::from_value(content).map_err(bad)?;
            let name = trimmed(&c.name).ok_or("invalid_content")?;
            serde_json::to_value(CrewContent { name })
        }
        EntrySlot::Status => {
            let c: StatusContent = serde_json::from_value(content).map_err(bad)?;
            let text = trimmed(&c.text).ok_or("invalid_content")?;
            serde_json::to_value(StatusContent { text })
        }
        EntrySlot::Pre | EntrySlot::Mid | EntrySlot::Post => {
            let c: TenkoContent = serde_json::from_value(content).map_err(bad)?;
            if !is_hh_mm(&c.time) || c.method.is_some_and(|m| !(1..=3).contains(&m)) {
                return Err("invalid_content");
            }
            serde_json::to_value(c)
        }
    };
    v.map(Some).map_err(bad)
}

/// 手書きの 1 行 (tenko_book_entries のうち、車両の点呼簿に要る列)
#[derive(Debug, Clone, PartialEq)]
pub struct BookEntry {
    pub row_key: String,
    pub slot: EntrySlot,
    pub entry_key: String,
    /// `None` = 手書きを消す
    pub content: Option<Value>,
    pub reason: String,
    pub changed_by_name: String,
    pub created_at: DateTime<Utc>,
}

/// 効いている手書き 1 つ
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EntryValue {
    /// 中間の鍵 (ほかの欄では出さない)
    #[serde(skip_serializing_if = "String::is_empty")]
    pub entry_key: String,
    pub content: Value,
    pub reason: String,
    pub changed_by_name: String,
    pub created_at: DateTime<Utc>,
}

/// 行 1 つの手書き (それぞれ最新が NULL でないものだけ。mid は entry_key ごとの最新を時刻順)
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct RowEntries {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crew: Option<EntryValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<EntryValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pre: Option<EntryValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post: Option<EntryValue>,
    pub mid: Vec<EntryValue>,
}

/// 中間の並び: content の time ("HH:MM") → entry_key
fn mid_key(e: &EntryValue) -> (&str, &str) {
    (
        e.content.get("time").and_then(Value::as_str).unwrap_or(""),
        &e.entry_key,
    )
}

/// 行ごとの効いている手書き。(row_key, slot, entry_key) ごとに `created_at` が最新の 1 行だけが効く
/// (同じ時刻なら入力の後のもの)。最新の content が NULL なら、その欄は手書き無し
pub fn latest(entries: &[BookEntry]) -> HashMap<String, RowEntries> {
    let mut last: HashMap<(&str, EntrySlot, &str), &BookEntry> = HashMap::new();
    for e in entries {
        let key = (e.row_key.as_str(), e.slot, e.entry_key.as_str());
        if last.get(&key).is_none_or(|p| e.created_at >= p.created_at) {
            last.insert(key, e);
        }
    }
    let mut rows: HashMap<String, RowEntries> = HashMap::new();
    for e in last.into_values() {
        let Some(content) = e.content.clone() else {
            continue;
        };
        let value = EntryValue {
            entry_key: e.entry_key.clone(),
            content,
            reason: e.reason.clone(),
            changed_by_name: e.changed_by_name.clone(),
            created_at: e.created_at,
        };
        let row = rows.entry(e.row_key.clone()).or_default();
        match e.slot {
            EntrySlot::Crew => row.crew = Some(value),
            EntrySlot::Status => row.status = Some(value),
            EntrySlot::Pre => row.pre = Some(value),
            EntrySlot::Post => row.post = Some(value),
            EntrySlot::Mid => row.mid.push(value),
        }
    }
    for row in rows.values_mut() {
        row.mid.sort_by(|a, b| mid_key(a).cmp(&mid_key(b)));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn slot_parses_five_values() {
        for s in ["crew", "status", "pre", "mid", "post"] {
            assert_eq!(EntrySlot::parse(s).map(EntrySlot::as_str), Some(s));
        }
        assert_eq!(EntrySlot::parse("normal"), None);
        assert_eq!(serde_json::to_value(EntrySlot::Mid).unwrap(), json!("mid"));
    }

    #[test]
    fn content_is_checked_per_slot() {
        use EntrySlot::*;
        let ok = |slot, key: &str, c: Value| check_content(slot, key, Some(c));
        // crew・status: 必須の文字列 (前後の空白を除く)
        assert_eq!(
            ok(Crew, "", json!({ "name": " 佐藤 " })),
            Ok(Some(json!({ "name": "佐藤" })))
        );
        assert_eq!(
            ok(Status, "", json!({ "text": "休車" })),
            Ok(Some(json!({ "text": "休車" })))
        );
        // pre・mid・post: time だけ必須。無い任意項目は出さない
        assert_eq!(
            ok(Pre, "", json!({ "time": "07:30" })),
            Ok(Some(json!({ "time": "07:30" })))
        );
        let full = json!({
            "time": "23:59", "location": "釧路", "method": 2, "detector_used": true,
            "drunk": false, "checks": "良", "manager_name": "管理者甲", "note": "電話",
        });
        assert_eq!(ok(Post, "", full.clone()), Ok(Some(full.clone())));
        assert_eq!(ok(Mid, "m1", full.clone()), Ok(Some(full)));
        // null は手書きを消す (どの欄でも)
        assert_eq!(check_content(Crew, "", None), Ok(None));
        assert_eq!(check_content(Mid, "m1", None), Ok(None));

        for (slot, c) in [
            (Crew, json!({ "name": " " })),
            (Crew, json!({ "name": 1 })),
            (Crew, json!({})),
            (Crew, json!({ "name": "佐藤", "x": 1 })),
            (Crew, json!("佐藤")),
            (Status, json!({ "text": "" })),
            (Status, json!({ "name": "休車" })),
            (Pre, json!({})),
            (Pre, json!({ "time": "7:30" })),
            (Pre, json!({ "time": "24:00" })),
            (Pre, json!({ "time": "07:60" })),
            (Pre, json!({ "time": "07:30", "method": 0 })),
            (Pre, json!({ "time": "07:30", "method": 4 })),
            (Post, json!({ "time": "07:30", "drunk": "no" })),
            (Post, json!({ "time": "07:30", "other": 1 })),
            (Post, json!([])),
        ] {
            assert_eq!(ok(slot, "", c.clone()), Err("invalid_content"), "{c}");
        }
        for m in [1, 3] {
            assert!(ok(Pre, "", json!({ "time": "00:00", "method": m })).is_ok());
        }
    }

    #[test]
    fn mid_needs_entry_key_and_others_must_not_have_one() {
        use EntrySlot::*;
        let c = || Some(json!({ "time": "12:00" }));
        assert_eq!(check_content(Mid, "", c()), Err("invalid_entry_key"));
        assert_eq!(check_content(Mid, "", None), Err("invalid_entry_key"));
        for slot in [Crew, Status, Pre, Post] {
            assert_eq!(check_content(slot, "k", None), Err("invalid_entry_key"));
        }
    }

    #[test]
    fn row_key_of_office_rows_is_checked() {
        use EntrySlot::*;
        const O: &str = "00000000-0000-0000-0000-00000000000a";
        const U: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";
        let notice = format!("notice:{O}");
        let def = format!("added-row:{O}:{U}");
        let added = format!("added:{O}:{U}");
        assert_eq!(check_row_key(&notice, Status), Ok(()));
        assert_eq!(check_row_key(&def, Status), Ok(()));
        for slot in [Crew, Status, Pre, Mid, Post] {
            assert_eq!(check_row_key(&added, slot), Ok(()));
        }
        // 今の鍵は検めない
        for key in ["U1", "vehicle:7", "ichiban:7:109", "notice", "added-rows:x"] {
            assert_eq!(check_row_key(key, Pre), Ok(()), "{key}");
        }
        let bad = |key: &str, slot| {
            assert_eq!(check_row_key(key, slot), Err("invalid_row_key"), "{key}");
        };
        // 欄違い
        bad(&notice, Pre);
        bad(&def, Crew);
        // UUID でない・書き方違い・個数違い
        bad("notice:", Status);
        bad("notice:x", Status);
        bad(&format!("notice:{}", O.to_uppercase()), Status);
        bad(&format!("notice:{}", O.replace('-', "")), Status);
        bad(&format!("notice:{O}:{U}"), Status);
        bad(&format!("added-row:{O}"), Status);
        bad(&format!("added-row:{O}:{U}:{U}"), Status);
        bad(&format!("added-row:{O}:x"), Status);
        bad(&format!("added:{O}"), Pre);
        bad(&format!("added:x:{U}"), Pre);
        bad(&format!("added:{O}:{U}:"), Mid);
        // merge: は status だけ・運行NO は空でなくコロンを含まない
        assert_eq!(check_row_key("merge:U2", Status), Ok(()));
        bad("merge:U2", Pre);
        bad("merge:U2", Crew);
        bad("merge:", Status);
        bad("merge:U2:x", Status);
    }

    #[test]
    fn merge_content_is_only_merge_or_null() {
        let text = |t: &str| json!({ "text": t });
        assert_eq!(check_merge("merge:U2", Some(&text("merge"))), Ok(()));
        assert_eq!(check_merge("merge:U2", None), Ok(()));
        for c in [text("まとめる"), text("Merge"), json!({})] {
            assert_eq!(
                check_merge("merge:U2", Some(&c)),
                Err("invalid_content"),
                "{c}"
            );
        }
        // ほかの鍵は検めない
        assert_eq!(check_merge("U2", Some(&text("休車"))), Ok(()));
        // 前後の空白は check_content が除く
        let c = check_content(EntrySlot::Status, "", Some(text(" merge "))).unwrap();
        assert_eq!(check_merge("merge:U2", c.as_ref()), Ok(()));
    }

    fn entry(row: &str, slot: EntrySlot, key: &str, c: Option<Value>, at: &str) -> BookEntry {
        BookEntry {
            row_key: row.into(),
            slot,
            entry_key: key.into(),
            content: c,
            reason: "電話点呼".into(),
            changed_by_name: "管理者甲".into(),
            created_at: at.parse().unwrap(),
        }
    }

    #[test]
    fn latest_per_key_and_null_clears() {
        use EntrySlot::*;
        let t = |s: &str| Some(json!({ "time": s }));
        let rows = latest(&[
            entry(
                "U1",
                Crew,
                "",
                Some(json!({ "name": "甲" })),
                "2026-12-09T01:00:00Z",
            ),
            entry(
                "U1",
                Crew,
                "",
                Some(json!({ "name": "乙" })),
                "2026-12-09T02:00:00Z",
            ),
            // 古い行は後に来ても効かない
            entry(
                "U1",
                Crew,
                "",
                Some(json!({ "name": "丙" })),
                "2026-12-09T00:00:00Z",
            ),
            // 最新が NULL → 消える
            entry(
                "U1",
                Status,
                "",
                Some(json!({ "text": "休" })),
                "2026-12-09T01:00:00Z",
            ),
            entry("U1", Status, "", None, "2026-12-09T02:00:00Z"),
            entry("U1", Pre, "", t("07:00"), "2026-12-09T01:00:00Z"),
            // mid は entry_key ごと。時刻順 (同じ時刻は entry_key 順)。消したものは出ない
            entry("U1", Mid, "b", t("15:00"), "2026-12-09T01:00:00Z"),
            entry("U1", Mid, "a", t("12:00"), "2026-12-09T01:00:00Z"),
            entry("U1", Mid, "d", t("12:00"), "2026-12-09T01:00:00Z"),
            entry("U1", Mid, "c", t("13:00"), "2026-12-09T01:00:00Z"),
            entry("U1", Mid, "c", None, "2026-12-09T03:00:00Z"),
            // 同じ時刻なら入力の後のもの
            entry("vehicle:7", Post, "", t("18:00"), "2026-12-09T01:00:00Z"),
            entry("vehicle:7", Post, "", t("19:00"), "2026-12-09T01:00:00Z"),
            entry("gone", Crew, "", None, "2026-12-09T01:00:00Z"),
        ]);
        assert!(!rows.contains_key("gone"));
        let u1 = &rows["U1"];
        assert_eq!(u1.crew.as_ref().unwrap().content, json!({ "name": "乙" }));
        assert!(u1.status.is_none() && u1.post.is_none());
        assert_eq!(u1.pre.as_ref().unwrap().content, json!({ "time": "07:00" }));
        let mids: Vec<_> = u1.mid.iter().map(|e| e.entry_key.as_str()).collect();
        assert_eq!(mids, ["a", "d", "b"]);
        assert_eq!(
            rows["vehicle:7"].post.as_ref().unwrap().content,
            json!({ "time": "19:00" })
        );
        // 応答の形: 無い欄は出さず、mid は配列。entry_key は中間だけ
        assert_eq!(
            serde_json::to_value(u1).unwrap(),
            json!({
                "crew": { "content": { "name": "乙" }, "reason": "電話点呼",
                          "changed_by_name": "管理者甲", "created_at": "2026-12-09T02:00:00Z" },
                "pre": { "content": { "time": "07:00" }, "reason": "電話点呼",
                         "changed_by_name": "管理者甲", "created_at": "2026-12-09T01:00:00Z" },
                "mid": [
                    { "entry_key": "a", "content": { "time": "12:00" }, "reason": "電話点呼",
                      "changed_by_name": "管理者甲", "created_at": "2026-12-09T01:00:00Z" },
                    { "entry_key": "d", "content": { "time": "12:00" }, "reason": "電話点呼",
                      "changed_by_name": "管理者甲", "created_at": "2026-12-09T01:00:00Z" },
                    { "entry_key": "b", "content": { "time": "15:00" }, "reason": "電話点呼",
                      "changed_by_name": "管理者甲", "created_at": "2026-12-09T01:00:00Z" },
                ],
            })
        );
        assert_eq!(
            serde_json::to_value(RowEntries::default()).unwrap(),
            json!({ "mid": [] })
        );
    }
}

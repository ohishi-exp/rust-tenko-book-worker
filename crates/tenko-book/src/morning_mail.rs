//! 毎朝 7 時 (日本時間) に、昨日 (日本時間) の点呼簿をメールで送る (Refs ohishi-exp/nuxt-tenko-book#1)。
//!
//! - worker の Cron Trigger [`CRON`] (22:00 UTC = 07:00 日本時間、本番だけ) が [`run`] を呼ぶ
//! - 送る会社は notify のグループ「点呼簿」([`MAIL_GROUP`]) に宛先がある会社だけ ([`Store::mail_tenants`]。
//!   SECURITY DEFINER の関数 `list_tenko_book_mail_tenants()`、alc-migrations 237)。呼べなければログ 1 行で終える
//! - 会社ごとに宛先 ([`Store::mail_recipients`]) → 車両の点呼簿の材料 ([`Store::vehicle_book`]) を読み、
//!   `/vehicle-book` と同じ [`vehicle_book::build`] で組み立てて [`book_mail::compose`] で件名と HTML にする
//! - 宛先 1 人に 1 通 ([`Mailer`]。worker では Cloudflare の `send_email` の binding)。1 社の失敗で他社を止めない
//! - 会社 1 つぶんの処理 (宛先 [`recipients`] → 点呼簿を組み立てて送る [`send_book`]) は、口 `POST /mail-send`
//!   (ログインした人の会社だけへ今すぐ送る。`routes`) も同じものを呼ぶ
//! - 一番星はその日の 1 回だけ読む (届かなければ一番星なしで組み立てる。`/vehicle-book` と同じ)
//! - **ログは固定の語と件数だけ** (メールアドレス・氏名・tenant_id を出さない)。送った印は付けない (1 日 1 回の Cron に任せる)
//!
//! 宛先の SQL と [`Mailer`] は ippoan/alc-tenko-worker の `crates/tenko/src/mail.rs` (`RECIPIENTS`・`Mailer`・
//! `send_to_group`) の写し。違いは本文が HTML なことと、グループの名前。

use chrono::NaiveDate;
use futures_util::future::BoxFuture;
use uuid::Uuid;

use crate::book;
use crate::book_mail;
use crate::ichiban::{self, IchibanApi};
use crate::pg::Store;
use crate::routes::LogSink;
use crate::vehicle_book;

/// 宛先のグループの名前 (テナントごとに notify の画面で作る。`notify_groups` は (tenant_id, name) が UNIQUE)
pub const MAIL_GROUP: &str = "点呼簿";

/// 毎朝のメールの Cron (wrangler.toml の `[triggers]`。22:00 UTC = 07:00 日本時間)。worker の `scheduled` はこの式で分ける
pub const CRON: &str = "0 22 * * *";

/// 送信の失敗。持つのは段の名前だけ (宛先・本文・ランタイムのエラー文を持たない)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MailError(pub &'static str);

/// 1 人宛の 1 通 (差出人は送り手 [`Mailer`] が持つ)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mail {
    pub to: String,
    pub subject: String,
    pub html: String,
}

/// メールの送り手 (worker では `send_email` の binding、テストでは偽物)
pub trait Mailer: Send + Sync {
    fn send<'a>(&'a self, mail: &'a Mail) -> BoxFuture<'a, Result<(), MailError>>;
}

/// 1 回の送信の件数
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Outcome {
    /// 送った会社の数 (1 通以上送ろうとした会社)
    pub tenants: usize,
    pub sent: usize,
    pub failed: usize,
}

/// 宛先を読めなかった・送らない理由 (会社 1 つぶん)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skip {
    /// グループ「点呼簿」が無い
    NoGroup,
    /// グループは在るが宛先が 0 人
    NoRecipients,
    /// DB の読みに失敗した
    Db,
}

/// 会社 1 つぶんの宛先 (グループ「点呼簿」のメンバーの email)。0 人・グループ無し・DB の失敗は [`Skip`]
pub async fn recipients(store: &dyn Store, tenant_id: Uuid) -> Result<Vec<String>, Skip> {
    match store.mail_recipients(tenant_id).await {
        Ok(r) if !r.group_exists => Err(Skip::NoGroup),
        Ok(r) if r.emails.is_empty() => Err(Skip::NoRecipients),
        Ok(r) => Ok(r.emails),
        Err(_) => Err(Skip::Db),
    }
}

/// 会社 1 つぶんの送信の結果
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sent {
    pub sent: usize,
    /// 送れなかった宛先ごとの段の名前 (宛先は持たない)。件数は `failed.len()`
    pub failed: Vec<&'static str>,
}

/// 会社 1 つぶん: date (日本時間) の車両の点呼簿を読み、`/vehicle-book` と同じ組み立てで件名と HTML にして、
/// 宛先 `to` へ 1 人 1 通ずつ送る。毎朝の [`run`] と口 `POST /mail-send` の両方がこれを呼ぶ。
/// 点呼簿の読みに失敗したら送らずに `None`。ログは呼び手が出す
pub async fn send_book(
    store: &dyn Store,
    ichiban: Option<&book::Ichiban>,
    mailer: &dyn Mailer,
    tenant_id: Uuid,
    date: NaiveDate,
    to: Vec<String>,
) -> Option<Sent> {
    let db = store.vehicle_book(tenant_id, date).await.ok()?;
    let (subject, html) =
        book_mail::compose(&vehicle_book::build(date, &db, ichiban), &db.book.employees);
    let mut out = Sent::default();
    for addr in to {
        let mail = Mail {
            to: addr,
            subject: subject.clone(),
            html: html.clone(),
        };
        match mailer.send(&mail).await {
            Ok(()) => out.sent += 1,
            Err(e) => out.failed.push(e.0),
        }
    }
    Some(out)
}

/// date (日本時間) の点呼簿を、宛先のある会社ごとにグループ「点呼簿」へ 1 人 1 通ずつ送る。
/// 失敗は固定の語でログに出して次の会社へ進む。最後に件数を 1 行
pub async fn run(
    store: &dyn Store,
    ichiban: Option<&dyn IchibanApi>,
    mailer: &dyn Mailer,
    log: &LogSink,
    date: NaiveDate,
) -> Outcome {
    let mut out = Outcome::default();
    let tenants = match store.mail_tenants().await {
        Ok(t) => t,
        Err(_) => {
            log("morning-mail: tenants failed: db");
            return out;
        }
    };
    let data = if tenants.is_empty() {
        None
    } else {
        let data = ichiban::load(ichiban, date).await;
        if data.is_none() && ichiban.is_some() {
            log("morning-mail: ichiban unavailable");
        }
        data
    };
    for tenant_id in tenants {
        let to = match recipients(store, tenant_id).await {
            Ok(to) => to,
            Err(Skip::NoGroup) => {
                log("morning-mail: skipped: no group");
                continue;
            }
            Err(Skip::NoRecipients) => {
                log("morning-mail: skipped: no recipients");
                continue;
            }
            Err(Skip::Db) => {
                log("morning-mail: recipients failed: db");
                continue;
            }
        };
        let Some(s) = send_book(store, data.as_ref(), mailer, tenant_id, date, to).await else {
            log("morning-mail: book failed: db");
            continue;
        };
        for stage in &s.failed {
            log(&format!("morning-mail: send failed: {stage}"));
        }
        out.tenants += 1;
        out.sent += s.sent;
        out.failed += s.failed.len();
    }
    log(&format!(
        "morning-mail: tenants={} sent={} failed={}",
        out.tenants, out.sent, out.failed
    ));
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::ichiban::tests::{fake, FakeIchiban};
    use crate::pg::{Recipients, StoreError};
    use crate::routes::tests::FakeStore;
    use std::sync::{Arc, Mutex};

    /// 偽物の送り手。送ったものを記録し、宛先に "fail" を含むものは失敗にする
    #[derive(Default)]
    pub(crate) struct FakeMailer(pub(crate) Mutex<Vec<Mail>>);

    impl Mailer for FakeMailer {
        fn send<'a>(&'a self, mail: &'a Mail) -> BoxFuture<'a, Result<(), MailError>> {
            self.0.lock().unwrap().push(mail.clone());
            let r = if mail.to.contains("fail") {
                Err(MailError("send"))
            } else {
                Ok(())
            };
            Box::pin(async move { r })
        }
    }

    fn date() -> NaiveDate {
        "2026-12-07".parse().unwrap()
    }

    fn recipients(emails: &[&str]) -> Result<Recipients, StoreError> {
        Ok(Recipients {
            group_exists: true,
            emails: emails.iter().map(|e| e.to_string()).collect(),
        })
    }

    struct Run {
        outcome: Outcome,
        mails: Vec<Mail>,
        logs: Vec<String>,
        calls: Vec<String>,
    }

    async fn go(store: FakeStore, ichiban: Option<FakeIchiban>) -> Run {
        let mailer = FakeMailer::default();
        let logs = Arc::new(Mutex::new(vec![]));
        let sink = logs.clone();
        let log: LogSink = Arc::new(move |m: &str| sink.lock().unwrap().push(m.to_owned()));
        let outcome = run(
            &store,
            ichiban.as_ref().map(|i| i as &dyn IchibanApi),
            &mailer,
            &log,
            date(),
        )
        .await;
        let mails = mailer.0.lock().unwrap().clone();
        let logs = logs.lock().unwrap().clone();
        Run {
            outcome,
            mails,
            logs,
            calls: store.calls.lock().unwrap().clone(),
        }
    }

    fn t(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    #[tokio::test]
    async fn sends_each_tenant_to_each_recipient_and_goes_on_after_failures() {
        let mut store = FakeStore::ok();
        // 1: 2 人 (1 人は送信に失敗) / 2: グループ無し / 3: メンバー 0 / 4: 宛先の読みが失敗 /
        // 5: 点呼簿の読みが失敗 / 6: 1 人
        store.mail_tenants = Ok((1..=6).map(t).collect());
        store.recipients = [
            (t(1), recipients(&["a@example.com", "fail@example.com"])),
            (
                t(3),
                Ok(Recipients {
                    group_exists: true,
                    emails: vec![],
                }),
            ),
            (t(4), Err(StoreError)),
            (t(5), recipients(&["e@example.com"])),
            (t(6), recipients(&["f@example.com"])),
        ]
        .into_iter()
        .collect();
        store.vehicle_book_fails = vec![t(5)];
        let r = go(store, Some(fake())).await;
        assert_eq!(
            r.outcome,
            Outcome {
                tenants: 2,
                sent: 2,
                failed: 1
            }
        );
        let to: Vec<&str> = r.mails.iter().map(|m| m.to.as_str()).collect();
        assert_eq!(to, ["a@example.com", "fail@example.com", "f@example.com"]);
        let m = &r.mails[0];
        assert_eq!(m.subject, "【点呼簿】2026 年 12 月 7 日 ( 月 ) の点呼簿");
        assert!(m.html.contains("?date=2026-12-07"));
        assert!(m.html.contains(">甲社 本社</h2>"));
        assert!(m.html.contains(">佐藤</td>"));
        assert!(m.html.contains("甲社 本社: 佐藤</p>"));
        assert_eq!(
            r.logs,
            [
                "morning-mail: send failed: send",
                "morning-mail: skipped: no group",
                "morning-mail: skipped: no recipients",
                "morning-mail: recipients failed: db",
                "morning-mail: book failed: db",
                "morning-mail: tenants=2 sent=2 failed=1",
            ]
        );
        // 宛先の無い会社の点呼簿は読まない
        let books: Vec<&String> = r
            .calls
            .iter()
            .filter(|c| c.starts_with("vehicle_book"))
            .collect();
        assert_eq!(books.len(), 3);
        assert!(books[0].ends_with(&format!("{} 2026-12-07", t(1))));
    }

    #[tokio::test]
    async fn tenants_failure_ends_with_one_line() {
        let mut store = FakeStore::ok();
        store.mail_tenants = Err(StoreError);
        let r = go(store, Some(fake())).await;
        assert_eq!(r.outcome, Outcome::default());
        assert!(r.mails.is_empty());
        assert_eq!(r.logs, ["morning-mail: tenants failed: db"]);
    }

    #[tokio::test]
    async fn no_tenants_reads_nothing() {
        let r = go(FakeStore::ok(), Some(fake())).await;
        assert_eq!(r.outcome, Outcome::default());
        assert_eq!(r.calls, ["mail_tenants"]);
        assert_eq!(r.logs, ["morning-mail: tenants=0 sent=0 failed=0"]);
    }

    #[tokio::test]
    async fn without_ichiban_still_sends() {
        let mut store = FakeStore::ok();
        store.mail_tenants = Ok(vec![t(1)]);
        store.recipients = [(t(1), recipients(&["a@example.com"]))]
            .into_iter()
            .collect();
        // binding が無い (staging) ならログを出さない
        let r = go(store, None).await;
        assert_eq!(r.outcome.sent, 1);
        assert!(r.mails[0].html.contains("一番星を読めなかった"));
        assert_eq!(r.logs, ["morning-mail: tenants=1 sent=1 failed=0"]);
        // binding が在るのに届かなければログ 1 行
        let mut store = FakeStore::ok();
        store.mail_tenants = Ok(vec![t(1)]);
        store.recipients = [(t(1), recipients(&["a@example.com"]))]
            .into_iter()
            .collect();
        let r = go(store, Some(FakeIchiban(vec![]))).await;
        assert_eq!(r.outcome.sent, 1);
        assert_eq!(r.logs[0], "morning-mail: ichiban unavailable");
    }
}

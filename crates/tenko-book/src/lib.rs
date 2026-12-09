//! 点呼簿の API の route の crate (Refs ohishi-exp/nuxt-tenko-book#1)。
//! DB の接続も一番星 Worker の binding の実装も持たない (worker が [`routes::BookState`] に差す)。
//!
//! - [`auth`] — 認可 (tenant ヘッダーと AuthUser が揃っていること)
//! - [`book`] — 点呼簿の組み立て (純関数。DB にも binding にも触らない)
//! - [`carins`] — 電子車検証の登録年月日をデジタコの車両に結ぶ (純関数)
//! - [`entry`] — 点呼簿に手で書き足す欄の content の検査と、行ごとの効いている手書き (純関数)
//! - [`ichiban`] — 一番星 Worker の口の抽象と応答の解釈
//! - [`pg`] — DB の読み書きの抽象と、SQL を流す 1 か所 (`tenant_tx` + `query_typed` 系だけ)
//! - [`routes`] — 口 (`/api/tenko-book/…`)
//! - [`vehicle_book`] — 車両の点呼簿の組み立て (純関数。1 行 = 車両)

pub mod auth;
pub mod book;
pub mod carins;
pub mod entry;
pub mod ichiban;
pub mod pg;
pub mod routes;
pub mod vehicle_book;

pub use routes::{app, BookState, LogSink, HEALTH_PATH};

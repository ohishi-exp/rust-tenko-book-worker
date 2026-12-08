//! 点呼簿の API の route の crate (Refs ohishi-exp/nuxt-tenko-book#1)。
//! DB の接続は持たない (worker が張る)。
//!
//! - [`auth`] — 認可 (tenant ヘッダーと AuthUser が揃っていること)
//! - [`routes`] — 口 (`/api/tenko-book/…`)

pub mod auth;
pub mod routes;

pub use routes::{app, HEALTH_PATH};

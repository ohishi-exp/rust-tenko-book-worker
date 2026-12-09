//! crates/tenko-book の trait の Workers での実装: 一番星 Worker の Service Binding (`ICHIBAN_DB`)。
//! 下敷きは ohishi-exp/rust-leave-worker の `src/bindings.rs` (`IchibanBinding`)。
//!
//! 値と future は JS の値で `Send` でないので、`worker::send` の `SendWrapper`・`SendFuture` で包む (Workers は単一 thread)。
//! エラーは中身を捨てる (**ランタイムの生のエラー文はログに出さない**)。
//! 1 回の呼び出しは [`ICHIBAN_TIMEOUT`] で打ち切る (点呼簿は一番星なしでも返すので、待ち続けない)。
//!
//! このファイルは wasm 専用で、CI のテストと coverage の gate の外 (確かめるのは本番の実物)。

use std::time::Duration;

use futures_util::future::{select, BoxFuture, Either};
use tenko_book::ichiban::{IchibanApi, IchibanError, IchibanResponse};
use worker::send::{SendFuture, SendWrapper};
use worker::{Delay, Fetcher, Method, Request, RequestInit};

/// URL の host は名目の値 (binding は host で経路が決まらない。rust-leave-worker と同じ)
const ICHIBAN_NOMINAL_ORIGIN: &str = "https://ichibanboshi-ichiban";
/// 一番星の応答の本文の上限 (運転日報明細 5000 件・社員ﾏｽﾀ全件でも十分に収まる大きさ)
const ICHIBAN_BODY_LIMIT: usize = 16 * 1024 * 1024;
/// 1 回の呼び出しの上限 (本文の読み取りまで含む)
const ICHIBAN_TIMEOUT: Duration = Duration::from_secs(10);

/// 一番星 Worker (binding `ICHIBAN_DB`)
pub struct IchibanBinding(SendWrapper<Fetcher>);

impl IchibanBinding {
    pub fn new(fetcher: Fetcher) -> Self {
        Self(SendWrapper::new(fetcher))
    }

    async fn fetch(&self, path: &str) -> Result<IchibanResponse, IchibanError> {
        let mut init = RequestInit::new();
        init.with_method(Method::Get);
        let req = Request::new_with_init(&format!("{ICHIBAN_NOMINAL_ORIGIN}{path}"), &init)
            .map_err(|_| IchibanError)?;
        req.headers()
            .set("Accept", "application/json")
            .map_err(|_| IchibanError)?;
        let resp = self.0.fetch_request(req).await.map_err(|_| IchibanError)?;
        let status = resp.status().as_u16();
        let body =
            axum::body::to_bytes(axum::body::Body::new(resp.into_body()), ICHIBAN_BODY_LIMIT)
                .await
                .map_err(|_| IchibanError)?;
        Ok(IchibanResponse {
            status,
            body: body.to_vec(),
        })
    }
}

impl IchibanApi for IchibanBinding {
    fn get<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<IchibanResponse, IchibanError>> {
        Box::pin(SendFuture::new(async move {
            let call = Box::pin(self.fetch(path));
            let timeout = Box::pin(Delay::from(ICHIBAN_TIMEOUT));
            match select(call, timeout).await {
                Either::Left((result, _)) => result,
                Either::Right(_) => Err(IchibanError),
            }
        }))
    }
}

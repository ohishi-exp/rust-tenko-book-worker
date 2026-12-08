# rust-tenko-book-worker

点呼簿アプリ (ohishi-exp/nuxt-tenko-book#1) の back の Worker。大石運輸倉庫・北海大運だけが使う。
下敷きは ohishi-exp/rust-leave-worker (型は ippoan/alc-vein-worker と同じ)。いまは雛形 (health・me・CI・デプロイ・タグ) だけ。
直下 = Worker (wasm 専用、`src/lib.rs`・`src/db.rs`)、`crates/tenko-book/` = 口 (`routes.rs`) と認可 (`auth.rs`)。

## コマンド
```bash
bash scripts/check-exposure.sh && bash scripts/check-exposure-test.sh
cargo fmt --all --check && cargo clippy --locked --workspace --all-targets -- -D warnings
cargo clippy --locked --target wasm32-unknown-unknown --release -- -D warnings
worker-build --release && npx wrangler@4.144.0 deploy --dry-run
```
**Rust のテストはローカルで走らせない (遅いため禁止。CI に任せる)。** CI は `cargo llvm-cov -p tenko-book` で
lib の本数 (いま 5) を固定し、`coverage_100.toml` の 100% gate を通す。テストを足したら ci.yml の本数も上げる。
実 DB のテストを足すときは `scripts/fetch-migrations.sh` (版は `scripts/ALC_MIGRATIONS_REV`) と postgres の service を CI に戻す。

## 規範
- 口は `/api/tenko-book/…` だけ。`GET /api/tenko-book/health` だけが**認可の外** (`{"ok":true}`。worker は DB に繋がずに返す)。
  それ以外は `require_tenant_header` (X-Tenant-ID 無し → 401) → `require_auth_user` (X-User-ID/Email/Role が揃わない → 401)。
  新しい口は認可の内側 (`routes::tenant_router`) に足す。運行管理者への絞り込みは本体のタスクで足す。
- 公開範囲を弱めない: 本番・staging とも Service Binding (auth-worker) だけ。どの env も `workers_dev`/`preview_urls` = false、
  route 無し。`scripts/check-exposure.sh` が CI で検査し、`check-exposure-test.sh` が陰性対照。
  `wrangler.toml` の表の順を変えない (陰性対照が `[build]`・`[env.staging.observability]`・`[env.staging.version_metadata]` の
  直前に行を挿す作り。新しい表は placement より後)。binding は env に継承されないので named env には個別に再宣言する。
- DB の経路 (`src/db.rs`、上から見て最初にあるもの): staging は DO の binding `STAGING_DB` (別 Worker
  `alc-staging-db-staging` の PGlite。env.staging に 1 件だけ) → 本番 Hyperdrive `TENKO_BOOK_HYPERDRIVE` (トップレベルだけ。
  設定は他の worker と共有) → ローカル `DATABASE_URL` (`wrangler dev --env local`)。binding が在るのに繋がらなければ 500 で次の段へ落とさない。
- DB は `PgClient::tenant_tx` + `query_typed` 系だけ (名前付き prepared statement 禁止)。WHERE に tenant_id も明示する。
- 応答・ログには固定の語だけ (識別子・入力値・生のエラー文を出さない)。
- kit (`alc-core-wasm`・`alc-worker-db`) の rev は直下 `Cargo.toml` の 1 か所で、2 つとも同じ rev。
- public repo: ホスト名・tenant UUID・個人情報を書かない。デプロイは PR = dry-run、main = staging、`v*` タグ = 本番
  (Tag Release を手動。手で `v*` を push しない)。

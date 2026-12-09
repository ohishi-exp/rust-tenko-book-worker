# rust-tenko-book-worker

点呼簿アプリ (ohishi-exp/nuxt-tenko-book#1) の back の Worker。大石運輸倉庫・北海大運だけが使う。
下敷きは ohishi-exp/rust-leave-worker (型は ippoan/alc-vein-worker と同じ)。
口は health・me (`{tenant_id, email, allowed, employee}`。運行管理者でなくても呼べる)・点呼簿 (`/book`)・車両の点呼簿 (`/vehicle-book`、1 行 = 車両。一番星の明細はその日の分 (`kind: load`) に加え前の 7 日を 1 日ずつ同時に引き、その日に降ろす = `unload`・その日より後に降ろす = `transit` を、すでにある行の `trips` に足すだけ)・営業所の対応表 (`/office-sources`、migration 231 `tenko_office_sources`)・
点呼を手で借りる (`/tenko-links`、migration 234 `tenko_book_tenko_links`。追記だけ・その日の (運行NO, 乗務員, 欄) ごとの最新が `/vehicle-book` に効く)・
過去の点呼の場所の登録 (`/tenko-locations`・`/tenko-locations/bulk`、migration 235 `tenko_record_locations`。追記だけ・点呼ごとの最新が点呼の `location` に効く)・
手書き (`/entries`、migration 236 `tenko_book_entries`。追記だけ・(日, row_key, 欄, 鍵) ごとの最新が `/vehicle-book` の `entries` に効く。
営業所の本日の伝達事項 `notice:<office_id>` と手で足した車両の行 `added-row:`/`added:<office_id>:<uuid>` も同じ表で、営業所の `notice`・`added_rows` に効く。運行をまとめる `merge:<運行NO>` の status `{"text":"merge"}` (null = 分ける) は、その運行を同じ車両・同じ乗務員の直前の運行の行にまとめる
(`operations` が 2 件以上・出庫 = 最初・帰庫 = 最後・乗務前後は選び直し・`row_key` は最初の運行))・
毎朝のメールの確認 (`/mail-preview`、送らずに `{subject, html}`)・
点呼簿のメールを今すぐ送る (`POST /mail-send?date=`、ログインした人の会社だけ。会社 1 つぶんの処理は毎朝のメールと同じ `morning_mail::recipients`・`send_book`。
送り手が無ければ 503 `mail_unavailable`・宛先 0 人は 409 `no_recipients`・200 `{sent, failed}`)。
定時実行は毎朝 7 時 (日本時間) の点呼簿のメール (cron `0 22 * * *`、**本番だけ**。昨日の `/vehicle-book` を HTML の表にして
notify のグループ「点呼簿」へ 1 人 1 通。送る会社は `list_tenko_book_mail_tenants()` (migration 237)。送信は `send_email` の binding `BOOK_EMAIL`・差出人 var `NOTIFY_EMAIL_FROM`)。
直下 = Worker (wasm 専用、`src/lib.rs`・`src/db.rs`・一番星の binding `src/bindings.rs`・メールの送り手 `src/mail.rs`)、`crates/tenko-book/` = 口 (`routes.rs`)・
認可 (`auth.rs`)・点呼簿の組み立て (`book.rs`・`vehicle_book.rs`、純関数)・手書きの検査と組み立て (`entry.rs`、純関数)・電子車検証の登録年月日の照合 (`carins.rs`、純関数。登録日より前の日は車両を出さない)・一番星の応答の解釈 (`ichiban.rs`)・SQL (`pg.rs`)・
毎朝のメールの件名と HTML (`book_mail.rs`、純関数)・毎朝のメールの流れ (`morning_mail.rs`、DB と送り手は trait)。

## コマンド
```bash
bash scripts/check-exposure.sh && bash scripts/check-exposure-test.sh
cargo fmt --all --check && cargo clippy --locked --workspace --all-targets -- -D warnings
cargo clippy --locked --target wasm32-unknown-unknown --release -- -D warnings
worker-build --release && npx wrangler@4.144.0 deploy --dry-run
```
**Rust のテストはローカルで走らせない (遅いため禁止。CI に任せる)。** CI は `cargo llvm-cov -p tenko-book` で
lib の本数 (いま 105) を固定し、`coverage_100.toml` の 100% gate を通す。テストを足したら ci.yml の本数も上げる。
実 DB のテストを足すときは `scripts/fetch-migrations.sh` (版は `scripts/ALC_MIGRATIONS_REV`) と postgres の service を CI に戻す。

## 規範
- 口は `/api/tenko-book/…` だけ。`GET /api/tenko-book/health` だけが**認可の外** (`{"ok":true}`。worker は DB に繋がずに返す)。
  それ以外は `require_tenant_header` (X-Tenant-ID 無し → 401) → `require_auth_user` (X-User-ID/Email/Role が揃わない → 401)。
  そのうえで `/me` 以外の口 (読みも書きも) は**運行管理者だけ** (`routes::require_manager` の route_layer 1 か所。それ以外 403 `{"error":"not_manager"}`・照会が DB に届かなければ 500)。
  運行管理者 = ログインの役割 (`AuthUser.role`) が admin / manager、または LINE WORKS で結び付いた社員 (`pg::sql::ME`、
  alc-measurements-worker の `bp_settings.rs` の写し。削除された社員は結び付かない) の `employees.role` に manager / admin を含む (`auth::is_manager`)。
  新しい口は認可の内側 (`routes::tenant_router` の `managers_only`) に足す。口の中で役割を判定し直さない。
- 組み立て (`book::build`・`vehicle_book::build`) は DB にも binding にも触らない純関数に保つ。SQL (`pg.rs`) と binding (`src/bindings.rs`) は薄い写し替えだけ。
  口のテストは `pg::Store`・`ichiban::IchibanApi` の偽物を差す (`pg.rs` は実 DB のテストが無いので coverage の登録簿の外)。
- 一番星 Worker は Service Binding `ICHIBAN_DB` (本番だけ。staging には置かない)。無い・失敗・タイムアウトでも点呼簿は 500 にせず、
  `ichiban.ok = false` で点呼とデジタコだけで組み立てる。
- 公開範囲を弱めない: 本番・staging とも Service Binding (auth-worker) だけ。どの env も `workers_dev`/`preview_urls` = false、
  route 無し。`scripts/check-exposure.sh` が CI で検査し、`check-exposure-test.sh` が陰性対照。
  `wrangler.toml` の表の順を変えない (陰性対照が `[build]`・`[env.staging.observability]`・`[env.staging.version_metadata]` の
  直前に行を挿す作り。vars は既に在る表の中に行を足す。新しい表は placement より後)。binding は env に継承されないので named env には個別に再宣言する。
- DB の経路 (`src/db.rs`、上から見て最初にあるもの): staging は DO の binding `STAGING_DB` (別 Worker
  `alc-staging-db-staging` の PGlite。env.staging に 1 件だけ) → 本番 Hyperdrive `TENKO_BOOK_HYPERDRIVE` (トップレベルだけ。
  設定は他の worker と共有) → ローカル `DATABASE_URL` (`wrangler dev --env local`)。binding が在るのに繋がらなければ 500 で次の段へ落とさない。
- DB は `PgClient::tenant_tx` + `query_typed` 系だけ (名前付き prepared statement 禁止)。WHERE に tenant_id も明示する。
- 応答・ログには固定の語だけ (識別子・入力値・生のエラー文を出さない)。メールのログも固定の語と件数だけ (宛先・氏名・tenant_id を出さない)。
- 定時実行 (`[triggers]`) は本番だけ。triggers は env に継承されるので staging・local は `crons = []` (check-exposure が検査)。
  `send_email` の binding に宛先 (`destination_address`) を書かない (宛先は notify のグループで決める)。
- kit (`alc-core-wasm`・`alc-worker-db`) の rev は直下 `Cargo.toml` の 1 か所で、2 つとも同じ rev。
- public repo: ホスト名・tenant UUID・個人情報を書かない。デプロイは PR = dry-run、main = staging、`v*` タグ = 本番
  (Tag Release を手動。手で `v*` を push しない)。

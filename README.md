# rust-tenko-book-worker

点呼簿作成アプリ (大石運輸倉庫・北海大運)。Refs ohishi-exp/nuxt-tenko-book#1

## 口 (auth-worker から Service Binding で呼ばれる)
- `GET /api/tenko-book/health` — 認可の外
- `GET /api/tenko-book/me`
- `GET /api/tenko-book/book?date=YYYY-MM-DD` — その日 (JST) の点呼簿 (点呼の営業所ごとの表と所属未確定)
- `GET /api/tenko-book/vehicle-book?date=YYYY-MM-DD` — その日 (JST) の車両の点呼簿 (1 行 = 車両。営業所ごとの全車両 (90 日以内に運行のある車両。営業所は直近の運行の営業所) と所属未確定。車両の中はその日に掛かる運行 (何日もかかる運行は途中の日にも) 1 件 = 1 行 (`source: "dtako"`) と、デジタコにまだ無く一番星にだけ明細がある乗務員の行 (`source: "ichiban"`)。点呼の乗務前・乗務後は行ごとに選ぶ)
- `GET /api/tenko-book/office-sources` — 一番星の部門・デジタコの営業所を点呼の営業所に対応づける表と、その登録画面の材料
- `PUT` / `DELETE /api/tenko-book/office-sources/{source}/{code}` — 対応表の読み書き (admin / manager だけ)
- `POST /api/tenko-book/tenko-links` — 空欄の乗務前・乗務後に別の運行の点呼を手で借りる (1 行足すだけ。admin / manager だけ。`tenko_record_id: null` で借りるのをやめる)。`/vehicle-book` ではその日の (運行NO, 乗務員, 欄) ごとの最新の行が自動の結果より優先され、置き換えた欄に `pre_link` / `post_link` が付く
- `GET /api/tenko-book/tenko-links?date=YYYY-MM-DD&unko_no=…&employee_id=…` — その行の手で借りた点呼の履歴 (新しい順)
- `POST /api/tenko-book/tenko-locations` — 過去の点呼の場所 (点呼の営業所) を登録する (1 行足すだけ。admin / manager だけ。`office_id: null` で登録をやめる)。点呼の `location` は 登録の最新 → 記録の場所 → 端末の営業所の補い の順で決まり、登録なら `location_registered: true`
- `POST /api/tenko-book/tenko-locations/bulk` — その日 (JST) の点呼のうち、記録の場所が空で登録が無く、端末の営業所が 1 つに決まるものを全部その営業所で登録する (admin / manager だけ。`{registered, skipped_ambiguous}`)
- `GET /api/tenko-book/tenko-locations?tenko_record_id=…` — その点呼の場所の登録の履歴 (新しい順)
- `POST /api/tenko-book/entries` — 点呼簿の行の欄 (crew・status・pre・mid・post) に手で書き足す (1 行足すだけ。admin / manager だけ。`content: null` で消す)。`/vehicle-book` の行 (`crews` の各行と車両の行) に `row_key` と、効いている手書き `entries` が付く (自動の値はそのまま)
- `GET /api/tenko-book/entries?date=YYYY-MM-DD&row_key=…&slot=…&entry_key=…` — その欄の手書きの履歴 (新しい順)

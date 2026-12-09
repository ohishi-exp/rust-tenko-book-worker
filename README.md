# rust-tenko-book-worker

点呼簿作成アプリ (大石運輸倉庫・北海大運)。Refs ohishi-exp/nuxt-tenko-book#1

## 口 (auth-worker から Service Binding で呼ばれる)
- `GET /api/tenko-book/health` — 認可の外
- `GET /api/tenko-book/me`
- `GET /api/tenko-book/book?date=YYYY-MM-DD` — その日 (JST) の点呼簿 (点呼の営業所ごとの表と所属未確定)
- `GET /api/tenko-book/office-sources` — 一番星の部門・デジタコの営業所を点呼の営業所に対応づける表と、その登録画面の材料
- `PUT` / `DELETE /api/tenko-book/office-sources/{source}/{code}` — 対応表の読み書き (admin / manager だけ)

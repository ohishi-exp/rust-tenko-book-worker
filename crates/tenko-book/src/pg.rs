//! DB の読み書きの抽象 ([`Store`]) と、postgres での実装 ([`PgStore`])。
//!
//! SQL を流すのはこの 1 か所だけ。すべて `PgClient::tenant_tx` (transaction 単位の RLS) の中で、型付きの名前なしの文
//! (`query_typed` 系・`execute_typed`) だけを使う (Hyperdrive 経由では名前付き prepared statement で接続が切れる)。
//! RLS に加えて、どの文も `tenant_id = <ヘッダーの tenant>` を WHERE / VALUES に明示する
//! (dtako_offices・dtako_operations は FORCE RLS が無いので、これが絞り込みの担保になる)。
//!
//! [`PgStore`] は薄い写し替えだけ (組み立ては `book::build`)。実 DB のテストは持たない (CI の coverage の対象外。
//! 口のテストは [`Store`] の偽物を差す)。

use alc_worker_db::{PgClient, TenantTx, TxOutput};
use chrono::{DateTime, NaiveDate, Utc};
use futures_util::future::BoxFuture;
use futures_util::lock::Mutex;
use serde::Serialize;
use tokio_postgres::types::Type;
use uuid::Uuid;

use crate::auth::LinkedEmployee;
use crate::book::{
    jst_day_range, office_order, DbBook, DtakoOp, Employee, LocationCandidate, Office, Source,
    TenkoRec,
};
use crate::carins::grant_date;
use crate::entry::{BookEntry, EntrySlot};
use crate::morning_mail::MAIL_GROUP;
use crate::vehicle_book::{running_range, DbVehicleBook, DtakoVehicle, LinkKind, TenkoLink};

/// DB の失敗。中身は持たない (応答・ログに生のエラー文を出さない)
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StoreError;

/// 対応表の登録画面の材料 (一番星の部門は別に一番星から読む)
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SourcesData {
    /// `book::office_order` の順
    pub offices: Vec<Office>,
    /// dtako_offices の (office_cd, office_name)。office_cd 順
    pub dtako_offices: Vec<(String, String)>,
    pub sources: Vec<Source>,
}

/// 手で借りる点呼の 1 行 (tenko_book_tenko_links へ足すもの。口で確かめ済み)
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NewTenkoLink {
    pub work_date: NaiveDate,
    pub unko_no: String,
    pub employee_id: Uuid,
    pub kind: LinkKind,
    pub tenko_record_id: Option<Uuid>,
    pub reason: String,
    pub previous_label: String,
    pub changed_by_user_id: Uuid,
    pub changed_by_name: String,
}

/// 手で借りた点呼の履歴の 1 行 (`GET /tenko-links`)
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TenkoLinkHistory {
    /// "pre" | "post"
    pub kind: String,
    pub tenko_record_id: Option<Uuid>,
    /// 借りた点呼の時刻 (NULL の行は null)
    pub recorded_at: Option<DateTime<Utc>>,
    pub reason: String,
    pub previous_label: String,
    pub changed_by_name: String,
    pub created_at: DateTime<Utc>,
}

/// 点呼の場所の登録 1 行 (tenko_record_locations へ足すもの。口で確かめ済み)
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NewLocation {
    pub tenko_record_id: Uuid,
    /// `None` = 登録をやめる
    pub office_id: Option<Uuid>,
    pub reason: String,
    pub previous_label: String,
    pub changed_by_user_id: Uuid,
    pub changed_by_name: String,
}

/// 点呼の場所の登録の履歴の 1 行 (`GET /tenko-locations`)
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LocationHistory {
    pub office_id: Option<Uuid>,
    /// 営業所名 (NULL の行は null)
    pub office_name: Option<String>,
    pub reason: String,
    pub previous_label: String,
    pub changed_by_name: String,
    pub created_at: DateTime<Utc>,
}

/// 手書きの 1 行 (tenko_book_entries へ足すもの。口で確かめ済み)
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NewEntry {
    pub work_date: NaiveDate,
    pub row_key: String,
    pub slot: EntrySlot,
    pub entry_key: String,
    /// `None` = 手書きを消す
    pub content: Option<serde_json::Value>,
    pub reason: String,
    pub previous_label: String,
    pub changed_by_user_id: Uuid,
    pub changed_by_name: String,
}

/// 手書きの履歴の 1 行 (`GET /entries`)
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EntryHistory {
    pub content: Option<serde_json::Value>,
    pub reason: String,
    pub previous_label: String,
    pub changed_by_name: String,
    pub created_at: DateTime<Utc>,
}

/// 点呼の記録の乗務員と時刻 (手で借りる点呼の確かめ用)
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TenkoRecordRef {
    pub employee_id: Uuid,
    pub recorded_at: DateTime<Utc>,
}

/// 毎朝のメールの宛先 (グループが在るか, 使える email (昇順・重複なし))
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Recipients {
    pub group_exists: bool,
    pub emails: Vec<String>,
}

/// 口と毎朝のメールが使う DB の読み書き
pub trait Store: Send + Sync {
    /// その日 (JST) の点呼簿の材料
    fn book(&self, tenant_id: Uuid, date: NaiveDate) -> BoxFuture<'_, Result<DbBook, StoreError>>;
    /// その日 (JST) の車両の点呼簿の材料 (点呼簿の材料 + date までの 90 日以内に運行がある車両)
    fn vehicle_book(
        &self,
        tenant_id: Uuid,
        date: NaiveDate,
    ) -> BoxFuture<'_, Result<DbVehicleBook, StoreError>>;
    fn sources(&self, tenant_id: Uuid) -> BoxFuture<'_, Result<SourcesData, StoreError>>;
    /// 対応表の upsert。`office_id` がテナントの営業所でなければ `Ok(false)` (何も書かない)
    fn put_source(&self, tenant_id: Uuid, s: Source) -> BoxFuture<'_, Result<bool, StoreError>>;
    /// 対応表の 1 行を消す (無くても `Ok`)
    fn delete_source(
        &self,
        tenant_id: Uuid,
        source: String,
        code: String,
    ) -> BoxFuture<'_, Result<(), StoreError>>;
    /// テナントの点呼の記録 1 件 (無ければ `Ok(None)`)
    fn tenko_record(
        &self,
        tenant_id: Uuid,
        id: Uuid,
    ) -> BoxFuture<'_, Result<Option<TenkoRecordRef>, StoreError>>;
    /// 手で借りる点呼を 1 行足す。`employee_id` がテナントの社員でなければ `Ok(None)` (何も書かない)。
    /// 足せたら created_at
    fn add_tenko_link(
        &self,
        tenant_id: Uuid,
        link: NewTenkoLink,
    ) -> BoxFuture<'_, Result<Option<DateTime<Utc>>, StoreError>>;
    /// その行 (日・運行NO・乗務員) の手で借りた点呼の履歴 (新しい順)
    fn tenko_links(
        &self,
        tenant_id: Uuid,
        date: NaiveDate,
        unko_no: String,
        employee_id: Uuid,
    ) -> BoxFuture<'_, Result<Vec<TenkoLinkHistory>, StoreError>>;
    /// 点呼の場所の登録を 1 行足す。点呼か営業所 (NULL でないとき) がテナントのものでなければ `Ok(None)` (何も書かない)。
    /// 足せたら created_at
    fn add_location(
        &self,
        tenant_id: Uuid,
        loc: NewLocation,
    ) -> BoxFuture<'_, Result<Option<DateTime<Utc>>, StoreError>>;
    /// その日 (JST) の点呼の、場所の一括登録の材料
    fn location_candidates(
        &self,
        tenant_id: Uuid,
        date: NaiveDate,
    ) -> BoxFuture<'_, Result<Vec<LocationCandidate>, StoreError>>;
    /// 場所の登録をまとめて足す (1 つの transaction)。その間に登録が入った点呼は足さない。足した数
    fn add_locations(
        &self,
        tenant_id: Uuid,
        locs: Vec<NewLocation>,
    ) -> BoxFuture<'_, Result<u64, StoreError>>;
    /// その点呼の場所の登録の履歴 (新しい順)
    fn tenko_locations(
        &self,
        tenant_id: Uuid,
        tenko_record_id: Uuid,
    ) -> BoxFuture<'_, Result<Vec<LocationHistory>, StoreError>>;
    /// 手書きを 1 行足す。created_at
    fn add_entry(
        &self,
        tenant_id: Uuid,
        entry: NewEntry,
    ) -> BoxFuture<'_, Result<DateTime<Utc>, StoreError>>;
    /// その欄 (日・行・欄・鍵) の手書きの履歴 (新しい順)
    fn entries(
        &self,
        tenant_id: Uuid,
        date: NaiveDate,
        row_key: String,
        slot: EntrySlot,
        entry_key: String,
    ) -> BoxFuture<'_, Result<Vec<EntryHistory>, StoreError>>;
    /// 毎朝のメールを送る会社 (notify のグループ「点呼簿」に宛先がある会社。全テナントの横断)
    fn mail_tenants(&self) -> BoxFuture<'_, Result<Vec<Uuid>, StoreError>>;
    /// その会社のグループ「点呼簿」([`crate::morning_mail::MAIL_GROUP`]) の宛先
    fn mail_recipients(&self, tenant_id: Uuid) -> BoxFuture<'_, Result<Recipients, StoreError>>;
    /// ログインした人 (users.id) に結び付いた社員 (無い・削除済みなら `None`)。運行管理者の判定と `/me` が使う
    fn linked_employee(
        &self,
        tenant_id: Uuid,
        user_id: Uuid,
    ) -> BoxFuture<'_, Result<Option<LinkedEmployee>, StoreError>>;
}

pub mod sql {
    /// ログインした人に結び付いた社員 ($1 tenant_id / $2 users.id → name, role)。
    /// ippoan/alc-measurements-worker の `crates/measurements/src/bp_settings.rs` の `sql::ME` の写し
    /// (alc-app の運行管理者の入口と同じ結び付け): users.lineworks_id と bp_notify_settings.lineworks_user_id
    /// (どちらも LINE WORKS の userId) を突き合わせ、削除されていない社員だけ
    pub const ME: &str = "SELECT e.name, e.role FROM alc_api.users u \
         JOIN alc_api.bp_notify_settings s ON s.tenant_id = u.tenant_id AND s.lineworks_user_id = u.lineworks_id \
         JOIN alc_api.employees e ON e.tenant_id = s.tenant_id AND e.id = s.employee_id AND e.deleted_at IS NULL \
         WHERE u.tenant_id = $1 AND u.id = $2";

    /// 毎朝のメールを送る会社 (SECURITY DEFINER の関数、alc-migrations 237。nil のテナントの transaction で呼ぶ)
    pub const MAIL_TENANTS: &str = "SELECT t FROM alc_api.list_tenko_book_mail_tenants() AS t";

    /// 宛先 (ippoan/alc-tenko-worker の mail.rs の `RECIPIENTS` の写し)。グループ → (LEFT JOIN) メンバー → 宛先。
    /// グループが在ってメンバーが 0 でもグループの行は 1 行返る (email は NULL)。グループが無ければ 0 行 —
    /// 設定漏れと「メンバー 0」を見分けるため。使えない宛先 (`enabled` でない・email が NULL) は JOIN の条件で落とす。
    /// $1 グループの名前 / $2 tenant_id → email
    pub const RECIPIENTS: &str = "SELECT r.email \
         FROM alc_api.notify_groups g \
         LEFT JOIN alc_api.notify_recipient_groups m ON m.group_id = g.id \
         LEFT JOIN alc_api.notify_recipients r ON r.id = m.recipient_id \
             AND r.tenant_id = $2 AND r.enabled AND r.email IS NOT NULL \
         WHERE g.name = $1 AND g.tenant_id = $2";

    /// 点呼の記録 ($1 tenant_id / $2 以上 / $3 未満)。点呼者は 責任者名 → 判定者 (記録に紐づく判定の表の最新の行。
    /// 無ければセッションの判定者) の順 (alc-tenko-worker の records.rs の LATERAL と同じ取り方)。
    /// 最後の 2 列は場所が空 (NULL か空白だけ) の記録だけ、その点呼のセッションの測定の端末 (measurements.device_id) が
    /// 今登録されている点呼の営業所 (tenko_office_devices) の id と名前 (営業所名・id の順。無ければ空の配列)。
    /// 記録は書き換えず、表示のときに場所を補う (`book::tenko`)。
    /// その後の 1 列は後から登録した場所 (tenko_record_locations の最新の行の営業所名。最新の行の営業所が NULL・登録が無ければ NULL)。
    /// 最後の 2 列は記録の状態と取消の理由 (record_data の `cancel_reason`)。取り消した点呼を外すのは組み立て (`book::TenkoRec::is_cancelled`)
    pub const RECORDS: &str = "SELECT r.employee_id, r.tenko_type, r.recorded_at, r.tenko_method, \
         r.alcohol_result, r.alcohol_value, \
         COALESCE(NULLIF(btrim(r.responsible_manager_name), ''), \
             CASE WHEN j.id IS NULL THEN e.name ELSE j.judged_by_name END), \
         r.self_declaration::text, r.daily_inspection::text, r.instruction, \
         r.report_vehicle_road_status, r.report_driver_alternation, r.report_no_report, \
         r.temperature, r.systolic, r.diastolic, r.location, r.id, \
         COALESCE(dev.ids, '{}'), COALESCE(dev.names, '{}'), reg.name, \
         r.status, r.record_data->>'cancel_reason' \
         FROM alc_api.tenko_records r \
         LEFT JOIN alc_api.tenko_sessions s ON s.id = r.session_id AND s.tenant_id = r.tenant_id \
         LEFT JOIN alc_api.employees e ON e.id = s.manager_judgment_by AND e.tenant_id = r.tenant_id \
         LEFT JOIN LATERAL (SELECT jj.id, jj.judged_by_name FROM alc_api.tenko_record_judgments jj \
             WHERE jj.tenant_id = r.tenant_id AND jj.record_id = r.id \
             ORDER BY jj.created_at DESC, jj.id DESC LIMIT 1) j ON true \
         LEFT JOIN LATERAL (SELECT array_agg(o.id ORDER BY o.name, o.id) AS ids, \
             array_agg(o.name ORDER BY o.name, o.id) AS names \
             FROM alc_api.measurements m \
             JOIN alc_api.tenko_office_devices d ON d.tenant_id = m.tenant_id AND d.device_id = m.device_id \
             JOIN alc_api.tenko_offices o ON o.tenant_id = d.tenant_id AND o.id = d.office_id \
             WHERE NULLIF(btrim(r.location), '') IS NULL \
             AND m.tenant_id = r.tenant_id AND m.id = s.measurement_id) dev ON true \
         LEFT JOIN LATERAL (SELECT lo.name FROM alc_api.tenko_record_locations l \
             LEFT JOIN alc_api.tenko_offices lo ON lo.tenant_id = l.tenant_id AND lo.id = l.office_id \
             WHERE l.tenant_id = r.tenant_id AND l.tenko_record_id = r.id \
             ORDER BY l.created_at DESC, l.id DESC LIMIT 1) reg ON true \
         WHERE r.tenant_id = $1 AND r.recorded_at >= $2 AND r.recorded_at < $3 \
         ORDER BY r.recorded_at, r.id";

    /// 場所の一括登録の材料 ($1 tenant_id / $2 以上 / $3 未満): 点呼の記録の場所、場所の登録が 1 行でもあるか、
    /// 場所が空 (NULL か空白だけ) の記録だけ、その点呼の端末が今登録されている点呼の営業所の id (重複なし。RECORDS と同じ取り方)
    pub const LOCATION_CANDIDATES: &str = "SELECT r.id, r.location, \
         EXISTS (SELECT 1 FROM alc_api.tenko_record_locations l \
             WHERE l.tenant_id = r.tenant_id AND l.tenko_record_id = r.id), \
         COALESCE(dev.ids, '{}') \
         FROM alc_api.tenko_records r \
         LEFT JOIN alc_api.tenko_sessions s ON s.id = r.session_id AND s.tenant_id = r.tenant_id \
         LEFT JOIN LATERAL (SELECT array_agg(DISTINCT o.id) AS ids \
             FROM alc_api.measurements m \
             JOIN alc_api.tenko_office_devices d ON d.tenant_id = m.tenant_id AND d.device_id = m.device_id \
             JOIN alc_api.tenko_offices o ON o.tenant_id = d.tenant_id AND o.id = d.office_id \
             WHERE NULLIF(btrim(r.location), '') IS NULL \
             AND m.tenant_id = r.tenant_id AND m.id = s.measurement_id) dev ON true \
         WHERE r.tenant_id = $1 AND r.recorded_at >= $2 AND r.recorded_at < $3 \
         ORDER BY r.recorded_at, r.id";

    /// 点呼の場所の登録を 1 行足す ($1 tenant_id / $2 tenko_record_id / $3 office_id / $4 reason / $5 previous_label /
    /// $6 changed_by_user_id / $7 changed_by_name)。点呼がテナントに無い・営業所 (NULL でないとき) がテナントに無ければ 0 行
    pub const LOCATION_INSERT: &str = "INSERT INTO alc_api.tenko_record_locations \
         (tenant_id, tenko_record_id, office_id, reason, previous_label, changed_by_user_id, changed_by_name) \
         SELECT $1, $2, $3, $4, $5, $6, $7 \
         WHERE EXISTS (SELECT 1 FROM alc_api.tenko_records WHERE tenant_id = $1 AND id = $2) \
         AND ($3 IS NULL OR EXISTS (SELECT 1 FROM alc_api.tenko_offices WHERE tenant_id = $1 AND id = $3)) \
         RETURNING created_at";

    /// 一括登録の 1 行 (引数は LOCATION_INSERT と同じ。営業所は NULL にしない)。その点呼に登録が既にあれば足さない
    pub const LOCATION_BULK_INSERT: &str = "INSERT INTO alc_api.tenko_record_locations \
         (tenant_id, tenko_record_id, office_id, reason, previous_label, changed_by_user_id, changed_by_name) \
         SELECT $1, $2, $3, $4, $5, $6, $7 \
         WHERE EXISTS (SELECT 1 FROM alc_api.tenko_records WHERE tenant_id = $1 AND id = $2) \
         AND EXISTS (SELECT 1 FROM alc_api.tenko_offices WHERE tenant_id = $1 AND id = $3) \
         AND NOT EXISTS (SELECT 1 FROM alc_api.tenko_record_locations \
             WHERE tenant_id = $1 AND tenko_record_id = $2)";

    /// その点呼の場所の登録の履歴 ($1 tenant_id / $2 tenko_record_id)。新しい順
    pub const LOCATION_HISTORY: &str = "SELECT l.office_id, o.name, l.reason, l.previous_label, \
         l.changed_by_name, l.created_at \
         FROM alc_api.tenko_record_locations l \
         LEFT JOIN alc_api.tenko_offices o ON o.tenant_id = l.tenant_id AND o.id = l.office_id \
         WHERE l.tenant_id = $1 AND l.tenko_record_id = $2 \
         ORDER BY l.created_at DESC, l.id DESC";

    /// その日の手書き ($1 tenant_id / $2 work_date)。(行, 欄, 鍵) ごとの最新の 1 行
    pub const ENTRIES: &str = "SELECT DISTINCT ON (row_key, slot, entry_key) \
         row_key, slot, entry_key, content::text, reason, changed_by_name, created_at \
         FROM alc_api.tenko_book_entries \
         WHERE tenant_id = $1 AND work_date = $2 \
         ORDER BY row_key, slot, entry_key, created_at DESC, id DESC";

    /// 手書きを 1 行足す ($1 tenant_id / $2 work_date / $3 row_key / $4 slot / $5 entry_key / $6 content (JSON の文字列) /
    /// $7 reason / $8 previous_label / $9 changed_by_user_id / $10 changed_by_name)
    pub const ENTRY_INSERT: &str = "INSERT INTO alc_api.tenko_book_entries \
         (tenant_id, work_date, row_key, slot, entry_key, content, reason, previous_label, \
          changed_by_user_id, changed_by_name) \
         VALUES ($1, $2, $3, $4, $5, $6::jsonb, $7, $8, $9, $10) \
         RETURNING created_at";

    /// その欄の手書きの履歴 ($1 tenant_id / $2 work_date / $3 row_key / $4 slot / $5 entry_key)。新しい順
    pub const ENTRY_HISTORY: &str =
        "SELECT content::text, reason, previous_label, changed_by_name, \
         created_at FROM alc_api.tenko_book_entries \
         WHERE tenant_id = $1 AND work_date = $2 AND row_key = $3 AND slot = $4 AND entry_key = $5 \
         ORDER BY created_at DESC, id DESC";

    /// その日のデジタコの運行 ($1 tenant_id / $2 日付)。営業所は dtako_offices.office_cd に引き直す
    pub const OPERATIONS: &str = "SELECT o.driver_id, o.vehicle_id, d.office_cd, d.office_name, \
         o.departure_at, o.return_at, o.garage_out_at, o.garage_in_at, o.unko_no, o.total_distance \
         FROM alc_api.dtako_operations o \
         LEFT JOIN alc_api.dtako_offices d ON d.id = o.office_id AND d.tenant_id = o.tenant_id \
         WHERE o.tenant_id = $1 AND COALESCE(o.operation_date, o.reading_date) = $2 \
         AND o.driver_id IS NOT NULL \
         ORDER BY o.driver_id, o.unko_no, o.crew_role";

    /// 車両の点呼簿の運行 ($1 tenant_id / $2 日付 / $3 以上 / $4 未満): 始業 (出庫、無ければ出発) が
    /// `vehicle_book::running_range` の中 (デジタコの壁時計のまま比べる) の運行と、始業の無い運行のうち運行日 (無ければ読取日) = $2 のもの。
    /// その日に掛かるかは `vehicle_book::runs_on` が決める (ここは全期間を持ってこないための前絞り)
    pub const RUNNING_OPERATIONS: &str =
        "SELECT o.driver_id, o.vehicle_id, d.office_cd, d.office_name, \
         o.departure_at, o.return_at, o.garage_out_at, o.garage_in_at, o.unko_no, o.total_distance \
         FROM alc_api.dtako_operations o \
         LEFT JOIN alc_api.dtako_offices d ON d.id = o.office_id AND d.tenant_id = o.tenant_id \
         WHERE o.tenant_id = $1 AND o.driver_id IS NOT NULL \
         AND (COALESCE(o.garage_out_at, o.departure_at) >= $3 \
             AND COALESCE(o.garage_out_at, o.departure_at) < $4 \
           OR COALESCE(o.garage_out_at, o.departure_at) IS NULL \
             AND COALESCE(o.operation_date, o.reading_date) = $2) \
         ORDER BY o.driver_id, o.unko_no, o.crew_role";

    /// 車両の点呼簿に載せる車両 ($1 tenant_id / $2 日付): $2 までの 90 日 ($2 を含む) に運行がある車両と、
    /// その車両の直近の運行 (運行日 → 出発 → 運行NO の新しい順の先頭) の営業所の office_cd。
    /// dtako_vehicles・dtako_offices・dtako_operations は FORCE RLS が無いので、3 つとも tenant_id で絞る
    pub const VEHICLES: &str =
        "SELECT DISTINCT ON (v.id) v.id, v.vehicle_cd, v.vehicle_name, d.office_cd \
         FROM alc_api.dtako_vehicles v \
         JOIN alc_api.dtako_operations o ON o.vehicle_id = v.id AND o.tenant_id = v.tenant_id \
         LEFT JOIN alc_api.dtako_offices d ON d.id = o.office_id AND d.tenant_id = o.tenant_id \
         WHERE v.tenant_id = $1 AND o.tenant_id = $1 \
         AND COALESCE(o.operation_date, o.reading_date) <= $2 \
         AND COALESCE(o.operation_date, o.reading_date) > $2 - 90 \
         ORDER BY v.id, COALESCE(o.operation_date, o.reading_date) DESC, \
         o.departure_at DESC NULLS LAST, o.unko_no DESC, o.crew_role";

    /// 電子車検証の登録番号と登録年月日 (元号・年・月・日の TEXT。西暦への変換は `carins::grant_date`)。
    /// car_inspection は FORCE RLS (tenant_isolation) が効くが、ほかと揃えて tenant_id でも絞る
    pub const CAR_REGISTRATIONS: &str =
        "SELECT \"EntryNoCarNo\", \"ReggrantdateE\", \"ReggrantdateY\", \
         \"ReggrantdateM\", \"ReggrantdateD\" FROM alc_api.car_inspection WHERE tenant_id = $1";

    /// テナントの社員 (削除されたものも。driver_cd の突き合わせでは削除されていない方を先に使う)
    pub const EMPLOYEES: &str = "SELECT id, name, driver_cd, deleted_at IS NULL, \
         face_approval_status <> 'none', department \
         FROM alc_api.employees WHERE tenant_id = $1 ORDER BY (deleted_at IS NULL) DESC, id";

    /// 営業所と会社名 (migration 214 の意味: 事業者の名前 → 営業所の company_name (空白だけは無いもの扱い) →
    /// テナントの既定の事業者 (is_self) の名前。company_id が NULL の営業所は自社とみなす。どれも無ければ NULL)。
    /// 並びは `book::office_order` と同じ (会社名 (NULL は最後)・営業所名・id)。読んだ後も Rust で並べ直す
    pub const OFFICES: &str = "SELECT o.id, o.name, \
         COALESCE(c.name, NULLIF(btrim(o.company_name), ''), s.name) AS company_name \
         FROM alc_api.tenko_offices o \
         LEFT JOIN alc_api.tenko_companies c ON c.tenant_id = o.tenant_id AND c.id = o.company_id \
         LEFT JOIN alc_api.tenko_companies s ON s.tenant_id = o.tenant_id AND s.is_self \
         WHERE o.tenant_id = $1 \
         ORDER BY COALESCE(c.name, NULLIF(btrim(o.company_name), ''), s.name) NULLS LAST, o.name, o.id";

    pub const SOURCES: &str = "SELECT source, code, office_id FROM alc_api.tenko_office_sources \
         WHERE tenant_id = $1 ORDER BY source, code";

    pub const DTAKO_OFFICES: &str = "SELECT office_cd, office_name FROM alc_api.dtako_offices \
         WHERE tenant_id = $1 ORDER BY office_cd";

    /// 対応表の upsert ($1 tenant_id / $2 source / $3 code / $4 office_id)。営業所がテナントに無ければ 0 行
    pub const SOURCE_UPSERT: &str = "INSERT INTO alc_api.tenko_office_sources \
         (tenant_id, source, code, office_id) \
         SELECT $1, $2, $3, $4 WHERE EXISTS \
         (SELECT 1 FROM alc_api.tenko_offices WHERE tenant_id = $1 AND id = $4) \
         ON CONFLICT (tenant_id, source, code) DO UPDATE SET office_id = EXCLUDED.office_id";

    /// その日の手で借りた点呼 ($1 tenant_id / $2 work_date)。(運行NO, 乗務員, 欄) ごとの最新の 1 行
    pub const LINKS: &str = "SELECT DISTINCT ON (unko_no, employee_id, kind) \
         unko_no, employee_id, kind, tenko_record_id, reason, changed_by_name, created_at \
         FROM alc_api.tenko_book_tenko_links \
         WHERE tenant_id = $1 AND work_date = $2 \
         ORDER BY unko_no, employee_id, kind, created_at DESC, id DESC";

    /// 点呼の記録 1 件の乗務員と時刻 ($1 tenant_id / $2 id)
    pub const TENKO_RECORD: &str = "SELECT employee_id, recorded_at FROM alc_api.tenko_records \
         WHERE tenant_id = $1 AND id = $2";

    /// 手で借りる点呼を 1 行足す ($1 tenant_id / $2 work_date / $3 unko_no / $4 employee_id / $5 kind /
    /// $6 tenko_record_id / $7 reason / $8 previous_label / $9 changed_by_user_id / $10 changed_by_name)。
    /// 社員がテナントに無ければ 0 行
    pub const LINK_INSERT: &str = "INSERT INTO alc_api.tenko_book_tenko_links \
         (tenant_id, work_date, unko_no, employee_id, kind, tenko_record_id, reason, previous_label, \
          changed_by_user_id, changed_by_name) \
         SELECT $1, $2, $3, $4, $5, $6, $7, $8, $9, $10 WHERE EXISTS \
         (SELECT 1 FROM alc_api.employees WHERE tenant_id = $1 AND id = $4) \
         RETURNING created_at";

    /// その行の履歴 ($1 tenant_id / $2 work_date / $3 unko_no / $4 employee_id)。新しい順
    pub const LINK_HISTORY: &str = "SELECT l.kind, l.tenko_record_id, r.recorded_at, l.reason, \
         l.previous_label, l.changed_by_name, l.created_at \
         FROM alc_api.tenko_book_tenko_links l \
         LEFT JOIN alc_api.tenko_records r ON r.tenant_id = l.tenant_id AND r.id = l.tenko_record_id \
         WHERE l.tenant_id = $1 AND l.work_date = $2 AND l.unko_no = $3 AND l.employee_id = $4 \
         ORDER BY l.created_at DESC, l.id DESC";

    pub const SOURCE_DELETE: &str = "DELETE FROM alc_api.tenko_office_sources \
         WHERE tenant_id = $1 AND source = $2 AND code = $3";
}

impl TxOutput for DbBook {}
impl TxOutput for DbVehicleBook {}
impl TxOutput for SourcesData {}
impl TxOutput for TenkoRecordRef {}
impl TxOutput for TenkoLinkHistory {}
impl TxOutput for LocationCandidate {}
impl TxOutput for LocationHistory {}
impl TxOutput for EntryHistory {}
impl TxOutput for Recipients {}
impl TxOutput for LinkedEmployee {}

/// 足した行の created_at (transaction の外へ持ち出す印。kit の版によっては DateTime に TxOutput が無い)
struct Created(DateTime<Utc>);
impl TxOutput for Created {}

/// [`Store`] の postgres での実装。接続は 1 本 (リクエストごとに worker が張る)
pub struct PgStore(Mutex<PgClient>);

impl PgStore {
    pub fn new(pg: PgClient) -> Self {
        Self(Mutex::new(pg))
    }
}

fn offices(rows: &[tokio_postgres::Row]) -> Vec<Office> {
    let mut v: Vec<Office> = rows
        .iter()
        .map(|r| Office {
            id: r.get(0),
            name: r.get(1),
            company_name: r.get(2),
        })
        .collect();
    v.sort_by(office_order);
    v
}

fn sources(rows: &[tokio_postgres::Row]) -> Vec<Source> {
    rows.iter()
        .map(|r| Source {
            source: r.get(0),
            code: r.get(1),
            office_id: r.get(2),
        })
        .collect()
}

/// JSONB を text で読んだものを JSON に戻す (NULL・読めないものは `None`)
fn json(text: Option<String>) -> Option<serde_json::Value> {
    serde_json::from_str(&text?).ok()
}

/// 点呼簿の材料を読む (transaction の中)。`running` = 車両の点呼簿 (運行はその日に掛かりうるもの。
/// `/book` はその日の運行日 (無ければ読取日) の運行)
async fn read_book(
    tx: &TenantTx<'_>,
    tenant_id: Uuid,
    date: NaiveDate,
    running: bool,
) -> Result<DbBook, tokio_postgres::Error> {
    let (from, to) = jst_day_range(date);
    let records = tx
        .query_typed(
            sql::RECORDS,
            &[
                (&tenant_id, Type::UUID),
                (&from, Type::TIMESTAMPTZ),
                (&to, Type::TIMESTAMPTZ),
            ],
        )
        .await?;
    let operations = if running {
        let (op_from, op_to) = running_range(date);
        tx.query_typed(
            sql::RUNNING_OPERATIONS,
            &[
                (&tenant_id, Type::UUID),
                (&date, Type::DATE),
                (&op_from, Type::TIMESTAMPTZ),
                (&op_to, Type::TIMESTAMPTZ),
            ],
        )
        .await?
    } else {
        tx.query_typed(
            sql::OPERATIONS,
            &[(&tenant_id, Type::UUID), (&date, Type::DATE)],
        )
        .await?
    };
    let employees = tx
        .query_typed(sql::EMPLOYEES, &[(&tenant_id, Type::UUID)])
        .await?;
    let office_rows = tx
        .query_typed(sql::OFFICES, &[(&tenant_id, Type::UUID)])
        .await?;
    let source_rows = tx
        .query_typed(sql::SOURCES, &[(&tenant_id, Type::UUID)])
        .await?;
    Ok(DbBook {
        records: records
            .iter()
            .map(|r| TenkoRec {
                id: r.get(17),
                employee_id: r.get(0),
                tenko_type: r.get(1),
                recorded_at: r.get(2),
                tenko_method: r.get(3),
                alcohol_result: r.get(4),
                alcohol_value: r.get(5),
                manager_name: r.get(6),
                self_declaration: json(r.get(7)),
                daily_inspection: json(r.get(8)),
                instruction: r.get(9),
                report_vehicle_road_status: r.get(10),
                report_driver_alternation: r.get(11),
                report_no_report: r.get(12),
                temperature: r.get(13),
                systolic: r.get(14),
                diastolic: r.get(15),
                location: r.get(16),
                registered_location: r.get(20),
                status: r.get(21),
                cancel_reason: r.get(22),
                device_offices: r
                    .get::<_, Vec<Uuid>>(18)
                    .into_iter()
                    .zip(r.get::<_, Vec<String>>(19))
                    .collect(),
            })
            .collect(),
        operations: operations
            .iter()
            .map(|r| DtakoOp {
                driver_id: r.get(0),
                unko_no: r.get(8),
                vehicle_id: r.get(1),
                office_cd: r.get(2),
                office_name: r.get(3),
                departure_at: r.get(4),
                return_at: r.get(5),
                garage_out_at: r.get(6),
                garage_in_at: r.get(7),
                total_distance: r.get(9),
            })
            .collect(),
        employees: employees
            .iter()
            .map(|r| Employee {
                id: r.get(0),
                name: r.get(1),
                driver_cd: r.get(2),
                active: r.get(3),
                face_registered: r.get(4),
                department: r.get(5),
            })
            .collect(),
        offices: offices(&office_rows),
        sources: sources(&source_rows),
    })
}

impl Store for PgStore {
    fn book(&self, tenant_id: Uuid, date: NaiveDate) -> BoxFuture<'_, Result<DbBook, StoreError>> {
        Box::pin(async move {
            let mut pg = self.0.lock().await;
            pg.tenant_tx(tenant_id, move |tx| {
                Box::pin(async move { read_book(tx, tenant_id, date, false).await })
            })
            .await
            .map_err(|_| StoreError)
        })
    }

    fn vehicle_book(
        &self,
        tenant_id: Uuid,
        date: NaiveDate,
    ) -> BoxFuture<'_, Result<DbVehicleBook, StoreError>> {
        Box::pin(async move {
            let mut pg = self.0.lock().await;
            pg.tenant_tx(tenant_id, move |tx| {
                Box::pin(async move {
                    let book = read_book(tx, tenant_id, date, true).await?;
                    let vehicles = tx
                        .query_typed(
                            sql::VEHICLES,
                            &[(&tenant_id, Type::UUID), (&date, Type::DATE)],
                        )
                        .await?;
                    let links = tx
                        .query_typed(sql::LINKS, &[(&tenant_id, Type::UUID), (&date, Type::DATE)])
                        .await?;
                    let entries = tx
                        .query_typed(
                            sql::ENTRIES,
                            &[(&tenant_id, Type::UUID), (&date, Type::DATE)],
                        )
                        .await?;
                    let registrations = tx
                        .query_typed(sql::CAR_REGISTRATIONS, &[(&tenant_id, Type::UUID)])
                        .await?;
                    Ok(DbVehicleBook {
                        book,
                        car_registrations: registrations
                            .iter()
                            .map(|r| (r.get(0), grant_date(r.get(1), r.get(2), r.get(3), r.get(4))))
                            .collect(),
                        entries: entries
                            .iter()
                            .filter_map(|r| {
                                Some(BookEntry {
                                    row_key: r.get(0),
                                    slot: EntrySlot::parse(r.get(1))?,
                                    entry_key: r.get(2),
                                    content: json(r.get(3)),
                                    reason: r.get(4),
                                    changed_by_name: r.get(5),
                                    created_at: r.get(6),
                                })
                            })
                            .collect(),
                        links: links
                            .iter()
                            .filter_map(|r| {
                                Some(TenkoLink {
                                    unko_no: r.get(0),
                                    employee_id: r.get(1),
                                    kind: LinkKind::parse(r.get(2))?,
                                    tenko_record_id: r.get(3),
                                    reason: r.get(4),
                                    changed_by_name: r.get(5),
                                    created_at: r.get(6),
                                })
                            })
                            .collect(),
                        vehicles: vehicles
                            .iter()
                            .map(|r| DtakoVehicle {
                                id: r.get(0),
                                vehicle_cd: r.get(1),
                                vehicle_name: r.get(2),
                                office_cd: r.get(3),
                            })
                            .collect(),
                    })
                })
            })
            .await
            .map_err(|_| StoreError)
        })
    }

    fn sources(&self, tenant_id: Uuid) -> BoxFuture<'_, Result<SourcesData, StoreError>> {
        Box::pin(async move {
            let mut pg = self.0.lock().await;
            pg.tenant_tx(tenant_id, move |tx| {
                Box::pin(async move {
                    let office_rows = tx
                        .query_typed(sql::OFFICES, &[(&tenant_id, Type::UUID)])
                        .await?;
                    let dtako = tx
                        .query_typed(sql::DTAKO_OFFICES, &[(&tenant_id, Type::UUID)])
                        .await?;
                    let source_rows = tx
                        .query_typed(sql::SOURCES, &[(&tenant_id, Type::UUID)])
                        .await?;
                    Ok(SourcesData {
                        offices: offices(&office_rows),
                        dtako_offices: dtako.iter().map(|r| (r.get(0), r.get(1))).collect(),
                        sources: sources(&source_rows),
                    })
                })
            })
            .await
            .map_err(|_| StoreError)
        })
    }

    fn put_source(&self, tenant_id: Uuid, s: Source) -> BoxFuture<'_, Result<bool, StoreError>> {
        Box::pin(async move {
            let mut pg = self.0.lock().await;
            pg.tenant_tx(tenant_id, move |tx| {
                Box::pin(async move {
                    let n = tx
                        .execute_typed(
                            sql::SOURCE_UPSERT,
                            &[
                                (&tenant_id, Type::UUID),
                                (&s.source, Type::TEXT),
                                (&s.code, Type::TEXT),
                                (&s.office_id, Type::UUID),
                            ],
                        )
                        .await?;
                    Ok(n > 0)
                })
            })
            .await
            .map_err(|_| StoreError)
        })
    }

    fn delete_source(
        &self,
        tenant_id: Uuid,
        source: String,
        code: String,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        Box::pin(async move {
            let mut pg = self.0.lock().await;
            pg.tenant_tx(tenant_id, move |tx| {
                Box::pin(async move {
                    tx.execute_typed(
                        sql::SOURCE_DELETE,
                        &[
                            (&tenant_id, Type::UUID),
                            (&source, Type::TEXT),
                            (&code, Type::TEXT),
                        ],
                    )
                    .await?;
                    Ok(())
                })
            })
            .await
            .map_err(|_| StoreError)
        })
    }
    fn tenko_record(
        &self,
        tenant_id: Uuid,
        id: Uuid,
    ) -> BoxFuture<'_, Result<Option<TenkoRecordRef>, StoreError>> {
        Box::pin(async move {
            let mut pg = self.0.lock().await;
            pg.tenant_tx(tenant_id, move |tx| {
                Box::pin(async move {
                    let row = tx
                        .query_typed_opt(
                            sql::TENKO_RECORD,
                            &[(&tenant_id, Type::UUID), (&id, Type::UUID)],
                        )
                        .await?;
                    Ok(row.map(|r| TenkoRecordRef {
                        employee_id: r.get(0),
                        recorded_at: r.get(1),
                    }))
                })
            })
            .await
            .map_err(|_| StoreError)
        })
    }

    fn add_tenko_link(
        &self,
        tenant_id: Uuid,
        l: NewTenkoLink,
    ) -> BoxFuture<'_, Result<Option<DateTime<Utc>>, StoreError>> {
        Box::pin(async move {
            let mut pg = self.0.lock().await;
            pg.tenant_tx(tenant_id, move |tx| {
                Box::pin(async move {
                    let kind = match l.kind {
                        LinkKind::Pre => "pre",
                        LinkKind::Post => "post",
                    };
                    let row = tx
                        .query_typed_opt(
                            sql::LINK_INSERT,
                            &[
                                (&tenant_id, Type::UUID),
                                (&l.work_date, Type::DATE),
                                (&l.unko_no, Type::TEXT),
                                (&l.employee_id, Type::UUID),
                                (&kind, Type::TEXT),
                                (&l.tenko_record_id, Type::UUID),
                                (&l.reason, Type::TEXT),
                                (&l.previous_label, Type::TEXT),
                                (&l.changed_by_user_id, Type::UUID),
                                (&l.changed_by_name, Type::TEXT),
                            ],
                        )
                        .await?;
                    Ok(row.map(|r| Created(r.get(0))))
                })
            })
            .await
            .map(|c| c.map(|Created(t)| t))
            .map_err(|_| StoreError)
        })
    }

    fn tenko_links(
        &self,
        tenant_id: Uuid,
        date: NaiveDate,
        unko_no: String,
        employee_id: Uuid,
    ) -> BoxFuture<'_, Result<Vec<TenkoLinkHistory>, StoreError>> {
        Box::pin(async move {
            let mut pg = self.0.lock().await;
            pg.tenant_tx(tenant_id, move |tx| {
                Box::pin(async move {
                    let rows = tx
                        .query_typed(
                            sql::LINK_HISTORY,
                            &[
                                (&tenant_id, Type::UUID),
                                (&date, Type::DATE),
                                (&unko_no, Type::TEXT),
                                (&employee_id, Type::UUID),
                            ],
                        )
                        .await?;
                    Ok(rows
                        .iter()
                        .map(|r| TenkoLinkHistory {
                            kind: r.get(0),
                            tenko_record_id: r.get(1),
                            recorded_at: r.get(2),
                            reason: r.get(3),
                            previous_label: r.get(4),
                            changed_by_name: r.get(5),
                            created_at: r.get(6),
                        })
                        .collect())
                })
            })
            .await
            .map_err(|_| StoreError)
        })
    }

    fn add_location(
        &self,
        tenant_id: Uuid,
        l: NewLocation,
    ) -> BoxFuture<'_, Result<Option<DateTime<Utc>>, StoreError>> {
        Box::pin(async move {
            let mut pg = self.0.lock().await;
            pg.tenant_tx(tenant_id, move |tx| {
                Box::pin(async move {
                    let row = tx
                        .query_typed_opt(sql::LOCATION_INSERT, &location_params(&tenant_id, &l))
                        .await?;
                    Ok(row.map(|r| Created(r.get(0))))
                })
            })
            .await
            .map(|c| c.map(|Created(t)| t))
            .map_err(|_| StoreError)
        })
    }

    fn location_candidates(
        &self,
        tenant_id: Uuid,
        date: NaiveDate,
    ) -> BoxFuture<'_, Result<Vec<LocationCandidate>, StoreError>> {
        Box::pin(async move {
            let mut pg = self.0.lock().await;
            pg.tenant_tx(tenant_id, move |tx| {
                Box::pin(async move {
                    let (from, to) = jst_day_range(date);
                    let rows = tx
                        .query_typed(
                            sql::LOCATION_CANDIDATES,
                            &[
                                (&tenant_id, Type::UUID),
                                (&from, Type::TIMESTAMPTZ),
                                (&to, Type::TIMESTAMPTZ),
                            ],
                        )
                        .await?;
                    Ok(rows
                        .iter()
                        .map(|r| LocationCandidate {
                            tenko_record_id: r.get(0),
                            location: r.get(1),
                            registered: r.get(2),
                            device_offices: r.get(3),
                        })
                        .collect())
                })
            })
            .await
            .map_err(|_| StoreError)
        })
    }

    fn add_locations(
        &self,
        tenant_id: Uuid,
        locs: Vec<NewLocation>,
    ) -> BoxFuture<'_, Result<u64, StoreError>> {
        Box::pin(async move {
            let mut pg = self.0.lock().await;
            pg.tenant_tx(tenant_id, move |tx| {
                Box::pin(async move {
                    let mut n = 0;
                    for l in &locs {
                        n += tx
                            .execute_typed(
                                sql::LOCATION_BULK_INSERT,
                                &location_params(&tenant_id, l),
                            )
                            .await?;
                    }
                    Ok(n)
                })
            })
            .await
            .map_err(|_| StoreError)
        })
    }

    fn tenko_locations(
        &self,
        tenant_id: Uuid,
        tenko_record_id: Uuid,
    ) -> BoxFuture<'_, Result<Vec<LocationHistory>, StoreError>> {
        Box::pin(async move {
            let mut pg = self.0.lock().await;
            pg.tenant_tx(tenant_id, move |tx| {
                Box::pin(async move {
                    let rows = tx
                        .query_typed(
                            sql::LOCATION_HISTORY,
                            &[(&tenant_id, Type::UUID), (&tenko_record_id, Type::UUID)],
                        )
                        .await?;
                    Ok(rows
                        .iter()
                        .map(|r| LocationHistory {
                            office_id: r.get(0),
                            office_name: r.get(1),
                            reason: r.get(2),
                            previous_label: r.get(3),
                            changed_by_name: r.get(4),
                            created_at: r.get(5),
                        })
                        .collect())
                })
            })
            .await
            .map_err(|_| StoreError)
        })
    }

    fn add_entry(
        &self,
        tenant_id: Uuid,
        e: NewEntry,
    ) -> BoxFuture<'_, Result<DateTime<Utc>, StoreError>> {
        Box::pin(async move {
            let mut pg = self.0.lock().await;
            pg.tenant_tx(tenant_id, move |tx| {
                Box::pin(async move {
                    let slot = e.slot.as_str();
                    let content = e.content.as_ref().map(|v| v.to_string());
                    let row = tx
                        .query_typed_one(
                            sql::ENTRY_INSERT,
                            &[
                                (&tenant_id, Type::UUID),
                                (&e.work_date, Type::DATE),
                                (&e.row_key, Type::TEXT),
                                (&slot, Type::TEXT),
                                (&e.entry_key, Type::TEXT),
                                (&content, Type::TEXT),
                                (&e.reason, Type::TEXT),
                                (&e.previous_label, Type::TEXT),
                                (&e.changed_by_user_id, Type::UUID),
                                (&e.changed_by_name, Type::TEXT),
                            ],
                        )
                        .await?;
                    Ok(Created(row.get(0)))
                })
            })
            .await
            .map(|Created(t)| t)
            .map_err(|_| StoreError)
        })
    }

    fn entries(
        &self,
        tenant_id: Uuid,
        date: NaiveDate,
        row_key: String,
        slot: EntrySlot,
        entry_key: String,
    ) -> BoxFuture<'_, Result<Vec<EntryHistory>, StoreError>> {
        Box::pin(async move {
            let mut pg = self.0.lock().await;
            pg.tenant_tx(tenant_id, move |tx| {
                Box::pin(async move {
                    let slot = slot.as_str();
                    let rows = tx
                        .query_typed(
                            sql::ENTRY_HISTORY,
                            &[
                                (&tenant_id, Type::UUID),
                                (&date, Type::DATE),
                                (&row_key, Type::TEXT),
                                (&slot, Type::TEXT),
                                (&entry_key, Type::TEXT),
                            ],
                        )
                        .await?;
                    Ok(rows
                        .iter()
                        .map(|r| EntryHistory {
                            content: json(r.get(0)),
                            reason: r.get(1),
                            previous_label: r.get(2),
                            changed_by_name: r.get(3),
                            created_at: r.get(4),
                        })
                        .collect())
                })
            })
            .await
            .map_err(|_| StoreError)
        })
    }

    fn mail_tenants(&self) -> BoxFuture<'_, Result<Vec<Uuid>, StoreError>> {
        Box::pin(async move {
            let mut pg = self.0.lock().await;
            pg.tenant_tx(Uuid::nil(), |tx| {
                Box::pin(async move {
                    let rows = tx.query_typed(sql::MAIL_TENANTS, &[]).await?;
                    Ok(rows.iter().map(|r| r.get::<_, Uuid>(0)).collect())
                })
            })
            .await
            .map_err(|_| StoreError)
        })
    }

    fn mail_recipients(&self, tenant_id: Uuid) -> BoxFuture<'_, Result<Recipients, StoreError>> {
        Box::pin(async move {
            let mut pg = self.0.lock().await;
            pg.tenant_tx(tenant_id, move |tx| {
                Box::pin(async move {
                    let rows = tx
                        .query_typed(
                            sql::RECIPIENTS,
                            &[(&MAIL_GROUP, Type::TEXT), (&tenant_id, Type::UUID)],
                        )
                        .await?;
                    let mut emails: Vec<String> = rows
                        .iter()
                        .filter_map(|r| r.get::<_, Option<String>>(0))
                        .filter(|e| !e.trim().is_empty())
                        .collect();
                    // 同じ email の宛先が 2 つ在っても 1 通
                    emails.sort();
                    emails.dedup();
                    Ok(Recipients {
                        group_exists: !rows.is_empty(),
                        emails,
                    })
                })
            })
            .await
            .map_err(|_| StoreError)
        })
    }

    fn linked_employee(
        &self,
        tenant_id: Uuid,
        user_id: Uuid,
    ) -> BoxFuture<'_, Result<Option<LinkedEmployee>, StoreError>> {
        Box::pin(async move {
            let mut pg = self.0.lock().await;
            pg.tenant_tx(tenant_id, move |tx| {
                Box::pin(async move {
                    let row = tx
                        .query_typed_opt(
                            sql::ME,
                            &[(&tenant_id, Type::UUID), (&user_id, Type::UUID)],
                        )
                        .await?;
                    Ok(row.map(|r| LinkedEmployee {
                        name: r.get(0),
                        role: r.get::<_, Option<Vec<String>>>(1).unwrap_or_default(),
                    }))
                })
            })
            .await
            .map_err(|_| StoreError)
        })
    }
}

/// LOCATION_INSERT・LOCATION_BULK_INSERT の引数
fn location_params<'a>(
    tenant_id: &'a Uuid,
    l: &'a NewLocation,
) -> [(&'a (dyn tokio_postgres::types::ToSql + Sync), Type); 7] {
    [
        (tenant_id, Type::UUID),
        (&l.tenko_record_id, Type::UUID),
        (&l.office_id, Type::UUID),
        (&l.reason, Type::TEXT),
        (&l.previous_label, Type::TEXT),
        (&l.changed_by_user_id, Type::UUID),
        (&l.changed_by_name, Type::TEXT),
    ]
}

/// DB に繋がない口 (health) で state を埋めるための [`Store`]。どの読み書きも失敗する
pub struct NoStore;

impl Store for NoStore {
    fn book(&self, _: Uuid, _: NaiveDate) -> BoxFuture<'_, Result<DbBook, StoreError>> {
        Box::pin(async { Err(StoreError) })
    }

    fn vehicle_book(
        &self,
        _: Uuid,
        _: NaiveDate,
    ) -> BoxFuture<'_, Result<DbVehicleBook, StoreError>> {
        Box::pin(async { Err(StoreError) })
    }

    fn sources(&self, _: Uuid) -> BoxFuture<'_, Result<SourcesData, StoreError>> {
        Box::pin(async { Err(StoreError) })
    }

    fn put_source(&self, _: Uuid, _: Source) -> BoxFuture<'_, Result<bool, StoreError>> {
        Box::pin(async { Err(StoreError) })
    }

    fn delete_source(
        &self,
        _: Uuid,
        _: String,
        _: String,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        Box::pin(async { Err(StoreError) })
    }

    fn tenko_record(
        &self,
        _: Uuid,
        _: Uuid,
    ) -> BoxFuture<'_, Result<Option<TenkoRecordRef>, StoreError>> {
        Box::pin(async { Err(StoreError) })
    }

    fn add_tenko_link(
        &self,
        _: Uuid,
        _: NewTenkoLink,
    ) -> BoxFuture<'_, Result<Option<DateTime<Utc>>, StoreError>> {
        Box::pin(async { Err(StoreError) })
    }

    fn tenko_links(
        &self,
        _: Uuid,
        _: NaiveDate,
        _: String,
        _: Uuid,
    ) -> BoxFuture<'_, Result<Vec<TenkoLinkHistory>, StoreError>> {
        Box::pin(async { Err(StoreError) })
    }

    fn add_location(
        &self,
        _: Uuid,
        _: NewLocation,
    ) -> BoxFuture<'_, Result<Option<DateTime<Utc>>, StoreError>> {
        Box::pin(async { Err(StoreError) })
    }

    fn location_candidates(
        &self,
        _: Uuid,
        _: NaiveDate,
    ) -> BoxFuture<'_, Result<Vec<LocationCandidate>, StoreError>> {
        Box::pin(async { Err(StoreError) })
    }

    fn add_locations(
        &self,
        _: Uuid,
        _: Vec<NewLocation>,
    ) -> BoxFuture<'_, Result<u64, StoreError>> {
        Box::pin(async { Err(StoreError) })
    }

    fn tenko_locations(
        &self,
        _: Uuid,
        _: Uuid,
    ) -> BoxFuture<'_, Result<Vec<LocationHistory>, StoreError>> {
        Box::pin(async { Err(StoreError) })
    }

    fn add_entry(&self, _: Uuid, _: NewEntry) -> BoxFuture<'_, Result<DateTime<Utc>, StoreError>> {
        Box::pin(async { Err(StoreError) })
    }

    fn entries(
        &self,
        _: Uuid,
        _: NaiveDate,
        _: String,
        _: EntrySlot,
        _: String,
    ) -> BoxFuture<'_, Result<Vec<EntryHistory>, StoreError>> {
        Box::pin(async { Err(StoreError) })
    }

    fn mail_tenants(&self) -> BoxFuture<'_, Result<Vec<Uuid>, StoreError>> {
        Box::pin(async { Err(StoreError) })
    }

    fn mail_recipients(&self, _: Uuid) -> BoxFuture<'_, Result<Recipients, StoreError>> {
        Box::pin(async { Err(StoreError) })
    }

    fn linked_employee(
        &self,
        _: Uuid,
        _: Uuid,
    ) -> BoxFuture<'_, Result<Option<LinkedEmployee>, StoreError>> {
        Box::pin(async { Err(StoreError) })
    }
}

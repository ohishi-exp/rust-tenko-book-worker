//! 認可。layer を掛けるのは `routes::app` だけ。
//!
//! ヘッダーは auth-worker の `/alc-proxy` が JWT を検証したうえで付け直したもの (この Worker は JWT を検証しない)。
//! 外側の `alc_core_wasm::require_tenant_header` が `X-Tenant-ID` を確かめ (無い・UUID でない → 401)、
//! `X-User-ID` / `X-User-Email` / `X-User-Role` が揃っていれば `AuthUser` を request に入れる。
//! [`require_auth_user`] はその `AuthUser` が在ることだけを求める (無ければ 401 `unauthorized`)。
//!
//! そのうえで `/me` 以外の口は運行管理者 ([`is_manager`]) だけが使える (判定は `routes::require_manager` の 1 か所)。

use alc_core_wasm::AuthUser;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;

/// `AuthUser` が無ければ 401 `{"error":"unauthorized"}` で止める (handler に届かない)
pub async fn require_auth_user(req: Request, next: Next) -> Response {
    if req.extensions().get::<AuthUser>().is_some() {
        next.run(req).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "unauthorized" })),
        )
            .into_response()
    }
}

/// ログインした人に結び付いた社員 (LINE WORKS の userId で結ぶ。`pg::sql::ME`)。削除された社員は結び付かない
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LinkedEmployee {
    pub name: String,
    /// `employees.role` (text[])
    pub role: Vec<String>,
}

/// 運行管理者とみなす役割
const MANAGER_ROLES: [&str; 2] = ["admin", "manager"];

fn is_manager_role(role: &str) -> bool {
    MANAGER_ROLES.contains(&role)
}

/// ログインの役割で運行管理者か (結び付いた社員を見なくても決まる)
pub fn is_login_manager(user: &AuthUser) -> bool {
    is_manager_role(&user.role)
}

/// 運行管理者 = ログインの役割が admin / manager、または結び付いた社員の role に admin / manager を含む。
/// 閲覧と書き込みの両方にこの判定だけを使う
pub fn is_manager(user: &AuthUser, employee: Option<&LinkedEmployee>) -> bool {
    is_login_manager(user) || employee.is_some_and(|e| e.role.iter().any(|r| is_manager_role(r)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn user(role: &str) -> AuthUser {
        AuthUser {
            user_id: Uuid::from_u128(1),
            email: "a@example.com".into(),
            name: "甲".into(),
            tenant_id: Uuid::from_u128(2),
            tenant_slug: None,
            role: role.into(),
        }
    }

    fn employee(role: &[&str]) -> LinkedEmployee {
        LinkedEmployee {
            name: "佐藤".into(),
            role: role.iter().map(|r| (*r).to_owned()).collect(),
        }
    }

    #[test]
    fn manager_by_login_role_or_linked_employee() {
        // ログインの役割が admin / manager なら社員を見ずに可
        for role in ["admin", "manager"] {
            assert!(is_login_manager(&user(role)), "{role}");
            assert!(is_manager(&user(role), None), "{role}");
        }
        // viewer でも結び付いた社員が manager / admin を含めば可
        let viewer = user("viewer");
        assert!(!is_login_manager(&viewer));
        assert!(is_manager(&viewer, Some(&employee(&["driver", "manager"]))));
        assert!(is_manager(&viewer, Some(&employee(&["admin"]))));
        // 社員が driver だけ・role 無し → 不可
        assert!(!is_manager(&viewer, Some(&employee(&["driver"]))));
        assert!(!is_manager(&viewer, Some(&employee(&[]))));
        // 結び付き無し (削除された社員は SQL で結び付かない = None) → 不可
        assert!(!is_manager(&viewer, None));
    }
}

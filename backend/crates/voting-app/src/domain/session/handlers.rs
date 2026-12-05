use crate::AppState;
use crate::core::auth::middleware::SyncedUser;
use axum::{Json, extract::Path, extract::State, http::StatusCode, response::IntoResponse};
use entity::enums::{JoinLeft, SessionStatus};
use entity::{session, user_session};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, IntoActiveModel, QueryFilter,
};
use serde::Deserialize;
use serde::Serialize;
use serde_json::json;
use utoipa::ToSchema;

#[derive(Serialize, ToSchema)]
pub struct CreateSessionResponse {
    pub session_code: String,
}

#[derive(Serialize, ToSchema)]
pub struct EndSessionResponse {
    pub session_code: String,
    pub status: SessionStatus,
}

#[derive(Serialize, ToSchema)]
pub struct SessionInvolvement {
    pub session_code: String,
    pub status: SessionStatus,
}

#[derive(Serialize, ToSchema)]
pub struct StatusSessionResponse {
    pub in_session: bool,
    pub hosting: Option<SessionInvolvement>,
    pub participating: Option<SessionInvolvement>,
}

#[derive(Deserialize, ToSchema)]
pub struct SetSessionProxyRequest {
    pub is_senator: bool,
    pub proxy_for: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct SetSessionProxyResponse {
    pub vote_instance_count: usize,
    pub is_senator: bool,
    pub has_proxy: bool,
}

fn involvement_from(session: &session::Model) -> SessionInvolvement {
    SessionInvolvement {
        session_code: session.join_code.clone(),
        status: session.status.clone(),
    }
}

#[utoipa::path(
    post,
    path = "/session/create",
    tag = "sessions",
    responses(
        (status = 201, description = "Session created", body = CreateSessionResponse),
        (status = 409, description = "Caller is already hosting an open or locked session"),
    )
)]
pub async fn create_session(user: SyncedUser, State(state): State<AppState>) -> impl IntoResponse {
    let store = &state.store;

    match store.sessions().find_active_hosted_by_user(user.0.id).await {
        Ok(Some(_)) => {
            return (
                StatusCode::CONFLICT,
                Json(json!({"error": "Already hosting an active session"})),
            )
                .into_response();
        }
        Ok(None) => {}
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR).into_response(),
    }

    let session_code = petname::petname(2, "-").expect("Failed to generate session code");

    // logic should be implemented to verify that the join code is actually unique but as of right now this is low priority because 36^6 > 2 billion
    // TODO: database logic to force uniqueness
    let session = session::ActiveModel {
        join_code: Set(session_code),
        status: Set(SessionStatus::Open),
        created_by_user_id: Set(user.0.id),
        ..Default::default()
    };
    match store.sessions().create(session).await {
        Ok(session) => (
            StatusCode::CREATED,
            Json(CreateSessionResponse {
                session_code: session.join_code,
            }),
        )
            .into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR).into_response(),
    }
}

#[utoipa::path(
    get,
    path = "/session/status",
    tag = "sessions",
    responses(
        (status = 200, description = "Caller's current session involvement", body = StatusSessionResponse),
    )
)]
pub async fn status_session(user: SyncedUser, State(state): State<AppState>) -> impl IntoResponse {
    let store = &state.store;

    let hosting = match store.sessions().find_active_hosted_by_user(user.0.id).await {
        Ok(session) => session.map(|s| involvement_from(&s)),
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR).into_response(),
    };

    let participating = match store
        .user_sessions()
        .find_active_participation_session(user.0.id)
        .await
    {
        Ok(session) => session.map(|s| involvement_from(&s)),
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR).into_response(),
    };

    (
        StatusCode::OK,
        Json(StatusSessionResponse {
            in_session: hosting.is_some() || participating.is_some(),
            hosting,
            participating,
        }),
    )
        .into_response()
}

#[utoipa::path(
    post,
    path = "/session/join/{session_code}",
    tag = "sessions",
    params(
        ("session_code" = String, Path, description = "Session join code")
    ),
    responses(
        (status = 200, description = "Joined the session (or already joined, including when locked)"),
        (status = 403, description = "Session is not open for new joins"),
        (status = 404, description = "Session not found"),
        (status = 409, description = "Caller is already participating in another active session"),
    )
)]
pub async fn join_session(
    user: SyncedUser,
    State(state): State<AppState>,
    Path(session_code): Path<String>,
) -> impl IntoResponse {
    let store = &state.store;

    let session = match store.sessions().find_by_join_code(session_code).await {
        Ok(Some(session)) => session,
        Ok(None) => return (StatusCode::NOT_FOUND).into_response(),
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR).into_response(),
    };

    match store
        .user_sessions()
        .find_active_participation_session(user.0.id)
        .await
    {
        Ok(Some(active)) if active.id == session.id => {
            return StatusCode::OK.into_response();
        }
        Ok(Some(_)) => {
            return (
                StatusCode::CONFLICT,
                Json(json!({"error": "Already participating in an active session"})),
            )
                .into_response();
        }
        Ok(None) => {}
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR).into_response(),
    }

    if session.status != SessionStatus::Open {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error": "Session is not open"})),
        )
            .into_response();
    }

    let new_user_session = user_session::ActiveModel {
        user_id: Set(user.0.id),
        session_id: Set(session.id),
        join_left: Set(JoinLeft::Joined),
        ..Default::default()
    };

    match store.user_sessions().create(new_user_session).await {
        Ok(_) => (StatusCode::OK).into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR).into_response(),
    }
}

#[utoipa::path(
    post,
    path = "/session/{session_code}/participants/{user_id}/kick",
    tag = "sessions",
    params(
        ("session_code" = String, Path, description = "Session join code"),
        ("user_id" = i32, Path, description = "Participant user ID"),
    ),
    responses(
        (status = 204, description = "Participant kicked"),
        (status = 403, description = "Caller is not the session host"),
        (status = 404, description = "Session or active participant not found"),
        (status = 500, description = "Database error"),
    )
)]

pub async fn kick_session_participant(
    user: SyncedUser,
    State(state): State<AppState>,
    Path((session_code, user_id)): Path<(String, i32)>,
) -> impl IntoResponse {
    let store = &state.store;

    let session = match store.sessions().find_by_join_code(session_code).await {
        Ok(Some(session)) => session,
        Ok(None) => return (StatusCode::NOT_FOUND).into_response(),
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR).into_response(),
    };

    if user.0.id != session.created_by_user_id {
        return StatusCode::FORBIDDEN.into_response();
    };
    match store
        .user_sessions()
        .kick_participant(session.id, user_id)
        .await
    {
        Ok(0) => StatusCode::NOT_FOUND.into_response(),
        Ok(_) => (StatusCode::NO_CONTENT).into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR).into_response(),
    }
}

fn normalize_proxy_for(proxy_for: Option<&str>) -> Option<String> {
    proxy_for
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

#[utoipa::path(
    post,
    path = "/session/{session_code}/proxy",
    tag = "sessions",
    params(
        ("session_code" = String, Path, description = "Session join code")
    ),
    request_body = SetSessionProxyRequest,
    responses(
        (status = 200, description = "Proxy / senator vote instances updated", body = SetSessionProxyResponse),
        (status = 403, description = "Session is not open"),
        (status = 404, description = "Session not found"),
    )
)]
pub async fn set_session_proxy(
    user: SyncedUser,
    State(state): State<AppState>,
    Path(session_code): Path<String>,
    Json(body): Json<SetSessionProxyRequest>,
) -> impl IntoResponse {
    let store = &state.store;

    let session = match store.sessions().find_by_join_code(session_code).await {
        Ok(Some(session)) => session,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": "Session not found"})),
            )
                .into_response();
        }
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Database error"})),
            )
                .into_response();
        }
    };

    if session.status != SessionStatus::Open {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error": "Session is not open"})),
        )
            .into_response();
    }

    let proxy_for = normalize_proxy_for(body.proxy_for.as_deref());

    let existing_instances = match entity::prelude::UserSession::find()
        .filter(user_session::Column::SessionId.eq(session.id))
        .filter(user_session::Column::UserId.eq(user.0.id))
        .filter(user_session::Column::JoinLeft.eq(JoinLeft::Joined))
        .all(store.db())
        .await
    {
        Ok(instances) => instances,
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Database error"})),
            )
                .into_response();
        }
    };

    let mut base_instances = existing_instances
        .iter()
        .filter(|instance| instance.proxy.is_none())
        .cloned()
        .collect::<Vec<_>>();
    let mut proxy_instances = existing_instances
        .iter()
        .filter(|instance| instance.proxy.is_some())
        .cloned()
        .collect::<Vec<_>>();

    if body.is_senator {
        if base_instances.is_empty() {
            let base = user_session::ActiveModel {
                user_id: Set(user.0.id),
                session_id: Set(session.id),
                join_left: Set(JoinLeft::Joined),
                ..Default::default()
            };

            if store.user_sessions().create(base).await.is_err() {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": "Failed to ensure senator vote instance"})),
                )
                    .into_response();
            }
        }
    } else {
        for base in &base_instances {
            if entity::prelude::UserSession::delete_by_id(base.id)
                .exec(store.db())
                .await
                .is_err()
            {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": "Failed to remove non-senator vote instance"})),
                )
                    .into_response();
            }
        }
        base_instances.clear();
    }

    match proxy_for {
        Some(proxy_for_value) => {
            if let Some(proxy_instance) = proxy_instances.first() {
                let mut proxy_model: user_session::ActiveModel = proxy_instance.clone().into();
                proxy_model.proxy = Set(Some(proxy_for_value));

                if proxy_model.update(store.db()).await.is_err() {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({"error": "Failed to update proxy vote instance"})),
                    )
                        .into_response();
                }
            } else {
                let proxy_instance = user_session::ActiveModel {
                    user_id: Set(user.0.id),
                    session_id: Set(session.id),
                    proxy: Set(Some(proxy_for_value)),
                    join_left: Set(JoinLeft::Joined),
                    ..Default::default()
                };

                if store.user_sessions().create(proxy_instance).await.is_err() {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({"error": "Failed to add proxy vote instance"})),
                    )
                        .into_response();
                }
            }
        }
        None => {
            for proxy_instance in &proxy_instances {
                if entity::prelude::UserSession::delete_by_id(proxy_instance.id)
                    .exec(store.db())
                    .await
                    .is_err()
                {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({"error": "Failed to remove proxy vote instance"})),
                    )
                        .into_response();
                }
            }
            proxy_instances.clear();
        }
    }

    let final_instances = match entity::prelude::UserSession::find()
        .filter(user_session::Column::SessionId.eq(session.id))
        .filter(user_session::Column::UserId.eq(user.0.id))
        .filter(user_session::Column::JoinLeft.eq(JoinLeft::Joined))
        .all(store.db())
        .await
    {
        Ok(instances) => instances,
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Database error"})),
            )
                .into_response();
        }
    };

    (
        StatusCode::OK,
        Json(SetSessionProxyResponse {
            vote_instance_count: final_instances.len(),
            is_senator: body.is_senator,
            has_proxy: final_instances
                .iter()
                .any(|instance| instance.proxy.is_some()),
        }),
    )
        .into_response()
}

#[utoipa::path(
    post,
    path = "/session/end",
    tag = "sessions",
    responses(
        (status = 200, description = "Session ended", body = EndSessionResponse),
        (status = 404, description = "Caller is not hosting an active session"),
    )
)]
pub async fn end_session(user: SyncedUser, State(state): State<AppState>) -> impl IntoResponse {
    let store = &state.store;

    let session = match store.sessions().find_active_hosted_by_user(user.0.id).await {
        Ok(Some(session)) => session,
        Ok(None) => return (StatusCode::NOT_FOUND).into_response(),
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR).into_response(),
    };

    let mut session_to_update = session.into_active_model();
    session_to_update.status = Set(SessionStatus::Closed);

    match store.sessions().update(session_to_update).await {
        Ok(updated) => (
            StatusCode::OK,
            Json(EndSessionResponse {
                session_code: updated.join_code,
                status: updated.status,
            }),
        )
            .into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR).into_response(),
    }
}

async fn transition_hosted_session(
    user: SyncedUser,
    state: State<AppState>,
    expected: SessionStatus,
    next: SessionStatus,
) -> axum::response::Response {
    let store = &state.store;

    let session = match store.sessions().find_active_hosted_by_user(user.0.id).await {
        Ok(Some(session)) => session,
        Ok(None) => return (StatusCode::NOT_FOUND).into_response(),
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR).into_response(),
    };

    if session.status != expected {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "error": format!("Session must be {expected:?} to transition to {next:?}")
            })),
        )
            .into_response();
    }

    let mut session_to_update = session.into_active_model();
    session_to_update.status = Set(next);

    match store.sessions().update(session_to_update).await {
        Ok(updated) => (
            StatusCode::OK,
            Json(EndSessionResponse {
                session_code: updated.join_code,
                status: updated.status,
            }),
        )
            .into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR).into_response(),
    }
}

#[utoipa::path(
    post,
    path = "/session/lock",
    tag = "sessions",
    responses(
        (status = 200, description = "Session locked", body = EndSessionResponse),
        (status = 404, description = "Caller is not hosting an active session"),
        (status = 409, description = "Session is not open"),
    )
)]
pub async fn lock_session(user: SyncedUser, State(state): State<AppState>) -> impl IntoResponse {
    transition_hosted_session(
        user,
        State(state),
        SessionStatus::Open,
        SessionStatus::Locked,
    )
    .await
}

#[utoipa::path(
    post,
    path = "/session/open",
    tag = "sessions",
    responses(
        (status = 200, description = "Session opened", body = EndSessionResponse),
        (status = 404, description = "Caller is not hosting an active session"),
        (status = 409, description = "Session is not locked"),
    )
)]
pub async fn open_session(user: SyncedUser, State(state): State<AppState>) -> impl IntoResponse {
    transition_hosted_session(
        user,
        State(state),
        SessionStatus::Locked,
        SessionStatus::Open,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::{Path, State};
    use chrono::Utc;
    use entity::enums::JoinLeft;
    use entity::{session, user, user_session};
    use sea_orm::{DatabaseBackend, MockDatabase};
    use std::sync::Arc;
    use voting_app_store::Store;

    fn test_user(id: i32) -> SyncedUser {
        SyncedUser(Arc::new(user::Model {
            id,
            name: "Test User".to_string(),
            andrew_id: "testuser".to_string(),
            oidc_subject: "test-oidc-subject".to_string(),
            created_at: Utc::now().fixed_offset(),
        }))
    }

    fn make_state(db: sea_orm::DatabaseConnection) -> AppState {
        AppState {
            store: Store::new(db.clone()),
            db,
            config: crate::config::Config::default(),
        }
    }

    async fn axum_to_json(response: axum::response::Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn make_session(
        id: i32,
        join_code: &str,
        status: SessionStatus,
        created_by: i32,
    ) -> session::Model {
        session::Model {
            id,
            join_code: join_code.to_string(),
            status,
            created_by_user_id: created_by,
        }
    }

    fn make_user_session(
        id: i32,
        user_id: i32,
        session_id: i32,
        proxy: Option<String>,
    ) -> user_session::Model {
        user_session::Model {
            id,
            user_id,
            session_id,
            proxy,
            join_left: JoinLeft::Joined,
            timestamp: Utc::now().fixed_offset(),
        }
    }

    #[test]
    fn normalize_proxy_for_returns_none_when_absent() {
        assert_eq!(normalize_proxy_for(None), None);
    }

    #[test]
    fn normalize_proxy_for_returns_none_for_empty_string() {
        assert_eq!(normalize_proxy_for(Some("")), None);
    }

    #[test]
    fn normalize_proxy_for_returns_none_for_whitespace_only() {
        assert_eq!(normalize_proxy_for(Some("   ")), None);
    }

    #[test]
    fn normalize_proxy_for_returns_trimmed_value() {
        assert_eq!(
            normalize_proxy_for(Some("  alice  ")),
            Some("alice".to_string())
        );
    }

    #[test]
    fn normalize_proxy_for_returns_value_unchanged_when_no_padding() {
        assert_eq!(
            normalize_proxy_for(Some("alice")),
            Some("alice".to_string())
        );
    }

    // fn create_session

    #[tokio::test]
    async fn create_session_rejects_when_already_hosting_open() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![make_session(1, "ABC123", SessionStatus::Open, 1)]])
            .into_connection();

        let response = create_session(test_user(1), State(make_state(db)))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn create_session_rejects_when_already_hosting_locked() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![make_session(1, "ABC123", SessionStatus::Locked, 1)]])
            .into_connection();

        let response = create_session(test_user(1), State(make_state(db)))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::CONFLICT);
    }

    // fn status_session

    #[tokio::test]
    async fn status_session_reports_hosting_and_participating() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![make_session(1, "ABC123", SessionStatus::Open, 1)]])
            .append_query_results([vec![make_user_session(10, 1, 1, None)]])
            .append_query_results([vec![make_session(1, "ABC123", SessionStatus::Open, 1)]])
            .into_connection();

        let response = status_session(test_user(1), State(make_state(db)))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let json = axum_to_json(response).await;
        assert_eq!(json["in_session"], true);
        assert_eq!(json["hosting"]["session_code"], "ABC123");
        assert_eq!(json["hosting"]["status"], "Open");
        assert_eq!(json["participating"]["session_code"], "ABC123");
    }

    #[tokio::test]
    async fn status_session_reports_not_in_session() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![] as Vec<session::Model>])
            .append_query_results([vec![] as Vec<user_session::Model>])
            .into_connection();

        let response = status_session(test_user(1), State(make_state(db)))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let json = axum_to_json(response).await;
        assert_eq!(json["in_session"], false);
        assert!(json["hosting"].is_null());
        assert!(json["participating"].is_null());
    }

    // fn join_session

    #[tokio::test]
    async fn join_session_succeeds_for_new_participant() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![make_session(1, "ABC123", SessionStatus::Open, 99)]])
            .append_query_results([vec![] as Vec<user_session::Model>])
            .append_query_results([vec![make_user_session(10, 1, 1, None)]])
            .into_connection();

        let response = join_session(
            test_user(1),
            State(make_state(db)),
            Path("ABC123".to_string()),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn join_session_is_idempotent_when_already_joined() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![make_session(1, "ABC123", SessionStatus::Open, 99)]])
            .append_query_results([vec![make_user_session(10, 1, 1, None)]])
            .append_query_results([vec![make_session(1, "ABC123", SessionStatus::Open, 99)]])
            .into_connection();

        let response = join_session(
            test_user(1),
            State(make_state(db)),
            Path("ABC123".to_string()),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn join_session_is_idempotent_when_already_joined_locked() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![make_session(1, "ABC123", SessionStatus::Locked, 99)]])
            .append_query_results([vec![make_user_session(10, 1, 1, None)]])
            .append_query_results([vec![make_session(1, "ABC123", SessionStatus::Locked, 99)]])
            .into_connection();

        let response = join_session(
            test_user(1),
            State(make_state(db)),
            Path("ABC123".to_string()),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn join_session_rejects_when_participating_elsewhere() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![make_session(2, "XYZ789", SessionStatus::Open, 99)]])
            .append_query_results([vec![make_user_session(10, 1, 1, None)]])
            .append_query_results([vec![make_session(1, "ABC123", SessionStatus::Locked, 50)]])
            .into_connection();

        let response = join_session(
            test_user(1),
            State(make_state(db)),
            Path("XYZ789".to_string()),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn join_session_rejects_closed_session() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![make_session(1, "ABC123", SessionStatus::Closed, 99)]])
            .append_query_results([vec![] as Vec<user_session::Model>])
            .into_connection();

        let response = join_session(
            test_user(1),
            State(make_state(db)),
            Path("ABC123".to_string()),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn join_session_rejects_new_join_when_locked() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![make_session(1, "ABC123", SessionStatus::Locked, 99)]])
            .append_query_results([vec![] as Vec<user_session::Model>])
            .into_connection();

        let response = join_session(
            test_user(1),
            State(make_state(db)),
            Path("ABC123".to_string()),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn join_session_returns_404_when_not_found() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![] as Vec<session::Model>])
            .into_connection();

        let response = join_session(
            test_user(1),
            State(make_state(db)),
            Path("NOPE00".to_string()),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    // fn end_session

    #[tokio::test]
    async fn end_session_closes_open_session_for_creator() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([
                vec![make_session(1, "ABC123", SessionStatus::Open, 1)],
                vec![make_session(1, "ABC123", SessionStatus::Closed, 1)],
            ])
            .into_connection();

        let response = end_session(test_user(1), State(make_state(db)))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let json = axum_to_json(response).await;
        assert_eq!(json["session_code"], "ABC123");
        assert_eq!(json["status"], "Closed");
    }

    #[tokio::test]
    async fn end_session_closes_locked_session_for_creator() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([
                vec![make_session(1, "ABC123", SessionStatus::Locked, 1)],
                vec![make_session(1, "ABC123", SessionStatus::Closed, 1)],
            ])
            .into_connection();

        let response = end_session(test_user(1), State(make_state(db)))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let json = axum_to_json(response).await;
        assert_eq!(json["session_code"], "ABC123");
    }

    #[tokio::test]
    async fn end_session_returns_404_when_not_hosting() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![] as Vec<session::Model>])
            .into_connection();

        let response = end_session(test_user(1), State(make_state(db)))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    // fn lock_session

    #[tokio::test]
    async fn lock_session_locks_open_session_for_host() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([
                vec![make_session(1, "ABC123", SessionStatus::Open, 1)],
                vec![make_session(1, "ABC123", SessionStatus::Locked, 1)],
            ])
            .into_connection();

        let response = lock_session(test_user(1), State(make_state(db)))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let json = axum_to_json(response).await;
        assert_eq!(json["session_code"], "ABC123");
        assert_eq!(json["status"], "Locked");
    }

    #[tokio::test]
    async fn lock_session_returns_404_when_not_hosting() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![] as Vec<session::Model>])
            .into_connection();

        let response = lock_session(test_user(1), State(make_state(db)))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn lock_session_rejects_when_already_locked() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![make_session(1, "ABC123", SessionStatus::Locked, 1)]])
            .into_connection();

        let response = lock_session(test_user(1), State(make_state(db)))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::CONFLICT);
    }

    // fn open_session

    #[tokio::test]
    async fn open_session_opens_locked_session_for_host() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([
                vec![make_session(1, "ABC123", SessionStatus::Locked, 1)],
                vec![make_session(1, "ABC123", SessionStatus::Open, 1)],
            ])
            .into_connection();

        let response = open_session(test_user(1), State(make_state(db)))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let json = axum_to_json(response).await;
        assert_eq!(json["session_code"], "ABC123");
        assert_eq!(json["status"], "Open");
    }

    #[tokio::test]
    async fn open_session_returns_404_when_not_hosting() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![] as Vec<session::Model>])
            .into_connection();

        let response = open_session(test_user(1), State(make_state(db)))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn open_session_rejects_when_already_open() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![make_session(1, "ABC123", SessionStatus::Open, 1)]])
            .into_connection();

        let response = open_session(test_user(1), State(make_state(db)))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::CONFLICT);
    }
}

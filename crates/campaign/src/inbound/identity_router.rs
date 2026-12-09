//! A user's SMTP and SendGrid identities. Credentials are the person's own,
//! so only a directly authenticated user may list, add or remove them;
//! internal services and bots cannot.

use crate::domain::identities::IdentityService;
use crate::domain::models::{
    AddSendgridSender, CampaignError, ConnectSendgrid, CreateSendingIdentity, SendgridAccount,
    SendingIdentity,
};
use axum::{
    Json, Router,
    extract::{FromRef, Path, State},
    http::StatusCode,
    routing::{delete, get, post},
};
use macro_authorization::{
    MacroAuthorizationExtractor, MacroAuthorizationService, MacroAuthorizationState, UserOnly,
};
use std::sync::Arc;
use uuid::Uuid;

/// Services used by identity routes.
pub struct IdentityRouterState<I, A> {
    /// Identity use cases.
    pub service: Arc<I>,
    /// Authentication state.
    pub authorization: MacroAuthorizationState<A>,
}

impl<I, A> Clone for IdentityRouterState<I, A> {
    fn clone(&self) -> Self {
        Self {
            service: self.service.clone(),
            authorization: self.authorization.clone(),
        }
    }
}
impl<I, A> FromRef<IdentityRouterState<I, A>> for MacroAuthorizationState<A> {
    fn from_ref(state: &IdentityRouterState<I, A>) -> Self {
        state.authorization.clone()
    }
}

/// Merge into the campaign router before it is mounted at `/campaigns`.
pub fn router<I, A, S>(state: IdentityRouterState<I, A>) -> Router<S>
where
    I: IdentityService,
    A: MacroAuthorizationService,
    S: Send + Sync + 'static,
{
    Router::new()
        .route("/identities", get(list::<I, A>).post(create::<I, A>))
        .route("/identities/{id}", delete(remove::<I, A>))
        .route(
            "/sendgrid",
            get(sendgrid_account::<I, A>).put(connect_sendgrid::<I, A>),
        )
        .route("/sendgrid/senders", post(add_sendgrid_sender::<I, A>))
        .with_state(state)
}

/// The caller's sending identities, without secrets.
#[utoipa::path(get, path = "/campaigns/identities", operation_id = "list_campaign_identities",
    responses((status = 200, body = Vec<SendingIdentity>)))]
pub async fn list<I: IdentityService, A: MacroAuthorizationService>(
    auth: MacroAuthorizationExtractor<A, UserOnly>,
    State(state): State<IdentityRouterState<I, A>>,
) -> Result<Json<Vec<SendingIdentity>>, CampaignError> {
    Ok(Json(
        state
            .service
            .list(&auth.authorization.macro_user_id)
            .await?,
    ))
}

/// Check SMTP or SendGrid credentials with the provider, then store them
/// encrypted. A wrong password answers 400; an unreachable server 502.
#[utoipa::path(post, path = "/campaigns/identities", operation_id = "create_campaign_identity",
    request_body = CreateSendingIdentity, responses((status = 200, body = SendingIdentity)))]
pub async fn create<I: IdentityService, A: MacroAuthorizationService>(
    auth: MacroAuthorizationExtractor<A, UserOnly>,
    State(state): State<IdentityRouterState<I, A>>,
    Json(input): Json<CreateSendingIdentity>,
) -> Result<Json<SendingIdentity>, CampaignError> {
    Ok(Json(
        state
            .service
            .create(&auth.authorization.macro_user_id, input)
            .await?,
    ))
}

/// Delete one of the caller's identities; campaigns stop sending from it.
#[utoipa::path(delete, path = "/campaigns/identities/{id}", operation_id = "delete_campaign_identity",
    params(("id" = Uuid, Path)), responses((status = 204)))]
pub async fn remove<I: IdentityService, A: MacroAuthorizationService>(
    auth: MacroAuthorizationExtractor<A, UserOnly>,
    State(state): State<IdentityRouterState<I, A>>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, CampaignError> {
    state
        .service
        .delete(&auth.authorization.macro_user_id, id)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The caller's connected SendGrid account and what it may send from.
#[utoipa::path(get, path = "/campaigns/sendgrid", operation_id = "get_campaign_sendgrid",
    responses((status = 200, body = SendgridAccount)))]
pub async fn sendgrid_account<I: IdentityService, A: MacroAuthorizationService>(
    auth: MacroAuthorizationExtractor<A, UserOnly>,
    State(state): State<IdentityRouterState<I, A>>,
) -> Result<Json<SendgridAccount>, CampaignError> {
    Ok(Json(
        state
            .service
            .sendgrid_account(&auth.authorization.macro_user_id)
            .await?,
    ))
}

/// Check a SendGrid API key with SendGrid, store it encrypted and read its
/// domains. A key without Mail Send answers 400.
#[utoipa::path(put, path = "/campaigns/sendgrid", operation_id = "connect_campaign_sendgrid",
    request_body = ConnectSendgrid, responses((status = 200, body = SendgridAccount)))]
pub async fn connect_sendgrid<I: IdentityService, A: MacroAuthorizationService>(
    auth: MacroAuthorizationExtractor<A, UserOnly>,
    State(state): State<IdentityRouterState<I, A>>,
    Json(input): Json<ConnectSendgrid>,
) -> Result<Json<SendgridAccount>, CampaignError> {
    Ok(Json(
        state
            .service
            .connect_sendgrid(&auth.authorization.macro_user_id, input.api_key)
            .await?,
    ))
}

/// A SendGrid sender for one address using the connected key.
#[utoipa::path(post, path = "/campaigns/sendgrid/senders", operation_id = "add_campaign_sendgrid_sender",
    request_body = AddSendgridSender, responses((status = 200, body = SendingIdentity)))]
pub async fn add_sendgrid_sender<I: IdentityService, A: MacroAuthorizationService>(
    auth: MacroAuthorizationExtractor<A, UserOnly>,
    State(state): State<IdentityRouterState<I, A>>,
    Json(input): Json<AddSendgridSender>,
) -> Result<Json<SendingIdentity>, CampaignError> {
    Ok(Json(
        state
            .service
            .add_sendgrid_sender(&auth.authorization.macro_user_id, input)
            .await?,
    ))
}

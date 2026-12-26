use std::{collections::BTreeMap, str::FromStr, sync::Arc};

use anyhow::{Context as _, Result};
use async_lock::{RwLock as AsyncRwLock, RwLockUpgradableReadGuard, RwLockWriteGuard};
use futures::AsyncReadExt as _;
use http_client::{
    AsyncBody, HttpClient as _, HttpClientWithUrl, Method, Request, Response, StatusCode, http,
};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use thiserror::Error;
use url::Url;

/// Indicates that a request failed because the LLM token's validity period has passed.
const EXPIRED_LLM_TOKEN_HEADER_NAME: &str = "x-zed-expired-token";
/// Indicates that a request failed because the server could not parse the LLM token's claims.
const OUTDATED_LLM_TOKEN_HEADER_NAME: &str = "x-zed-outdated-token";
const EDIT_PREDICTIONS_USAGE_LIMIT_HEADER_NAME: &str = "x-zed-edit-predictions-usage-limit";
const EDIT_PREDICTIONS_USAGE_AMOUNT_HEADER_NAME: &str = "x-zed-edit-predictions-usage-amount";

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Clone, Serialize, Deserialize)]
pub struct OrganizationId(pub Arc<str>);

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct Organization {
    pub id: OrganizationId,
    pub name: Arc<str>,
    pub is_personal: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Plan {
    #[default]
    ZedFree,
    ZedPro,
    ZedProTrial,
    ZedBusiness,
    ZedVip,
    ZedStudent,
    ZedTrial,
    ZedPayAsYouGo,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
enum KnownOrUnknownPlan {
    Known(Plan),
    Unknown(String),
}

impl KnownOrUnknownPlan {
    fn plan(&self) -> Plan {
        match self {
            Self::Known(plan) => *plan,
            Self::Unknown(_) => Plan::ZedFree,
        }
    }
}

#[derive(Debug, PartialEq, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageLimit {
    Limited(i32),
    Unlimited,
}

impl FromStr for UsageLimit {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "unlimited" => Ok(Self::Unlimited),
            limit => limit
                .parse::<i32>()
                .map(Self::Limited)
                .context("failed to parse limit"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EditPredictionUsage {
    pub limit: UsageLimit,
    pub amount: i32,
}

impl EditPredictionUsage {
    pub fn from_headers(headers: &http::HeaderMap) -> Result<Self> {
        let header = |name: &str| {
            headers
                .get(name)
                .with_context(|| format!("missing {name:?} header"))?
                .to_str()
                .with_context(|| format!("invalid {name:?} header"))
        };
        Ok(Self {
            limit: header(EDIT_PREDICTIONS_USAGE_LIMIT_HEADER_NAME)?.parse()?,
            amount: header(EDIT_PREDICTIONS_USAGE_AMOUNT_HEADER_NAME)?.parse()?,
        })
    }
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct UsageData {
    used: u32,
    limit: UsageLimit,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct CurrentUsage {
    edit_predictions: UsageData,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct PlanInfo {
    #[serde(rename = "plan_v3")]
    plan: KnownOrUnknownPlan,
    usage: CurrentUsage,
    is_account_too_young: bool,
    has_overdue_invoices: bool,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct AuthenticatedUser {
    pub username: String,
    pub avatar_url: String,
    pub name: Option<String>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct OrganizationEditPredictionConfiguration {
    is_enabled: bool,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct OrganizationConfiguration {
    edit_prediction: OrganizationEditPredictionConfiguration,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct AuthenticatedUserResponse {
    pub user: AuthenticatedUser,
    #[serde(default)]
    organizations: Vec<Organization>,
    #[serde(default)]
    default_organization_id: Option<OrganizationId>,
    #[serde(default)]
    plans_by_organization: BTreeMap<OrganizationId, KnownOrUnknownPlan>,
    #[serde(default)]
    configuration_by_organization: BTreeMap<OrganizationId, OrganizationConfiguration>,
    plan: PlanInfo,
}

/// The part of a Zed account that decides whether it can use hosted edit predictions.
#[derive(Clone, Debug)]
pub struct CloudAccount {
    organization: Option<Arc<Organization>>,
    /// `None` when the selected organization has no active subscription.
    plan: Option<Plan>,
    edit_predictions_enabled_by_organization: bool,
    is_too_young: bool,
    has_overdue_invoices: bool,
    edit_prediction_usage: EditPredictionUsage,
}

impl CloudAccount {
    pub(super) fn from_response(response: AuthenticatedUserResponse) -> Self {
        let AuthenticatedUserResponse {
            user: _,
            organizations,
            default_organization_id,
            plans_by_organization,
            configuration_by_organization,
            plan,
        } = response;

        let mut organizations = organizations.into_iter().map(Arc::new).collect::<Vec<_>>();
        let selected_index = organizations
            .iter()
            .position(|organization| Some(&organization.id) == default_organization_id.as_ref())
            .unwrap_or(0);
        let organization = (selected_index < organizations.len())
            .then(|| organizations.swap_remove(selected_index));

        Self {
            plan: match &organization {
                Some(organization) => plans_by_organization
                    .get(&organization.id)
                    .map(KnownOrUnknownPlan::plan),
                None => Some(plan.plan.plan()),
            },
            edit_predictions_enabled_by_organization: organization
                .as_ref()
                .and_then(|organization| configuration_by_organization.get(&organization.id))
                .is_none_or(|configuration| configuration.edit_prediction.is_enabled),
            // Business organizations vouch for their members, however new their accounts are.
            is_too_young: plan.is_account_too_young
                && organization
                    .as_ref()
                    .is_none_or(|organization| organization.is_personal),
            has_overdue_invoices: plan.has_overdue_invoices,
            edit_prediction_usage: EditPredictionUsage {
                limit: plan.usage.edit_predictions.limit,
                amount: i32::try_from(plan.usage.edit_predictions.used).unwrap_or(i32::MAX),
            },
            organization,
        }
    }

    pub fn organization(&self) -> Option<&Arc<Organization>> {
        self.organization.as_ref()
    }

    pub fn plan(&self) -> Option<Plan> {
        self.plan
    }

    pub fn edit_prediction_usage(&self) -> EditPredictionUsage {
        self.edit_prediction_usage
    }

    pub(super) fn set_edit_prediction_usage(&mut self, usage: EditPredictionUsage) {
        self.edit_prediction_usage = usage;
    }

    /// Why the server would refuse this account's edit prediction requests, if it would.
    pub fn edit_predictions_unavailable_reason(&self) -> Option<EditPredictionsUnavailable> {
        if !self.edit_predictions_enabled_by_organization {
            Some(EditPredictionsUnavailable::DisabledByOrganization)
        } else if self.plan.is_none() {
            Some(EditPredictionsUnavailable::NoSubscription)
        } else if self.plan == Some(Plan::ZedFree) {
            // Cloud may still report a nonzero Free allowance while it denies requests, so the
            // plan decides this rather than the usage limit.
            Some(EditPredictionsUnavailable::NotIncludedInPlan)
        } else if self.is_too_young {
            Some(EditPredictionsUnavailable::AccountTooYoung)
        } else if self.has_overdue_invoices {
            Some(EditPredictionsUnavailable::OverdueInvoices)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditPredictionsUnavailable {
    DisabledByOrganization,
    NoSubscription,
    NotIncludedInPlan,
    AccountTooYoung,
    OverdueInvoices,
}

impl EditPredictionsUnavailable {
    pub fn message(self) -> &'static str {
        match self {
            Self::DisabledByOrganization => "Your organization turned off edit predictions",
            Self::NoSubscription => "Your organization has no active Zed subscription",
            Self::NotIncludedInPlan => "The Free plan does not include edit predictions",
            Self::AccountTooYoung => "Your GitHub account is too new to use edit predictions",
            Self::OverdueInvoices => "Your Zed account has overdue invoices",
        }
    }
}

/// Resolves service routes from the configured Zed server.
pub trait CloudUrlExt {
    fn build_cloud_url(&self, path: &str) -> Result<Url>;
    fn build_llm_url(&self, path: &str) -> Result<Url>;
}

impl CloudUrlExt for HttpClientWithUrl {
    fn build_cloud_url(&self, path: &str) -> Result<Url> {
        let base = self.base_url();
        let base = service_base(&base, "https://cloud.zed.dev");
        Ok(Url::parse(&format!("{base}{path}"))?)
    }

    fn build_llm_url(&self, path: &str) -> Result<Url> {
        let base = self.base_url();
        let base = service_base(&base, "https://llm-staging.zed.dev");
        Ok(Url::parse(&format!("{base}{path}"))?)
    }
}

fn service_base<'a>(base: &'a str, staging: &'a str) -> &'a str {
    match base {
        "https://zed.dev" => "https://cloud.zed.dev",
        "https://staging.zed.dev" => staging,
        "http://localhost:3000" => "http://localhost:8787",
        server => server,
    }
}

#[derive(Debug, Error)]
pub enum ClientApiError {
    #[error("unauthorized")]
    Unauthorized,
    #[error("not signed in")]
    NotSignedIn,
    #[error("connection to {host} failed")]
    ConnectionFailed {
        host: String,
        #[source]
        source: anyhow::Error,
    },
    #[error("{host} returned {status}: {body}")]
    ServerError {
        host: String,
        status: StatusCode,
        body: String,
    },
    #[error("invalid response")]
    InvalidResponse(#[source] anyhow::Error),
    #[error("failed to build request")]
    RequestBuildFailed(#[source] anyhow::Error),
}

struct CloudCredentials {
    user_id: u64,
    access_token: String,
}

pub struct CloudApiClient {
    credentials: RwLock<Option<CloudCredentials>>,
    http_client: Arc<HttpClientWithUrl>,
}

impl CloudApiClient {
    pub(super) fn new(http_client: Arc<HttpClientWithUrl>) -> Self {
        Self {
            credentials: RwLock::new(None),
            http_client,
        }
    }

    pub fn has_credentials(&self) -> bool {
        self.credentials.read().is_some()
    }

    pub(super) fn set_credentials(&self, user_id: u64, access_token: String) {
        *self.credentials.write() = Some(CloudCredentials {
            user_id,
            access_token,
        });
    }

    pub(super) fn clear_credentials(&self) {
        *self.credentials.write() = None;
    }

    pub(super) async fn get_authenticated_user(
        &self,
    ) -> Result<AuthenticatedUserResponse, ClientApiError> {
        self.send_authenticated(Method::GET, "/client/users/me", AsyncBody::default())
            .await
    }

    async fn create_llm_token(
        &self,
        organization_id: OrganizationId,
    ) -> Result<String, ClientApiError> {
        #[derive(Serialize)]
        struct Body {
            organization_id: OrganizationId,
        }

        #[derive(Deserialize)]
        struct Response {
            token: String,
        }

        let body = serde_json::to_string(&Body { organization_id })
            .map_err(|error| ClientApiError::RequestBuildFailed(error.into()))?;
        let response: Response = self
            .send_authenticated(Method::POST, "/client/llm_tokens", body.into())
            .await?;
        Ok(response.token)
    }

    async fn send_authenticated<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: AsyncBody,
    ) -> Result<T, ClientApiError> {
        let url = self
            .http_client
            .build_cloud_url(path)
            .map_err(ClientApiError::RequestBuildFailed)?;
        let host = url.host_str().unwrap_or("the Zed server").to_string();
        let request = {
            let credentials = self.credentials.read();
            let credentials = credentials.as_ref().ok_or(ClientApiError::NotSignedIn)?;
            build_request(method, &url, credentials, body)
                .map_err(ClientApiError::RequestBuildFailed)?
        };
        let mut response = self.http_client.send(request).await.map_err(|source| {
            ClientApiError::ConnectionFailed {
                host: host.clone(),
                source,
            }
        })?;

        let status = response.status();
        if status == StatusCode::UNAUTHORIZED {
            return Err(ClientApiError::Unauthorized);
        }
        let body = read_body(&mut response).await;
        if !status.is_success() {
            let body =
                body.unwrap_or_else(|error| format!("failed to read response body: {error}"));
            return Err(ClientApiError::ServerError { host, status, body });
        }
        let body = body.map_err(ClientApiError::InvalidResponse)?;
        serde_json::from_str(&body).map_err(|error| ClientApiError::InvalidResponse(error.into()))
    }

    /// Returns whether the server still accepts the given credentials.
    pub(super) async fn validate_credentials(
        &self,
        user_id: u64,
        access_token: &str,
    ) -> Result<bool> {
        let request = build_request(
            Method::GET,
            &self.http_client.build_cloud_url("/client/users/me")?,
            &CloudCredentials {
                user_id,
                access_token: access_token.into(),
            },
            AsyncBody::default(),
        )?;
        let mut response = self.http_client.send(request).await?;
        if response.status().is_success() {
            return Ok(true);
        }
        if response.status() == StatusCode::UNAUTHORIZED {
            return Ok(false);
        }
        let body = read_body(&mut response).await?;
        anyhow::bail!(
            "Failed to get authenticated user.\nStatus: {:?}\nBody: {body}",
            response.status()
        )
    }
}

fn build_request(
    method: Method,
    url: &Url,
    credentials: &CloudCredentials,
    body: AsyncBody,
) -> Result<Request<AsyncBody>> {
    Ok(Request::builder()
        .method(method)
        .uri(url.as_str())
        .header("Content-Type", "application/json")
        .header(
            "Authorization",
            format!("{} {}", credentials.user_id, credentials.access_token),
        )
        .body(body)?)
}

async fn read_body(response: &mut Response<AsyncBody>) -> Result<String> {
    let mut body = String::new();
    response.body_mut().read_to_string(&mut body).await?;
    Ok(body)
}

pub(super) fn needs_llm_token_refresh(response: &Response<AsyncBody>) -> bool {
    response.status() == StatusCode::UNAUTHORIZED
        || response
            .headers()
            .contains_key(EXPIRED_LLM_TOKEN_HEADER_NAME)
        || response
            .headers()
            .contains_key(OUTDATED_LLM_TOKEN_HEADER_NAME)
}

/// A short-lived token for Zed's prediction service, minted for one organization.
#[derive(Default)]
pub(super) struct LlmApiToken(AsyncRwLock<Option<CachedLlmApiToken>>);

struct CachedLlmApiToken {
    organization_id: OrganizationId,
    token: String,
}

impl LlmApiToken {
    pub async fn cached(
        &self,
        client: &CloudApiClient,
        organization_id: OrganizationId,
    ) -> Result<String, ClientApiError> {
        let lock = self.0.upgradable_read().await;
        if let Some(cached) = lock.as_ref()
            && cached.organization_id == organization_id
        {
            return Ok(cached.token.clone());
        }
        Self::fetch(
            RwLockUpgradableReadGuard::upgrade(lock).await,
            client,
            organization_id,
        )
        .await
    }

    pub async fn refresh(
        &self,
        client: &CloudApiClient,
        organization_id: OrganizationId,
    ) -> Result<String, ClientApiError> {
        Self::fetch(self.0.write().await, client, organization_id).await
    }

    pub async fn clear(&self) {
        *self.0.write().await = None;
    }

    async fn fetch(
        mut lock: RwLockWriteGuard<'_, Option<CachedLlmApiToken>>,
        client: &CloudApiClient,
        organization_id: OrganizationId,
    ) -> Result<String, ClientApiError> {
        *lock = None;
        let token = client.create_llm_token(organization_id.clone()).await?;
        *lock = Some(CachedLlmApiToken {
            organization_id,
            token: token.clone(),
        });
        Ok(token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn account(response: serde_json::Value) -> CloudAccount {
        CloudAccount::from_response(serde_json::from_value(response).unwrap())
    }

    fn response(plan: &str, organization_plan: Option<&str>) -> serde_json::Value {
        json!({
            "user": { "username": "user", "avatar_url": "", "name": null, "is_staff": false },
            "feature_flags": [],
            "organizations": [
                { "id": "other", "name": "Other", "is_personal": false },
                { "id": "mine", "name": "Mine", "is_personal": true }
            ],
            "default_organization_id": "mine",
            "plans_by_organization": organization_plan
                .map_or(json!({}), |plan| json!({ "mine": plan })),
            "plan": {
                "plan_v3": plan,
                "subscription_period": null,
                "usage": { "edit_predictions": { "used": 3, "limit": { "limited": 2000 } } },
                "is_account_too_young": false,
                "has_overdue_invoices": false
            }
        })
    }

    #[test]
    fn test_account_uses_the_selected_organizations_plan() {
        let account = account(response("zed_free", Some("zed_pro")));
        assert_eq!(
            account
                .organization()
                .map(|organization| &*organization.name),
            Some("Mine")
        );
        assert_eq!(account.plan(), Some(Plan::ZedPro));
        assert_eq!(account.edit_predictions_unavailable_reason(), None);
        assert_eq!(
            account.edit_prediction_usage(),
            EditPredictionUsage {
                limit: UsageLimit::Limited(2000),
                amount: 3
            }
        );
    }

    #[test]
    fn test_account_reports_why_predictions_are_unavailable() {
        assert_eq!(
            account(response("zed_free", Some("zed_free"))).edit_predictions_unavailable_reason(),
            Some(EditPredictionsUnavailable::NotIncludedInPlan)
        );
        assert_eq!(
            account(response("zed_pro", None)).edit_predictions_unavailable_reason(),
            Some(EditPredictionsUnavailable::NoSubscription)
        );
        assert_eq!(
            account(response("zed_pro", Some("a_plan_from_the_future"))).plan(),
            Some(Plan::ZedFree),
            "an unknown plan should be treated as the Free plan"
        );

        let mut disabled = response("zed_pro", Some("zed_pro"));
        disabled["configuration_by_organization"] = json!({
            "mine": { "edit_prediction": { "is_enabled": false, "is_feedback_enabled": false } }
        });
        assert_eq!(
            account(disabled).edit_predictions_unavailable_reason(),
            Some(EditPredictionsUnavailable::DisabledByOrganization)
        );
    }

    #[test]
    fn test_service_urls() -> Result<()> {
        let client = HttpClientWithUrl::new(
            Arc::new(http_client::BlockedHttpClient),
            "https://zed.dev",
            None,
        );
        assert_eq!(
            client.build_cloud_url("/client/users/me")?.as_str(),
            "https://cloud.zed.dev/client/users/me"
        );
        assert_eq!(
            client.build_llm_url("/predict_edits/v3")?.as_str(),
            "https://cloud.zed.dev/predict_edits/v3"
        );
        client.set_base_url("https://example.org/api");
        assert_eq!(
            client.build_llm_url("/predict_edits/v3")?.as_str(),
            "https://example.org/api/predict_edits/v3"
        );
        Ok(())
    }
}

use std::{sync::{Arc, OnceLock}, time::Duration};

use chrono::Utc;
use oauth2::{
    AuthUrl, AuthorizationCode, Client, ClientId, CsrfToken, EndpointNotSet, EndpointSet, HttpClientError,
    PkceCodeChallenge, RedirectUrl, RefreshToken, RequestTokenError, Scope, StandardErrorResponse,
    StandardRevocableToken, TokenResponse, TokenUrl,
    basic::{
        BasicErrorResponse, BasicErrorResponseType, BasicRevocationErrorResponse, BasicTokenIntrospectionResponse,
        BasicTokenResponse,
    },
};
use schema::minecraft_profile::MinecraftProfileResponse;

use crate::{
    constants,
    models::{
        DeviceCodeResponse, FinishedAuthorization, MinecraftAccessToken, MinecraftLoginWithXboxRequest,
        MinecraftLoginWithXboxResponse, MsaTokens, PendingAuthorization, TokenWithExpiry, XboxErrorResponse,
        XboxLiveAuthenticateRequest, XboxLiveAuthenticateRequestProperties, XboxLiveAuthenticateResponse,
        XboxLiveSecurityTokenRequest, XboxLiveSecurityTokenRequestProperties, XboxLiveSecurityTokenResponse,
        XstsToken,
    },
};

type OAuthClient = oauth2::Client<
    BasicErrorResponse,
    BasicTokenResponse,
    BasicTokenIntrospectionResponse,
    StandardRevocableToken,
    BasicRevocationErrorResponse,
    EndpointSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointSet,
>;

pub struct Authenticator {
    oauth2_client: OnceLock<OAuthClient>,
    client: reqwest::Client,
}

// #[derive(thiserror::Error, Debug)]
// pub enum AuthenticatorError {
//     #[error("Failed to make http request")]
//     Reqwest(#[from] reqwest::Error),
//     #[error("Failed to deserialize response")]
//     SerdeJson(#[from] serde_json::Error),
// }

#[derive(thiserror::Error, Debug)]
pub enum MsaAuthorizationError {
    #[error("Connection error: {0}")]
    ConnectionError(HttpClientError<reqwest::Error>),
    #[error("Invalid grant (token is expired, invalid or revoked)")]
    InvalidGrant,
    #[error("Authorization was declined by the user")]
    Declined,
    #[error("Device code expired before sign-in completed")]
    Expired,
    #[error("Device code error: {0}")]
    DeviceCodeError(String),
    #[error("External error")]
    ExternalError(Option<BasicErrorResponseType>),
    #[error("Internal error")]
    InternalError,
}

pub enum DeviceCodePollResult {
    Pending,
    SlowDown,
    Complete(MsaTokens),
}

impl MsaAuthorizationError {
    pub fn is_connection_error(&self) -> bool {
        match self {
            Self::ConnectionError(_) => true,
            _ => false,
        }
    }
}

impl From<RequestTokenError<HttpClientError<reqwest::Error>, StandardErrorResponse<BasicErrorResponseType>>>
    for MsaAuthorizationError
{
    fn from(
        value: RequestTokenError<HttpClientError<reqwest::Error>, StandardErrorResponse<BasicErrorResponseType>>,
    ) -> Self {
        match value {
            RequestTokenError::ServerResponse(server_response) => match server_response.error() {
                BasicErrorResponseType::InvalidClient => {
                    Self::ExternalError(Some(BasicErrorResponseType::InvalidClient))
                },
                BasicErrorResponseType::InvalidGrant => Self::InvalidGrant,
                BasicErrorResponseType::InvalidRequest => {
                    Self::ExternalError(Some(BasicErrorResponseType::InvalidRequest))
                },
                BasicErrorResponseType::InvalidScope => Self::ExternalError(Some(BasicErrorResponseType::InvalidScope)),
                BasicErrorResponseType::UnauthorizedClient => {
                    Self::ExternalError(Some(BasicErrorResponseType::UnauthorizedClient))
                },
                BasicErrorResponseType::UnsupportedGrantType => {
                    Self::ExternalError(Some(BasicErrorResponseType::UnsupportedGrantType))
                },
                BasicErrorResponseType::Extension(_) => Self::ExternalError(None),
            },
            RequestTokenError::Request(error) => Self::ConnectionError(error),
            RequestTokenError::Parse(..) => Self::InternalError,
            RequestTokenError::Other(_) => Self::InternalError,
        }
    }
}

#[derive(thiserror::Error, Debug)]
pub enum XboxAuthenticateError {
    #[error("Connection error: {0}")]
    ConnectionError(#[from] reqwest::Error),
    #[error("Serialization error")]
    SerializationError,
    #[error("Non-OK Http Status: {0}")]
    NonOkHttpStatus(reqwest::StatusCode),
    #[error("{0}")]
    XstsError(String),
    #[error("Missing xbox user identity")]
    MissingXui,
    #[error("Missing userhash")]
    MissingUhs,
}

impl XboxAuthenticateError {
    pub fn is_connection_error(&self) -> bool {
        match self {
            Self::ConnectionError(_) => true,
            _ => false,
        }
    }
}

impl Authenticator {
    pub fn new(client: reqwest::Client) -> Self {
        Self {
            client,
            oauth2_client: OnceLock::new(),
        }
    }

    fn resolve_client_id() -> String {
        std::env::var("CUBELAUNCHER_MS_CLIENT_ID")
            .or_else(|_| {
                if let Ok(appdata) = std::env::var("APPDATA") {
                    let path = std::path::Path::new(&appdata).join("CubeLauncher").join("ms_client_id.txt");
                    if let Ok(id) = std::fs::read_to_string(path) {
                        let trimmed = id.trim().to_string();
                        if !trimmed.is_empty() {
                            return Ok(trimmed);
                        }
                    }
                }
                if let Ok(id) = std::fs::read_to_string("ms_client_id.txt") {
                    let trimmed = id.trim().to_string();
                    if !trimmed.is_empty() {
                        return Ok(trimmed);
                    }
                }
                Err(std::env::VarError::NotPresent)
            })
            .unwrap_or_else(|_| constants::CLIENT_ID.to_string())
    }

    fn oauth2_client(&self) -> &OAuthClient {
        self.oauth2_client.get_or_init(|| {
            let client_id = Self::resolve_client_id();
            Client::new(ClientId::new(client_id))
                .set_auth_type(oauth2::AuthType::RequestBody)
                .set_auth_uri(AuthUrl::new(constants::AUTH_URL.to_string()).unwrap())
                .set_token_uri(TokenUrl::new(constants::TOKEN_URL.to_string()).unwrap())
                .set_redirect_uri(RedirectUrl::new(constants::REDIRECT_URL.to_string()).unwrap())
        })
    }

    pub async fn request_device_code(&self) -> Result<DeviceCodeResponse, MsaAuthorizationError> {
        let client_id = Self::resolve_client_id();
        let response = self
            .client
            .post(constants::DEVICE_CODE_URL)
            .form(&[
                ("client_id", client_id.as_str()),
                ("scope", "XboxLive.signin XboxLive.offline_access"),
            ])
            .send()
            .await
            .map_err(|e| MsaAuthorizationError::ConnectionError(HttpClientError::Reqwest(Box::new(e))))?;

        if response.status() != reqwest::StatusCode::OK {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(MsaAuthorizationError::DeviceCodeError(format!("HTTP {status}: {text}")));
        }

        response
            .json::<DeviceCodeResponse>()
            .await
            .map_err(|e| MsaAuthorizationError::DeviceCodeError(format!("Invalid device code response: {e}")))
    }

    pub async fn poll_device_code_once(&self, device_code: &str) -> Result<DeviceCodePollResult, MsaAuthorizationError> {
        let client_id = Self::resolve_client_id();
        let response = self
            .client
            .post(constants::TOKEN_URL)
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("client_id", client_id.as_str()),
                ("device_code", device_code),
            ])
            .send()
            .await
            .map_err(|e| MsaAuthorizationError::ConnectionError(HttpClientError::Reqwest(Box::new(e))))?;

        let status = response.status();
        let bytes = response
            .bytes()
            .await
            .map_err(|e| MsaAuthorizationError::ConnectionError(HttpClientError::Reqwest(Box::new(e))))?;

        if status == reqwest::StatusCode::OK {
            #[derive(serde::Deserialize)]
            struct TokenJson {
                access_token: String,
                refresh_token: Option<String>,
                expires_in: Option<u64>,
            }
            let parsed: TokenJson = serde_json::from_slice(&bytes)
                .map_err(|_| MsaAuthorizationError::InternalError)?;
            let expires_at = Utc::now() + Duration::from_secs(parsed.expires_in.unwrap_or(3600));
            return Ok(DeviceCodePollResult::Complete(MsaTokens {
                access: TokenWithExpiry {
                    token: parsed.access_token.into(),
                    expiry: expires_at,
                },
                refresh: parsed.refresh_token.map(Into::into),
            }));
        }

        #[derive(serde::Deserialize)]
        struct ErrorJson {
            error: String,
            error_description: Option<String>,
        }
        if let Ok(err) = serde_json::from_slice::<ErrorJson>(&bytes) {
            return match err.error.as_str() {
                "authorization_pending" => Ok(DeviceCodePollResult::Pending),
                "slow_down" => Ok(DeviceCodePollResult::SlowDown),
                "authorization_declined" => Err(MsaAuthorizationError::Declined),
                "expired_token" | "bad_verification_code" => Err(MsaAuthorizationError::Expired),
                other => Err(MsaAuthorizationError::DeviceCodeError(
                    err.error_description.unwrap_or_else(|| other.to_string()),
                )),
            };
        }

        Err(MsaAuthorizationError::DeviceCodeError(format!("HTTP {status}")))
    }

    pub fn create_authorization(&mut self) -> PendingAuthorization {
        let (pkce_challenge, pkce_verifier) = PkceCodeChallenge::new_random_sha256();

        let (url, csrf_token) = self
            .oauth2_client()
            .authorize_url(CsrfToken::new_random)
            .add_extra_param("prompt", "select_account")
            .add_scope(Scope::new("XboxLive.signin".to_string()))
            .add_scope(Scope::new("XboxLive.offline_access".to_string()))
            .set_pkce_challenge(pkce_challenge)
            .url();

        PendingAuthorization {
            url,
            csrf_token,
            pkce_verifier,
        }
    }

    pub async fn finish_authorization(
        &mut self,
        finished: FinishedAuthorization,
    ) -> Result<MsaTokens, MsaAuthorizationError> {
        let token_response = self
            .oauth2_client()
            .exchange_code(AuthorizationCode::new(finished.code))
            .set_pkce_verifier(finished.pending.pkce_verifier)
            .request_async(&self.client)
            .await;

        let token_response = token_response?;

        let expires_in = token_response.expires_in().unwrap_or(Duration::from_secs(3600));
        let expires_at = Utc::now() + expires_in;
        Ok(MsaTokens {
            access: TokenWithExpiry {
                token: token_response.access_token().secret().as_str().into(),
                expiry: expires_at,
            },
            refresh: token_response.refresh_token().map(|v| v.secret().as_str().into()),
        })
    }

    pub async fn refresh_msa(&mut self, refresh: &str, force_client_id: &Option<Arc<str>>) -> Result<Option<MsaTokens>, MsaAuthorizationError> {
        let client = if let Some(force_client_id) = force_client_id && &**force_client_id != constants::CLIENT_ID {
            &Client::new(ClientId::new(force_client_id.to_string()))
                .set_auth_type(oauth2::AuthType::RequestBody)
                .set_auth_uri(AuthUrl::new(constants::AUTH_URL.to_string()).unwrap())
                .set_token_uri(TokenUrl::new(constants::TOKEN_URL.to_string()).unwrap())
                .set_redirect_uri(RedirectUrl::new(constants::REDIRECT_URL.to_string()).unwrap())
        } else {
            self.oauth2_client()
        };

        let token_response = client
            .exchange_refresh_token(&RefreshToken::new(refresh.to_string()))
            .request_async(&self.client)
            .await;

        if let Err(RequestTokenError::ServerResponse(ref err)) = token_response
            && let BasicErrorResponseType::InvalidGrant = err.error()
        {
            return Ok(None);
        }

        let token_response = token_response?;

        let expires_in = token_response.expires_in().unwrap_or(Duration::from_secs(3600));
        let expires_at = Utc::now() + expires_in;
        Ok(Some(MsaTokens {
            access: TokenWithExpiry {
                token: token_response.access_token().secret().as_str().into(),
                expiry: expires_at,
            },
            refresh: token_response.refresh_token().map(|v| v.secret().as_str().into()),
        }))
    }

    pub async fn authenticate_xbox(&mut self, msa_access: &str) -> Result<TokenWithExpiry, XboxAuthenticateError> {
        let request = XboxLiveAuthenticateRequest {
            properties: XboxLiveAuthenticateRequestProperties {
                auth_method: "RPS",
                site_name: "user.auth.xboxlive.com",
                rps_ticket: &format!("d={}", msa_access),
            },
            relying_party: "http://auth.xboxlive.com",
            token_type: "JWT",
        };

        let response = self.client.post(constants::XBOX_AUTHENTICATE_URL).json(&request).send().await?;

        if response.status() != reqwest::StatusCode::OK {
            return Err(XboxAuthenticateError::NonOkHttpStatus(response.status()));
        }

        let bytes = response.bytes().await?;

        let response: XboxLiveAuthenticateResponse =
            serde_json::from_slice(&bytes).map_err(|_| XboxAuthenticateError::SerializationError)?;

        let skew = Utc::now() - response.issue_instant;
        Ok(TokenWithExpiry {
            token: response.token,
            expiry: response.not_after + skew,
        })
    }

    pub async fn obtain_xsts(&mut self, xbl: &str) -> Result<XstsToken, XboxAuthenticateError> {
        let request = XboxLiveSecurityTokenRequest {
            properties: XboxLiveSecurityTokenRequestProperties {
                sandbox_id: "RETAIL",
                user_tokens: &[xbl],
            },
            relying_party: "rp://api.minecraftservices.com/",
            token_type: "JWT",
        };

        let response = self.client.post(constants::XSTS_AUTHORIZE_URL).json(&request).send().await?;

        if response.status() != reqwest::StatusCode::OK {
            let status = response.status();
            let bytes = response.bytes().await.unwrap_or_default();
            if status == reqwest::StatusCode::UNAUTHORIZED {
                if let Ok(err) = serde_json::from_slice::<XboxErrorResponse>(&bytes) {
                    if let Some(xerr) = err.x_err {
                        let msg = match xerr {
                            2148916233 => "This Microsoft account does not have an Xbox profile. Sign in at xbox.com to create one, then try again.".to_string(),
                            2148916235 => "Xbox Live is not available in your country or region.".to_string(),
                            2148916236 | 2148916237 => "This Microsoft account requires adult verification on xbox.com before signing in.".to_string(),
                            2148916238 => "This is a child Microsoft account and must be added to a Family by an adult account before signing in.".to_string(),
                            code => format!("Xbox Live rejected sign-in (XErr {code}){}", err.message.map(|m| format!(": {m}")).unwrap_or_default()),
                        };
                        return Err(XboxAuthenticateError::XstsError(msg));
                    }
                }
            }
            return Err(XboxAuthenticateError::NonOkHttpStatus(status));
        }

        let bytes = response.bytes().await?;

        let response: XboxLiveSecurityTokenResponse =
            serde_json::from_slice(&bytes).map_err(|_| XboxAuthenticateError::SerializationError)?;

        let skew = Utc::now() - response.issue_instant;
        let first_xui = response.display_claims.xui.first();

        Ok(XstsToken {
            token: response.token,
            expiry: response.not_after + skew,
            userhash: first_xui
                .ok_or(XboxAuthenticateError::MissingXui)?
                .get("uhs")
                .ok_or(XboxAuthenticateError::MissingUhs)?
                .as_str()
                .into(),
        })
    }

    pub async fn authenticate_minecraft(
        &mut self,
        xsts: &str,
        userhash: &str,
    ) -> Result<TokenWithExpiry, XboxAuthenticateError> {
        let request = MinecraftLoginWithXboxRequest {
            identity_token: &format!("XBL3.0 x={};{}", userhash, xsts),
        };

        let response = self.client.post(constants::MINECRAFT_LOGIN_WITH_XBOX_URL).json(&request).send().await?;

        if response.status() != reqwest::StatusCode::OK {
            return Err(XboxAuthenticateError::NonOkHttpStatus(response.status()));
        }

        let bytes = response.bytes().await?;

        let response: MinecraftLoginWithXboxResponse =
            serde_json::from_slice(&bytes).map_err(|_| XboxAuthenticateError::SerializationError)?;

        Ok(TokenWithExpiry {
            token: response.access_token,
            expiry: Utc::now() + Duration::from_secs(response.expires_in as u64),
        })
    }

    pub async fn get_minecraft_profile(
        &mut self,
        access_token: &MinecraftAccessToken,
    ) -> Result<Option<MinecraftProfileResponse>, XboxAuthenticateError> {
        let response = self
            .client
            .get(constants::MINECRAFT_PROFILE_URL)
            .bearer_auth(access_token.secret())
            .send()
            .await?;

        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }

        if response.status() != reqwest::StatusCode::OK {
            return Err(XboxAuthenticateError::NonOkHttpStatus(response.status()));
        }

        let bytes = response.bytes().await?;

        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| XboxAuthenticateError::SerializationError)
    }
}

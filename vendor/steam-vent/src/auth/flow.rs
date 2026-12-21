//! Patched for Steam Idler: step-by-step sign-in (QR code or password + Steam Guard) that an
//! application can drive from its own UI, plus signing in with a saved refresh token.

use super::{ConfirmationMethod, GuardTokenType, get_password_rsa};
use crate::connection::unauthenticated::service_method_un_authenticated;
use crate::connection::UnAuthenticatedConnection;
use crate::session::{ConnectionError, LoginError, LogonOptions, login};
use crate::{Connection, NetworkError};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use protobuf::{EnumOrUnknown, MessageField};
use std::time::Duration;
use steam_vent_crypto::encrypt_with_key_pkcs1;
use steam_vent_proto_steam::enums::ESessionPersistence;
use steam_vent_proto_steam::steammessages_auth_steamclient::{
    CAuthentication_BeginAuthSessionViaCredentials_Request,
    CAuthentication_BeginAuthSessionViaQR_Request, CAuthentication_DeviceDetails,
    CAuthentication_PollAuthSessionStatus_Request,
    CAuthentication_UpdateAuthSessionWithSteamGuardCode_Request, EAuthSessionGuardType,
    EAuthTokenPlatformType,
};
use steamid_ng::SteamID;

/// A sign-in that Steam has started and that is waiting to be confirmed.
#[derive(Debug, Clone)]
pub struct AuthSession {
    client_id: u64,
    request_id: Vec<u8>,
    steam_id: u64,
    /// How often to poll for the result.
    pub interval: Duration,
    /// For QR sign-in: the URL to show as a QR code.
    pub challenge_url: Option<String>,
    /// For password sign-in: the ways the user can confirm it.
    pub confirmations: Vec<ConfirmationMethod>,
}

/// The result of one poll.
#[derive(Debug, Clone)]
pub enum PollStatus {
    /// Still waiting. `scanned` is true once the QR code was scanned on a phone.
    /// `new_challenge_url` is set when the QR code changed and must be shown again.
    Pending {
        scanned: bool,
        new_challenge_url: Option<String>,
    },
    /// Confirmed.
    Done {
        account_name: String,
        refresh_token: String,
        new_guard_data: Option<String>,
    },
}

fn device(name: &str) -> MessageField<CAuthentication_DeviceDetails> {
    MessageField::some(CAuthentication_DeviceDetails {
        device_friendly_name: Some(name.into()),
        platform_type: Some(EnumOrUnknown::new(
            EAuthTokenPlatformType::k_EAuthTokenPlatformType_SteamClient,
        )),
        os_type: Some(16), // Windows 10
        ..CAuthentication_DeviceDetails::default()
    })
}

impl AuthSession {
    /// True when Steam wants a code typed in (email or mobile authenticator).
    pub fn code_type(&self) -> Option<(GuardTokenType, String)> {
        self.confirmations.iter().find_map(|c| {
            c.token_type().map(|t| (t, c.confirmation_details().to_string()))
        })
    }

    /// True when the sign-in can also be approved in the Steam Mobile app.
    pub fn device_confirmation(&self) -> bool {
        self.confirmations.iter().any(|c| {
            c.0.confirmation_type() == EAuthSessionGuardType::k_EAuthSessionGuardType_DeviceConfirmation
        })
    }

    pub fn steam_id(&self) -> u64 {
        self.steam_id
    }
}

impl UnAuthenticatedConnection {
    /// Start a QR code sign-in.
    pub async fn begin_qr(&self, device_name: &str) -> Result<AuthSession, ConnectionError> {
        let req = CAuthentication_BeginAuthSessionViaQR_Request {
            device_friendly_name: Some(device_name.into()),
            platform_type: Some(EnumOrUnknown::new(
                EAuthTokenPlatformType::k_EAuthTokenPlatformType_SteamClient,
            )),
            device_details: device(device_name),
            website_id: Some("Client".into()),
            ..Default::default()
        };
        let res = service_method_un_authenticated(&self.0, req).await?;
        Ok(AuthSession {
            client_id: res.client_id(),
            request_id: res.request_id().to_vec(),
            steam_id: 0,
            interval: Duration::from_secs_f32(res.interval().clamp(1.0, 10.0)),
            challenge_url: Some(res.challenge_url().to_string()),
            confirmations: res
                .allowed_confirmations
                .iter()
                .cloned()
                .map(ConfirmationMethod::from)
                .collect(),
        })
    }

    /// Start a password sign-in.
    pub async fn begin_password(
        &mut self,
        account: &str,
        password: &str,
        guard_data: Option<&str>,
        device_name: &str,
    ) -> Result<AuthSession, ConnectionError> {
        let (pub_key, timestamp) = get_password_rsa(&mut self.0, account.into()).await?;
        let encrypted = encrypt_with_key_pkcs1(&pub_key, password.as_bytes())
            .map_err(LoginError::InvalidPubKey)?;
        let req = CAuthentication_BeginAuthSessionViaCredentials_Request {
            account_name: Some(account.into()),
            encrypted_password: Some(BASE64_STANDARD.encode(encrypted)),
            encryption_timestamp: Some(timestamp),
            persistence: Some(EnumOrUnknown::new(
                ESessionPersistence::k_ESessionPersistence_Persistent,
            )),
            website_id: Some("Client".into()),
            device_details: device(device_name),
            guard_data: guard_data.map(String::from),
            ..Default::default()
        };
        let res = service_method_un_authenticated(&self.0, req)
            .await
            .map_err(|e| match e {
                NetworkError::ApiError(r) => ConnectionError::LoginError(LoginError::from(r)),
                e => ConnectionError::Network(e),
            })?;
        Ok(AuthSession {
            client_id: res.client_id(),
            request_id: res.request_id().to_vec(),
            steam_id: res.steamid(),
            interval: Duration::from_secs_f32(res.interval().clamp(1.0, 10.0)),
            challenge_url: None,
            confirmations: res
                .allowed_confirmations
                .iter()
                .cloned()
                .map(ConfirmationMethod::from)
                .collect(),
        })
    }

    /// Send a Steam Guard code. A wrong code returns `NetworkError::ApiError`.
    pub async fn submit_guard_code(
        &self,
        session: &AuthSession,
        code: &str,
        kind: GuardTokenType,
    ) -> Result<(), NetworkError> {
        let req = CAuthentication_UpdateAuthSessionWithSteamGuardCode_Request {
            client_id: Some(session.client_id),
            steamid: Some(session.steam_id),
            code: Some(code.into()),
            code_type: Some(EnumOrUnknown::new(kind.into())),
            ..Default::default()
        };
        service_method_un_authenticated(&self.0, req).await?;
        Ok(())
    }

    /// Ask Steam whether the sign-in was confirmed.
    pub async fn poll_auth(&self, session: &mut AuthSession) -> Result<PollStatus, NetworkError> {
        let req = CAuthentication_PollAuthSessionStatus_Request {
            client_id: Some(session.client_id),
            request_id: Some(session.request_id.clone()),
            ..Default::default()
        };
        let mut res = service_method_un_authenticated(&self.0, req).await?;
        if res.has_refresh_token() && !res.refresh_token().is_empty() {
            return Ok(PollStatus::Done {
                account_name: res.take_account_name(),
                refresh_token: res.take_refresh_token(),
                new_guard_data: res.new_guard_data.take().filter(|g| !g.is_empty()),
            });
        }
        if res.has_new_client_id() {
            session.client_id = res.new_client_id();
        }
        let new_challenge_url = res.new_challenge_url.take().filter(|u| !u.is_empty());
        if let Some(url) = &new_challenge_url {
            session.challenge_url = Some(url.clone());
        }
        Ok(PollStatus::Pending {
            scanned: res.had_remote_interaction(),
            new_challenge_url,
        })
    }

    /// Sign in with a refresh token on this connection.
    pub async fn logon(
        self,
        account: &str,
        refresh_token: &str,
        opts: &LogonOptions,
    ) -> Result<Connection, ConnectionError> {
        let mut raw = self.0;
        let steam_id = steam_id_from_jwt(refresh_token)
            .ok_or(ConnectionError::LoginError(LoginError::InvalidSteamId))?;
        raw.session = login(&mut raw, account, steam_id, refresh_token, opts).await?;
        raw.setup_heartbeat();
        Ok(Connection::new(raw))
    }
}

/// Read the SteamID from a Steam JWT (refresh or access token) without verifying it.
pub fn steam_id_from_jwt(token: &str) -> Option<SteamID> {
    use base64::prelude::BASE64_URL_SAFE_NO_PAD;
    let payload = token.split('.').nth(1)?;
    let json = BASE64_URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&json).ok()?;
    let sub = value.get("sub")?.as_str()?.parse::<u64>().ok()?;
    SteamID::from_steam64(sub).ok()
}

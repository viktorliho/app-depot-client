//! Device authorization and account-scoped library resources.
use super::{ApiClient, ApiError};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::time::{Duration, Instant};
use uuid::Uuid;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Device<'a> {
    pub device_id: String,
    pub name: &'a str,
    pub client_type: &'a str,
    pub platform: &'a str,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Identity {
    pub server_id: String,
    pub user_id: String,
    pub username: String,
    pub display_name: String,
    pub session: Session,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Session {
    Device {
        id: String,
        #[serde(rename = "deviceId")]
        device_id: String,
    },
    PersonalAccessToken,
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "camelCase")]
enum Authorization {
    Authorized {
        token: String,
        #[serde(rename = "sessionId")]
        session_id: String,
    },
    Denied,
    Pending,
}

// Secrets live only in this opaque pairing handle and cannot be formatted with Debug.
pub struct Pairing {
    pub user_code: String,
    pub verification_url: String,
    secret: String,
    interval: Duration,
    next_poll: Instant,
    deadline: Instant,
    server: Uuid,
    origin: String,
    device_id: String,
}

pub enum Poll {
    Pending(Duration),
    Denied,
    Expired,
    Authorized { token: String, identity: Identity },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Challenge {
    user_code: String,
    verification_path: String,
    device_secret: String,
    interval: u64,
    expires_in: u64,
}

#[derive(Deserialize, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Preference {
    pub app_id: String,
    pub favorite: bool,
    pub hidden: bool,
}

impl ApiClient {
    pub(crate) fn has_bearer(&self) -> bool {
        self.token.is_some()
    }

    /// Discovery must never present the credential held for the previous installation.
    pub fn discover_server_id(&self) -> Result<Uuid, ApiError> {
        let url = self.url(&["capabilities"], None, None)?;
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Instance {
            server_id: String,
        }
        let (instance, _) = Self::json_response::<Instance>(
            self.agent.get(url.as_str()).call(),
            super::MAX_JSON_BYTES,
        )?;
        Uuid::parse_str(&instance.server_id)
            .map_err(|_| ApiError::Protocol("invalid serverId".into()))
    }

    pub(crate) fn check_server(&self, expected: Uuid) -> Result<(), ApiError> {
        if self.discover_server_id()? != expected {
            return Err(ApiError::Config(
                "Server identity changed. Review this connection before signing in.".into(),
            ));
        }
        Ok(())
    }

    pub fn verify_identity(&self, expected: Uuid) -> Result<Identity, ApiError> {
        self.check_server(expected)?;
        let identity: Identity = self.get_json(&["me"], None, None)?;
        if Uuid::parse_str(&identity.server_id) != Ok(expected)
            || Uuid::parse_str(&identity.user_id).is_err()
        {
            return Err(ApiError::Protocol(
                "account identity does not match the connected Server".into(),
            ));
        }
        Ok(identity)
    }

    fn device_request<T: serde::de::DeserializeOwned>(
        &self,
        route: &[&str],
        body: &impl Serialize,
    ) -> Result<T, ApiError> {
        let url = self.url(route, None, None)?;
        let body = serde_json::to_vec(body)
            .map_err(|_| ApiError::Config("invalid authentication request".into()))?;
        let result = self
            .agent
            .post(url.as_str())
            .set("Content-Type", "application/json")
            .send_bytes(&body);
        Self::json_response(result, 64 * 1024)
            .map(|(response, _)| response)
            .map_err(|e| match e {
                ApiError::Protocol(_) => {
                    ApiError::Protocol("invalid authentication response".into())
                }
                ApiError::Authentication(_) => ApiError::Authentication(None),
                ApiError::Authorization(_) => ApiError::Authorization(None),
                ApiError::Http { status, .. } => ApiError::Http {
                    status,
                    problem: None,
                },
                other => other,
            })
    }

    fn verify_device(
        &self,
        expected: Uuid,
        device: &str,
        token: &str,
        session: &str,
    ) -> Result<Identity, ApiError> {
        let client = Self::new(self.origin(), Some(token.into()), true)?;
        let identity = client.verify_identity(expected)?;
        if !matches!(&identity.session, Session::Device {id, device_id} if id == session && device_id == device)
        {
            return Err(ApiError::Protocol("unexpected device session".into()));
        }
        Ok(identity)
    }

    pub fn device_login(
        &self,
        expected: Uuid,
        device: &Device<'_>,
        username: &str,
        password: &str,
    ) -> Result<(String, Identity), ApiError> {
        self.check_server(expected)?;
        match self.device_request(
            &["auth", "device-sessions"],
            &json!({ "username": username, "password":password,"device":device }),
        )? {
            Authorization::Authorized { token, session_id } => {
                let identity =
                    self.verify_device(expected, &device.device_id, &token, &session_id)?;
                Ok((token, identity))
            }
            _ => Err(ApiError::Protocol("unexpected login status".into())),
        }
    }

    pub fn begin_pairing(&self, expected: Uuid, device: &Device<'_>) -> Result<Pairing, ApiError> {
        self.check_server(expected)?;
        let c: Challenge = self.device_request(&["auth", "quick-connect"], device)?;
        let url = self
            .base
            .join(&c.verification_path)
            .map_err(|_| ApiError::Protocol("invalid verification path".into()))?;
        if !c.verification_path.starts_with('/')
            || url.origin() != self.base.origin()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(ApiError::Protocol("invalid verification origin".into()));
        }
        let now = Instant::now();
        let interval = Duration::from_secs(c.interval.max(5));
        let after = |d| {
            now.checked_add(d)
                .ok_or_else(|| ApiError::Protocol("invalid pairing timeout".into()))
        };
        Ok(Pairing {
            user_code: c.user_code,
            verification_url: url.into(),
            secret: c.device_secret,
            interval,
            next_poll: after(interval)?,
            deadline: after(Duration::from_secs(c.expires_in))?,
            server: expected,
            origin: self.origin().to_owned(),
            device_id: device.device_id.clone(),
        })
    }

    pub fn poll_pairing(&self, pair: &mut Pairing) -> Result<Poll, ApiError> {
        let now = Instant::now();
        if now >= pair.deadline {
            return Ok(Poll::Expired);
        }
        if now < pair.next_poll {
            return Ok(Poll::Pending(pair.next_poll - now));
        }
        if self.origin() != pair.origin {
            return Err(ApiError::Config("pairing connection changed".into()));
        }
        self.check_server(pair.server)?;
        pair.next_poll = now.checked_add(pair.interval).unwrap_or(pair.deadline);
        match self.device_request(
            &["auth", "quick-connect", "poll"],
            &json!({"deviceSecret":pair.secret}),
        ) {
            Ok(Authorization::Pending) => Ok(Poll::Pending(pair.interval)),
            Ok(Authorization::Denied) => Ok(Poll::Denied),
            Ok(Authorization::Authorized { token, session_id }) => {
                let identity =
                    self.verify_device(pair.server, &pair.device_id, &token, &session_id)?;
                Ok(Poll::Authorized { token, identity })
            }
            Err(ApiError::Http { status: 410, .. }) => Ok(Poll::Expired),
            Err(ApiError::Http { status: 429, .. }) => {
                pair.interval = pair.interval.saturating_add(Duration::from_secs(5));
                pair.next_poll = Instant::now()
                    .checked_add(pair.interval)
                    .unwrap_or(pair.deadline);
                Ok(Poll::Pending(pair.interval))
            }
            Err(error) => Err(error),
        }
    }

    fn account_mutation(
        &self,
        method: &str,
        path: &[&str],
        body: Option<serde_json::Value>,
    ) -> Result<(), ApiError> {
        let token = self.token.as_ref().ok_or(ApiError::Authentication(None))?;
        let url = self.url(path, None, None)?;
        let request = self
            .agent
            .request(method, url.as_str())
            .set("Authorization", &format!("Bearer {token}"));
        let result = match body {
            Some(body) => request
                .set("Content-Type", "application/json")
                .send_string(&body.to_string()),
            None => request.call(),
        };
        match result {
            Ok(response) if response.status() == 204 => Ok(()),
            Ok(_) => Err(ApiError::Protocol(
                "unexpected account update response".into(),
            )),
            Err(ureq::Error::Status(401, _)) => Err(ApiError::Authentication(None)),
            Err(ureq::Error::Status(403, _)) => Err(ApiError::Authorization(None)),
            Err(ureq::Error::Status(status, _)) => Err(ApiError::Http {
                status,
                problem: None,
            }),
            Err(ureq::Error::Transport(e)) => Err(ApiError::Transport(e.to_string())),
        }
    }

    pub fn set_library_preference(
        &self,
        expected: Uuid,
        user: Uuid,
        app: Uuid,
        favorite: bool,
        hidden: bool,
    ) -> Result<(), ApiError> {
        self.verify_owner(expected, user)?;
        self.account_mutation(
            "PUT",
            &["me", "library", "preferences", &app.to_string()],
            Some(json!({"favorite":favorite,"hidden":hidden})),
        )
    }

    pub fn verify_owner(&self, server: Uuid, user: Uuid) -> Result<Identity, ApiError> {
        let identity = self.verify_identity(server)?;
        if Uuid::parse_str(&identity.user_id) != Ok(user) {
            return Err(ApiError::Config("authenticated account changed".into()));
        }
        Ok(identity)
    }

    /// PAT logout only forgets the local credential. Revoking a PAT would affect other devices.
    pub fn end_device_session(&self, server: Uuid, user: Uuid) -> Result<(), ApiError> {
        let identity = self.verify_owner(server, user)?;
        if let Session::Device { id, .. } = identity.session {
            self.account_mutation("DELETE", &["me", "sessions", &id], None)?;
        }
        Ok(())
    }

    pub fn library_preferences(
        &self,
        server: Uuid,
        user: Uuid,
    ) -> Result<Vec<Preference>, ApiError> {
        #[derive(Deserialize)]
        struct Preferences {
            items: Vec<Preference>,
        }
        self.verify_owner(server, user)?;
        self.get_json::<Preferences>(&["me", "library", "preferences"], None, None)
            .map(|p| p.items)
    }
}

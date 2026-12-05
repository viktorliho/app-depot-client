//! Personal revision store. A handle is bound to a verified device session.
use super::{ApiClient, ApiError, MAX_JSON_BYTES, identity::Session, read_bounded};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Environment {
    pub target_platform: String,
    pub release_id: String,
    pub host_platform: String,
    pub runtime: String,
}
#[derive(Clone, Serialize, Deserialize, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct InventoryKey {
    pub source: String,
    pub key: String,
}
#[derive(Clone, Serialize, Deserialize, Debug, Eq, PartialEq)]
pub struct Entry {
    #[serde(flatten)]
    pub name: InventoryKey,
    pub size: u64,
    pub sha256: String,
}
#[derive(Clone, Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Upload {
    pub env: Environment,
    pub scope_digest: String,
    pub base_revision: Option<String>,
    pub inventory: Vec<Entry>,
    pub deleted: Vec<InventoryKey>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Prepared {
    pub upload_id: String,
    pub missing: Vec<usize>,
}
#[derive(Debug, Deserialize, Serialize)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Publication {
    Published {
        revision_id: String,
        previous_head: Option<String>,
    },
    Unchanged {
        revision_id: Option<String>,
    },
    Conflict {
        revision_id: String,
        previous_head: String,
    },
}

pub struct DeviceStore<'a> {
    api: &'a ApiClient,
}
impl ApiClient {
    pub fn user_data(&self, server: Uuid, user: Uuid) -> Result<DeviceStore<'_>, ApiError> {
        let caps = self.capabilities()?;
        if !caps
            .unknown
            .get("userDataVersions")
            .and_then(Value::as_array)
            .is_some_and(|v| v.iter().any(|n| n.as_u64() == Some(2)))
        {
            return Err(ApiError::Incompatible(
                "Server does not advertise UserDataManifestV2".into(),
            ));
        }
        let me = self.verify_identity(server)?;
        if me.user_id.parse() != Ok(user) || !matches!(me.session, Session::Device { .. }) {
            return Err(ApiError::Authorization(None));
        }
        if caps
            .unknown
            .get("userDataPolicyVersion")
            .and_then(Value::as_u64)
            != Some(1)
        {
            return Err(ApiError::Incompatible(
                "Cloud Saves account policy unavailable".into(),
            ));
        }
        Ok(DeviceStore { api: self })
    }
}

#[derive(Debug, Clone)]
pub struct Stream<'a> {
    pub app: &'a str,
    pub group: &'a str,
    pub format: &'a str,
}
impl Stream<'_> {
    fn segments<'a>(&'a self, suffix: &[&'a str]) -> Vec<&'a str> {
        let mut route = vec![
            "me",
            "user-data",
            "apps",
            self.app,
            "groups",
            self.group,
            "formats",
            self.format,
        ];
        route.extend_from_slice(suffix);
        route
    }
}

impl DeviceStore<'_> {
    fn request(&self, method: &str, route: &[&str]) -> Result<ureq::Request, ApiError> {
        let token = self
            .api
            .token
            .as_ref()
            .ok_or(ApiError::Authentication(None))?;
        let url = self.api.url(route, None, None)?;
        Ok(self
            .api
            .agent
            .request(method, url.as_str())
            .set("Authorization", &format!("Bearer {token}")))
    }

    pub fn overview(&self) -> Result<Value, ApiError> {
        self.api.get_json(&["me", "user-data"], None, None)
    }

    pub fn declaration(&self, app: &str, env: &Environment) -> Result<Value, ApiError> {
        let mut url = self
            .api
            .url(&["me", "user-data", "apps", app, "declaration"], None, None)?;
        url.query_pairs_mut()
            .append_pair("releaseId", &env.release_id)
            .append_pair("targetPlatform", &env.target_platform)
            .append_pair("hostPlatform", &env.host_platform)
            .append_pair("runtime", &env.runtime);
        self.api.read_url(&url).map(|(v, _)| v)
    }

    pub fn app_policy(&self, app: &str, enabled: bool) -> Result<(), ApiError> {
        no_content(
            self.request("PUT", &["me", "user-data", "apps", app, "policy"])?
                .set("Content-Type", "application/json")
                .send_string(&json!({"enabled":enabled}).to_string()),
        )
    }
    pub fn grant(
        &self,
        app: &str,
        group: &str,
        binding: &str,
        env: &Environment,
        digest: &str,
        enabled: bool,
    ) -> Result<(), ApiError> {
        let req = self.request(
            "PUT",
            &[
                "me",
                "user-data",
                "apps",
                app,
                "groups",
                group,
                "preferences",
                binding,
            ],
        )?;
        no_content(
            req.set("Content-Type", "application/json").send_string(
                &json!({"env":env,"scopeDigest":digest,"enabled":enabled}).to_string(),
            ),
        )
    }
    pub fn head(&self, stream: &Stream<'_>) -> Result<Value, ApiError> {
        self.api.get_json(&stream.segments(&["head"]), None, None)
    }
    pub fn history(&self, stream: &Stream<'_>) -> Result<Value, ApiError> {
        self.api
            .get_json(&stream.segments(&["revisions"]), None, None)
    }
    pub fn revision(&self, stream: &Stream<'_>, rev: &str) -> Result<Value, ApiError> {
        self.api
            .get_json(&stream.segments(&["revisions", rev]), None, None)
    }
    pub fn prepare(
        &self,
        stream: &Stream<'_>,
        key: Uuid,
        body: &Upload,
    ) -> Result<Prepared, ApiError> {
        if !body.inventory.windows(2).all(|w| w[0].name < w[1].name)
            || !body.deleted.windows(2).all(|w| w[0] < w[1])
        {
            return Err(ApiError::Config(
                "Inventory and tombstones must be unique and sorted".into(),
            ));
        }
        let bytes =
            serde_json::to_vec(body).map_err(|_| ApiError::Config("Invalid inventory".into()))?;
        let req = self
            .request("POST", &stream.segments(&["uploads"]))?
            .set("Content-Type", "application/json")
            .set("Idempotency-Key", &key.to_string());
        let (result, _) =
            ApiClient::json_response::<Prepared>(req.send_bytes(&bytes), MAX_JSON_BYTES)?;
        if result.missing.iter().any(|i| *i >= body.inventory.len()) {
            return Err(ApiError::Protocol("Invalid missing entry index".into()));
        }
        Ok(result)
    }
    pub fn send_entry(
        &self,
        stream: &Stream<'_>,
        id: &str,
        index: usize,
        entry: &Entry,
        bytes: &[u8],
    ) -> Result<(), ApiError> {
        verify_bytes(entry, bytes)?;
        let req = self.request(
            "PUT",
            &stream.segments(&["uploads", id, "entries", &index.to_string()]),
        )?;
        no_content(
            req.set("Content-Type", "application/octet-stream")
                .send_bytes(bytes),
        )
    }
    pub fn commit(&self, stream: &Stream<'_>, id: &str) -> Result<Publication, ApiError> {
        let req = self.request("POST", &stream.segments(&["uploads", id, "commit"]))?;
        match req.call() {
            Err(ureq::Error::Status(409, r)) if r.content_type() == "application/json" => {
                match serde_json::from_slice(&read_bounded(r, 65536)?) {
                    Ok(p @ Publication::Conflict { .. }) => Ok(p),
                    _ => Err(ApiError::Protocol("Invalid conflict publication".into())),
                }
            }
            result => ApiClient::json_response(result, 65536).map(|(v, _)| v),
        }
    }
    pub fn content(
        &self,
        stream: &Stream<'_>,
        rev: &str,
        index: usize,
        entry: &Entry,
    ) -> Result<Vec<u8>, ApiError> {
        if entry.size > 8 * 1024 * 1024 {
            return Err(ApiError::Protocol("Cloud entry exceeds 8 MiB".into()));
        }
        let req = self.request(
            "GET",
            &stream.segments(&["revisions", rev, "entries", &index.to_string(), "content"]),
        )?;
        let r = match req.call() {
            Ok(r) if r.status() == 200 && r.content_type() == "application/octet-stream" => r,
            other => return Err(response_error(other)),
        };
        let bytes = read_bounded(r, entry.size)?;
        verify_bytes(entry, &bytes)?;
        Ok(bytes)
    }
    pub fn decide(
        &self,
        stream: &Stream<'_>,
        key: Uuid,
        head: &str,
        source: &str,
        action: &str,
    ) -> Result<Value, ApiError> {
        if !matches!(action, "keepHead" | "useAlternative" | "restore") {
            return Err(ApiError::Config("Unknown revision decision".into()));
        }
        let req = self
            .request("POST", &stream.segments(&["decisions"]))?
            .set("Content-Type", "application/json")
            .set("Idempotency-Key", &key.to_string());
        ApiClient::json_response(
            req.send_string(
                &json!({"expectedHead":head,"sourceRevision":source,"action":action}).to_string(),
            ),
            65536,
        )
        .map(|(v, _)| v)
    }
}
fn verify_bytes(entry: &Entry, bytes: &[u8]) -> Result<(), ApiError> {
    if bytes.len() > 8 * 1024 * 1024
        || entry.size != bytes.len() as u64
        || format!("{:x}", Sha256::digest(bytes)) != entry.sha256
    {
        return Err(ApiError::Protocol(
            "Cloud content size or digest mismatch".into(),
        ));
    }
    Ok(())
}
fn response_error(result: Result<ureq::Response, ureq::Error>) -> ApiError {
    ApiClient::json_response::<Value>(result, 65536)
        .err()
        .unwrap_or_else(|| ApiError::Protocol("Unexpected response".into()))
}
fn no_content(result: Result<ureq::Response, ureq::Error>) -> Result<(), ApiError> {
    match result {
        Ok(r) if r.status() == 204 => Ok(()),
        other => Err(response_error(other)),
    }
}

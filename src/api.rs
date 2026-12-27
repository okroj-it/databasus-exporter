//! Minimal client for the parts of the Databasus REST API the exporter reads.
//!
//! Databasus has no API keys, so the client signs in with a user's email and
//! password (`POST /api/v1/sessions`). Since v3.86 the session comes back as an
//! HttpOnly `databasus_session` cookie (older servers returned a bearer token in
//! the body; both are handled). When a request comes back 401 (the session
//! expired, or the password was changed) it signs in again once and retries.

use std::time::Duration;

use serde::Deserialize;
use serde::de::DeserializeOwned;

#[derive(Debug)]
pub enum Error {
    Http(ureq::Error),
    Json(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Http(e) => write!(f, "{e}"),
            Error::Json(e) => write!(f, "unexpected response: {e}"),
        }
    }
}

impl From<ureq::Error> for Error {
    fn from(e: ureq::Error) -> Self {
        Error::Http(e)
    }
}

#[derive(Debug, Deserialize)]
pub struct Workspace {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Deserialize)]
pub struct DatabaseSettings {
    #[serde(rename = "type")]
    pub kind: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Database {
    pub id: String,
    pub name: String,
    pub settings: DatabaseSettings,
    pub health_status: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Backup {
    pub status: String,
    pub verification_status: Option<String>,
    pub size_mb: Option<f64>,
    pub raw_database_size_mb: Option<f64>,
    pub duration_ms: Option<f64>,
    pub created_at: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PhysicalBackupRow {
    #[serde(rename = "type")]
    row_type: Option<String>,
    status: String,
    size_mb: Option<f64>,
    created_at: String,
    completed_at: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupConfig {
    pub is_backups_enabled: bool,
    pub completed_backup_count: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page<T> {
    items: Vec<T>,
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
struct SignIn {
    outcome: String,
    token: Option<String>,
}

const SESSION_COOKIE: &str = "databasus_session";

/// Value of the session cookie in one `Set-Cookie` header, if it is that cookie.
fn session_cookie(set_cookie: &str) -> Option<&str> {
    let pair = set_cookie.split(';').next()?.trim();
    let (name, value) = pair.split_once('=')?;
    (name.trim() == SESSION_COOKIE && !value.is_empty()).then_some(value)
}

/// How requests prove the session: header name and value.
type Auth = (&'static str, String);

pub struct Client {
    base: String,
    email: String,
    password: String,
    agent: ureq::Agent,
    auth: Option<Auth>,
}

impl Client {
    /// `base` is the Databasus URL without the /api/v1 suffix.
    pub fn new(base: &str, email: String, password: String) -> Self {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(15)))
            .build()
            .into();
        Client {
            base: format!("{}/api/v1", base.trim_end_matches('/')),
            email,
            password,
            agent,
            auth: None,
        }
    }

    fn sign_in(&mut self) -> Result<(), Error> {
        let body = serde_json::json!({ "email": self.email, "password": self.password });
        let mut resp = self
            .agent
            .post(format!("{}/sessions", self.base))
            .send_json(&body)?;
        let cookie = resp
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find_map(session_cookie)
            .map(str::to_owned);
        let s: SignIn = resp
            .body_mut()
            .read_json()
            .map_err(|e| Error::Json(e.to_string()))?;
        if s.outcome != "COMPLETED" {
            return Err(Error::Json(format!(
                "sign-in requires additional step: {}",
                s.outcome
            )));
        }
        let auth = match (cookie, s.token.filter(|t| !t.is_empty())) {
            (Some(c), _) => ("Cookie", format!("{SESSION_COOKIE}={c}")),
            (None, Some(t)) => ("Authorization", format!("Bearer {t}")),
            (None, None) => {
                return Err(Error::Json(
                    "sign-in completed without session cookie or token".into(),
                ));
            }
        };
        self.auth = Some(auth);
        Ok(())
    }

    fn get<T: DeserializeOwned>(&mut self, path: &str) -> Result<T, Error> {
        if self.auth.is_none() {
            self.sign_in()?;
        }
        match self.try_get(path) {
            Err(Error::Http(ureq::Error::StatusCode(401))) => {
                self.sign_in()?;
                self.try_get(path)
            }
            other => other,
        }
    }

    fn try_get<T: DeserializeOwned>(&self, path: &str) -> Result<T, Error> {
        let mut req = self.agent.get(format!("{}{path}", self.base));
        if let Some((name, value)) = &self.auth {
            req = req.header(*name, value);
        }
        let mut resp = req.call()?;
        resp.body_mut()
            .read_json()
            .map_err(|e| Error::Json(format!("{path}: {e}")))
    }

    fn get_all_pages<T: DeserializeOwned>(&mut self, base_path: &str) -> Result<Vec<T>, Error> {
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        let sep = if base_path.contains('?') { '&' } else { '?' };
        loop {
            let path = match &cursor {
                Some(c) => format!("{base_path}{sep}after={c}"),
                None => base_path.to_string(),
            };
            let page: Page<T> = self.get(&path)?;
            all.extend(page.items);
            match page.next_cursor {
                Some(next) if !next.is_empty() && cursor.as_deref() != Some(next.as_str()) => {
                    cursor = Some(next);
                }
                _ => break,
            }
        }
        Ok(all)
    }

    pub fn workspaces(&mut self) -> Result<Vec<Workspace>, Error> {
        self.get_all_pages("/workspaces")
    }

    pub fn databases(&mut self, workspace_id: &str) -> Result<Vec<Database>, Error> {
        self.get_all_pages(&format!("/databases?workspaceId={workspace_id}"))
    }

    /// Newest first.
    pub fn backups(&mut self, database_id: &str, kind: &str, limit: u32) -> Result<Vec<Backup>, Error> {
        if kind == "POSTGRES_PHYSICAL" {
            let page: Page<PhysicalBackupRow> =
                self.get(&format!("/physical-backups?databaseId={database_id}&limit={limit}"))?;
            let items = page
                .items
                .into_iter()
                .filter(|r| r.row_type.as_deref() != Some("WAL_RANGE"))
                .map(|r| {
                    let duration_ms = r.completed_at.as_deref().and_then(|done| {
                        let start = r.created_at.parse::<jiff::Timestamp>().ok()?;
                        let end = done.parse::<jiff::Timestamp>().ok()?;
                        let diff = end.as_millisecond() - start.as_millisecond();
                        (diff >= 0).then_some(diff as f64)
                    });
                    Backup {
                        status: r.status,
                        verification_status: None,
                        size_mb: r.size_mb,
                        raw_database_size_mb: None,
                        duration_ms,
                        created_at: r.created_at,
                    }
                })
                .collect();
            return Ok(items);
        }
        let page: Page<Backup> =
            self.get(&format!("/logical-backups?databaseId={database_id}&limit={limit}"))?;
        Ok(page.items)
    }

    pub fn backup_config(&mut self, database_id: &str) -> Result<BackupConfig, Error> {
        self.get(&format!("/backup-configs/{database_id}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_session_cookie() {
        assert_eq!(
            session_cookie(
                "databasus_session=abc123; Path=/api; Max-Age=34560000; HttpOnly; SameSite=Strict"
            ),
            Some("abc123")
        );
        assert_eq!(session_cookie("other=x; Path=/"), None);
        assert_eq!(session_cookie("databasus_session=; Path=/api"), None);
        let v386: SignIn =
            serde_json::from_str(r#"{"outcome":"COMPLETED","userId":"u1"}"#).unwrap();
        assert!(v386.token.is_none());
    }

    #[test]
    fn parses_v376_sign_in_and_pages() {
        let sign_in: SignIn = serde_json::from_str(
            r#"{"outcome":"COMPLETED","userId":"u1","email":"e@x","token":"tok123"}"#,
        )
        .unwrap();
        assert_eq!(sign_in.outcome, "COMPLETED");
        assert_eq!(sign_in.token.as_deref(), Some("tok123"));

        let ws: Page<Workspace> =
            serde_json::from_str(r#"{"items":[{"id":"w1","name":"Homelab"}]}"#).unwrap();
        assert_eq!(ws.items.len(), 1);
        assert!(ws.next_cursor.is_none());

        let dbs: Page<Database> = serde_json::from_str(
            r#"{"items":[{"id":"d1","workspaceId":"w1","name":"grafana","settings":{"type":"POSTGRES_LOGICAL"},"healthStatus":"AVAILABLE"}]}"#,
        )
        .unwrap();
        assert_eq!(dbs.items[0].settings.kind, "POSTGRES_LOGICAL");
        assert_eq!(dbs.items[0].health_status.as_deref(), Some("AVAILABLE"));

        let backups: Page<Backup> = serde_json::from_str(
            r#"{"totalUsageMb":12.5,"items":[{"id":"b1","status":"COMPLETED","verificationStatus":"VERIFIED_SUCCESSFUL","sizeMb":1.5,"rawDatabaseSizeMb":10.0,"durationMs":4200,"createdAt":"2026-12-04T01:00:00Z"}]}"#,
        )
        .unwrap();
        assert_eq!(backups.items[0].size_mb, Some(1.5));
        assert_eq!(backups.items[0].duration_ms, Some(4200.0));
        assert_eq!(
            backups.items[0].verification_status.as_deref(),
            Some("VERIFIED_SUCCESSFUL")
        );

        let cfg: BackupConfig = serde_json::from_str(
            r#"{"databaseId":"d1","isBackupsEnabled":true,"completedBackupCount":14}"#,
        )
        .unwrap();
        assert!(cfg.is_backups_enabled);
        assert_eq!(cfg.completed_backup_count, Some(14));
    }
}

use crate::error::BarqMemoryError;
use chrono::{DateTime, Utc};
use hikmah_kernel::secrets::contains_secret;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersistedWorkflowStep {
    pub stage: String,
    pub label: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersistedTaskSession {
    pub session_id: String,
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_goal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_checkpoint_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_checkpoint_sha256: Option<String>,
    #[serde(default)]
    pub workflow_steps: Vec<PersistedWorkflowStep>,
    pub updated_at: String,
}

impl PersistedTaskSession {
    pub fn new(session_id: impl Into<String>, mode: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            mode: mode.into(),
            active_goal: None,
            plan_summary: None,
            last_checkpoint_id: None,
            last_checkpoint_sha256: None,
            workflow_steps: Vec::new(),
            updated_at: DateTime::<Utc>::from(SystemTime::now()).to_rfc3339(),
        }
    }

    pub fn contains_credentials(&self) -> bool {
        if contains_secret(&self.session_id)
            || contains_secret(&self.mode)
            || contains_secret(&self.updated_at)
            || self.active_goal.as_deref().is_some_and(contains_secret)
            || self.plan_summary.as_deref().is_some_and(contains_secret)
            || self
                .last_checkpoint_id
                .as_deref()
                .is_some_and(contains_secret)
            || self
                .last_checkpoint_sha256
                .as_deref()
                .is_some_and(contains_secret)
        {
            return true;
        }
        self.workflow_steps.iter().any(|step| {
            contains_secret(&step.stage)
                || contains_secret(&step.label)
                || contains_secret(&step.status)
                || step.detail.as_deref().is_some_and(contains_secret)
        })
    }
}

#[derive(Debug, Clone)]
pub struct SessionSnapshotStore {
    path: PathBuf,
}

impl SessionSnapshotStore {
    pub fn for_repo(repo_root: impl AsRef<Path>) -> Self {
        Self {
            path: repo_root.as_ref().join(".barq").join("session-state.json"),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> Result<Option<PersistedTaskSession>, BarqMemoryError> {
        if !self.path.is_file() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&self.path)?;
        let snapshot: PersistedTaskSession = serde_json::from_str(&raw)?;
        Ok(Some(snapshot))
    }

    pub fn save(&self, snapshot: &PersistedTaskSession) -> Result<(), BarqMemoryError> {
        if snapshot.contains_credentials() {
            return Err(BarqMemoryError::CredentialRejected {
                location: self.path.display().to_string(),
            });
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let encoded = serde_json::to_string_pretty(snapshot)?;
        let tmp_path = self.path.with_extension("json.tmp");
        {
            let mut file = fs::File::create(&tmp_path)?;
            file.write_all(encoded.as_bytes())?;
            file.sync_all()?;
        }
        fs::rename(&tmp_path, &self.path)?;
        Ok(())
    }

    pub fn clear(&self) -> Result<(), BarqMemoryError> {
        if self.path.exists() {
            fs::remove_file(&self.path)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn session_snapshot_roundtrips_and_rejects_credentials() {
        let temp = TempDir::new().expect("temp dir");
        let store = SessionSnapshotStore::for_repo(temp.path());
        assert!(store.load().expect("empty load").is_none());

        let mut session = PersistedTaskSession::new("sess-1", "plan");
        session.active_goal = Some("Finish P0 audit".to_string());
        session.plan_summary = Some("Wire checkpoints and cost estimate".to_string());
        session.last_checkpoint_id = Some("cp-1".to_string());
        session.last_checkpoint_sha256 = Some("deadbeef".to_string());
        session.workflow_steps.push(PersistedWorkflowStep {
            stage: "task".to_string(),
            label: "Dispatched".to_string(),
            status: "ok".to_string(),
            detail: Some("mode=plan".to_string()),
        });
        store.save(&session).expect("save succeeds");

        let reopened = SessionSnapshotStore::for_repo(temp.path());
        let loaded = reopened
            .load()
            .expect("load succeeds")
            .expect("snapshot exists");
        assert_eq!(loaded, session);

        let mut secret_session = PersistedTaskSession::new("sess-2", "auto");
        secret_session.active_goal =
            Some("use token sk-1234567890abcdefghijklmnop123456".to_string());
        assert!(matches!(
            store.save(&secret_session),
            Err(BarqMemoryError::CredentialRejected { .. })
        ));

        store.clear().expect("clear succeeds");
        assert!(store.load().expect("load after clear").is_none());
    }
}

//! Portal 会话管理器（§22.6 D5）。
//!
//! daemon 持有 portal 会话（ScreenCast/RemoteDesktop/Clipboard 等），
//! 持久化 restore_token 到 `~/.local/state/agent-shell/sessions.json`。
//! daemon 重启时静默恢复，失败标记 invalid。

use std::collections::HashMap;
use std::path::PathBuf;

use agent_shell_rpc::SessionEntry;
use serde::{Deserialize, Serialize};

/// sessions.json 格式。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionsFile {
    pub version: u32,
    pub sessions: HashMap<String, PersistedSession>,
}

impl Default for SessionsFile {
    fn default() -> Self {
        Self {
            version: 1,
            sessions: HashMap::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PersistedSession {
    pub kind: String,
    pub restore_token: String,
    pub created_at: String,
    pub persist_mode: u32,
}

/// Portal 会话管理器——daemon 持有，持久化 restore_token。
pub struct PortalSessionManager {
    sessions: std::sync::Mutex<SessionsFile>,
    state_dir: PathBuf,
}

#[allow(dead_code)]
impl PortalSessionManager {
    pub fn new(state_dir: PathBuf) -> Self {
        let mgr = Self {
            sessions: std::sync::Mutex::new(SessionsFile::default()),
            state_dir,
        };
        mgr.ensure_dir();
        mgr.load();
        mgr
    }

    fn ensure_dir(&self) {
        let _ = std::fs::create_dir_all(&self.state_dir);
    }

    fn sessions_path(&self) -> PathBuf {
        self.state_dir.join("sessions.json")
    }

    pub fn load(&self) {
        let path = self.sessions_path();
        if let Ok(content) = std::fs::read_to_string(&path) {
            if let Ok(file) = serde_json::from_str::<SessionsFile>(&content) {
                tracing::debug!(sessions = file.sessions.len(), "loaded sessions.json");
                *self.sessions.lock().unwrap() = file;
            }
        }
    }

    pub fn save(&self) -> Result<(), String> {
        // 审查项 #9：原子写入——先写 .tmp 再 rename，避免崩溃产生半截文件。
        let path = self.sessions_path();
        let tmp = path.with_extension("json.tmp");
        let sf = self.sessions.lock().unwrap();
        let json = serde_json::to_string_pretty(&*sf).map_err(|e| format!("serialize: {e}"))?;
        std::fs::write(&tmp, json + "\n").map_err(|e| format!("write tmp: {e}"))?;
        std::fs::rename(&tmp, &path).map_err(|e| format!("rename: {e}"))?;
        Ok(())
    }

    pub fn set_token(&self, kind: &str, token: String, persist_mode: u32) -> Result<(), String> {
        let mut sf = self.sessions.lock().unwrap();
        sf.sessions.insert(
            kind.to_string(),
            PersistedSession {
                kind: kind.to_string(),
                restore_token: token,
                created_at: now_iso(),
                persist_mode,
            },
        );
        drop(sf);
        self.save()
    }

    pub fn get_token(&self, kind: &str) -> Option<String> {
        self.sessions
            .lock()
            .unwrap()
            .sessions
            .get(kind)
            .map(|s| s.restore_token.clone())
    }

    pub fn remove_token(&self, kind: &str) -> Result<(), String> {
        self.sessions.lock().unwrap().sessions.remove(kind);
        self.save()
    }

    pub fn list_sessions(&self) -> Vec<SessionEntry> {
        self.sessions
            .lock()
            .unwrap()
            .sessions
            .values()
            .map(|s| SessionEntry {
                kind: s.kind.clone(),
                restore_token: s.restore_token.clone(),
                created_at: s.created_at.clone(),
                persist_mode: s.persist_mode,
            })
            .collect()
    }
}

/// ScreenCast restore_token 持久化桥接——供 `CaptureDispatcher` 注入。
///
/// session kind 固定为 `"screencast"`（设计文档 §22.7）；persist_mode=2
/// （persist_until_revoked）。
impl agent_shell_capture::TokenStore for PortalSessionManager {
    fn get_restore_token(&self) -> Option<String> {
        self.get_token(SCREENCAST_SESSION_KIND)
    }

    fn save_restore_token(&self, token: Option<String>) {
        match token {
            Some(t) => {
                if let Err(e) = self.set_token(SCREENCAST_SESSION_KIND, t, 2) {
                    tracing::warn!("failed to persist screencast restore_token: {e}");
                }
            }
            None => {
                if let Err(e) = self.remove_token(SCREENCAST_SESSION_KIND) {
                    tracing::warn!("failed to remove screencast restore_token: {e}");
                }
            }
        }
    }
}

/// ScreenCast 会话在 sessions.json 中的 kind 键。
const SCREENCAST_SESSION_KIND: &str = "screencast";

fn now_iso() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    agent_shell_core::time::format_epoch_secs(secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portal_session_token_set_then_get_returns_stored_token() {
        let tmp = std::env::temp_dir().join(format!("as-test-{}", std::process::id()));
        let mgr = PortalSessionManager::new(tmp.clone());
        mgr.set_token("screencast", "token123".into(), 3).unwrap();
        assert_eq!(mgr.get_token("screencast").as_deref(), Some("token123"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn portal_session_token_persists_across_manager_instances() {
        let tmp = std::env::temp_dir().join(format!("as-test-reload-{}", std::process::id()));
        let mgr = PortalSessionManager::new(tmp.clone());
        mgr.set_token("remotedesktop", "tok".into(), 3).unwrap();
        let mgr2 = PortalSessionManager::new(tmp.clone());
        assert_eq!(mgr2.get_token("remotedesktop").as_deref(), Some("tok"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn portal_session_token_remove_clears_the_token() {
        let tmp = std::env::temp_dir().join(format!("as-test-rm-{}", std::process::id()));
        let mgr = PortalSessionManager::new(tmp.clone());
        mgr.set_token("clipboard", "c".into(), 3).unwrap();
        assert!(mgr.get_token("clipboard").is_some());
        mgr.remove_token("clipboard").unwrap();
        assert!(mgr.get_token("clipboard").is_none());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn portal_session_list_returns_every_stored_kind() {
        let tmp = std::env::temp_dir().join(format!("as-test-ls-{}", std::process::id()));
        let mgr = PortalSessionManager::new(tmp.clone());
        mgr.set_token("screencast", "t1".into(), 3).unwrap();
        mgr.set_token("clipboard", "t2".into(), 3).unwrap();
        assert_eq!(mgr.list_sessions().len(), 2);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn session_timestamp_is_real_utc_iso_8601() {
        // 审查项 #5：now_iso 必须产生真实时间戳（年份 >= 2026）。
        let iso = now_iso();
        let year: i64 = iso[..4].parse().expect("year prefix");
        assert!(year >= 2026, "expected year >= 2026, got {iso}");
        // 格式校验：YYYY-MM-DDTHH:MM:SSZ
        assert!(iso.ends_with('Z'));
        assert_eq!(iso.len(), 20);
    }

    #[test]
    fn token_store_failure_is_logged_not_panicking() {
        // 状态目录是普通文件：save 必然失败，TokenStore 包装只记日志。
        let dir = tempfile::tempdir().expect("tempdir");
        let state = dir.path().join("state-file");
        std::fs::write(&state, "not a directory").expect("write file");
        let mgr = PortalSessionManager::new(state);
        let store: &dyn agent_shell_capture::TokenStore = &mgr;
        // 持久化失败只记日志（TokenStore 无返回通道）；内存态仍按 set 更新。
        store.save_restore_token(Some("token".into()));
        store.save_restore_token(None);
        assert!(mgr.set_token("screencast", "x".into(), 2).is_err());
        assert_eq!(mgr.get_token(SCREENCAST_SESSION_KIND).as_deref(), Some("x"));
    }

    #[test]
    fn load_reads_back_sessions_from_disk() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mgr = PortalSessionManager::new(dir.path().to_path_buf());
        mgr.set_token("screencast", "persisted".into(), 2)
            .expect("persist token");
        let reloaded = PortalSessionManager::new(dir.path().to_path_buf());
        assert_eq!(
            reloaded.get_token("screencast").as_deref(),
            Some("persisted")
        );
        let sessions = reloaded.list_sessions();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].persist_mode, 2);
    }

    #[test]
    fn load_ignores_corrupt_sessions_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("sessions.json"), "{not json").expect("write corrupt file");
        let mgr = PortalSessionManager::new(dir.path().to_path_buf());

        assert!(
            mgr.list_sessions().is_empty(),
            "损坏的 sessions.json 不得阻止启动"
        );
        assert_eq!(mgr.get_token("screencast"), None);
    }

    #[test]
    fn token_store_reads_back_only_the_screencast_token() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mgr = PortalSessionManager::new(dir.path().to_path_buf());
        let store: &dyn agent_shell_capture::TokenStore = &mgr;

        assert_eq!(store.get_restore_token(), None, "初始没有 restore_token");
        store.save_restore_token(Some("sc-token".into()));
        assert_eq!(store.get_restore_token().as_deref(), Some("sc-token"));

        mgr.set_token("remotedesktop", "rd-token".into(), 2)
            .expect("persist other kind");
        assert_eq!(
            store.get_restore_token().as_deref(),
            Some("sc-token"),
            "其他会话种类不得串到 ScreenCast"
        );

        let raw = std::fs::read_to_string(dir.path().join("sessions.json")).expect("read sessions");
        let file: SessionsFile = serde_json::from_str(&raw).expect("parse sessions.json");
        assert_eq!(file.sessions["screencast"].restore_token, "sc-token");
        assert_eq!(file.sessions["screencast"].persist_mode, 2);
    }

    #[test]
    fn token_store_clear_removes_the_screencast_session() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mgr = PortalSessionManager::new(dir.path().to_path_buf());
        let store: &dyn agent_shell_capture::TokenStore = &mgr;

        store.save_restore_token(Some("tok".into()));
        store.save_restore_token(None);

        assert_eq!(store.get_restore_token(), None, "清除后不得再读到 token");
        assert!(mgr.list_sessions().is_empty(), "不得残留会话条目");
    }

    #[test]
    fn token_store_clear_failure_still_clears_memory_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = dir.path().join("state-file");
        std::fs::write(&state, "not a directory").expect("write file");
        let mgr = PortalSessionManager::new(state);
        let store: &dyn agent_shell_capture::TokenStore = &mgr;

        store.save_restore_token(Some("tok".into()));
        assert_eq!(store.get_restore_token().as_deref(), Some("tok"));
        store.save_restore_token(None);

        assert_eq!(
            store.get_restore_token(),
            None,
            "持久化失败也必须清除内存态，避免继续使用失效 token"
        );
    }
}

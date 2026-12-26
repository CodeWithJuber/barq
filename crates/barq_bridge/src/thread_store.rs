//! What a thread needs to come back after the daemon restarts: its messages, the model picked for
//! it and what it has cost. One append-only JSONL file per thread, kept in the person's data
//! directory and not in the repo, so a chat cannot be committed by accident.
//!
//! Only ids made by `new_session_id` are stored. Older daemons numbered their threads from 1 on
//! every start, so one old id can name threads in several projects and must not share a file.
//! The same check keeps an id that arrives over the wire from choosing a path.
//!
//! shortcut: messages only, no tool cards or steps, and nothing is pruned until the thread is
//! deleted; store the tool updates too when the history export lands.

use std::fs::{self, OpenOptions};
use std::io::{self, BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};

use barq_memory::contains_secret;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::contract_gates;

const THREADS_DIR: &str = "mizan-threads";
const ID_PREFIX: &str = "barq-session-";
const SECRET_NOTICE: &str = "[Not saved: this message looked like it contained a secret.]";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Author {
    User,
    Agent,
}

/// The parts of a thread that are not messages. The last one written wins.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ThreadState {
    /// `None` is the server's default model, which can be a deliberate pick.
    pub model: Option<String>,
    pub cost_usd: f64,
    pub cost_estimated: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Line {
    Thread { cwd: PathBuf },
    Message { author: Author, text: String },
    State(ThreadState),
}

#[derive(Debug, Default, PartialEq)]
pub struct SavedThread {
    pub cwd: PathBuf,
    pub messages: Vec<(Author, String)>,
    pub state: Option<ThreadState>,
}

pub struct ThreadSummary {
    pub session_id: String,
    pub cwd: PathBuf,
    pub first_message: Option<String>,
    pub updated_at: Option<String>,
}

pub fn new_session_id() -> String {
    format!("{ID_PREFIX}{}", Uuid::new_v4())
}

#[derive(Debug, Clone)]
pub struct ThreadStore {
    dir: PathBuf,
}

impl ThreadStore {
    pub fn in_data_dir(data_dir: &Path) -> Self {
        Self {
            dir: data_dir.join(THREADS_DIR),
        }
    }

    /// Where threads live for a real run. Unit tests get `None` so that none can write into the
    /// owner's history; they pass a temp directory explicitly.
    pub fn default_location() -> Option<Self> {
        if cfg!(test) {
            return None;
        }
        match contract_gates::data_dir() {
            Ok(dir) => Some(Self::in_data_dir(&dir)),
            Err(error) => {
                tracing::warn!(%error, "no data directory: threads will not survive a restart");
                None
            }
        }
    }

    fn path(&self, session_id: &str) -> Option<PathBuf> {
        // Rebuilt from the parsed id, so the file name never holds text from the wire.
        let id = Uuid::try_parse(session_id.strip_prefix(ID_PREFIX)?).ok()?;
        Some(self.dir.join(format!("{ID_PREFIX}{id}.jsonl")))
    }

    /// Adds one message, and starts the file when it is the thread's first. An id this store does
    /// not own is skipped.
    pub fn append_message(
        &self,
        session_id: &str,
        cwd: &Path,
        author: Author,
        text: &str,
    ) -> io::Result<()> {
        let Some(path) = self.path(session_id) else {
            return Ok(());
        };
        // In JSON-escaped output the `n` of a literal `\n` runs into a key that starts the next
        // line, and the scanner then sees no word boundary before it.
        let unescaped = text
            .replace(r"\n", "\n")
            .replace(r"\r", "\r")
            .replace(r"\t", "\t");
        let text = if contains_secret(text) || contains_secret(&unescaped) {
            SECRET_NOTICE
        } else {
            text
        };
        let message = Line::Message {
            author,
            text: text.to_string(),
        };
        if path.is_file() {
            return append(&path, &[message]);
        }
        fs::create_dir_all(&self.dir)?;
        let header = Line::Thread {
            cwd: cwd.to_path_buf(),
        };
        append(&path, &[header, message])
    }

    /// Records the state of a thread that has messages. A thread nobody has written in yet gets no
    /// file: the panel opens an empty one each time it shows a new draft.
    pub fn save_state(&self, session_id: &str, state: &ThreadState) -> io::Result<()> {
        match self.path(session_id) {
            Some(path) if path.is_file() => append(&path, &[Line::State(state.clone())]),
            _ => Ok(()),
        }
    }

    /// `Ok(None)` when nothing was ever saved for this id. A torn line is skipped, not fatal.
    pub fn load(&self, session_id: &str) -> io::Result<Option<SavedThread>> {
        let Some(path) = self.path(session_id) else {
            return Ok(None);
        };
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut thread = SavedThread::default();
        for line in text.lines() {
            match serde_json::from_str::<Line>(line) {
                Ok(Line::Thread { cwd }) => thread.cwd = cwd,
                Ok(Line::Message { author, text }) => thread.messages.push((author, text)),
                Ok(Line::State(state)) => thread.state = Some(state),
                Err(error) => {
                    tracing::warn!(%error, session_id, "skipped a damaged line of a saved thread");
                }
            }
        }
        Ok(Some(thread))
    }

    pub fn delete(&self, session_id: &str) -> io::Result<()> {
        let Some(path) = self.path(session_id) else {
            return Ok(());
        };
        match fs::remove_file(path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    pub fn list(&self) -> Vec<ThreadSummary> {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter_map(|entry| self.summary(&entry.path()))
            .collect()
    }

    fn summary(&self, path: &Path) -> Option<ThreadSummary> {
        let session_id = path.file_stem()?.to_str()?.to_string();
        if self.path(&session_id)? != path {
            return None;
        }
        let file = fs::File::open(path).ok()?;
        let modified = file.metadata().and_then(|meta| meta.modified()).ok();
        let mut lines = BufReader::new(file)
            .lines()
            .map_while(Result::ok)
            .filter_map(|line| serde_json::from_str::<Line>(&line).ok());
        let Some(Line::Thread { cwd }) = lines.next() else {
            return None;
        };
        Some(ThreadSummary {
            session_id,
            cwd,
            first_message: lines.find_map(|line| match line {
                Line::Message { text, .. } => Some(text),
                _ => None,
            }),
            updated_at: modified
                .map(|time| chrono::DateTime::<chrono::Utc>::from(time).to_rfc3339()),
        })
    }
}

fn append(path: &Path, lines: &[Line]) -> io::Result<()> {
    let mut block = String::new();
    for line in lines {
        block.push_str(&serde_json::to_string(line).map_err(io::Error::other)?);
        block.push('\n');
    }
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)?.write_all(block.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn store() -> (TempDir, ThreadStore) {
        let data = TempDir::new().expect("data");
        let store = ThreadStore::in_data_dir(data.path());
        (data, store)
    }

    #[test]
    fn a_thread_comes_back_with_its_messages_in_order_and_its_latest_state() {
        let (_data, store) = store();
        let id = new_session_id();
        let cwd = Path::new("/work/shop");
        store
            .append_message(&id, cwd, Author::User, "hello\nthere")
            .expect("user");
        let mut state = ThreadState {
            model: Some("m-cheap".to_string()),
            ..Default::default()
        };
        store.save_state(&id, &state).expect("state");
        store
            .append_message(&id, cwd, Author::Agent, "hi")
            .expect("agent");
        state.cost_usd = 0.25;
        state.cost_estimated = true;
        store.save_state(&id, &state).expect("state");

        let thread = store.load(&id).expect("load").expect("saved");
        assert_eq!(
            thread,
            SavedThread {
                cwd: cwd.to_path_buf(),
                messages: vec![
                    (Author::User, "hello\nthere".to_string()),
                    (Author::Agent, "hi".to_string())
                ],
                state: Some(state),
            }
        );
    }

    #[test]
    fn an_id_from_an_older_daemon_or_one_shaped_like_a_path_is_never_stored() {
        let (data, store) = store();
        for id in [
            "barq-session-1",
            "barq-session-../../escape",
            "../escape",
            "",
        ] {
            store
                .append_message(id, Path::new("/work"), Author::User, "hello")
                .expect("skipped, not an error");
            assert_eq!(store.load(id).expect("load"), None, "{id}");
        }
        assert_eq!(
            fs::read_dir(data.path()).expect("data dir").count(),
            0,
            "nothing was written"
        );
    }

    #[test]
    fn a_message_that_looks_like_a_secret_never_reaches_the_disk() {
        let (data, store) = store();
        let id = new_session_id();
        // Built here so that no key-shaped text sits in the source.
        let secret = format!("sk-{}", "a1b2".repeat(9));
        let plain = format!("use {secret}");
        let escaped = format!(r#"{{"output":"ok\n{secret}"}}"#);
        for text in [plain, escaped] {
            store
                .append_message(&id, Path::new("/w"), Author::User, &text)
                .expect("append");
        }
        let thread = store.load(&id).expect("load").expect("saved");
        let notice = (Author::User, SECRET_NOTICE.to_string());
        assert_eq!(thread.messages, [notice.clone(), notice]);
        let file = store.path(&id).expect("path");
        assert!(file.starts_with(data.path()));
        assert!(!fs::read_to_string(file).expect("raw").contains(&secret));
    }

    #[test]
    fn a_torn_line_loses_that_line_and_not_the_thread() {
        let (_data, store) = store();
        let id = new_session_id();
        store
            .append_message(&id, Path::new("/w"), Author::User, "one")
            .expect("append");
        let path = store.path(&id).expect("path");
        let whole = fs::read_to_string(&path).expect("raw");
        fs::write(&path, format!("{whole}{{\"kind\":\"mess\n")).expect("tear");
        store
            .append_message(&id, Path::new("/w"), Author::Agent, "two")
            .expect("append");
        let thread = store.load(&id).expect("load").expect("saved");
        assert_eq!(thread.messages.len(), 2);
    }

    #[test]
    fn a_draft_nobody_wrote_in_leaves_no_file() {
        let (_data, store) = store();
        store
            .save_state(&new_session_id(), &ThreadState::default())
            .expect("skipped");
        assert!(store.list().is_empty());
    }

    #[test]
    fn deleting_a_thread_removes_only_that_thread_and_the_list_shows_what_is_left() {
        let (_data, store) = store();
        let (gone, kept) = (new_session_id(), new_session_id());
        for id in [&gone, &kept] {
            store
                .append_message(id, Path::new("/work/shop"), Author::User, "hello")
                .expect("append");
        }
        store.delete(&gone).expect("delete");
        store.delete(&gone).expect("a second delete is fine");
        assert_eq!(store.load(&gone).expect("load"), None);
        let list = store.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].session_id, kept);
        assert_eq!(list[0].cwd, Path::new("/work/shop"));
        assert_eq!(list[0].first_message.as_deref(), Some("hello"));
        assert!(list[0].updated_at.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn a_saved_thread_is_readable_only_by_its_owner() {
        use std::os::unix::fs::PermissionsExt as _;
        let (_data, store) = store();
        let id = new_session_id();
        store
            .append_message(&id, Path::new("/w"), Author::User, "hello")
            .expect("append");
        let mode = fs::metadata(store.path(&id).expect("path"))
            .expect("meta")
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0, "{mode:o}");
    }
}

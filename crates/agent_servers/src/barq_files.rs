//! What the app checks for Barq's daemon. Its file tools serve a model on a server, so the text of
//! a file leaves the machine. Other agents read the disk by themselves and are not affected.
//!
//! The daemon (`barq_bridge::client_tools`) uses the same three names.

use crate::BARQ_DAEMON_ID;
use agent_client_protocol::v1::schema as acp;
use gpui::{App, Entity};
use project::{AgentId, EntryKind, Project, ProjectPath, WorktreeSettings};
use settings::Settings as _;
use std::path::Path;
use util::path_list::PathList;

/// `_meta` of a session: its folder is open in the project. With no folder open the app sends the
/// home folder, and for a single open file the folder around it.
const FOLDER_OPEN: &str = "barq_folder_open";
/// `_meta` of a file request made for a model on a server.
const FOR_SERVER_MODEL: &str = "barq_for_server_model";
/// Error data written here. It names no path, so the daemon may pass it on to the server.
const REFUSAL: &str = "barq_refusal";

pub(crate) fn session_meta(
    agent_id: &AgentId,
    project: &Entity<Project>,
    work_dirs: &PathList,
    cx: &App,
) -> Option<acp::Meta> {
    if agent_id.0.as_ref() != BARQ_DAEMON_ID {
        return None;
    }
    let cwd = work_dirs.ordered_paths().next()?;
    let is_open = project.read(cx).visible_worktrees(cx).any(|worktree| {
        let worktree = worktree.read(cx);
        !worktree.is_single_file() && worktree.abs_path().as_ref() == cwd.as_path()
    });
    is_open.then(|| acp::Meta::from_iter([(FOLDER_OPEN.to_string(), true.into())]))
}

/// Refuses a request for a server's model that touches a file the person keeps private, or that
/// would save over changes they have not saved yet.
pub(crate) fn check_request(
    meta: Option<&acp::Meta>,
    project: &Entity<Project>,
    path: &Path,
    changes: bool,
    cx: &App,
) -> Result<(), agent_client_protocol::Error> {
    if !is_for_server_model(meta) {
        return Ok(());
    }
    let project = project.read(cx);
    let refusal = match project.project_path_for_absolute_path(path, cx) {
        None => "the file is not in an open folder",
        Some(path) => {
            let has_unsaved_changes = project
                .get_open_buffer(&path, cx)
                .is_some_and(|buffer| buffer.read(cx).is_dirty());
            // Its list of names would look empty.
            let is_unloaded = project.entry_for_path(&path, cx).is_some_and(|entry| {
                matches!(entry.kind, EntryKind::UnloadedDir | EntryKind::PendingDir)
            });
            if is_private(&path, cx) {
                "the project's settings keep this file private"
            } else if is_unloaded {
                "the editor has not loaded this folder, as with folders git ignores"
            } else if changes && has_unsaved_changes {
                "the file has unsaved changes in the editor; the person must save it first"
            } else {
                return Ok(());
            }
        }
    };
    Err(agent_client_protocol::Error::invalid_request().data(serde_json::json!({REFUSAL: refusal})))
}

/// The names in a folder of the project, for a server's model: what the project panel holds, without
/// what the person keeps private. `None` for anything else than such a request for a folder.
pub(crate) fn list_folder(
    meta: Option<&acp::Meta>,
    project: &Entity<Project>,
    path: &Path,
    cx: &App,
) -> Option<String> {
    if !is_for_server_model(meta) {
        return None;
    }
    let project = project.read(cx);
    let folder = project.project_path_for_absolute_path(path, cx)?;
    let worktree = project.worktree_for_id(folder.worktree_id, cx)?.read(cx);
    if !worktree.entry_for_path(&folder.path)?.is_dir() {
        return None;
    }
    let names = worktree.child_entries(&folder.path).filter_map(|entry| {
        let path = (folder.worktree_id, entry.path.clone()).into();
        if is_private(&path, cx) {
            return None;
        }
        let name = entry.path.file_name()?;
        Some(match entry.is_dir() {
            true => format!("{name}/"),
            false => name.to_string(),
        })
    });
    Some(names.collect::<Vec<_>>().join("\n"))
}

fn is_for_server_model(meta: Option<&acp::Meta>) -> bool {
    meta.and_then(|meta| meta.get(FOR_SERVER_MODEL)) == Some(&true.into())
}

/// By the `private_files` and `file_scan_exclusions` settings, the person's and the project's.
fn is_private(path: &ProjectPath, cx: &App) -> bool {
    let global = WorktreeSettings::get_global(cx);
    let local = WorktreeSettings::get(Some(path.into()), cx);
    [global, local].iter().any(|settings| {
        settings.is_path_private(&path.path) || settings.is_path_excluded(&path.path)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, UpdateGlobal as _};
    use project::FakeFs;
    use settings::SettingsStore;
    use util::path;

    async fn project(root: &str, cx: &mut TestAppContext) -> Entity<Project> {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/work/shop"),
            serde_json::json!({"a.txt": "one", "clients.csv": "x", "deep": {"k.pem": "x"}}),
        )
        .await;
        Project::test(fs, [Path::new(root)], cx).await
    }

    fn refusal(
        project: &Entity<Project>,
        path: &str,
        changes: bool,
        cx: &mut TestAppContext,
    ) -> Option<String> {
        let meta = acp::Meta::from_iter([(FOR_SERVER_MODEL.to_string(), true.into())]);
        let result =
            cx.update(|cx| check_request(Some(&meta), project, Path::new(path), changes, cx));
        let data = result.err()?.data.expect("a reason");
        Some(data[REFUSAL].as_str().expect("text").to_string())
    }

    #[gpui::test]
    async fn only_an_open_folder_is_announced_and_only_to_barq(cx: &mut TestAppContext) {
        let (barq, other) = (AgentId(BARQ_DAEMON_ID.into()), AgentId("other".into()));
        let shop = PathList::new(&[Path::new(path!("/work/shop"))]);
        let folder = project(path!("/work/shop"), cx).await;
        let around = PathList::new(&[Path::new(path!("/work"))]);
        cx.update(|cx| {
            assert!(session_meta(&barq, &folder, &shop, cx).is_some());
            assert!(session_meta(&other, &folder, &shop, cx).is_none());
            assert!(session_meta(&barq, &folder, &around, cx).is_none());
        });
        // The app names the folder around a single open file as the session's folder.
        let single = project(path!("/work/shop/a.txt"), cx).await;
        cx.update(|cx| assert!(session_meta(&barq, &single, &shop, cx).is_none()));
    }

    #[gpui::test]
    async fn private_files_and_files_outside_are_refused(cx: &mut TestAppContext) {
        let project = project(path!("/work/shop"), cx).await;
        assert_eq!(refusal(&project, path!("/work/shop/a.txt"), true, cx), None);
        assert_eq!(
            refusal(&project, path!("/work/shop/new/b.txt"), true, cx),
            None
        );
        for path in [path!("/work/shop/deep/k.pem"), path!("/work/other.txt")] {
            assert!(refusal(&project, path, false, cx).is_some(), "{path}");
        }
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.worktree.private_files =
                        Some(vec!["**/clients.csv".to_string()].into());
                });
            });
        });
        assert!(refusal(&project, path!("/work/shop/clients.csv"), false, cx).is_some());
        // Other agents ask without the mark, and nothing changes for them.
        cx.update(|cx| {
            let path = Path::new(path!("/work/shop/clients.csv"));
            assert!(check_request(None, &project, path, false, cx).is_ok());
        });
    }

    #[gpui::test]
    async fn a_folder_the_editor_has_not_loaded_is_not_called_empty(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
        });
        let fs = FakeFs::new(cx.executor());
        let files = serde_json::json!({
            ".git": {}, ".gitignore": "built", "built": {"x.js": ""}, "src": {"a.rs": ""},
        });
        fs.insert_tree(path!("/work/shop"), files).await;
        let project = Project::test(fs, [Path::new(path!("/work/shop"))], cx).await;
        let built = refusal(&project, path!("/work/shop/built"), false, cx);
        assert!(built.is_some_and(|text| text.contains("not loaded")));
        assert_eq!(refusal(&project, path!("/work/shop/src"), false, cx), None);
    }

    #[gpui::test]
    async fn unsaved_changes_are_not_saved_over(cx: &mut TestAppContext) {
        let project = project(path!("/work/shop"), cx).await;
        let file = path!("/work/shop/a.txt");
        let buffer = project
            .update(cx, |project, cx| project.open_local_buffer(file, cx))
            .await
            .expect("buffer");
        assert_eq!(refusal(&project, file, true, cx), None);
        buffer.update(cx, |buffer, cx| buffer.edit([(0..0, "mine ")], None, cx));
        assert!(refusal(&project, file, true, cx).is_some_and(|text| text.contains("unsaved")));
        assert_eq!(refusal(&project, file, false, cx), None, "reading is fine");
    }
}

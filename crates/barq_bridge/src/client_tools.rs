//! The tools Mizan's model may use on the project open in the app: list, read, write and edit.
//!
//! Mizan asks the person first, as the chat's mode says. This module decides, on this machine and
//! for every call, whether the call may touch that path at all. In `auto` mode no approval ever
//! reaches Barq, so nothing here relies on one.

use crate::config::MizanMode;
use crate::held_call_gate::{HeldCallGate, protect_paths_gate};
use crate::mizan::MizanClientTool;
use barq_sandbox::HostFilesystemLocation;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Lines one read returns at most.
pub const READ_LINES: u32 = 2_000;
/// Mizan takes 262,144 characters in an answer; this leaves room for a note about the rest.
const OUTPUT_BYTES: usize = 100_000;
const LARGEST_FILE_BYTES: u64 = 5 * 1024 * 1024;
const LISTED_ENTRIES: usize = 500;
/// Mizan cuts a long text in an event at 1,024 characters or more and ends it with "…". A little
/// less is allowed for, because it never cuts through one of its own `[redacted]` marks.
const SHORTEST_CUT_TEXT: usize = 900;

/// Off limits to the tools, at any depth: git's own files, and settings that make Barq, the editor
/// or another agent start programs. They can hold keys too.
const CLOSED_NAMES: [&str; 6] = [".git", ".barq", ".zed", ".vscode", ".claude", ".mcp.json"];
/// The app's `private_files` default, and other files that hold keys.
const SECRET_NAMES: [&str; 6] = [
    "secrets.yml",
    "secrets.json",
    "credentials.json",
    ".netrc",
    ".npmrc",
    ".pypirc",
];
const SECRET_PREFIXES: [&str; 4] = [".env", "id_rsa", "id_ed25519", "id_ecdsa"];
const SECRET_SUFFIXES: [&str; 6] = [".pem", ".key", ".cert", ".crt", ".p12", ".pfx"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectAction {
    List,
    Read { first_line: u32 },
    Write { content: String },
    Edit { old_text: String, new_text: String },
}

/// A call that passed every check, with the file or folder it is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectCall {
    pub action: ProjectAction,
    /// Relative to the project, for the person and the model.
    pub shown: String,
    /// Under the project folder as the app names it. The app does not know a path by its resolved
    /// name (`/private/tmp` for `/tmp`).
    pub app_path: PathBuf,
    /// With every link resolved; what the checks were made on.
    pub on_disk: PathBuf,
}

impl ProjectCall {
    pub fn title(&self) -> String {
        let verb = match self.action {
            ProjectAction::List => "List",
            ProjectAction::Read { .. } => "Read",
            ProjectAction::Write { .. } => "Write",
            ProjectAction::Edit { .. } => "Edit",
        };
        format!("{verb} {}", self.shown)
    }
}

/// The project's name for Mizan, or `None` when no project is open. The app then sends the home
/// folder, and tools on that would reach everything the person has.
pub fn project_label(root: &Path) -> Option<String> {
    let home = fs::canonicalize(dirs::home_dir()?).ok()?;
    label_unless_it_holds(root, &home)
}

fn label_unless_it_holds(root: &Path, home: &Path) -> Option<String> {
    let root = fs::canonicalize(root).ok()?;
    if !root.is_dir() || home.starts_with(&root) {
        return None;
    }
    let name = root.file_name()?.to_string_lossy();
    let label: String = name.trim().chars().take(100).collect();
    Some(match label.is_empty() {
        true => "project".to_string(),
        false => label,
    })
}

pub fn declared_tools() -> Vec<MizanClientTool> {
    let tool = |name: &str, read_only, description: &str, properties: Value, required: Value| {
        MizanClientTool {
            name: name.to_string(),
            description: description.to_string(),
            input_schema: json!({
                "type": "object",
                "properties": properties,
                "required": required,
            }),
            read_only,
        }
    };
    let path = json!({"type": "string", "description": "Path relative to the project folder"});
    vec![
        tool(
            "list_files",
            true,
            "List one folder of the open project. A name ending in / is a folder.",
            json!({"path": {"type": "string", "description": "Folder; the project folder if left out"}}),
            json!([]),
        ),
        tool(
            "read_file",
            true,
            "Read a text file of the open project, at most 2,000 lines at a time.",
            json!({
                "path": path,
                "line": {"type": "integer", "minimum": 1, "description": "First line to read; 1 if left out"},
            }),
            json!(["path"]),
        ),
        tool(
            "write_file",
            false,
            "Create a file in the open project, or replace all of it. At most 30,000 characters: \
             start a longer file with this and add the rest with edit_file. To change a file that \
             exists, use edit_file.",
            json!({"path": path, "content": {"type": "string"}}),
            json!(["path", "content"]),
        ),
        tool(
            "edit_file",
            false,
            "Replace one piece of text in a file of the open project. Read the file first. \
             old_text must be copied exactly and appear once in the file.",
            json!({
                "path": path,
                "old_text": {"type": "string"},
                "new_text": {"type": "string"},
            }),
            json!(["path", "old_text", "new_text"]),
        ),
    ]
}

/// Checks a call and says what to do, or why not. The reason goes to the person and the model.
pub fn plan_call(
    root: &Path,
    mode: MizanMode,
    guard_modes: &BTreeMap<String, String>,
    name: &str,
    input: &Value,
) -> Result<ProjectCall, String> {
    let fields = input
        .as_object()
        .ok_or("the call did not arrive whole; use a smaller one")?;
    refuse_damaged_text(fields)?;

    let action = match name {
        "list_files" => ProjectAction::List,
        "read_file" => ProjectAction::Read {
            first_line: first_line(fields)?,
        },
        "write_file" => ProjectAction::Write {
            content: text(fields, "content")?,
        },
        "edit_file" => ProjectAction::Edit {
            old_text: text(fields, "old_text")?,
            new_text: text(fields, "new_text")?,
        },
        other => return Err(format!("Barq has no tool named '{other}'")),
    };
    let requested = match action {
        ProjectAction::List => fields.get("path").and_then(Value::as_str).unwrap_or("."),
        _ => fields
            .get("path")
            .and_then(Value::as_str)
            .ok_or("'path' is missing or is not text")?,
    };
    let changes = matches!(
        action,
        ProjectAction::Write { .. } | ProjectAction::Edit { .. }
    );
    if changes && mode == MizanMode::Plan {
        return Err("nothing is changed in plan mode".to_string());
    }

    let (relative, on_disk) = place(root, requested, changes)?;
    if changes
        && let HeldCallGate::Block(reason) =
            protect_paths_gate(root, &json!({"path": requested}), guard_modes)
    {
        return Err(reason);
    }
    let shown = match relative.as_os_str().is_empty() {
        true => ".".to_string(),
        false => relative.to_string_lossy().into_owned(),
    };
    check_kind(&action, &shown, &on_disk)?;
    Ok(ProjectCall {
        action,
        app_path: root.join(&relative),
        shown,
        on_disk,
    })
}

fn text(fields: &Map<String, Value>, key: &str) -> Result<String, String> {
    fields
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("'{key}' is missing or is not text"))
}

fn first_line(fields: &Map<String, Value>) -> Result<u32, String> {
    match fields.get("line") {
        None | Some(Value::Null) => Ok(1),
        Some(line) => line
            .as_u64()
            .and_then(|line| u32::try_from(line).ok())
            .filter(|line| *line >= 1)
            .ok_or_else(|| "'line' must be a whole number from 1".to_string()),
    }
}

/// Mizan shortens long texts in an event and covers what looks like a key, and does not say so.
/// Written to disk, either would damage the file.
fn refuse_damaged_text(fields: &Map<String, Value>) -> Result<(), String> {
    for (key, value) in fields {
        let Some(text) = value.as_str() else {
            continue;
        };
        if text.ends_with('…') && text.chars().count() >= SHORTEST_CUT_TEXT {
            return Err(format!(
                "'{key}' was cut short on the way; send it in smaller pieces with edit_file"
            ));
        }
        if holds_a_redaction_mark(text) {
            return Err(format!(
                "'{key}' holds a [redacted] mark in place of a key; leave that part of the file \
                 as it is and edit around it"
            ));
        }
    }
    Ok(())
}

/// `[redacted]` or `[redacted:<kind>]`, as Mizan writes them.
fn holds_a_redaction_mark(text: &str) -> bool {
    text.match_indices("[redacted").any(|(start, mark)| {
        let rest = &text[start + mark.len()..];
        rest.strip_prefix(':')
            .map_or(rest, |kind| {
                kind.trim_start_matches(|c: char| c.is_ascii_lowercase() || c == '_')
            })
            .starts_with(']')
    })
}

/// Where the path really is: relative to the project, and in full. The errors name only what was
/// asked for, because they go to the server.
fn place(root: &Path, requested: &str, changes: bool) -> Result<(PathBuf, PathBuf), String> {
    let capture = match changes {
        true => HostFilesystemLocation::capture_write,
        false => HostFilesystemLocation::capture,
    };
    let location = capture(root, Path::new(requested))
        .map_err(|_| format!("'{requested}' is outside the project or not open to tools"))?;
    let relative = location
        .canonical_path()
        .strip_prefix(location.canonical_workspace())
        .map_err(|_| format!("'{requested}' is outside the project"))?;
    if relative
        .components()
        .any(|part| is_closed(&part.as_os_str().to_string_lossy()))
    {
        return Err(format!(
            "'{requested}' is closed to tools: it can hold keys or make programs run"
        ));
    }
    Ok((
        relative.to_path_buf(),
        location.canonical_path().to_path_buf(),
    ))
}

fn is_closed(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    CLOSED_NAMES.contains(&name.as_str())
        || SECRET_NAMES.contains(&name.as_str())
        || SECRET_PREFIXES.iter().any(|start| name.starts_with(start))
        || SECRET_SUFFIXES.iter().any(|end| name.ends_with(end))
}

/// The app answers a read of a missing file with empty text, so that is told apart here.
fn check_kind(action: &ProjectAction, shown: &str, on_disk: &Path) -> Result<(), String> {
    let found = fs::metadata(on_disk).ok();
    let is_dir = found.as_ref().is_some_and(fs::Metadata::is_dir);
    match action {
        ProjectAction::List if !is_dir => Err(format!("there is no folder '{shown}'")),
        ProjectAction::List => Ok(()),
        ProjectAction::Write { .. } if is_dir => Err(format!("'{shown}' is a folder")),
        ProjectAction::Write { .. } => Ok(()),
        ProjectAction::Read { .. } | ProjectAction::Edit { .. } => match found {
            Some(file) if file.is_file() && file.len() > LARGEST_FILE_BYTES => {
                Err(format!("'{shown}' is larger than 5 MB"))
            }
            Some(file) if file.is_file() => Ok(()),
            _ => Err(format!("there is no file '{shown}'")),
        },
    }
}

pub fn list_folder(folder: &Path) -> Result<String, String> {
    let entries = fs::read_dir(folder).map_err(|err| format!("cannot list the folder: {err}"))?;
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            match entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                true => format!("{name}/"),
                false => name,
            }
        })
        .collect();
    if names.is_empty() {
        return Ok("[The folder is empty]".to_string());
    }
    names.sort();
    let left_out = names.len().saturating_sub(LISTED_ENTRIES);
    names.truncate(LISTED_ENTRIES);
    if left_out > 0 {
        names.push(format!("[{left_out} more are not shown]"));
    }
    Ok(names.join("\n"))
}

/// What the model gets of a read, with a note when that is not everything.
pub fn read_output(text: &str, first_line: u32) -> String {
    let mut shown = String::new();
    for (line, number) in text.split_inclusive('\n').zip(first_line..) {
        let shown_lines = number - first_line;
        if shown_lines == READ_LINES || (shown_lines > 0 && shown.len() + line.len() > OUTPUT_BYTES)
        {
            shown.push_str(&format!("\n[The file goes on. Read it from line {number}]"));
            return shown;
        }
        if line.len() > OUTPUT_BYTES {
            shown.push_str(&line[..line.floor_char_boundary(OUTPUT_BYTES)]);
            shown.push_str(&format!(
                "\n[Line {first_line} is too long to show in full]"
            ));
            return shown;
        }
        shown.push_str(line);
    }
    match shown.is_empty() {
        true => "[The file is empty]".to_string(),
        false => shown,
    }
}

pub fn edited(text: &str, old_text: &str, new_text: &str) -> Result<String, String> {
    if old_text.is_empty() {
        return Err("'old_text' is empty; use write_file for a new file".to_string());
    }
    match text.matches(old_text).count() {
        1 => Ok(text.replacen(old_text, new_text, 1)),
        0 => Err("'old_text' is not in the file; read it again and copy it exactly".to_string()),
        count => Err(format!(
            "'old_text' is in the file {count} times; include more of the text around it"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn plan(root: &Path, name: &str, input: Value) -> Result<ProjectCall, String> {
        plan_call(root, MizanMode::Auto, &BTreeMap::new(), name, &input)
    }

    fn write(root: &Path, path: &str, content: &str) -> Result<ProjectCall, String> {
        plan(
            root,
            "write_file",
            json!({"path": path, "content": content}),
        )
    }

    #[test]
    fn the_declared_tools_fit_what_mizan_accepts() {
        for tool in declared_tools() {
            assert!((1..=1_000).contains(&tool.description.len()));
            assert_eq!(tool.input_schema["type"], "object");
            assert!(
                tool.name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c == '_')
            );
            let changes = ["write_file", "edit_file"].contains(&tool.name.as_str());
            assert_eq!(tool.read_only, !changes, "{}", tool.name);
        }
    }

    #[test]
    fn no_project_means_the_home_folder_or_one_that_holds_it() {
        let place = TempDir::new().expect("dir");
        let home = place.path().join("home/me");
        let project = home.join("code/shop");
        fs::create_dir_all(&project).expect("dirs");
        let home = fs::canonicalize(&home).expect("home");
        for folder in [home.as_path(), place.path(), Path::new("/")] {
            assert_eq!(label_unless_it_holds(folder, &home), None, "{folder:?}");
        }
        assert_eq!(
            label_unless_it_holds(&home.join("missing"), &home),
            None,
            "not a folder"
        );
        assert_eq!(
            label_unless_it_holds(&project, &home).as_deref(),
            Some("shop")
        );
    }

    #[test]
    fn a_new_file_in_a_new_folder_is_allowed() {
        let repo = TempDir::new().expect("repo");
        let call = write(repo.path(), "src/new/hello.txt", "hi\n").expect("allowed");
        assert_eq!(call.title(), format!("Write {}", call.shown));
        assert_eq!(
            call.app_path,
            repo.path().join("src").join("new").join("hello.txt")
        );
    }

    #[test]
    fn paths_that_leave_the_project_hold_keys_or_start_programs_are_refused() {
        let repo = TempDir::new().expect("repo");
        let root = repo.path();
        for file in [".env", "deploy.pem", ".barq/contract.yaml"] {
            fs::create_dir_all(root.join(file).parent().expect("parent")).expect("dir");
            fs::write(root.join(file), "x").expect("write");
        }
        for path in [
            "../x",
            "a/../../x",
            "/etc/hosts",
            ".git/hooks/pre-commit",
            ".git/config",
            "sub/.git/config",
            ".barq/contract.yaml",
            ".BARQ/bridge.json",
            ".zed/settings.json",
            ".vscode/tasks.json",
            ".claude/settings.json",
            ".mcp.json",
            ".env",
            ".env.local",
            "deploy.pem",
            "keys/id_rsa",
        ] {
            assert!(write(root, path, "x").is_err(), "write {path}");
            let read = plan(root, "read_file", json!({"path": path}));
            assert!(read.is_err(), "read {path}");
        }
    }

    #[test]
    fn the_checks_hold_with_the_guard_off() {
        let repo = TempDir::new().expect("repo");
        let off = BTreeMap::from([("protect-paths".to_string(), "off".to_string())]);
        for path in ["../x", ".git/hooks/pre-commit", ".barq/contract.yaml"] {
            let input = json!({"path": path, "content": "x"});
            let call = plan_call(repo.path(), MizanMode::Auto, &off, "write_file", &input);
            assert!(call.is_err(), "{path}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_does_not_lead_out_or_around_a_closed_name() {
        use std::os::unix::fs::symlink;
        let (repo, outside) = (
            TempDir::new().expect("repo"),
            TempDir::new().expect("outside"),
        );
        fs::write(repo.path().join(".env"), "KEY=1").expect("write");
        fs::write(outside.path().join("there.txt"), "x").expect("write");
        symlink(outside.path(), repo.path().join("out")).expect("link");
        symlink(outside.path().join("new"), repo.path().join("dangling")).expect("link");
        symlink(repo.path().join(".env"), repo.path().join("notes.txt")).expect("link");
        for path in ["out/there.txt", "out/new.txt", "dangling", "notes.txt"] {
            assert!(write(repo.path(), path, "x").is_err(), "write {path}");
            let read = plan(repo.path(), "read_file", json!({"path": path}));
            assert!(read.is_err(), "read {path}");
        }
        let list = plan(repo.path(), "list_files", json!({"path": "out"}));
        assert!(list.is_err());
    }

    #[test]
    fn text_that_was_cut_or_covered_on_the_way_is_never_written() {
        let repo = TempDir::new().expect("repo");
        fs::write(repo.path().join("a.txt"), "old").expect("write");
        let cut = format!("{}…", "x".repeat(1_024));
        for damaged in [cut.as_str(), "k = [redacted]", "k = [redacted:api_key]\n"] {
            assert!(write(repo.path(), "a.txt", damaged).is_err(), "{damaged}");
            let edit = json!({"path": "a.txt", "old_text": "old", "new_text": damaged});
            assert!(plan(repo.path(), "edit_file", edit).is_err(), "{damaged}");
        }
        for whole in ["Loading…", "[redacted", "[redacted: by hand]", "plain"] {
            assert!(write(repo.path(), "a.txt", whole).is_ok(), "{whole}");
        }
        let summarised = json!("{\"path\": \"a.txt\"…");
        assert!(plan(repo.path(), "write_file", summarised).is_err());
    }

    #[test]
    fn plan_mode_reads_but_changes_nothing() {
        let repo = TempDir::new().expect("repo");
        fs::write(repo.path().join("a.txt"), "old").expect("write");
        let call = |name: &str, input: Value| {
            plan_call(repo.path(), MizanMode::Plan, &BTreeMap::new(), name, &input)
        };
        assert!(call("read_file", json!({"path": "a.txt"})).is_ok());
        assert!(call("write_file", json!({"path": "a.txt", "content": "x"})).is_err());
        let edit = json!({"path": "a.txt", "old_text": "old", "new_text": "x"});
        assert!(call("edit_file", edit).is_err());
    }

    #[test]
    fn a_missing_file_a_folder_and_an_unknown_tool_are_said_so() {
        let repo = TempDir::new().expect("repo");
        fs::create_dir(repo.path().join("src")).expect("dir");
        for (name, input) in [
            ("read_file", json!({"path": "none.txt"})),
            ("read_file", json!({"path": "src"})),
            ("read_file", json!({})),
            ("read_file", json!({"path": "src", "line": 0})),
            ("list_files", json!({"path": "none"})),
            ("write_file", json!({"path": "src", "content": "x"})),
            ("write_file", json!({"path": "a.txt"})),
            ("run_command", json!({"command": "ls"})),
        ] {
            assert!(
                plan(repo.path(), name, input.clone()).is_err(),
                "{name} {input}"
            );
        }
        assert!(plan(repo.path(), "list_files", json!({})).is_ok());
    }

    #[test]
    fn a_listing_marks_folders_and_says_what_it_left_out() {
        let repo = TempDir::new().expect("repo");
        assert_eq!(
            list_folder(repo.path()).as_deref(),
            Ok("[The folder is empty]")
        );
        fs::create_dir(repo.path().join("src")).expect("dir");
        fs::write(repo.path().join("a.txt"), "").expect("write");
        assert_eq!(list_folder(repo.path()).as_deref(), Ok("a.txt\nsrc/"));
        for number in 0..LISTED_ENTRIES {
            fs::write(repo.path().join(format!("f{number}")), "").expect("write");
        }
        let long = list_folder(repo.path()).expect("list");
        assert!(long.ends_with("[2 more are not shown]"));
    }

    #[test]
    fn a_long_read_says_where_to_go_on() {
        let lines = "x\n".repeat(READ_LINES as usize + 1);
        assert!(read_output(&lines, 1).ends_with("Read it from line 2001]"));
        assert!(read_output(&lines, 11).ends_with("Read it from line 2011]"));
        let whole = "x\n".repeat(READ_LINES as usize);
        assert_eq!(read_output(&whole, 1), whole);
        let wide = "é".repeat(OUTPUT_BYTES);
        let shown = read_output(&wide, 7);
        assert!(shown.ends_with("[Line 7 is too long to show in full]"));
        assert!(shown.len() < OUTPUT_BYTES + 100);
        for first_line in [1, u32::MAX] {
            assert_eq!(read_output("", first_line), "[The file is empty]");
        }
    }

    #[test]
    fn an_edit_needs_one_exact_match() {
        assert_eq!(edited("a b c", "b", "x").as_deref(), Ok("a x c"));
        for old_text in ["z", "", "a"] {
            assert!(edited("a a", old_text, "x").is_err(), "{old_text:?}");
        }
    }
}

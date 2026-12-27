//! The tools Mizan's model may use on the project open in the app: list, read, write and edit.
//!
//! Mizan asks the person first, as the chat's mode says. This module decides, on this machine and
//! for every call, whether the call may touch that path at all. In `auto` mode no approval ever
//! reaches Barq, so nothing here relies on one.

use crate::config::MizanMode;
use crate::mizan::MizanClientTool;
use barq_sandbox::HostFilesystemLocation;
use serde_json::{Map, Value, json};
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Lines one read returns at most.
pub const READ_LINES: u32 = 2_000;
/// Mizan takes 262,144 characters in an answer; this leaves room for a note about the rest.
const OUTPUT_BYTES: usize = 100_000;
const LARGEST_FILE_BYTES: u64 = 5 * 1024 * 1024;
const LISTED_ENTRIES: usize = 500;
/// Mizan cuts a long text in an event at 1,024 characters or more and ends it with "…". A little
/// less is allowed for, because it never cuts through one of its own `[redacted]` marks.
const SHORTEST_CUT_TEXT: usize = 900;

/// Names starting with a dot that are ordinary project files. Every other one is closed, at any
/// depth: such files hold keys, or settings that make git, an editor or an agent start programs.
const OPEN_DOT_NAMES: [&str; 13] = [
    ".browserslistrc",
    ".dockerignore",
    ".editorconfig",
    ".gitattributes",
    ".gitignore",
    ".gitkeep",
    ".htaccess",
    ".npmignore",
    ".nvmrc",
    ".prettierignore",
    ".python-version",
    ".tool-versions",
    ".well-known",
];
/// Other files that hold keys. The app adds the person's own `private_files` setting.
const SECRET_NAMES: [&str; 5] = [
    "secrets.yml",
    "secrets.yaml",
    "secrets.toml",
    "secrets.json",
    "credentials.json",
];
const SECRET_PREFIXES: [&str; 4] = ["id_rsa", "id_dsa", "id_ed25519", "id_ecdsa"];
const SECRET_SUFFIXES: [&str; 14] = [
    ".pem",
    ".key",
    ".cert",
    ".crt",
    ".p12",
    ".pfx",
    ".env",
    ".jks",
    ".keystore",
    ".kdbx",
    ".ppk",
    ".tfstate",
    ".tfstate.backup",
    ".tfvars",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectAction {
    List,
    Read { first_line: u32 },
    Write { content: String },
    Edit { old_text: String, new_text: String },
}

impl ProjectAction {
    fn changes_a_file(&self) -> bool {
        matches!(self, Self::Write { .. } | Self::Edit { .. })
    }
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
    pub fn changes_a_file(&self) -> bool {
        self.action.changes_a_file()
    }

    /// The text before and after, for the person to judge. No text before means a new file.
    pub fn change(&self) -> Option<(Option<String>, String)> {
        match &self.action {
            ProjectAction::Write { content } => {
                // `check_kind` let only a file of a sane size through. Text in another encoding
                // is shown with marks, never left out: that would look like a new file.
                let before = fs::read(&self.on_disk).ok();
                let before = before.map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
                Some((before, content.clone()))
            }
            ProjectAction::Edit { old_text, new_text } => {
                Some((Some(old_text.clone()), new_text.clone()))
            }
            ProjectAction::List | ProjectAction::Read { .. } => None,
        }
    }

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
    let changes = action.changes_a_file();
    if changes && mode == MizanMode::Plan {
        return Err("nothing is changed in plan mode".to_string());
    }

    let (relative, on_disk) = place(root, requested, changes)?;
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
                kind.trim_start_matches(|c: char| !c.is_whitespace() && c != ']')
            })
            .starts_with(']')
    })
}

/// Where the path really is: relative to the project, and in full. The errors name only what was
/// asked for, because they go to the server.
fn place(root: &Path, requested: &str, changes: bool) -> Result<(PathBuf, PathBuf), String> {
    let asked = Path::new(requested);
    if asked
        .components()
        .any(|part| matches!(part, Component::RootDir | Component::Prefix(_)))
    {
        return Err("'path' must be relative to the project folder".to_string());
    }
    let closed =
        || format!("'{requested}' is closed to tools: it can hold keys or make programs run");
    // The name asked for counts too: `.zed` may be a link to a folder with an ordinary name.
    if has_closed_part(asked) {
        return Err(closed());
    }
    let capture = match changes {
        true => HostFilesystemLocation::capture_write,
        false => HostFilesystemLocation::capture,
    };
    let location = capture(root, asked)
        .map_err(|_| format!("'{requested}' is outside the project or not open to tools"))?;
    let relative = location
        .canonical_path()
        .strip_prefix(location.canonical_workspace())
        .map_err(|_| format!("'{requested}' is outside the project"))?;
    if has_closed_part(relative) {
        return Err(closed());
    }
    Ok((
        relative.to_path_buf(),
        location.canonical_path().to_path_buf(),
    ))
}

fn has_closed_part(path: &Path) -> bool {
    path.components().any(|part| match part {
        Component::Normal(name) => is_closed(&name.to_string_lossy()),
        _ => false,
    })
}

fn is_closed(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    (name.starts_with('.') && !OPEN_DOT_NAMES.contains(&name.as_str()))
        || hides_its_real_name(&name)
        || SECRET_NAMES.contains(&name.as_str())
        || SECRET_PREFIXES.iter().any(|start| name.starts_with(start))
        || SECRET_SUFFIXES.iter().any(|end| name.ends_with(end))
        || (name.ends_with(".json") && name.replace('_', "-").contains("service-account"))
}

/// Characters that do not show, and spellings Windows reads as another name (`x.pem.`, `x.pem::$DATA`).
fn hides_its_real_name(name: &str) -> bool {
    let unseen = |c: char| {
        c.is_control()
            || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
    };
    name.contains(unseen) || (cfg!(windows) && (name.contains(':') || name.ends_with(['.', ' '])))
}

/// The app answers a read of a missing file with empty text, so that is told apart here.
fn check_kind(action: &ProjectAction, shown: &str, on_disk: &Path) -> Result<(), String> {
    let found = fs::metadata(on_disk).ok();
    let is_dir = found.as_ref().is_some_and(fs::Metadata::is_dir);
    match action {
        ProjectAction::List if !is_dir => Err(format!("there is no folder '{shown}'")),
        ProjectAction::List => Ok(()),
        ProjectAction::Write { .. } if is_dir => Err(format!("'{shown}' is a folder")),
        ProjectAction::Write { .. } if found.is_none() => Ok(()),
        _ => match found {
            Some(file) if file.is_file() && file.len() > LARGEST_FILE_BYTES => {
                Err(format!("'{shown}' is larger than 5 MB"))
            }
            Some(file) if file.is_file() => Ok(()),
            _ => Err(format!("there is no file '{shown}'")),
        },
    }
}

/// What the model gets of the app's list of a folder, one name per line.
pub fn folder_output(listing: &str) -> String {
    let mut names: Vec<String> = listing.lines().map(str::to_string).collect();
    if names.is_empty() {
        return "[The folder is empty]".to_string();
    }
    names.sort();
    let left_out = names.len().saturating_sub(LISTED_ENTRIES);
    names.truncate(LISTED_ENTRIES);
    if left_out > 0 {
        names.push(format!("[{left_out} more are not shown]"));
    }
    names.join("\n")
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
        plan_call(root, MizanMode::Auto, name, &input)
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

    fn put(root: &Path, path: &str) {
        let file = root.join(path);
        fs::create_dir_all(file.parent().expect("parent")).expect("dir");
        fs::write(file, "x").expect("write");
    }

    /// Every file is there, so only the rule itself can refuse it.
    fn assert_refused(root: &Path, path: &str, why: &str) {
        let read = plan(root, "read_file", json!({"path": path}));
        for (does, call) in [("write", write(root, path, "x")), ("read", read)] {
            let reason = call.expect_err(&format!("{does} {path}"));
            assert!(reason.contains(why), "{does} {path}: {reason}");
        }
    }

    #[test]
    fn a_path_that_leaves_the_project_is_refused() {
        let place = TempDir::new().expect("dir");
        put(place.path(), "out.txt");
        put(place.path(), "shop/a/b.txt");
        let root = place.path().join("shop");
        for path in ["../out.txt", "a/../../out.txt"] {
            assert_refused(&root, path, "outside the project");
        }
        let full = root.join("a").join("b.txt");
        assert_refused(&root, &full.to_string_lossy(), "must be relative");
        assert!(plan(&root, "read_file", json!({"path": "./a/../a/b.txt"})).is_ok());
    }

    #[test]
    fn files_that_hold_keys_or_start_programs_are_closed() {
        let repo = TempDir::new().expect("repo");
        for path in [
            ".git/hooks/pre-commit",
            "sub/.git/config",
            ".git-credentials",
            ".barq/contract.yaml",
            ".zed/settings.json",
            ".vscode/tasks.json",
            ".claude/settings.json",
            ".mcp.json",
            ".cursor/mcp.json",
            ".agents/skills/x/SKILL.md",
            ".devcontainer/devcontainer.json",
            ".devcontainer.json",
            ".husky/pre-commit",
            ".cargo/config.toml",
            ".idea/workspace.xml",
            ".aws/credentials",
            ".ssh/config",
            ".npmrc",
            ".prettierrc",
            ".eslintrc.json",
            ".github/hooks/x.json",
            ".github/workflows/ci.yml",
            ".env",
            ".env.local",
            "prod.env",
            "secrets.yaml",
            "terraform.tfstate",
            "prod.tfvars",
            "release.keystore",
            "conf/my_service-account.json",
            "service_account_prod.json",
            "deploy.pem",
            "keys/id_rsa",
            "keys/id_dsa",
            "conf/credentials.json",
        ] {
            put(repo.path(), path);
            assert_refused(repo.path(), path, "closed to tools");
        }
        for path in [
            ".gitignore",
            "src/env.rs",
            "service-account.ts",
            "docker/etc/x.conf",
        ] {
            put(repo.path(), path);
            assert!(write(repo.path(), path, "x").is_ok(), "{path}");
        }
    }

    #[test]
    fn a_new_file_cannot_pass_for_a_closed_one() {
        let repo = TempDir::new().expect("repo");
        for path in [
            ".BARQ/bridge.json",
            ".mcp.j\u{17f}on",
            ".v\u{17f}code/tasks.json",
            ".zed./settings.json",
            ".zed /settings.json",
            "\u{200b}.zed/settings.json",
            "a\u{202e}txt.sh",
        ] {
            let reason = write(repo.path(), path, "x").expect_err(path);
            assert!(reason.contains("closed to tools"), "{path}: {reason}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_spellings_of_a_key_file_are_closed() {
        let repo = TempDir::new().expect("repo");
        put(repo.path(), "x.pem");
        for path in ["x.pem.", "x.pem ", "x.pem::$DATA"] {
            assert!(write(repo.path(), path, "x").is_err(), "write {path}");
            let read = plan(repo.path(), "read_file", json!({"path": path}));
            assert!(read.is_err(), "read {path}");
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
        // And the other way round: a closed name that leads to an ordinary one.
        put(repo.path(), "conf/tasks.json");
        symlink(repo.path().join("conf"), repo.path().join(".zed")).expect("link");
        for path in [
            "out/there.txt",
            "out/new.txt",
            "dangling",
            "dangling/",
            "dangling/.",
            "notes.txt",
            ".zed/tasks.json",
        ] {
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
        for damaged in [
            cut.as_str(),
            "k = [redacted]",
            "k = [redacted:api_key]\n",
            "k = [redacted:AWS-S3.key]",
        ] {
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
        let call = |name: &str, input: Value| plan_call(repo.path(), MizanMode::Plan, name, &input);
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
    fn a_listing_is_sorted_and_says_what_it_left_out() {
        assert_eq!(folder_output(""), "[The folder is empty]");
        assert_eq!(folder_output("src/\na.txt"), "a.txt\nsrc/");
        let names: Vec<_> = (0..LISTED_ENTRIES + 2).map(|n| format!("f{n}")).collect();
        assert!(folder_output(&names.join("\n")).ends_with("[2 more are not shown]"));
    }

    #[test]
    fn a_very_large_file_is_neither_read_nor_replaced() {
        let repo = TempDir::new().expect("repo");
        let file = fs::File::create(repo.path().join("big.log")).expect("file");
        file.set_len(LARGEST_FILE_BYTES + 1).expect("size");
        for (name, input) in [
            ("read_file", json!({"path": "big.log"})),
            ("write_file", json!({"path": "big.log", "content": "x"})),
        ] {
            let refused = plan(repo.path(), name, input).err().expect("refused");
            assert!(refused.contains("larger than 5 MB"), "{name}: {refused}");
        }
    }

    #[test]
    fn a_card_shows_the_text_before_and_after() {
        let repo = TempDir::new().expect("repo");
        let shown = |name: &str, input: Value| plan(repo.path(), name, input).expect("ok").change();
        let text = |text: &str| text.to_string();
        let new_file = json!({"path": "a.txt", "content": "new"});
        assert_eq!(
            shown("write_file", new_file.clone()),
            Some((None, text("new")))
        );
        fs::write(repo.path().join("a.txt"), "old").expect("write");
        assert_eq!(
            shown("write_file", new_file),
            Some((Some(text("old")), text("new")))
        );
        let edit = json!({"path": "a.txt", "old_text": "old", "new_text": "2"});
        assert_eq!(
            shown("edit_file", edit),
            Some((Some(text("old")), text("2")))
        );
        assert_eq!(shown("read_file", json!({"path": "a.txt"})), None);
        fs::write(repo.path().join("latin.txt"), b"caf\xe9").expect("write");
        let over = json!({"path": "latin.txt", "content": "x"});
        let (before, _) = shown("write_file", over).expect("a change");
        assert_eq!(before.as_deref(), Some("caf\u{fffd}"));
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

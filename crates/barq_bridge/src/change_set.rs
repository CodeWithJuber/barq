//! Reads what changed in a repo, relative to a base revision, for `barq-daemon review`.

use anyhow::{Context, Result, bail};
use barq_harness::contract::flat;
use barq_harness::review::{Change, Review, Risk, Status};
use std::path::Path;
use tokio::process::Command;

/// An untracked file larger than this is counted by its first 1 MiB, not read whole.
const MAX_UNTRACKED_READ: u64 = 1024 * 1024;

/// Tracked changes in the working tree against `base`, plus untracked files (an agent's brand-new
/// files are the ones most worth reviewing, and `git diff` does not list them).
pub async fn collect(repo_root: &Path, base: &str) -> Result<Vec<Change>> {
    if base.is_empty() || base.starts_with('-') {
        bail!("`--base` must be a revision, not an option: {base:?}");
    }
    let counts = git(
        repo_root,
        &["diff", "--no-renames", "--numstat", "-z", base, "--"],
    )
    .await?;
    let states = git(
        repo_root,
        &["diff", "--no-renames", "--name-status", "-z", base, "--"],
    )
    .await?;
    let untracked = git(
        repo_root,
        &["ls-files", "--others", "--exclude-standard", "-z"],
    )
    .await?;

    let mut changes = join_tracked(&counts, &states)?;
    for path in nul_fields(&untracked) {
        changes.push(Change {
            added: count_lines(&repo_root.join(path)).await,
            removed: 0,
            status: Status::Added,
            path: path.to_string(),
        });
    }
    Ok(changes)
}

/// Plain-text report, riskiest first. Paths are untrusted file names, so control characters are
/// turned into spaces before they reach a terminal.
pub fn render(base: &str, review: &Review) -> String {
    if review.ranked.is_empty() {
        return format!("no changes against {}\n", flat(base));
    }
    let mut out = format!(
        "review against {}: {} files ({} source, {} test)\n",
        flat(base),
        review.ranked.len(),
        review.source_files_changed,
        review.test_files_changed
    );
    for ranked in &review.ranked {
        let label = match ranked.risk {
            Risk::High => "HIGH",
            Risk::Medium => "MED ",
            Risk::Low => "low ",
        };
        out.push_str(&format!(
            "  {label}  +{} -{}  {}\n",
            ranked.added,
            ranked.removed,
            flat(&ranked.path)
        ));
        for reason in &ranked.reasons {
            out.push_str(&format!("        {}\n", flat(reason)));
        }
    }
    out
}

async fn git(repo_root: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(args)
        .output()
        .await
        .context("could not run git")?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args.first().copied().unwrap_or(""),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn nul_fields(text: &str) -> impl Iterator<Item = &str> {
    text.split('\0').filter(|field| !field.is_empty())
}

/// `numstat -z` is `added\tremoved\tpath\0` per file; `name-status -z` is `S\0path\0`. Renames are
/// turned off, so each path appears once in both.
fn join_tracked(numstat: &str, name_status: &str) -> Result<Vec<Change>> {
    let mut statuses = std::collections::HashMap::new();
    let mut fields = nul_fields(name_status);
    while let Some(code) = fields.next() {
        let path = fields
            .next()
            .context("git name-status ended after a status code")?;
        let status = match code.chars().next() {
            Some('A') => Status::Added,
            Some('D') => Status::Deleted,
            _ => Status::Modified,
        };
        statuses.insert(path, status);
    }
    nul_fields(numstat)
        .map(|record| {
            let mut parts = record.splitn(3, '\t');
            let (added, removed, path) = (parts.next(), parts.next(), parts.next());
            let (Some(added), Some(removed), Some(path)) = (added, removed, path) else {
                bail!("unexpected git numstat record: {record:?}");
            };
            Ok(Change {
                // Binary files show "-"; there are no lines to count.
                added: added.parse().unwrap_or(0),
                removed: removed.parse().unwrap_or(0),
                status: statuses.get(path).copied().unwrap_or(Status::Modified),
                path: path.to_string(),
            })
        })
        .collect()
}

async fn count_lines(path: &Path) -> u64 {
    use tokio::io::AsyncReadExt as _;
    let Ok(meta) = tokio::fs::symlink_metadata(path).await else {
        return 0;
    };
    // A symlink or a directory (a nested repo) has no lines of its own.
    if !meta.file_type().is_file() {
        return 0;
    }
    let Ok(file) = tokio::fs::File::open(path).await else {
        return 0;
    };
    let mut bytes = Vec::new();
    if file
        .take(MAX_UNTRACKED_READ)
        .read_to_end(&mut bytes)
        .await
        .is_err()
    {
        return 0;
    }
    bytes.iter().filter(|byte| **byte == b'\n').count() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numstat_and_name_status_are_joined_by_path() {
        let numstat = "3\t1\tsrc/a.rs\x00-\t-\tlogo.png\x000\t9\tsrc/gone.rs\x00";
        let name_status = "M\x00src/a.rs\x00M\x00logo.png\x00D\x00src/gone.rs\x00";
        let changes = join_tracked(numstat, name_status).expect("parses");
        assert_eq!(changes.len(), 3);
        assert_eq!((changes[0].added, changes[0].removed), (3, 1));
        assert_eq!(
            (changes[1].added, changes[1].removed),
            (0, 0),
            "binary has no lines"
        );
        assert_eq!(changes[2].status, Status::Deleted);
    }

    #[test]
    fn a_truncated_record_is_an_error() {
        assert!(join_tracked("3\t1", "").is_err());
        assert!(join_tracked("", "M").is_err());
    }
    #[test]
    fn render_lists_the_riskiest_first_and_hides_control_characters() {
        let review = barq_harness::review::rank(vec![
            Change {
                path: "src/auth.rs".into(),
                status: Status::Modified,
                added: 2,
                removed: 1,
            },
            Change {
                path: "docs/a\u{1b}[2Jb.md".into(),
                status: Status::Added,
                added: 5,
                removed: 0,
            },
        ]);
        let text = render("HEAD", &review);
        assert!(text.find("HIGH").expect("high") < text.find("low").expect("low"));
        assert!(!text.contains('\u{1b}'));
        assert!(text.contains("2 files"));
        assert_eq!(
            render("HEAD", &barq_harness::review::rank(Vec::new())),
            "no changes against HEAD\n"
        );
    }
}

//! Risk-ranked review of a change set, so a person reads the riskiest files first.
//!
//! Pure: the caller supplies the changed files. The signals are heuristics on the path, the size
//! and whether any test file changed. They say where to look first, not whether the change is
//! correct, and they do not know which test covers which file.

use serde::Serialize;

/// Lines changed at which a file is called large (medium) and very large (high).
const LARGE_LINES: u64 = 150;
const VERY_LARGE_LINES: u64 = 500;

/// Path words that mark code worth a closer look. Matched as whole words, so `author` and
/// `tokenizer` do not match `auth` and `token`.
const SENSITIVE_WORDS: &[&str] = &[
    "auth",
    "authn",
    "authz",
    "authentication",
    "authorization",
    "secret",
    "secrets",
    "credential",
    "credentials",
    "token",
    "tokens",
    "password",
    "passwords",
    "permission",
    "permissions",
    "sandbox",
    "crypto",
    "keychain",
    "migration",
    "migrations",
    "apikey",
    "apikeys",
    "oauth",
    "jwt",
    "saml",
    "rbac",
    "firewall",
    "encryption",
];

/// Files that change what gets built or installed.
const BUILD_FILES: &[&str] = &[
    "cargo.toml",
    "cargo.lock",
    "build.rs",
    "package.json",
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "dockerfile",
    "pyproject.toml",
    "poetry.lock",
    "requirements.txt",
    "go.mod",
    "go.sum",
    "gemfile",
    "gemfile.lock",
    "makefile",
    "composer.json",
    "composer.lock",
    "pom.xml",
    "build.gradle",
];

const SOURCE_EXTENSIONS: &[&str] = &[
    "rs", "ts", "tsx", "js", "jsx", "py", "go", "java", "kt", "swift", "c", "cc", "cpp", "h", "rb",
    "php", "sh", "sql", "proto", "tf", "cs", "scala", "dart", "vue", "svelte",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Added,
    Modified,
    Deleted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub path: String,
    pub status: Status,
    pub added: u64,
    pub removed: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Risk {
    Low,
    Medium,
    High,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Ranked {
    pub path: String,
    pub status: Status,
    pub added: u64,
    pub removed: u64,
    pub risk: Risk,
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Review {
    /// Highest risk first, then the largest change, then the path.
    pub ranked: Vec<Ranked>,
    pub source_files_changed: usize,
    pub test_files_changed: usize,
}

pub fn rank(changes: Vec<Change>) -> Review {
    // A deleted test cannot cover new code, so it must not clear the "no test changed" flag.
    let test_files_changed = changes
        .iter()
        .filter(|c| is_test(&c.path) && c.status != Status::Deleted)
        .count();
    let source_files_changed = changes
        .iter()
        .filter(|c| is_source(&c.path) && !is_test(&c.path))
        .count();
    let mut ranked: Vec<Ranked> = changes
        .into_iter()
        .map(|change| rank_one(change, test_files_changed))
        .collect();
    ranked.sort_by(|a, b| {
        b.risk
            .cmp(&a.risk)
            .then((b.added + b.removed).cmp(&(a.added + a.removed)))
            .then_with(|| a.path.cmp(&b.path))
    });
    Review {
        ranked,
        source_files_changed,
        test_files_changed,
    }
}

fn rank_one(change: Change, test_files_changed: usize) -> Ranked {
    let mut found: Vec<(Risk, String)> = Vec::new();
    let lines = change.added + change.removed;

    if let Some(word) = sensitive_word(&change.path) {
        found.push((Risk::High, format!("touches `{word}` code")));
    }
    if is_build_file(&change.path) {
        found.push((Risk::High, "changes what is built or installed".to_string()));
    }
    if change.path.starts_with(".github/workflows/") {
        found.push((Risk::High, "changes CI".to_string()));
    }
    if is_test(&change.path) && change.status == Status::Deleted {
        found.push((Risk::High, "a test file was deleted".to_string()));
    }
    if lines >= VERY_LARGE_LINES {
        found.push((Risk::High, format!("very large change ({lines} lines)")));
    } else if lines >= LARGE_LINES {
        found.push((Risk::Medium, format!("large change ({lines} lines)")));
    }
    let source_changed = is_source(&change.path) && !is_test(&change.path);
    if source_changed && change.status != Status::Deleted && test_files_changed == 0 {
        found.push((
            Risk::Medium,
            "no test file changed in this diff".to_string(),
        ));
    }

    let risk = found
        .iter()
        .map(|(risk, _)| *risk)
        .max()
        .unwrap_or(Risk::Low);
    Ranked {
        path: change.path,
        status: change.status,
        added: change.added,
        removed: change.removed,
        risk,
        reasons: found.into_iter().map(|(_, reason)| reason).collect(),
    }
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn is_build_file(path: &str) -> bool {
    let name = file_name(path).to_ascii_lowercase();
    // `Dockerfile.prod`, `Dockerfile.dev`: the suffix names the variant.
    BUILD_FILES.contains(&name.as_str()) || name.starts_with("dockerfile.")
}

fn is_source(path: &str) -> bool {
    file_name(path)
        .rsplit_once('.')
        .is_some_and(|(_, ext)| SOURCE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
}

fn is_test(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let in_test_dir = lower
        .split('/')
        .rev()
        .skip(1)
        .any(|dir| matches!(dir, "test" | "tests" | "__tests__" | "spec" | "specs"));
    let name = file_name(&lower);
    let stem = name.split('.').next().unwrap_or(name);
    in_test_dir
        || stem.starts_with("test_")
        || stem.ends_with("_test")
        || name.contains(".test.")
        || name.contains(".spec.")
}

fn sensitive_word(path: &str) -> Option<String> {
    words(path)
        .into_iter()
        .find(|word| SENSITIVE_WORDS.contains(&word.as_str()))
}

/// Splits a path into lowercase words at separators and at lower-to-upper case changes, so
/// `AuthService.ts` gives `auth` and `service`.
fn words(path: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut previous_lower = false;
    for ch in path.chars() {
        if !ch.is_alphanumeric() {
            push_word(&mut words, &mut current);
            previous_lower = false;
            continue;
        }
        if ch.is_uppercase() && previous_lower {
            push_word(&mut words, &mut current);
        }
        current.extend(ch.to_lowercase());
        previous_lower = ch.is_lowercase();
    }
    push_word(&mut words, &mut current);
    words
}

fn push_word(words: &mut Vec<String>, current: &mut String) {
    if !current.is_empty() {
        words.push(std::mem::take(current));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(path: &str, status: Status, added: u64, removed: u64) -> Change {
        Change {
            path: path.to_string(),
            status,
            added,
            removed,
        }
    }

    fn modified(path: &str, lines: u64) -> Change {
        change(path, Status::Modified, lines, 0)
    }

    fn reviewed(changes: Vec<Change>, path: &str) -> Ranked {
        rank(changes)
            .ranked
            .into_iter()
            .find(|ranked| ranked.path == path)
            .expect("path is in the review")
    }

    #[test]
    fn auth_code_is_high_risk_even_when_small() {
        let found = reviewed(
            vec![
                modified("src/auth/login.rs", 3),
                modified("tests/login.rs", 3),
            ],
            "src/auth/login.rs",
        );
        assert_eq!(found.risk, Risk::High);
        assert!(found.reasons.iter().any(|reason| reason.contains("`auth`")));
    }

    #[test]
    fn sensitive_words_match_whole_words_only() {
        let changes = vec![modified("src/author.rs", 3), modified("tests/a_test.rs", 1)];
        assert_eq!(reviewed(changes, "src/author.rs").risk, Risk::Low);
        let tokenizer = vec![
            modified("src/tokenizer.rs", 3),
            modified("tests/a_test.rs", 1),
        ];
        assert_eq!(reviewed(tokenizer, "src/tokenizer.rs").risk, Risk::Low);
    }

    #[test]
    fn camel_case_paths_are_split_into_words() {
        let changes = vec![
            modified("web/AuthService.ts", 3),
            modified("web/a.test.ts", 1),
        ];
        assert_eq!(reviewed(changes, "web/AuthService.ts").risk, Risk::High);
    }

    #[test]
    fn build_files_and_ci_are_high_risk() {
        let changes = vec![
            modified("Cargo.lock", 2),
            modified("crates/x/Cargo.toml", 1),
            modified(".github/workflows/ci.yml", 1),
        ];
        let review = rank(changes);
        assert!(review.ranked.iter().all(|ranked| ranked.risk == Risk::High));
    }

    #[test]
    fn other_ecosystems_manifests_and_sensitive_names_are_not_missed() {
        for (path, expected) in [
            ("pyproject.toml", Risk::High),
            ("go.mod", Risk::High),
            ("deploy/Dockerfile.prod", Risk::High),
            ("deploy/apikeys.yaml", Risk::High),
            ("web/OAuthClient.ts", Risk::High),
            ("db/schema.sql", Risk::Medium),
            ("api/user.proto", Risk::Medium),
        ] {
            let found = reviewed(vec![modified(path, 4)], path);
            assert_eq!(found.risk, expected, "{path}");
        }
        // A changed test in the same diff clears the "no test changed" flag.
        let with_test = reviewed(
            vec![modified("db/schema.sql", 4), modified("tests/t.rs", 1)],
            "db/schema.sql",
        );
        assert_eq!(with_test.risk, Risk::Low);
    }

    #[test]
    fn a_deleted_test_is_high_risk() {
        let found = reviewed(
            vec![change("tests/it.rs", Status::Deleted, 0, 40)],
            "tests/it.rs",
        );
        assert_eq!(found.risk, Risk::High);
        assert!(found.reasons[0].contains("deleted"));
    }

    #[test]
    fn size_sets_medium_then_high() {
        let tests = modified("tests/t.rs", 1);
        let medium = reviewed(vec![modified("src/a.rs", 150), tests.clone()], "src/a.rs");
        let high = reviewed(vec![modified("src/a.rs", 500), tests], "src/a.rs");
        assert_eq!((medium.risk, high.risk), (Risk::Medium, Risk::High));
    }

    #[test]
    fn source_changes_with_no_test_change_are_flagged_and_stop_being_flagged_with_one() {
        let alone = reviewed(vec![modified("src/a.rs", 5)], "src/a.rs");
        assert_eq!(alone.risk, Risk::Medium);
        assert!(alone.reasons[0].contains("no test file changed"));

        let with_test = reviewed(
            vec![modified("src/a.rs", 5), modified("tests/a.rs", 5)],
            "src/a.rs",
        );
        assert_eq!(with_test.risk, Risk::Low);
        assert!(with_test.reasons.is_empty());
    }

    #[test]
    fn a_deleted_test_does_not_count_as_a_test_that_covers_new_code() {
        let review = rank(vec![
            modified("src/new.rs", 5),
            change("tests/old.rs", Status::Deleted, 0, 9),
        ]);
        assert_eq!(review.test_files_changed, 0);
        let new_code = review
            .ranked
            .iter()
            .find(|r| r.path == "src/new.rs")
            .expect("new.rs");
        assert_eq!(new_code.risk, Risk::Medium);
    }

    #[test]
    fn docs_only_changes_are_low_risk_and_deleting_source_is_not_flagged_for_tests() {
        let review = rank(vec![
            modified("docs/BARQ.md", 40),
            change("src/old.rs", Status::Deleted, 0, 20),
        ]);
        assert!(review.ranked.iter().all(|ranked| ranked.risk == Risk::Low));
    }

    #[test]
    fn test_paths_are_recognised_by_directory_and_by_name() {
        for path in [
            "crates/x/tests/it.rs",
            "src/a_test.rs",
            "src/test_a.py",
            "web/a.test.ts",
            "web/a.spec.tsx",
            "web/__tests__/a.ts",
        ] {
            assert!(is_test(path), "{path}");
        }
        for path in ["src/latest.rs", "src/contest.rs", "src/attest.rs"] {
            assert!(!is_test(path), "{path}");
        }
    }

    #[test]
    fn ranking_puts_high_first_then_larger_changes_then_path() {
        let review = rank(vec![
            modified("src/z.rs", 10),
            modified("src/a.rs", 10),
            modified("src/big.rs", 200),
            modified("src/auth.rs", 1),
        ]);
        let order: Vec<&str> = review.ranked.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(order, ["src/auth.rs", "src/big.rs", "src/a.rs", "src/z.rs"]);
    }

    #[test]
    fn an_empty_change_set_is_an_empty_review() {
        let review = rank(Vec::new());
        assert!(review.ranked.is_empty());
        assert_eq!(
            (review.source_files_changed, review.test_files_changed),
            (0, 0)
        );
    }
}

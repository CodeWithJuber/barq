//! Today's Mizan spend, kept on disk so every daemon (one per open window) and the separate
//! `cockpit-status` process the UI polls read one figure, and so the daily cap survives a restart.
//!
//! One JSON line per charge, appended. An append needs no lock, so two daemons cannot lose each
//! other's charges the way a read-modify-write file would. A "day" is the machine's local date
//! (Asia/Dubai on the owner's machine).
//!
//! shortcut: the file grows by one short line per turn and is never pruned; rotate it if it
//! passes a few MB. Task spend is not stored here: a task has no stable id yet (every daemon's
//! first session is `barq-session-1`), so it stays per-daemon in memory.

use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use barq_router::{BudgetCaps, HardBudgetBreaker, RouterError};
use serde::{Deserialize, Serialize};

use crate::contract_gates;

const LEDGER_FILE: &str = "spend-ledger.jsonl";

#[derive(Serialize, Deserialize)]
struct Entry {
    day: String,
    usd: f64,
}

pub fn ledger_in(data_dir: &Path) -> PathBuf {
    data_dir.join(LEDGER_FILE)
}

/// Where the ledger lives for a real run. Unit tests get `None` so that no test can charge the
/// owner's real daily cap; they pass a temp path explicitly.
pub fn default_path() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    match contract_gates::data_dir() {
        Ok(dir) => Some(ledger_in(&dir)),
        Err(error) => {
            tracing::warn!(%error, "no data directory: daily spend will not survive a restart");
            None
        }
    }
}

pub fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

/// Sum of the charges recorded for `day`. A missing file is a day with no spend (`Some(0.0)`); a
/// file that exists but cannot be read is `None`, so a caller keeps what it already knows instead
/// of treating a read error as "nothing spent". A malformed line is skipped, not fatal: one torn
/// write must not wipe out the rest of the day.
pub fn daily_total(path: &Path, day: &str) -> Option<f64> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Some(0.0),
        Err(error) => {
            tracing::warn!(%error, path = %path.display(), "could not read the spend ledger");
            return None;
        }
    };
    // Not `.sum()`: an empty `f64` sum is `-0.0`, which the home card printed as "$-0.00".
    let total = text
        .lines()
        .filter_map(|line| serde_json::from_str::<Entry>(line).ok())
        .filter(|entry| entry.day == day && entry.usd.is_finite() && entry.usd >= 0.0)
        .fold(0.0, |sum, entry| sum + entry.usd);
    Some(total)
}

pub fn append(path: &Path, day: &str, usd: f64) -> io::Result<()> {
    if !usd.is_finite() || usd < 0.0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a charge must be a finite, non-negative amount",
        ));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut line = serde_json::to_string(&Entry {
        day: day.to_string(),
        usd,
    })
    .map_err(io::Error::other)?;
    line.push('\n');
    // One write_all of a short line: O_APPEND keeps concurrent writers' lines whole.
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(line.as_bytes())
}

/// The breaker every daemon and the status command start from: configured caps, plus whatever
/// has already been spent today.
pub fn seeded_breaker(
    caps: &BudgetCaps,
    ledger: Option<&Path>,
) -> Result<HardBudgetBreaker, RouterError> {
    let mut breaker = HardBudgetBreaker::from_caps(caps)?;
    if let Some(spent) = ledger.and_then(|path| daily_total(path, &today())) {
        breaker.daily_spent_usd = spent;
    }
    Ok(breaker)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn ledger(dir: &TempDir) -> PathBuf {
        dir.path().join("nested").join(LEDGER_FILE)
    }

    #[test]
    fn two_writers_and_a_reader_agree_on_the_day() {
        let dir = TempDir::new().expect("dir");
        let path = ledger(&dir);
        append(&path, "2026-12-20", 0.25).expect("first daemon");
        append(&path, "2026-12-20", 0.5).expect("second daemon");
        assert_eq!(daily_total(&path, "2026-12-20"), Some(0.75));
    }

    #[test]
    fn a_day_with_no_charges_totals_a_positive_zero() {
        let dir = TempDir::new().expect("dir");
        let path = ledger(&dir);
        append(&path, "2026-12-19", 0.5).expect("yesterday only");

        // `-0.0 == 0.0`, so only the sign tells a clean zero from the "$-0.00" the home card showed.
        let total = daily_total(&path, "2026-12-20").expect("readable");
        assert_eq!(total, 0.0);
        assert!(total.is_sign_positive(), "got {total:?}");
        assert_eq!(format!("{total:.2}"), "0.00");
        let no_file = daily_total(&ledger(&TempDir::new().expect("dir")), "2026-12-20").unwrap();
        assert!(no_file.is_sign_positive(), "got {no_file:?}");
    }

    #[test]
    fn another_days_charges_do_not_count() {
        let dir = TempDir::new().expect("dir");
        let path = ledger(&dir);
        append(&path, "2026-12-19", 9.0).expect("yesterday");
        append(&path, "2026-12-20", 0.5).expect("today");
        assert_eq!(daily_total(&path, "2026-12-20"), Some(0.5));
    }

    #[test]
    fn a_torn_line_does_not_zero_the_rest_of_the_day() {
        let dir = TempDir::new().expect("dir");
        let path = ledger(&dir);
        append(&path, "2026-12-20", 0.5).expect("good line");
        let mut file = OpenOptions::new().append(true).open(&path).expect("open");
        file.write_all(b"{\"day\":\"2026-12-20\",\"us\n")
            .expect("torn");
        file.write_all(b"not json at all\n").expect("garbage");
        drop(file);
        append(&path, "2026-12-20", 0.25).expect("later line");
        assert_eq!(daily_total(&path, "2026-12-20"), Some(0.75));
    }

    #[test]
    fn a_missing_ledger_is_zero_but_an_unreadable_one_is_unknown() {
        let dir = TempDir::new().expect("dir");
        assert_eq!(daily_total(&ledger(&dir), "2026-12-20"), Some(0.0));
        // A directory where the file should be: it exists, but cannot be read as text.
        let unreadable = dir.path().join("a-directory");
        fs::create_dir_all(&unreadable).expect("mkdir");
        assert_eq!(daily_total(&unreadable, "2026-12-20"), None);
    }

    #[test]
    fn a_charge_must_be_a_finite_non_negative_amount() {
        let dir = TempDir::new().expect("dir");
        let path = ledger(&dir);
        for bad in [-0.01, f64::NAN, f64::INFINITY] {
            assert!(append(&path, "2026-12-20", bad).is_err(), "{bad}");
        }
        assert!(!path.exists(), "a rejected charge writes nothing");
    }

    #[test]
    fn a_new_breaker_starts_from_what_was_already_spent_today() {
        let dir = TempDir::new().expect("dir");
        let path = ledger(&dir);
        append(&path, &today(), 1.5).expect("earlier charge");
        let caps = BudgetCaps::new(5.0, 25.0, 80).expect("caps");
        let breaker = seeded_breaker(&caps, Some(&path)).expect("breaker");
        assert_eq!(breaker.daily_spent_usd, 1.5);
        assert_eq!(breaker.task_spent_usd, 0.0, "task spend is per daemon");
        assert_eq!(seeded_breaker(&caps, None).expect("b").daily_spent_usd, 0.0);
    }
}

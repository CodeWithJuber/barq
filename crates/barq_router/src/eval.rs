use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EvalTaskRun {
    pub task_id: String,
    pub attempts: Vec<bool>,
    pub cost_usd: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EvalSummary {
    pub suite_sha256: String,
    pub k: usize,
    pub task_count: usize,
    pub pass_at_k: f64,
    pub pass_pow_k: f64,
    pub mean_cost_usd: f64,
}

/// Evaluates `forge eval` multi-run reliability (`pass@k` unbiased estimator and `pass^k`
/// all-k-attempts consistency) over a SHA-256-pinned task suite.
pub fn evaluate_suite(
    suite_sha256: impl Into<String>,
    runs: &[EvalTaskRun],
    k: usize,
) -> EvalSummary {
    let suite_sha256 = suite_sha256.into();
    if runs.is_empty() || k == 0 {
        return EvalSummary {
            suite_sha256,
            k,
            task_count: runs.len(),
            pass_at_k: 0.0,
            pass_pow_k: 0.0,
            mean_cost_usd: 0.0,
        };
    }

    let mut sum_pass_at_k = 0.0;
    let mut sum_pass_pow_k = 0.0;
    let mut sum_cost = 0.0;

    for run in runs {
        let n = run.attempts.len();
        let c = run.attempts.iter().filter(|passed| **passed).count();
        sum_cost += run.cost_usd;

        if n == 0 {
            continue;
        }
        let eff_k = k.min(n);
        let pass_at_k = if n - c < eff_k {
            1.0
        } else {
            1.0 - comb_ratio(n - c, n, eff_k)
        };
        let pass_pow_k = (c as f64 / n as f64).powi(k as i32);
        sum_pass_at_k += pass_at_k;
        sum_pass_pow_k += pass_pow_k;
    }

    let count = runs.len() as f64;
    EvalSummary {
        suite_sha256,
        k,
        task_count: runs.len(),
        pass_at_k: sum_pass_at_k / count,
        pass_pow_k: sum_pass_pow_k / count,
        mean_cost_usd: sum_cost / count,
    }
}

fn comb_ratio(failures: usize, total: usize, k: usize) -> f64 {
    let mut ratio = 1.0;
    for idx in 0..k {
        ratio *= (failures - idx) as f64 / (total - idx) as f64;
    }
    ratio
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct CalibrationOutcome {
    pub predicted_prob: f64,
    pub observed: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CalibrationStatus {
    Anecdotal,
    Uncalibrated,
    Calibrated,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CalibrationScorecard {
    pub outcome_count: usize,
    pub brier_score: f64,
    pub base_rate_brier: f64,
    pub ece: f64,
    pub spiegelhalter_z: f64,
    pub status: CalibrationStatus,
}

pub const HIKMAH_CALIBRATION_MIN_OUTCOMES: usize = 50;
const SPIEGELHALTER_Z_ALPHA_0_05: f64 = 1.96;

/// Computes Hikmah Stack Brier + ECE + Spiegelhalter's Z calibration scorecard.
/// Requires `>= 50` outcomes, `|Z| <= 1.96` (`alpha = 0.05`), and Brier better than base rate.
pub fn score_calibration(outcomes: &[CalibrationOutcome]) -> CalibrationScorecard {
    let count = outcomes.len();
    if count == 0 {
        return CalibrationScorecard {
            outcome_count: 0,
            brier_score: 0.0,
            base_rate_brier: 0.0,
            ece: 0.0,
            spiegelhalter_z: 0.0,
            status: CalibrationStatus::Anecdotal,
        };
    }

    let n = count as f64;
    let base_rate = outcomes.iter().filter(|outcome| outcome.observed).count() as f64 / n;
    let base_rate_brier = base_rate * (1.0 - base_rate);

    let mut brier_sum = 0.0;
    let mut z_num = 0.0;
    let mut z_den = 0.0;
    let mut bins = [(0usize, 0.0f64, 0.0f64); 10];

    for outcome in outcomes {
        let p = outcome.predicted_prob.clamp(0.0, 1.0);
        let y = if outcome.observed { 1.0 } else { 0.0 };
        let diff = y - p;
        brier_sum += diff * diff;

        z_num += diff * (1.0 - 2.0 * p);
        let one_minus_2p = 1.0 - 2.0 * p;
        z_den += one_minus_2p * one_minus_2p * p * (1.0 - p);

        let bin_idx = ((p * 10.0).floor() as usize).min(9);
        bins[bin_idx].0 += 1;
        bins[bin_idx].1 += p;
        bins[bin_idx].2 += y;
    }

    let brier_score = brier_sum / n;
    let spiegelhalter_z = if z_den > 1e-12 {
        z_num / z_den.sqrt()
    } else {
        0.0
    };

    let mut ece = 0.0;
    for (bin_count, prob_sum, obs_sum) in bins {
        if bin_count > 0 {
            let avg_prob = prob_sum / bin_count as f64;
            let avg_obs = obs_sum / bin_count as f64;
            ece += (bin_count as f64 / n) * (avg_obs - avg_prob).abs();
        }
    }

    let status = if count < HIKMAH_CALIBRATION_MIN_OUTCOMES {
        CalibrationStatus::Anecdotal
    } else if spiegelhalter_z.abs() <= SPIEGELHALTER_Z_ALPHA_0_05 && brier_score < base_rate_brier {
        CalibrationStatus::Calibrated
    } else {
        CalibrationStatus::Uncalibrated
    };

    CalibrationScorecard {
        outcome_count: count,
        brier_score,
        base_rate_brier,
        ece,
        spiegelhalter_z,
        status,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileChurnSample {
    pub file_path: String,
    pub lines_added: u64,
    pub lines_deleted: u64,
    pub lines_moved: u64,
    pub duplicated_lines: u64,
    pub lines_churned_within_14d: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DirectoryChurnMetrics {
    pub directory: String,
    pub file_count: usize,
    pub lines_added: u64,
    pub lines_deleted: u64,
    pub lines_moved: u64,
    pub duplicated_lines: u64,
    pub lines_churned_within_14d: u64,
    pub churn_rate: f64,
    pub duplication_rate: f64,
    pub move_refactor_ratio: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChurnTelemetryReport {
    pub directories: Vec<DirectoryChurnMetrics>,
    pub total_lines_added: u64,
    pub overall_churn_rate: f64,
    pub overall_duplication_rate: f64,
    pub high_churn_directories: Vec<String>,
}

#[derive(Default)]
struct DirectoryChurnAccumulator {
    file_count: usize,
    lines_added: u64,
    lines_deleted: u64,
    lines_moved: u64,
    duplicated_lines: u64,
    lines_churned_within_14d: u64,
}

fn normalize_parent_directory(file_path: &str) -> String {
    let normalized = file_path.replace('\\', "/");
    let trimmed = normalized.trim_start_matches("./").trim_end_matches('/');
    match trimmed.rsplit_once('/') {
        Some((parent, _)) => {
            let cleaned_parent = parent.trim_end_matches('/');
            if cleaned_parent.is_empty() {
                ".".to_string()
            } else {
                cleaned_parent.to_string()
            }
        }
        None => ".".to_string(),
    }
}

fn safe_rate(numerator: u64, denominator: u64) -> f64 {
    if denominator == 0 {
        0.0
    } else {
        numerator as f64 / denominator as f64
    }
}

/// Computes GitClear-style per-directory churn, duplication, and move-refactor telemetry.
pub fn analyze_churn_telemetry(
    samples: &[FileChurnSample],
    churn_alert_threshold: f64,
) -> ChurnTelemetryReport {
    let mut grouped: BTreeMap<String, DirectoryChurnAccumulator> = BTreeMap::new();
    let mut total_lines_added = 0u64;
    let mut total_duplicated_lines = 0u64;
    let mut total_lines_churned_within_14d = 0u64;

    for sample in samples {
        let directory = normalize_parent_directory(&sample.file_path);
        let entry = grouped.entry(directory).or_default();
        entry.file_count = entry.file_count.saturating_add(1);
        entry.lines_added = entry.lines_added.saturating_add(sample.lines_added);
        entry.lines_deleted = entry.lines_deleted.saturating_add(sample.lines_deleted);
        entry.lines_moved = entry.lines_moved.saturating_add(sample.lines_moved);
        entry.duplicated_lines = entry
            .duplicated_lines
            .saturating_add(sample.duplicated_lines);
        entry.lines_churned_within_14d = entry
            .lines_churned_within_14d
            .saturating_add(sample.lines_churned_within_14d);

        total_lines_added = total_lines_added.saturating_add(sample.lines_added);
        total_duplicated_lines = total_duplicated_lines.saturating_add(sample.duplicated_lines);
        total_lines_churned_within_14d =
            total_lines_churned_within_14d.saturating_add(sample.lines_churned_within_14d);
    }

    let mut directories = Vec::with_capacity(grouped.len());
    let mut high_churn_directories = Vec::new();

    for (directory, totals) in grouped {
        let churn_rate = safe_rate(totals.lines_churned_within_14d, totals.lines_added);
        let duplication_rate = safe_rate(totals.duplicated_lines, totals.lines_added);
        let move_denominator = totals.lines_moved.saturating_add(totals.lines_added);
        let move_refactor_ratio = safe_rate(totals.lines_moved, move_denominator);

        if totals.lines_added > 0 && churn_rate >= churn_alert_threshold {
            high_churn_directories.push(directory.clone());
        }

        directories.push(DirectoryChurnMetrics {
            directory,
            file_count: totals.file_count,
            lines_added: totals.lines_added,
            lines_deleted: totals.lines_deleted,
            lines_moved: totals.lines_moved,
            duplicated_lines: totals.duplicated_lines,
            lines_churned_within_14d: totals.lines_churned_within_14d,
            churn_rate,
            duplication_rate,
            move_refactor_ratio,
        });
    }

    ChurnTelemetryReport {
        directories,
        total_lines_added,
        overall_churn_rate: safe_rate(total_lines_churned_within_14d, total_lines_added),
        overall_duplication_rate: safe_rate(total_duplicated_lines, total_lines_added),
        high_churn_directories,
    }
}

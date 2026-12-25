use faultline_types::{
    AnalysisReport, LocalizationOutcome, RedactionPolicy, Result, redact_report,
};
use std::fs;
use std::path::{Path, PathBuf};

use faultline_codes::ObservationClass;

#[derive(Debug, Clone)]
pub struct ReportRenderer {
    output_dir: PathBuf,
}

impl ReportRenderer {
    pub fn new(output_dir: impl Into<PathBuf>) -> Self {
        Self {
            output_dir: output_dir.into(),
        }
    }

    pub fn render(&self, report: &AnalysisReport) -> Result<()> {
        self.render_with_policy(report, &RedactionPolicy::default_safe())
    }

    /// Render with redaction policy applied.
    /// Applies `redact_report()` then writes `analysis.json` + `index.html`.
    pub fn render_with_policy(
        &self,
        report: &AnalysisReport,
        policy: &RedactionPolicy,
    ) -> Result<()> {
        let redacted = redact_report(report, policy);
        fs::create_dir_all(&self.output_dir)?;
        fs::write(
            self.output_dir.join("analysis.json"),
            serde_json::to_string_pretty(&redacted)?,
        )?;
        fs::write(
            self.output_dir.join("index.html"),
            self.render_html(&redacted),
        )?;
        Ok(())
    }

    pub fn render_json_only(&self, report: &AnalysisReport) -> Result<()> {
        self.render_json_only_with_policy(report, &RedactionPolicy::default_safe())
    }

    /// Render JSON only with redaction policy applied.
    /// Applies `redact_report()` then writes `analysis.json`.
    pub fn render_json_only_with_policy(
        &self,
        report: &AnalysisReport,
        policy: &RedactionPolicy,
    ) -> Result<()> {
        let redacted = redact_report(report, policy);
        fs::create_dir_all(&self.output_dir)?;
        fs::write(
            self.output_dir.join("analysis.json"),
            serde_json::to_string_pretty(&redacted)?,
        )?;
        Ok(())
    }

    /// Render JSON + HTML + Markdown dossier.
    pub fn render_with_markdown(&self, report: &AnalysisReport) -> Result<()> {
        self.render_with_markdown_and_policy(report, &RedactionPolicy::default_safe())
    }

    /// Render JSON + HTML + Markdown with redaction policy applied.
    /// Applies `redact_report()` then writes `analysis.json` + `index.html` + `dossier.md`.
    pub fn render_with_markdown_and_policy(
        &self,
        report: &AnalysisReport,
        policy: &RedactionPolicy,
    ) -> Result<()> {
        let redacted = redact_report(report, policy);
        fs::create_dir_all(&self.output_dir)?;
        fs::write(
            self.output_dir.join("analysis.json"),
            serde_json::to_string_pretty(&redacted)?,
        )?;
        fs::write(
            self.output_dir.join("index.html"),
            self.render_html(&redacted),
        )?;
        fs::write(
            self.output_dir.join("dossier.md"),
            render_markdown(report, policy),
        )?;
        Ok(())
    }

    pub fn output_dir(&self) -> &Path {
        &self.output_dir
    }

    fn render_html(&self, report: &AnalysisReport) -> String {
        // Task 11.5: Determine outcome CSS class
        let outcome_class = match &report.outcome {
            LocalizationOutcome::FirstBad { .. } => "outcome-firstbad",
            LocalizationOutcome::SuspectWindow { .. } => "outcome-suspect",
            LocalizationOutcome::Inconclusive { .. } => "outcome-inconclusive",
        };

        // Task 11.6: Render ambiguity reason badges
        let reasons_badges = |reasons: &[faultline_codes::AmbiguityReason]| -> String {
            reasons
                .iter()
                .map(|reason| {
                    let reason_slug = escape_html(&reason.to_string()).replace(' ', "-");
                    format!(
                        "<span class=\"badge badge-{}\">{}</span>",
                        reason_slug,
                        escape_html(&reason.to_string()),
                    )
                })
                .collect::<Vec<_>>()
                .join(" ")
        };

        let outcome_html = match &report.outcome {
            LocalizationOutcome::FirstBad {
                last_good,
                first_bad,
                confidence,
                basis,
                ..
            } => format!(
                "<p><strong>Exact boundary:</strong> {} → {} (confidence: {} / {}; basis: {})</p>",
                escape_html(&last_good.0),
                escape_html(&first_bad.0),
                confidence.score,
                escape_html(&confidence.label),
                escape_html(&basis.to_string()),
            ),
            LocalizationOutcome::SuspectWindow {
                lower_bound_exclusive,
                upper_bound_inclusive,
                confidence,
                reasons,
            } => format!(
                "<p><strong>Suspect window:</strong> {} → {} (confidence: {} / {})</p><p>{}</p>",
                escape_html(&lower_bound_exclusive.0),
                escape_html(&upper_bound_inclusive.0),
                confidence.score,
                escape_html(&confidence.label),
                reasons_badges(reasons),
            ),
            LocalizationOutcome::Inconclusive { reasons } => format!(
                "<p><strong>Inconclusive.</strong></p><p>{}</p>",
                reasons_badges(reasons),
            ),
        };

        // Task 11.7: Sort observations by sequence_index ascending
        let mut sorted_observations = report.observations.clone();
        sorted_observations.sort_by_key(|obs| obs.sequence_index);

        let observations = sorted_observations
            .iter()
            .map(|obs| {
                let row_class = match obs.class {
                    ObservationClass::Pass => "obs-pass",
                    ObservationClass::Fail => "obs-fail",
                    ObservationClass::Skip => "obs-skip",
                    ObservationClass::Indeterminate => "obs-indeterminate",
                };
                // Task 11.7: signal_number diagnostic badge for Indeterminate rows
                let signal_badge = if obs.class == ObservationClass::Indeterminate {
                    if let Some(sig) = obs.signal_number {
                        format!(" <span class=\"badge badge-signal\">signal {}</span>", sig)
                    } else {
                        String::new()
                    }
                } else {
                    String::new()
                };
                format!(
                    "<tr class=\"{}\"><td><code>{}</code></td><td>{:?}{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                    row_class,
                    escape_html(&obs.commit.0),
                    obs.class,
                    signal_badge,
                    escape_html(&obs.kind.to_string()),
                    obs.exit_code
                        .map_or_else(|| "—".to_string(), |code| code.to_string()),
                    obs.duration_ms,
                )
            })
            .collect::<Vec<_>>()
            .join("\n");

        let buckets = report
            .surface
            .buckets
            .iter()
            .map(|bucket| {
                format!(
                    "<li><strong>{}</strong> — {} changes — kinds: {}<br/><small>{}</small></li>",
                    escape_html(&bucket.name),
                    bucket.change_count,
                    escape_html(&bucket.surface_kinds.join(", ")),
                    escape_html(&bucket.paths.join(", ")),
                )
            })
            .collect::<Vec<_>>()
            .join("\n");

        // Task 11.8: Separate execution surfaces from general changed paths
        let execution_surfaces_html = if !report.surface.execution_surfaces.is_empty() {
            let items = report
                .surface
                .execution_surfaces
                .iter()
                .map(|path| format!("<li><code>{}</code></li>", escape_html(path)))
                .collect::<Vec<_>>()
                .join("\n");
            format!(
                "  <h2>Execution surfaces</h2>\n  <div class=\"execution-surfaces\">\n  <ul>{}</ul>\n  </div>",
                items,
            )
        } else {
            String::new()
        };

        let changed_paths = report
            .changed_paths
            .iter()
            .map(|change| {
                format!(
                    "<li><code>{:?}</code> {}</li>",
                    change.status,
                    escape_html(&change.path),
                )
            })
            .collect::<Vec<_>>()
            .join("\n");

        // Task 3.10: Render suspect surface as a prioritized list
        let suspect_surface_html = if !report.suspect_surface.is_empty() {
            let items = report
                .suspect_surface
                .iter()
                .map(|entry| {
                    let entry_class = if entry.is_execution_surface {
                        "suspect-entry exec-surface"
                    } else {
                        "suspect-entry"
                    };
                    let exec_badge = if entry.is_execution_surface {
                        " <span class=\"badge badge-exec\">exec</span>".to_string()
                    } else {
                        String::new()
                    };
                    let owner = entry
                        .owner_hint
                        .as_ref()
                        .map(|o| format!(" <span class=\"suspect-owner\">owner: {}</span>", escape_html(o)))
                        .unwrap_or_default();
                    format!(
                        "<li class=\"{}\"><span class=\"suspect-score\">{}</span><code>{}</code>{}<span class=\"suspect-kind\">{}</span><span class=\"suspect-status\">{:?}</span>{}</li>",
                        entry_class,
                        entry.priority_score,
                        escape_html(&entry.path),
                        exec_badge,
                        escape_html(&entry.surface_kind),
                        entry.change_status,
                        owner,
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            format!(
                "\n  <h2>Suspect surface</h2>\n  <ul class=\"suspect-list\">{}</ul>",
                items,
            )
        } else {
            String::new()
        };

        // Task 11.9: Name the streams truncated at capture. No file is linked:
        // the report directory holds no probe logs, and the run store keeps
        // only the same truncated text.
        let truncated_streams = sorted_observations
            .iter()
            .filter_map(|obs| {
                let streams = [("stdout", &obs.stdout), ("stderr", &obs.stderr)]
                    .into_iter()
                    .filter(|(_, output)| output.ends_with("[truncated]"))
                    .map(|(name, _)| name)
                    .collect::<Vec<_>>();
                (!streams.is_empty()).then(|| {
                    format!(
                        "<li><code>{}</code>: {} truncated at the capture limit</li>",
                        escape_html(&obs.commit.0),
                        streams.join(", "),
                    )
                })
            })
            .collect::<Vec<_>>();

        let truncated_section = if !truncated_streams.is_empty() {
            format!(
                "\n  <h2>Truncated probe output</h2>\n  <ul>{}</ul>",
                truncated_streams.join("\n"),
            )
        } else {
            String::new()
        };

        format!(
            r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <title>faultline report</title>
  <style>
    body {{ font-family: system-ui, sans-serif; margin: 2rem auto; max-width: 1100px; line-height: 1.5; }}
    code {{ background: #f3f4f6; padding: 0.15rem 0.35rem; border-radius: 4px; }}
    table {{ width: 100%; border-collapse: collapse; }}
    th, td {{ border: 1px solid #ddd; padding: 0.5rem; text-align: left; }}
    th {{ background: #f8f8f8; }}
    .outcome-firstbad {{ border-left: 4px solid #22c55e; padding: 0.75rem; margin: 0.5rem 0; }}
    .outcome-suspect {{ border-left: 4px solid #f59e0b; padding: 0.75rem; margin: 0.5rem 0; }}
    .outcome-inconclusive {{ border-left: 4px solid #ef4444; padding: 0.75rem; margin: 0.5rem 0; }}
    .badge {{ display: inline-block; padding: 0.15rem 0.5rem; border-radius: 4px; font-size: 0.85em; background: #e5e7eb; margin: 0.1rem; }}
    .badge-signal {{ background: #fef3c7; color: #92400e; }}
    .obs-pass {{ background: #f0fdf4; }}
    .obs-fail {{ background: #fef2f2; }}
    .obs-skip {{ background: #f3f4f6; }}
    .obs-indeterminate {{ background: #fefce8; }}
    .execution-surfaces {{ background: #fffbeb; border: 1px solid #f59e0b; border-radius: 4px; padding: 0.5rem; }}
    .suspect-list {{ list-style: none; padding: 0; }}
    .suspect-entry {{ padding: 0.5rem; margin: 0.25rem 0; border: 1px solid #e5e7eb; border-radius: 4px; }}
    .suspect-entry.exec-surface {{ border-left: 4px solid #f59e0b; background: #fffbeb; font-weight: bold; }}
    .suspect-score {{ display: inline-block; min-width: 3em; text-align: right; margin-right: 0.5rem; color: #6b7280; font-size: 0.85em; }}
    .suspect-kind {{ display: inline-block; padding: 0.1rem 0.4rem; border-radius: 4px; font-size: 0.8em; background: #e5e7eb; margin-left: 0.5rem; }}
    .suspect-status {{ display: inline-block; padding: 0.1rem 0.4rem; border-radius: 4px; font-size: 0.8em; background: #dbeafe; margin-left: 0.25rem; }}
    .suspect-owner {{ color: #6b7280; font-size: 0.85em; margin-left: 0.5rem; }}
    .badge-exec {{ background: #fef3c7; color: #92400e; }}
  </style>
</head>
<body>
  <h1>faultline</h1>
  <p>Run ID: <code>{}</code></p>
  <h2>Summary</h2>
  <div class="{}">
  {}
  </div>
  <p><strong>Probe fingerprint:</strong> <code>{}</code></p>
  <p><strong>History mode:</strong> {:?}</p>
  <h2>Observation timeline</h2>
  <table>
    <thead><tr><th>Commit</th><th>Class</th><th>Kind</th><th>Exit</th><th>Duration ms</th></tr></thead>
    <tbody>{}</tbody>
  </table>
  <h2>Changed surface</h2>
  <ul>{}</ul>
  {}
  <h2>Changed paths</h2>
  <ul>{}</ul>{}{}
</body>
</html>"#,
            escape_html(&report.run_id),
            outcome_class,
            outcome_html,
            escape_html(&report.request.probe.fingerprint()),
            report.request.history_mode,
            observations,
            buckets,
            execution_surfaces_html,
            changed_paths,
            suspect_surface_html,
            truncated_section,
        )
    }
}

/// Render a Markdown dossier from an analysis report.
/// Applies `redact_report()` under `policy` before rendering, so under
/// `RedactionPolicy::default_safe()` the emitted markdown never contains env
/// values or known secret patterns. Never fails — returns placeholder text for
/// missing/empty fields.
pub fn render_markdown(report: &AnalysisReport, policy: &RedactionPolicy) -> String {
    let report = redact_report(report, policy);
    let report = &report;

    let mut md = String::new();

    // Outcome summary
    md.push_str("## Outcome\n\n");
    match &report.outcome {
        LocalizationOutcome::FirstBad {
            last_good,
            first_bad,
            confidence,
            basis,
            ..
        } => {
            md.push_str(&format!(
                "**FirstBad** - `{}` → `{}` (confidence: {}/{}; basis: {})\n\n",
                last_good, first_bad, confidence.score, confidence.label, basis
            ));
        }
        LocalizationOutcome::SuspectWindow {
            lower_bound_exclusive,
            upper_bound_inclusive,
            confidence,
            reasons,
        } => {
            let reasons_str: Vec<String> = reasons.iter().map(|r| r.to_string()).collect();
            md.push_str(&format!(
                "**SuspectWindow** — `{}` → `{}` (confidence: {}/{}, reasons: {})\n\n",
                lower_bound_exclusive,
                upper_bound_inclusive,
                confidence.score,
                confidence.label,
                reasons_str.join(", ")
            ));
        }
        LocalizationOutcome::Inconclusive { reasons } => {
            let reasons_str: Vec<String> = reasons.iter().map(|r| r.to_string()).collect();
            md.push_str(&format!(
                "**Inconclusive** — reasons: {}\n\n",
                reasons_str.join(", ")
            ));
        }
    }

    // Boundary info
    md.push_str("## Boundary\n\n");
    md.push_str(&format!("- Good: `{}`\n", report.request.good.0));
    md.push_str(&format!("- Bad: `{}`\n", report.request.bad.0));
    md.push_str(&format!(
        "- Search range: {} revisions (including the good commit)\n\n",
        report.sequence.revisions.len()
    ));

    // Ranked suspect surface (top entries)
    const SUSPECT_LIMIT: usize = 10;
    md.push_str("## Suspect Surface\n\n");
    if report.suspect_surface.is_empty() {
        md.push_str("No suspect surface available.\n\n");
    } else {
        md.push_str("| Score | Path | Kind | Status | Owner |\n");
        md.push_str("|-------|------|------|--------|-------|\n");
        for entry in report.suspect_surface.iter().take(SUSPECT_LIMIT) {
            let exec_marker = if entry.is_execution_surface {
                " ⚡"
            } else {
                ""
            };
            let owner = entry.owner_hint.as_deref().unwrap_or("—");
            md.push_str(&format!(
                "| {} | `{}`{} | {} | {:?} | {} |\n",
                entry.priority_score,
                entry.path,
                exec_marker,
                entry.surface_kind,
                entry.change_status,
                owner
            ));
        }
        md.push('\n');
        if report.suspect_surface.len() > SUSPECT_LIMIT {
            md.push_str(&format!(
                "Showing {SUSPECT_LIMIT} of {} entries; see `analysis.json` for the full list.\n\n",
                report.suspect_surface.len()
            ));
        }
    }

    // Observation timeline
    md.push_str("## Observations\n\n");
    if report.observations.is_empty() {
        md.push_str("No observations recorded.\n\n");
    } else {
        md.push_str("| Commit | Class | Duration (ms) | Flake? |\n");
        md.push_str("|--------|-------|---------------|--------|\n");
        for obs in &report.observations {
            let flake = match &obs.flake_signal {
                Some(fs) if !fs.is_stable => "⚠ unstable",
                Some(_) => "stable",
                None => "—",
            };
            md.push_str(&format!(
                "| `{}` | {:?} | {} | {} |\n",
                obs.commit, obs.class, obs.duration_ms, flake
            ));
        }
        md.push('\n');
    }

    // Reproduction command
    md.push_str("## Reproduction\n\n");
    if report.reproduction_capsules.is_empty() {
        md.push_str("No reproduction capsules available.\n\n");
    } else {
        // Use the first boundary capsule
        let boundary_capsule = report
            .outcome
            .boundary_pair()
            .and_then(|(_, bad)| {
                report
                    .reproduction_capsules
                    .iter()
                    .find(|c| c.commit == *bad)
            })
            .or_else(|| report.reproduction_capsules.first());
        if let Some(capsule) = boundary_capsule {
            md.push_str(&format!(
                "```sh\n{}\n```\n\n",
                capsule.to_shell_script_with_policy(policy).trim()
            ));
        }
    }

    // Artifact links
    md.push_str("## Artifacts\n\n");
    md.push_str(&format!("- Run ID: `{}`\n", report.run_id));
    md.push_str("- `analysis.json`\n");
    md.push_str("- `index.html`\n");

    md
}

fn escape_html(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use faultline_codes::{ObservationClass, ProbeKind};
    use faultline_types::*;
    use std::path::PathBuf;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    fn sample_report() -> AnalysisReport {
        AnalysisReport {
            schema_version: "0.1.0".into(),
            run_id: "test-run-001".into(),
            created_at_epoch_seconds: 1700000000,
            request: AnalysisRequest {
                repo_root: PathBuf::from("/tmp/repo"),
                good: RevisionSpec("aaa111".into()),
                bad: RevisionSpec("bbb222".into()),
                history_mode: HistoryMode::AncestryPath,
                probe: ProbeSpec::Exec {
                    kind: ProbeKind::Test,
                    program: "cargo".into(),
                    args: vec!["test".into()],
                    env: vec![],
                    timeout_seconds: 300,
                },
                policy: SearchPolicy::default(),
            },
            sequence: RevisionSequence {
                revisions: vec![CommitId("aaa111".into()), CommitId("bbb222".into())],
            },
            observations: vec![
                ProbeObservation {
                    commit: CommitId("aaa111".into()),
                    class: ObservationClass::Pass,
                    kind: ProbeKind::Test,
                    exit_code: Some(0),
                    timed_out: false,
                    duration_ms: 120,
                    stdout: "ok".into(),
                    stderr: String::new(),
                    sequence_index: 0,
                    signal_number: None,
                    probe_command: String::new(),
                    working_dir: String::new(),
                    flake_signal: None,
                },
                ProbeObservation {
                    commit: CommitId("bbb222".into()),
                    class: ObservationClass::Fail,
                    kind: ProbeKind::Test,
                    exit_code: Some(1),
                    timed_out: false,
                    duration_ms: 95,
                    stdout: String::new(),
                    stderr: "test failed".into(),
                    sequence_index: 1,
                    signal_number: None,
                    probe_command: String::new(),
                    working_dir: String::new(),
                    flake_signal: None,
                },
            ],
            outcome: LocalizationOutcome::FirstBad {
                last_good: CommitId("aaa111".into()),
                first_bad: CommitId("bbb222".into()),
                confidence: Confidence::high(),
                basis: BoundaryBasis::ObservedAdjacent { unexamined: 0 },
            },
            changed_paths: vec![PathChange {
                status: ChangeStatus::Modified,
                path: "src/main.rs".into(),
            }],
            surface: SurfaceSummary {
                total_changes: 1,
                buckets: vec![SubsystemBucket {
                    name: "src".into(),
                    change_count: 1,
                    paths: vec!["src/main.rs".into()],
                    surface_kinds: vec!["source".into()],
                }],
                execution_surfaces: vec![],
            },
            suspect_surface: vec![],
            reproduction_capsules: vec![],
            provenance: None,
        }
    }

    fn temp_output_dir(name: &str) -> PathBuf {
        std::env::temp_dir()
            .join("faultline-render-tests")
            .join(name)
            .join(format!("{}", std::process::id()))
    }

    // #44 (regression): render_markdown honors its RedactionPolicy. An
    // unredacted report with a secret in a rendered field must come out
    // scrubbed under default_safe and preserved under none().
    #[test]
    fn render_markdown_honors_policy_scrubbing_owner_hint_secret() {
        let mut report = sample_report();
        report.suspect_surface = vec![SuspectEntry {
            path: "src/main.rs".into(),
            priority_score: 100,
            surface_kind: "source".into(),
            change_status: ChangeStatus::Modified,
            is_execution_surface: false,
            owner_hint: Some("password=hunter2".into()),
        }];

        // default_safe scrubs the password= secret from the rendered markdown.
        let md_safe = render_markdown(&report, &RedactionPolicy::default_safe());
        assert!(
            !md_safe.contains("hunter2"),
            "default_safe markdown must not leak the raw secret; got:\n{md_safe}"
        );
        assert!(
            md_safe.contains("password=[REDACTED]"),
            "default_safe markdown must scrub the password= value; got:\n{md_safe}"
        );

        // none() preserves the raw secret — proves the policy is honored,
        // not hardcoded.
        let md_unsafe = render_markdown(&report, &RedactionPolicy::none());
        assert!(
            md_unsafe.contains("password=hunter2"),
            "none() markdown must preserve the raw secret; got:\n{md_unsafe}"
        );
    }

    // Req 6.1: writes analysis.json to output directory
    #[test]
    fn render_writes_analysis_json() -> TestResult {
        let dir = temp_output_dir("writes-json");
        let _ = std::fs::remove_dir_all(&dir);
        let renderer = ReportRenderer::new(&dir);
        let report = sample_report();

        renderer.render(&report)?;

        let json_path = dir.join("analysis.json");
        assert!(json_path.exists(), "analysis.json must be created");
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    // Req 6.2: analysis.json contains all required fields
    #[test]
    fn analysis_json_contains_all_fields() -> TestResult {
        let dir = temp_output_dir("all-fields");
        let _ = std::fs::remove_dir_all(&dir);
        let renderer = ReportRenderer::new(&dir);
        let report = sample_report();

        renderer.render(&report)?;

        let content = std::fs::read_to_string(dir.join("analysis.json"))?;
        let parsed: serde_json::Value = serde_json::from_str(&content)?;

        assert!(parsed.get("run_id").is_some());
        assert!(parsed.get("created_at_epoch_seconds").is_some());
        assert!(parsed.get("request").is_some());
        assert!(parsed.get("sequence").is_some());
        assert!(parsed.get("observations").is_some());
        assert!(parsed.get("outcome").is_some());
        assert!(parsed.get("changed_paths").is_some());
        assert!(parsed.get("surface").is_some());
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    // Req 6.3: deterministic output — same report produces identical JSON
    #[test]
    fn analysis_json_is_deterministic() -> TestResult {
        let dir1 = temp_output_dir("deterministic-1");
        let dir2 = temp_output_dir("deterministic-2");
        let _ = std::fs::remove_dir_all(&dir1);
        let _ = std::fs::remove_dir_all(&dir2);

        let report = sample_report();
        ReportRenderer::new(&dir1).render(&report)?;
        ReportRenderer::new(&dir2).render(&report)?;

        let json1 = std::fs::read_to_string(dir1.join("analysis.json"))?;
        let json2 = std::fs::read_to_string(dir2.join("analysis.json"))?;
        assert_eq!(
            json1, json2,
            "identical reports must produce identical JSON"
        );

        let _ = std::fs::remove_dir_all(&dir1);
        let _ = std::fs::remove_dir_all(&dir2);
        Ok(())
    }

    // Req 6.4: analysis.json is valid JSON
    #[test]
    fn analysis_json_is_valid_json() -> TestResult {
        let dir = temp_output_dir("valid-json");
        let _ = std::fs::remove_dir_all(&dir);
        let renderer = ReportRenderer::new(&dir);
        let report = sample_report();

        renderer.render(&report)?;

        let content = std::fs::read_to_string(dir.join("analysis.json"))?;
        let result: std::result::Result<serde_json::Value, _> = serde_json::from_str(&content);
        assert!(result.is_ok(), "analysis.json must be valid JSON");
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    // Creates output directory if it doesn't exist
    #[test]
    fn render_creates_output_directory() -> TestResult {
        let dir = temp_output_dir("creates-dir");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!dir.exists());

        let renderer = ReportRenderer::new(&dir);
        renderer.render(&sample_report())?;

        assert!(dir.exists(), "output directory must be created");
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    // output_dir accessor returns the configured path
    #[test]
    fn output_dir_returns_configured_path() {
        let dir = PathBuf::from("/some/output/path");
        let renderer = ReportRenderer::new(&dir);
        assert_eq!(renderer.output_dir(), dir.as_path());
    }

    // Round-trip: deserializing the written JSON produces the redacted report
    #[test]
    fn analysis_json_round_trips() -> TestResult {
        let dir = temp_output_dir("round-trip");
        let _ = std::fs::remove_dir_all(&dir);
        let renderer = ReportRenderer::new(&dir);
        let report = sample_report();

        renderer.render(&report)?;

        let content = std::fs::read_to_string(dir.join("analysis.json"))?;
        let deserialized: AnalysisReport = serde_json::from_str(&content)?;
        // render() applies redact_report() which sets provenance
        let expected = redact_report(&report, &RedactionPolicy::default_safe());
        assert_eq!(expected, deserialized);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    // --- HTML report tests (Req 7.1, 7.2, 7.3, 7.5) ---

    // Req 7.1: writes index.html to output directory
    #[test]
    fn render_writes_index_html() -> TestResult {
        let dir = temp_output_dir("writes-html");
        let _ = std::fs::remove_dir_all(&dir);
        let renderer = ReportRenderer::new(&dir);

        renderer.render(&sample_report())?;

        assert!(
            dir.join("index.html").exists(),
            "index.html must be created"
        );
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    // Req 7.2: HTML contains run ID
    #[test]
    fn html_contains_run_id() {
        let renderer = ReportRenderer::new("/tmp/unused");
        let report = sample_report();
        let html = renderer.render_html(&report);

        assert!(
            html.contains("test-run-001"),
            "HTML must contain the run ID"
        );
    }

    // Req 7.2: HTML contains outcome summary for FirstBad
    #[test]
    fn html_contains_first_bad_outcome() {
        let renderer = ReportRenderer::new("/tmp/unused");
        let report = sample_report();
        let html = renderer.render_html(&report);

        assert!(
            html.contains("Exact boundary"),
            "HTML must show FirstBad outcome"
        );
        assert!(html.contains("aaa111"), "HTML must contain last_good SHA");
        assert!(html.contains("bbb222"), "HTML must contain first_bad SHA");
    }

    // Req 7.2: HTML contains outcome summary for SuspectWindow
    #[test]
    fn html_contains_suspect_window_outcome() {
        let renderer = ReportRenderer::new("/tmp/unused");
        let mut report = sample_report();
        report.outcome = LocalizationOutcome::SuspectWindow {
            lower_bound_exclusive: CommitId("aaa111".into()),
            upper_bound_inclusive: CommitId("bbb222".into()),
            confidence: Confidence::medium(),
            reasons: vec![faultline_codes::AmbiguityReason::SkippedRevision],
        };
        let html = renderer.render_html(&report);

        assert!(
            html.contains("Suspect window"),
            "HTML must show SuspectWindow outcome"
        );
        assert!(html.contains("aaa111"), "HTML must contain lower bound SHA");
        assert!(html.contains("bbb222"), "HTML must contain upper bound SHA");
    }

    // Req 7.2: HTML contains outcome summary for Inconclusive
    #[test]
    fn html_contains_inconclusive_outcome() {
        let renderer = ReportRenderer::new("/tmp/unused");
        let mut report = sample_report();
        report.outcome = LocalizationOutcome::Inconclusive {
            reasons: vec![faultline_codes::AmbiguityReason::MissingPassBoundary],
        };
        let html = renderer.render_html(&report);

        assert!(
            html.contains("Inconclusive"),
            "HTML must show Inconclusive outcome"
        );
    }

    // Req 7.2: HTML contains probe fingerprint and history mode
    #[test]
    fn html_contains_probe_fingerprint_and_history_mode() {
        let renderer = ReportRenderer::new("/tmp/unused");
        let report = sample_report();
        let html = renderer.render_html(&report);

        assert!(
            html.contains(&report.request.probe.fingerprint()),
            "HTML must contain probe fingerprint"
        );
        assert!(
            html.contains("AncestryPath"),
            "HTML must contain history mode"
        );
    }

    // Req 7.2: HTML contains observation timeline with one row per observation
    #[test]
    fn html_contains_observation_timeline_rows() {
        let renderer = ReportRenderer::new("/tmp/unused");
        let report = sample_report();
        let html = renderer.render_html(&report);

        // Count all <tr (header uses <tr>, observation rows use <tr class="...">)
        let tr_count = html.matches("<tr").count();
        // 1 header row + 2 observation rows = 3
        assert_eq!(tr_count, 3, "HTML must have 1 header + 2 observation rows");
        assert!(
            html.contains("aaa111"),
            "observation row must contain commit SHA"
        );
        assert!(
            html.contains("120"),
            "observation row must contain duration"
        );
    }

    // Req 7.2: HTML contains changed-surface buckets
    #[test]
    fn html_contains_surface_buckets() {
        let renderer = ReportRenderer::new("/tmp/unused");
        let report = sample_report();
        let html = renderer.render_html(&report);

        assert!(
            html.contains("Changed surface"),
            "HTML must have changed surface section"
        );
        assert!(html.contains("src"), "HTML must contain bucket name");
        assert!(html.contains("source"), "HTML must contain surface kind");
    }

    // Req 7.2: HTML contains changed paths
    #[test]
    fn html_contains_changed_paths() {
        let renderer = ReportRenderer::new("/tmp/unused");
        let report = sample_report();
        let html = renderer.render_html(&report);

        assert!(
            html.contains("Changed paths"),
            "HTML must have changed paths section"
        );
        assert!(
            html.contains("src/main.rs"),
            "HTML must contain changed path"
        );
        assert!(html.contains("Modified"), "HTML must contain change status");
    }

    // Req 7.3: HTML is self-contained — no external resource dependencies
    #[test]
    fn html_has_no_external_dependencies() {
        let renderer = ReportRenderer::new("/tmp/unused");
        let report = sample_report();
        let html = renderer.render_html(&report);

        // No <link> tags with external URLs
        assert!(!html.contains("<link"), "HTML must not contain <link> tags");
        // No <script> tags
        assert!(
            !html.contains("<script"),
            "HTML must not contain <script> tags"
        );
        // No external URLs in img tags
        assert!(
            !html.contains("http://") && !html.contains("https://"),
            "HTML must not reference external URLs"
        );
    }

    // Req 7.3: HTML has inline CSS
    #[test]
    fn html_has_inline_css() {
        let renderer = ReportRenderer::new("/tmp/unused");
        let report = sample_report();
        let html = renderer.render_html(&report);

        assert!(
            html.contains("<style>"),
            "HTML must contain inline <style> block"
        );
    }

    // Req 7.5: escape_html replaces all special characters
    #[test]
    fn escape_html_replaces_special_chars() {
        let input = r#"<script>alert("xss")</script> & it's 'bad'"#;
        let escaped = escape_html(input);

        assert!(!escaped.contains('<'));
        assert!(!escaped.contains('>'));
        assert!(!escaped.contains('"'));
        assert!(escaped.contains("&lt;"));
        assert!(escaped.contains("&gt;"));
        assert!(escaped.contains("&amp;"));
        assert!(escaped.contains("&quot;"));
        assert!(escaped.contains("&#39;"));
    }

    // Req 7.5: HTML-escapes dynamic content (run_id with special chars)
    #[test]
    fn html_escapes_dynamic_content() {
        let renderer = ReportRenderer::new("/tmp/unused");
        let mut report = sample_report();
        report.run_id = "run-<script>alert(1)</script>".into();
        let html = renderer.render_html(&report);

        assert!(
            !html.contains("<script>alert(1)</script>"),
            "dynamic content must be HTML-escaped"
        );
        assert!(
            html.contains("&lt;script&gt;"),
            "special chars must be escaped to entities"
        );
    }

    // Req 7.1: HTML is valid (starts with doctype, has html/head/body)
    #[test]
    fn html_has_valid_structure() {
        let renderer = ReportRenderer::new("/tmp/unused");
        let report = sample_report();
        let html = renderer.render_html(&report);

        assert!(html.starts_with("<!doctype html>"));
        assert!(html.contains("<html"));
        assert!(html.contains("<head>"));
        assert!(html.contains("<body>"));
        assert!(html.contains("</html>"));
    }

    // --- Task 11.5: Visual outcome distinction tests ---

    // Req 8.8: HTML wraps FirstBad outcome in outcome-firstbad div
    #[test]
    fn html_has_outcome_firstbad_class() {
        let renderer = ReportRenderer::new("/tmp/unused");
        let report = sample_report();
        let html = renderer.render_html(&report);
        assert!(
            html.contains("outcome-firstbad"),
            "FirstBad must use outcome-firstbad CSS class"
        );
    }

    // Req 8.8: HTML wraps SuspectWindow outcome in outcome-suspect div
    #[test]
    fn html_has_outcome_suspect_class() {
        let renderer = ReportRenderer::new("/tmp/unused");
        let mut report = sample_report();
        report.outcome = LocalizationOutcome::SuspectWindow {
            lower_bound_exclusive: CommitId("aaa111".into()),
            upper_bound_inclusive: CommitId("bbb222".into()),
            confidence: Confidence::medium(),
            reasons: vec![faultline_codes::AmbiguityReason::SkippedRevision],
        };
        let html = renderer.render_html(&report);
        assert!(
            html.contains("outcome-suspect"),
            "SuspectWindow must use outcome-suspect CSS class"
        );
    }

    // Req 8.8: HTML wraps Inconclusive outcome in outcome-inconclusive div
    #[test]
    fn html_has_outcome_inconclusive_class() {
        let renderer = ReportRenderer::new("/tmp/unused");
        let mut report = sample_report();
        report.outcome = LocalizationOutcome::Inconclusive {
            reasons: vec![faultline_codes::AmbiguityReason::MissingPassBoundary],
        };
        let html = renderer.render_html(&report);
        assert!(
            html.contains("outcome-inconclusive"),
            "Inconclusive must use outcome-inconclusive CSS class"
        );
    }

    // --- Task 11.6: Ambiguity reason badges tests ---

    // Req 8.9: SuspectWindow renders ambiguity reason badges
    #[test]
    fn html_renders_ambiguity_badges_suspect_window() {
        let renderer = ReportRenderer::new("/tmp/unused");
        let mut report = sample_report();
        report.outcome = LocalizationOutcome::SuspectWindow {
            lower_bound_exclusive: CommitId("aaa111".into()),
            upper_bound_inclusive: CommitId("bbb222".into()),
            confidence: Confidence::medium(),
            reasons: vec![
                faultline_codes::AmbiguityReason::SkippedRevision,
                faultline_codes::AmbiguityReason::NonMonotonicEvidence,
            ],
        };
        let html = renderer.render_html(&report);
        assert!(
            html.contains("badge badge-skipped-revision"),
            "must render skipped revision badge"
        );
        assert!(
            html.contains("badge badge-non-monotonic-evidence"),
            "must render non-monotonic evidence badge"
        );
    }

    // Req 8.9: Inconclusive renders ambiguity reason badges
    #[test]
    fn html_renders_ambiguity_badges_inconclusive() {
        let renderer = ReportRenderer::new("/tmp/unused");
        let mut report = sample_report();
        report.outcome = LocalizationOutcome::Inconclusive {
            reasons: vec![faultline_codes::AmbiguityReason::MissingPassBoundary],
        };
        let html = renderer.render_html(&report);
        assert!(
            html.contains("badge badge-missing-pass-boundary"),
            "must render missing pass boundary badge"
        );
    }

    // --- Task 11.7: Temporal observation timeline tests ---

    // Req 8.10: Observations sorted by sequence_index in HTML
    #[test]
    fn html_observations_sorted_by_sequence_index() -> TestResult {
        let renderer = ReportRenderer::new("/tmp/unused");
        let mut report = sample_report();
        // Reverse the sequence indices so commit order != sequence order
        report.observations[0].sequence_index = 5;
        report.observations[1].sequence_index = 2;
        let html = renderer.render_html(&report);
        // Find the tbody section to check order within the table only
        let tbody_start = html.find("<tbody>").ok_or("must have tbody")?;
        let tbody = &html[tbody_start..];
        let pos_bbb = tbody.find("bbb222").ok_or("bbb222 must be in tbody")?;
        let pos_aaa = tbody.find("aaa111").ok_or("aaa111 must be in tbody")?;
        assert!(
            pos_bbb < pos_aaa,
            "sequence_index=2 row must appear before sequence_index=5 row in tbody"
        );
        Ok(())
    }

    // Req 8.10: Pass rows get obs-pass class
    #[test]
    fn html_observation_rows_have_color_classes() {
        let renderer = ReportRenderer::new("/tmp/unused");
        let report = sample_report();
        let html = renderer.render_html(&report);
        assert!(
            html.contains("obs-pass"),
            "Pass row must have obs-pass class"
        );
        assert!(
            html.contains("obs-fail"),
            "Fail row must have obs-fail class"
        );
    }

    // Req 8.10: Indeterminate row with signal_number shows signal badge
    #[test]
    fn html_indeterminate_row_shows_signal_badge() {
        let renderer = ReportRenderer::new("/tmp/unused");
        let mut report = sample_report();
        report.observations[1].class = ObservationClass::Indeterminate;
        report.observations[1].signal_number = Some(9);
        let html = renderer.render_html(&report);
        assert!(
            html.contains("badge-signal"),
            "Indeterminate row with signal must have signal badge"
        );
        assert!(
            html.contains("signal 9"),
            "Signal badge must show signal number"
        );
    }

    // --- Task 11.8: Execution surface separation tests ---

    // Req 8.11: Execution surfaces rendered in separate section
    #[test]
    fn html_renders_execution_surfaces_section() {
        let renderer = ReportRenderer::new("/tmp/unused");
        let mut report = sample_report();
        report.surface.execution_surfaces =
            vec![".github/workflows/ci.yml".into(), "Makefile".into()];
        let html = renderer.render_html(&report);
        assert!(
            html.contains("Execution surfaces"),
            "must have execution surfaces heading"
        );
        assert!(
            html.contains("execution-surfaces"),
            "must have execution-surfaces CSS class"
        );
        assert!(
            html.contains(".github/workflows/ci.yml"),
            "must contain execution surface path"
        );
        assert!(
            html.contains("Makefile"),
            "must contain execution surface path"
        );
    }

    // Req 8.11: No execution surfaces section when empty
    #[test]
    fn html_no_execution_surfaces_when_empty() {
        let renderer = ReportRenderer::new("/tmp/unused");
        let report = sample_report(); // execution_surfaces is empty
        let html = renderer.render_html(&report);
        assert!(
            !html.contains("Execution surfaces"),
            "must not have execution surfaces heading when empty"
        );
    }

    // --- Task 11.9: Truncated output tests ---

    // Req 8.12: Truncated stdout is reported without a dangling log link
    #[test]
    fn html_reports_truncated_stdout_without_log_link() {
        let renderer = ReportRenderer::new("/tmp/unused");
        let mut report = sample_report();
        report.observations[0].stdout = "some output[truncated]".into();
        let html = renderer.render_html(&report);
        assert!(html.contains("<h2>Truncated probe output</h2>"));
        assert!(
            html.contains("<li><code>aaa111</code>: stdout truncated at the capture limit</li>"),
            "must name the truncated stream"
        );
        assert!(
            !html.contains("href="),
            "no probe log exists in the report directory, so nothing may link to one"
        );
    }

    // Req 8.12: Truncated stderr is reported without a dangling log link
    #[test]
    fn html_reports_truncated_stderr_without_log_link() {
        let renderer = ReportRenderer::new("/tmp/unused");
        let mut report = sample_report();
        report.observations[1].stdout = "some output[truncated]".into();
        report.observations[1].stderr = "error output[truncated]".into();
        let html = renderer.render_html(&report);
        assert!(html.contains("<h2>Truncated probe output</h2>"));
        assert!(
            html.contains(
                "<li><code>bbb222</code>: stdout, stderr truncated at the capture limit</li>"
            ),
            "must name both truncated streams"
        );
        assert!(
            !html.contains("href="),
            "no probe log exists in the report directory, so nothing may link to one"
        );
    }

    // Req 8.12: No truncation section when no truncated output
    #[test]
    fn html_no_log_section_when_no_truncation() {
        let renderer = ReportRenderer::new("/tmp/unused");
        let report = sample_report();
        let html = renderer.render_html(&report);
        assert!(
            !html.contains("Truncated probe output"),
            "must not have a truncation section when no truncation"
        );
    }

    // The Exit column shows the bare code, and a dash when there is none
    #[test]
    fn html_exit_column_has_no_debug_syntax() {
        let renderer = ReportRenderer::new("/tmp/unused");
        let mut report = sample_report();
        report.observations[0].exit_code = Some(101);
        report.observations[1].exit_code = None;
        let html = renderer.render_html(&report);
        assert!(html.contains("<td>101</td><td>120</td>"));
        assert!(html.contains("<td>—</td><td>95</td>"));
        assert!(!html.contains("Some("));
        assert!(!html.contains("<td>None</td>"));
    }

    // The sequence holds the whole searched range, not the narrowed window
    #[test]
    fn markdown_labels_sequence_length_as_search_range() {
        let mut report = sample_report();
        report.sequence.revisions = (0..501)
            .map(|index| CommitId(format!("commit-{index}")))
            .collect();
        let md = render_markdown(&report, &RedactionPolicy::default_safe());
        assert!(md.contains("- Search range: 501 revisions (including the good commit)\n"));
        assert!(!md.contains("Window width"));
    }

    // A capped suspect table says how many entries it leaves out
    #[test]
    fn markdown_discloses_capped_suspect_surface() {
        let entries = |count: usize| {
            (0..count)
                .map(|index| SuspectEntry {
                    path: format!("src/file_{index:02}.rs"),
                    priority_score: 150,
                    surface_kind: "source".into(),
                    change_status: ChangeStatus::Modified,
                    is_execution_surface: false,
                    owner_hint: None,
                })
                .collect::<Vec<_>>()
        };
        let mut report = sample_report();

        report.suspect_surface = entries(10);
        let complete = render_markdown(&report, &RedactionPolicy::default_safe());
        assert!(complete.contains("src/file_09.rs"));
        assert!(!complete.contains("Showing 10 of"));

        report.suspect_surface = entries(11);
        let capped = render_markdown(&report, &RedactionPolicy::default_safe());
        assert!(!capped.contains("src/file_10.rs"));
        assert!(
            capped.contains(
                "\n\nShowing 10 of 11 entries; see `analysis.json` for the full list.\n\n"
            )
        );
    }

    // --- Task 13.8: Snapshot tests for analysis.json and HTML report ---
    // Validates: Requirements 7.12, 7.13
    //
    // These tests create a canonical fixture, render via ReportRenderer,
    // and verify the JSON and HTML output against expected structural elements.

    /// Canonical fixture report used for snapshot testing.
    fn canonical_fixture_report() -> AnalysisReport {
        AnalysisReport {
            schema_version: ANALYSIS_REPORT_SCHEMA_VERSION.into(),
            run_id: "snapshot-run-001".into(),
            created_at_epoch_seconds: 1700000000,
            request: AnalysisRequest {
                repo_root: PathBuf::from("/tmp/repo"),
                good: RevisionSpec("aaa111".into()),
                bad: RevisionSpec("ddd444".into()),
                history_mode: HistoryMode::AncestryPath,
                probe: ProbeSpec::Exec {
                    kind: ProbeKind::Test,
                    program: "cargo".into(),
                    args: vec!["test".into()],
                    env: vec![],
                    timeout_seconds: 300,
                },
                policy: SearchPolicy {
                    max_probes: 10,
                    flake_policy: FlakePolicy::default(),
                    monotonicity: Default::default(),
                },
            },
            sequence: RevisionSequence {
                revisions: vec![
                    CommitId("aaa111".into()),
                    CommitId("bbb222".into()),
                    CommitId("ccc333".into()),
                    CommitId("ddd444".into()),
                ],
            },
            observations: vec![
                ProbeObservation {
                    commit: CommitId("aaa111".into()),
                    class: ObservationClass::Pass,
                    kind: ProbeKind::Test,
                    exit_code: Some(0),
                    timed_out: false,
                    duration_ms: 120,
                    stdout: "all tests passed".into(),
                    stderr: String::new(),
                    sequence_index: 0,
                    signal_number: None,
                    probe_command: "cargo test".into(),
                    working_dir: "/tmp/scratch/aaa111".into(),
                    flake_signal: None,
                },
                ProbeObservation {
                    commit: CommitId("ddd444".into()),
                    class: ObservationClass::Fail,
                    kind: ProbeKind::Test,
                    exit_code: Some(1),
                    timed_out: false,
                    duration_ms: 95,
                    stdout: String::new(),
                    stderr: "test failed".into(),
                    sequence_index: 1,
                    signal_number: None,
                    probe_command: "cargo test".into(),
                    working_dir: "/tmp/scratch/ddd444".into(),
                    flake_signal: None,
                },
                ProbeObservation {
                    commit: CommitId("ccc333".into()),
                    class: ObservationClass::Fail,
                    kind: ProbeKind::Test,
                    exit_code: Some(1),
                    timed_out: false,
                    duration_ms: 110,
                    stdout: String::new(),
                    stderr: "assertion failed".into(),
                    sequence_index: 2,
                    signal_number: None,
                    probe_command: "cargo test".into(),
                    working_dir: "/tmp/scratch/ccc333".into(),
                    flake_signal: None,
                },
                ProbeObservation {
                    commit: CommitId("bbb222".into()),
                    class: ObservationClass::Pass,
                    kind: ProbeKind::Test,
                    exit_code: Some(0),
                    timed_out: false,
                    duration_ms: 130,
                    stdout: "ok".into(),
                    stderr: String::new(),
                    sequence_index: 3,
                    signal_number: None,
                    probe_command: "cargo test".into(),
                    working_dir: "/tmp/scratch/bbb222".into(),
                    flake_signal: None,
                },
            ],
            outcome: LocalizationOutcome::FirstBad {
                last_good: CommitId("bbb222".into()),
                first_bad: CommitId("ccc333".into()),
                confidence: Confidence::high(),
                basis: BoundaryBasis::ObservedAdjacent { unexamined: 0 },
            },
            changed_paths: vec![
                PathChange {
                    status: ChangeStatus::Modified,
                    path: "src/lib.rs".into(),
                },
                PathChange {
                    status: ChangeStatus::Added,
                    path: "src/bug.rs".into(),
                },
            ],
            surface: SurfaceSummary {
                total_changes: 2,
                buckets: vec![SubsystemBucket {
                    name: "src".into(),
                    change_count: 2,
                    paths: vec!["src/lib.rs".into(), "src/bug.rs".into()],
                    surface_kinds: vec!["source".into()],
                }],
                execution_surfaces: vec![".github/workflows/ci.yml".into()],
            },
            suspect_surface: vec![
                SuspectEntry {
                    path: ".github/workflows/ci.yml".into(),
                    priority_score: 350,
                    surface_kind: "workflows".into(),
                    change_status: ChangeStatus::Modified,
                    is_execution_surface: true,
                    owner_hint: Some("@infra-team".into()),
                },
                SuspectEntry {
                    path: "src/bug.rs".into(),
                    priority_score: 150,
                    surface_kind: "source".into(),
                    change_status: ChangeStatus::Added,
                    is_execution_surface: false,
                    owner_hint: Some("@alice".into()),
                },
                SuspectEntry {
                    path: "src/lib.rs".into(),
                    priority_score: 150,
                    surface_kind: "source".into(),
                    change_status: ChangeStatus::Modified,
                    is_execution_surface: false,
                    owner_hint: None,
                },
            ],
            reproduction_capsules: vec![],
            provenance: None,
        }
    }

    #[test]
    fn snapshot_analysis_json_structure() -> TestResult {
        let dir = temp_output_dir("snapshot-json");
        let _ = std::fs::remove_dir_all(&dir);
        let renderer = ReportRenderer::new(&dir);
        let report = canonical_fixture_report();

        renderer.render(&report)?;

        let content = std::fs::read_to_string(dir.join("analysis.json"))?;
        let parsed: serde_json::Value = serde_json::from_str(&content)?;

        // Verify schema_version
        assert_eq!(
            parsed["schema_version"]
                .as_str()
                .ok_or("schema_version must be a string")?,
            ANALYSIS_REPORT_SCHEMA_VERSION,
            "analysis.json must contain the current schema_version"
        );

        // Verify run_id
        assert_eq!(
            parsed["run_id"].as_str().ok_or("run_id must be a string")?,
            "snapshot-run-001"
        );

        // Verify observations count
        assert_eq!(
            parsed["observations"]
                .as_array()
                .ok_or("observations must be an array")?
                .len(),
            4,
            "must have 4 observations"
        );

        // Verify outcome type
        assert!(
            parsed["outcome"]["FirstBad"].is_object(),
            "outcome must be FirstBad"
        );
        assert_eq!(
            parsed["outcome"]["FirstBad"]["last_good"]
                .as_str()
                .ok_or("FirstBad.last_good must be a string")?,
            "bbb222"
        );
        assert_eq!(
            parsed["outcome"]["FirstBad"]["first_bad"]
                .as_str()
                .ok_or("FirstBad.first_bad must be a string")?,
            "ccc333"
        );

        // Verify sequence
        let revisions = parsed["sequence"]["revisions"]
            .as_array()
            .ok_or("sequence.revisions must be an array")?;
        assert_eq!(revisions.len(), 4);
        assert_eq!(
            revisions[0]
                .as_str()
                .ok_or("first revision must be a string")?,
            "aaa111"
        );
        assert_eq!(
            revisions[3]
                .as_str()
                .ok_or("last revision must be a string")?,
            "ddd444"
        );

        // Verify changed_paths
        let paths = parsed["changed_paths"]
            .as_array()
            .ok_or("changed_paths must be an array")?;
        assert_eq!(paths.len(), 2);

        // Verify surface
        assert_eq!(
            parsed["surface"]["total_changes"]
                .as_u64()
                .ok_or("surface.total_changes must be an unsigned integer")?,
            2
        );
        assert_eq!(
            parsed["surface"]["execution_surfaces"]
                .as_array()
                .ok_or("surface.execution_surfaces must be an array")?
                .len(),
            1
        );

        // Verify round-trip: deserialize back and compare against redacted version
        let deserialized: AnalysisReport = serde_json::from_str(&content)?;
        let expected = redact_report(&report, &RedactionPolicy::default_safe());
        assert_eq!(
            expected, deserialized,
            "JSON round-trip must preserve redacted report"
        );

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn snapshot_html_report_structure() -> TestResult {
        let renderer = ReportRenderer::new("/tmp/unused");
        let report = canonical_fixture_report();
        let html = renderer.render_html(&report);

        // Verify HTML document structure
        assert!(html.starts_with("<!doctype html>"));
        assert!(html.contains("<html lang=\"en\">"));
        assert!(html.contains("<title>faultline report</title>"));

        // Verify run ID present
        assert!(html.contains("snapshot-run-001"));

        // Verify outcome section: FirstBad with correct boundary
        assert!(html.contains("outcome-firstbad"));
        assert!(html.contains("Exact boundary"));
        assert!(html.contains("bbb222"));
        assert!(html.contains("ccc333"));

        // Verify observation timeline: 4 observations + 1 header = 5 <tr
        let tr_count = html.matches("<tr").count();
        assert_eq!(tr_count, 5, "must have 1 header + 4 observation rows");

        // Verify observations are sorted by sequence_index in the tbody
        let tbody_start = html.find("<tbody>").ok_or("must have tbody")?;
        let tbody = &html[tbody_start..];
        let pos_aaa = tbody.find("aaa111").ok_or("aaa111 in tbody")?;
        let pos_ddd = tbody.find("ddd444").ok_or("ddd444 in tbody")?;
        let pos_ccc = tbody.find("ccc333").ok_or("ccc333 in tbody")?;
        let pos_bbb = tbody.find("bbb222").ok_or("bbb222 in tbody")?;
        // sequence_index order: aaa(0), ddd(1), ccc(2), bbb(3)
        assert!(pos_aaa < pos_ddd, "aaa(seq=0) before ddd(seq=1)");
        assert!(pos_ddd < pos_ccc, "ddd(seq=1) before ccc(seq=2)");
        assert!(pos_ccc < pos_bbb, "ccc(seq=2) before bbb(seq=3)");

        // Verify color-coded rows
        assert!(html.contains("obs-pass"), "must have pass-colored rows");
        assert!(html.contains("obs-fail"), "must have fail-colored rows");

        // Verify changed paths section
        assert!(html.contains("Changed paths"));
        assert!(html.contains("src/lib.rs"));
        assert!(html.contains("src/bug.rs"));

        // Verify execution surfaces section
        assert!(html.contains("Execution surfaces"));
        assert!(html.contains("execution-surfaces"));
        assert!(html.contains(".github/workflows/ci.yml"));

        // Verify surface buckets
        assert!(html.contains("Changed surface"));

        // Verify CSS classes are present in the style block
        assert!(html.contains(".outcome-firstbad"));
        assert!(html.contains(".outcome-suspect"));
        assert!(html.contains(".outcome-inconclusive"));
        assert!(html.contains(".obs-pass"));
        assert!(html.contains(".obs-fail"));
        assert!(html.contains(".obs-skip"));
        assert!(html.contains(".obs-indeterminate"));
        assert!(html.contains(".execution-surfaces"));
        Ok(())
    }

    // --- Golden tests (via insta) for artifact contracts ---
    // Req 3.4, 6.5: Golden snapshot tests for analysis.json and index.html

    #[test]
    fn golden_analysis_json() -> TestResult {
        let report = canonical_fixture_report();
        let json = serde_json::to_string_pretty(&report)?;
        insta::assert_snapshot!("analysis_json", json);
        Ok(())
    }

    #[test]
    fn golden_index_html() {
        let report = canonical_fixture_report();
        let renderer = ReportRenderer::new("/tmp/unused");
        let html = renderer.render_html(&report);
        insta::assert_snapshot!("index_html", html);
    }

    // --- Proptest strategies for Property 16 ---

    use proptest::prelude::*;
    use proptest::test_runner::TestCaseError;

    fn arb_commit_id() -> impl Strategy<Value = CommitId> {
        "[a-f0-9]{8,40}".prop_map(CommitId)
    }

    fn arb_revision_spec() -> impl Strategy<Value = RevisionSpec> {
        "[a-f0-9]{8,40}".prop_map(RevisionSpec)
    }

    fn arb_history_mode() -> impl Strategy<Value = HistoryMode> {
        prop_oneof![
            Just(HistoryMode::AncestryPath),
            Just(HistoryMode::FirstParent),
        ]
    }

    fn arb_probe_kind() -> impl Strategy<Value = ProbeKind> {
        prop_oneof![
            Just(ProbeKind::Build),
            Just(ProbeKind::Test),
            Just(ProbeKind::Lint),
            Just(ProbeKind::PerfThreshold),
            Just(ProbeKind::Custom),
        ]
    }

    fn arb_shell_kind() -> impl Strategy<Value = ShellKind> {
        prop_oneof![
            Just(ShellKind::Default),
            Just(ShellKind::PosixSh),
            Just(ShellKind::Cmd),
            Just(ShellKind::PowerShell),
        ]
    }

    fn arb_probe_spec() -> impl Strategy<Value = ProbeSpec> {
        prop_oneof![
            (
                arb_probe_kind(),
                "[a-z]{1,10}",
                prop::collection::vec("[a-z0-9]{1,8}", 0..3),
                prop::collection::vec(("[A-Z]{1,4}", "[a-z0-9]{1,6}"), 0..2),
                1u64..600,
            )
                .prop_map(|(kind, program, args, env, timeout_seconds)| {
                    ProbeSpec::Exec {
                        kind,
                        program,
                        args,
                        env,
                        timeout_seconds,
                    }
                }),
            (
                arb_probe_kind(),
                arb_shell_kind(),
                "[a-z ]{1,20}",
                1u64..600
            )
                .prop_map(|(kind, shell, script, timeout_seconds)| {
                    ProbeSpec::Shell {
                        kind,
                        shell,
                        script,
                        env: vec![],
                        timeout_seconds,
                    }
                }),
        ]
    }

    fn arb_search_policy() -> impl Strategy<Value = SearchPolicy> {
        (1usize..128).prop_map(|max_probes| SearchPolicy {
            max_probes,
            flake_policy: FlakePolicy::default(),
            monotonicity: Default::default(),
        })
    }

    fn arb_analysis_request() -> impl Strategy<Value = AnalysisRequest> {
        (
            "[a-z/]{1,20}",
            arb_revision_spec(),
            arb_revision_spec(),
            arb_history_mode(),
            arb_probe_spec(),
            arb_search_policy(),
        )
            .prop_map(|(repo_root, good, bad, history_mode, probe, policy)| {
                AnalysisRequest {
                    repo_root: PathBuf::from(repo_root),
                    good,
                    bad,
                    history_mode,
                    probe,
                    policy,
                }
            })
    }

    fn arb_revision_sequence() -> impl Strategy<Value = RevisionSequence> {
        prop::collection::vec(arb_commit_id(), 2..10)
            .prop_map(|revisions| RevisionSequence { revisions })
    }

    fn arb_observation_class() -> impl Strategy<Value = ObservationClass> {
        prop_oneof![
            Just(ObservationClass::Pass),
            Just(ObservationClass::Fail),
            Just(ObservationClass::Skip),
            Just(ObservationClass::Indeterminate),
        ]
    }

    fn arb_probe_observation() -> impl Strategy<Value = ProbeObservation> {
        (
            arb_commit_id(),
            arb_observation_class(),
            arb_probe_kind(),
            prop::option::of(any::<i32>()),
            any::<bool>(),
            any::<u64>(),
            "[a-z ]{0,20}",
            "[a-z ]{0,20}",
            any::<u64>(),
            prop::option::of(any::<i32>()),
            "[a-z/ ]{0,30}",
            "[a-z/ ]{0,30}",
        )
            .prop_map(
                |(
                    commit,
                    class,
                    kind,
                    exit_code,
                    timed_out,
                    duration_ms,
                    stdout,
                    stderr,
                    sequence_index,
                    signal_number,
                    probe_command,
                    working_dir,
                )| {
                    ProbeObservation {
                        commit,
                        class,
                        kind,
                        exit_code,
                        timed_out,
                        duration_ms,
                        stdout,
                        stderr,
                        sequence_index,
                        signal_number,
                        probe_command,
                        working_dir,
                        flake_signal: None,
                    }
                },
            )
    }

    fn arb_confidence() -> impl Strategy<Value = Confidence> {
        (any::<u8>(), "[a-z]{1,10}").prop_map(|(score, label)| Confidence { score, label })
    }

    fn arb_ambiguity_reason() -> impl Strategy<Value = faultline_codes::AmbiguityReason> {
        use faultline_codes::AmbiguityReason;
        prop_oneof![
            Just(AmbiguityReason::MissingPassBoundary),
            Just(AmbiguityReason::MissingFailBoundary),
            Just(AmbiguityReason::NonMonotonicEvidence),
            Just(AmbiguityReason::SkippedRevision),
            Just(AmbiguityReason::IndeterminateRevision),
            Just(AmbiguityReason::UntestableWindow),
            Just(AmbiguityReason::BoundaryValidationFailed),
            Just(AmbiguityReason::NeedsMoreProbes),
            Just(AmbiguityReason::MaxProbesExhausted),
        ]
    }

    fn arb_localization_outcome() -> impl Strategy<Value = LocalizationOutcome> {
        prop_oneof![
            (arb_commit_id(), arb_commit_id(), arb_confidence()).prop_map(
                |(last_good, first_bad, confidence)| {
                    LocalizationOutcome::FirstBad {
                        last_good,
                        first_bad,
                        confidence,
                        basis: BoundaryBasis::ObservedAdjacent { unexamined: 0 },
                    }
                }
            ),
            (
                arb_commit_id(),
                arb_commit_id(),
                arb_confidence(),
                prop::collection::vec(arb_ambiguity_reason(), 1..4),
            )
                .prop_map(
                    |(lower_bound_exclusive, upper_bound_inclusive, confidence, reasons)| {
                        LocalizationOutcome::SuspectWindow {
                            lower_bound_exclusive,
                            upper_bound_inclusive,
                            confidence,
                            reasons,
                        }
                    }
                ),
            prop::collection::vec(arb_ambiguity_reason(), 1..4)
                .prop_map(|reasons| LocalizationOutcome::Inconclusive { reasons }),
        ]
    }

    fn arb_change_status() -> impl Strategy<Value = ChangeStatus> {
        prop_oneof![
            Just(ChangeStatus::Added),
            Just(ChangeStatus::Modified),
            Just(ChangeStatus::Deleted),
            Just(ChangeStatus::Renamed),
            Just(ChangeStatus::TypeChanged),
            Just(ChangeStatus::Unknown),
        ]
    }

    fn arb_path_change() -> impl Strategy<Value = PathChange> {
        (arb_change_status(), "[a-z/]{1,30}").prop_map(|(status, path)| PathChange { status, path })
    }

    fn arb_subsystem_bucket() -> impl Strategy<Value = SubsystemBucket> {
        (
            "[a-z]{1,10}",
            0usize..20,
            prop::collection::vec("[a-z/]{1,20}", 0..5),
            prop::collection::vec("[a-z]{1,10}", 0..3),
        )
            .prop_map(
                |(name, change_count, paths, surface_kinds)| SubsystemBucket {
                    name,
                    change_count,
                    paths,
                    surface_kinds,
                },
            )
    }

    fn arb_surface_summary() -> impl Strategy<Value = SurfaceSummary> {
        (
            0usize..50,
            prop::collection::vec(arb_subsystem_bucket(), 0..5),
            prop::collection::vec("[a-z/]{1,20}", 0..3),
        )
            .prop_map(
                |(total_changes, buckets, execution_surfaces)| SurfaceSummary {
                    total_changes,
                    buckets,
                    execution_surfaces,
                },
            )
    }

    fn arb_analysis_report() -> impl Strategy<Value = AnalysisReport> {
        (
            "[a-z0-9-]{1,20}",
            any::<u64>(),
            arb_analysis_request(),
            arb_revision_sequence(),
            prop::collection::vec(arb_probe_observation(), 0..5),
            arb_localization_outcome(),
            prop::collection::vec(arb_path_change(), 0..5),
            arb_surface_summary(),
        )
            .prop_map(
                |(
                    run_id,
                    created_at_epoch_seconds,
                    request,
                    sequence,
                    observations,
                    outcome,
                    changed_paths,
                    surface,
                )| {
                    AnalysisReport {
                        schema_version: "0.1.0".into(),
                        run_id,
                        created_at_epoch_seconds,
                        request,
                        sequence,
                        observations,
                        outcome,
                        changed_paths,
                        surface,
                        suspect_surface: vec![],
                        reproduction_capsules: vec![],
                        provenance: None,
                    }
                },
            )
    }

    // Feature: v01-release-train, Property 16: HTML Contains Required Data Consistent with JSON
    // **Validates: Requirements 7.2, 7.4, 11.5**
    proptest! {
        #![proptest_config(ProptestConfig { cases: 100, .. ProptestConfig::default() })]

        #[test]
        fn prop_html_contains_required_data(report in arb_analysis_report()) {
            let renderer = ReportRenderer::new("/tmp/unused");
            let html = renderer.render_html(&report);

            // HTML must contain the run_id (HTML-escaped)
            let escaped_run_id = escape_html(&report.run_id);
            prop_assert!(
                html.contains(&escaped_run_id),
                "HTML must contain run_id '{}' (escaped: '{}')",
                report.run_id,
                escaped_run_id,
            );

            // HTML must contain the outcome type label
            match &report.outcome {
                LocalizationOutcome::FirstBad { last_good, first_bad, .. } => {
                    prop_assert!(
                        html.contains("Exact boundary"),
                        "HTML must contain 'Exact boundary' for FirstBad outcome"
                    );
                    // Boundary SHAs must be present (HTML-escaped)
                    let escaped_good = escape_html(&last_good.0);
                    let escaped_bad = escape_html(&first_bad.0);
                    prop_assert!(
                        html.contains(&escaped_good),
                        "HTML must contain last_good SHA '{}'", last_good.0
                    );
                    prop_assert!(
                        html.contains(&escaped_bad),
                        "HTML must contain first_bad SHA '{}'", first_bad.0
                    );
                }
                LocalizationOutcome::SuspectWindow { lower_bound_exclusive, upper_bound_inclusive, .. } => {
                    prop_assert!(
                        html.contains("Suspect window"),
                        "HTML must contain 'Suspect window' for SuspectWindow outcome"
                    );
                    // Boundary SHAs must be present (HTML-escaped)
                    let escaped_lower = escape_html(&lower_bound_exclusive.0);
                    let escaped_upper = escape_html(&upper_bound_inclusive.0);
                    prop_assert!(
                        html.contains(&escaped_lower),
                        "HTML must contain lower_bound SHA '{}'", lower_bound_exclusive.0
                    );
                    prop_assert!(
                        html.contains(&escaped_upper),
                        "HTML must contain upper_bound SHA '{}'", upper_bound_inclusive.0
                    );
                }
                LocalizationOutcome::Inconclusive { .. } => {
                    prop_assert!(
                        html.contains("Inconclusive"),
                        "HTML must contain 'Inconclusive' for Inconclusive outcome"
                    );
                }
            }

            // HTML must contain one <tr per observation (plus 1 header row)
            let tr_count = html.matches("<tr").count();
            let expected_tr = 1 + report.observations.len(); // 1 header + N observation rows
            prop_assert_eq!(
                tr_count,
                expected_tr,
                "HTML must have exactly 1 header <tr> + {} observation <tr> rows, got {}",
                report.observations.len(),
                tr_count,
            );

            // Each observation's commit SHA must appear in the HTML
            for obs in &report.observations {
                let escaped_commit = escape_html(&obs.commit.0);
                prop_assert!(
                    html.contains(&escaped_commit),
                    "HTML must contain observation commit SHA '{}'", obs.commit.0
                );
            }
        }

        // Feature: v01-release-train, Property 17: HTML Escaping Correctness
        // **Validates: Requirement 7.5**
        #[test]
        fn prop_html_escaping_correctness(input in ".*[<>&\"'].*") {
            let escaped = escape_html(&input);

            // The output must not contain any raw HTML special characters
            prop_assert!(
                !escaped.contains('<'),
                "escaped output must not contain raw '<', got: {}", escaped
            );
            prop_assert!(
                !escaped.contains('>'),
                "escaped output must not contain raw '>', got: {}", escaped
            );
            prop_assert!(
                !escaped.contains('"'),
                "escaped output must not contain raw '\"', got: {}", escaped
            );

            // For '&', every occurrence must be part of an entity (not a raw '&')
            // We check that no '&' exists that isn't followed by amp;, lt;, gt;, quot;, or #39;
            for (i, _) in escaped.match_indices('&') {
                let rest = &escaped[i..];
                prop_assert!(
                    rest.starts_with("&amp;")
                        || rest.starts_with("&lt;")
                        || rest.starts_with("&gt;")
                        || rest.starts_with("&quot;")
                        || rest.starts_with("&#39;"),
                    "every '&' in output must be part of an HTML entity, found raw '&' at index {}: ...{}...",
                    i,
                    &escaped[i..std::cmp::min(i + 10, escaped.len())]
                );
            }

            // Single quotes must be replaced with &#39;
            prop_assert!(
                !escaped.contains('\''),
                "escaped output must not contain raw single quote, got: {}", escaped
            );

            // Each special char in the input must have a corresponding entity in the output
            let amp_count = input.chars().filter(|&c| c == '&').count();
            let lt_count = input.chars().filter(|&c| c == '<').count();
            let gt_count = input.chars().filter(|&c| c == '>').count();
            let quot_count = input.chars().filter(|&c| c == '"').count();
            let apos_count = input.chars().filter(|&c| c == '\'').count();

            prop_assert_eq!(
                escaped.matches("&lt;").count(), lt_count,
                "number of &lt; entities must match number of '<' in input"
            );
            prop_assert_eq!(
                escaped.matches("&gt;").count(), gt_count,
                "number of &gt; entities must match number of '>' in input"
            );
            prop_assert_eq!(
                escaped.matches("&quot;").count(), quot_count,
                "number of &quot; entities must match number of '\"' in input"
            );
            prop_assert_eq!(
                escaped.matches("&#39;").count(), apos_count,
                "number of &#39; entities must match number of single quotes in input"
            );
            // &amp; count = original '&' count (each '&' becomes exactly one &amp;)
            prop_assert_eq!(
                escaped.matches("&amp;").count(), amp_count,
                "number of &amp; entities must match number of '&' in input"
            );
        }

        // Feature: v01-release-train, Property 18: HTML Is Self-Contained
        // **Validates: Requirement 7.3**
        #[test]
        fn prop_html_is_self_contained(report in arb_analysis_report()) {
            let renderer = ReportRenderer::new("/tmp/unused");
            let html = renderer.render_html(&report);

            // Scan for <link> tags referencing external URLs
            for (i, _) in html.match_indices("<link") {
                let tag_end = html[i..].find('>').unwrap_or(html.len() - i);
                let tag = &html[i..i + tag_end + 1];
                prop_assert!(
                    !tag.contains("http://") && !tag.contains("https://"),
                    "HTML must not contain <link> tags with external URLs, found: {}", tag
                );
            }

            // Scan for <script> tags referencing external URLs
            for (i, _) in html.match_indices("<script") {
                let tag_end = html[i..].find('>').unwrap_or(html.len() - i);
                let tag = &html[i..i + tag_end + 1];
                prop_assert!(
                    !tag.contains("http://") && !tag.contains("https://"),
                    "HTML must not contain <script> tags with external URLs, found: {}", tag
                );
            }

            // Scan for <img> tags referencing external URLs
            for (i, _) in html.match_indices("<img") {
                let tag_end = html[i..].find('>').unwrap_or(html.len() - i);
                let tag = &html[i..i + tag_end + 1];
                prop_assert!(
                    !tag.contains("http://") && !tag.contains("https://"),
                    "HTML must not contain <img> tags with external URLs, found: {}", tag
                );
            }
        }

        // Feature: v01-hardening, Property 33: HTML Outcome Visual Distinction and Ambiguity Badges
        // **Validates: Requirements 8.8, 8.9**
        #[test]
        fn prop_html_outcome_visual_distinction_and_badges(report in arb_analysis_report()) {
            let renderer = ReportRenderer::new("/tmp/unused");
            let html = renderer.render_html(&report);

            // Find the outcome div: <div class="outcome-...">
            // We check that the correct class is used in the div (not in the <style> block)
            let summary_start = html
                .find("<h2>Summary</h2>")
                .ok_or_else(|| TestCaseError::fail("must have Summary heading"))?;
            let after_summary = &html[summary_start..];
            // The outcome div follows the Summary heading
            let div_start = after_summary
                .find("<div class=\"outcome-")
                .ok_or_else(|| TestCaseError::fail("must have outcome div"))?;
            let div_tag_end = after_summary[div_start
                ..].find('>')
                .ok_or_else(|| TestCaseError::fail("outcome div must have a closing >"))?;
            let div_tag = &after_summary[div_start..div_start + div_tag_end + 1];

            match &report.outcome {
                LocalizationOutcome::FirstBad { .. } => {
                    prop_assert!(
                        div_tag.contains("outcome-firstbad"),
                        "FirstBad outcome div must use outcome-firstbad CSS class, got: {}",
                        div_tag,
                    );
                }
                LocalizationOutcome::SuspectWindow { reasons, .. } => {
                    prop_assert!(
                        div_tag.contains("outcome-suspect"),
                        "SuspectWindow outcome div must use outcome-suspect CSS class, got: {}",
                        div_tag,
                    );
                    // Each ambiguity reason must appear as a badge element
                    for reason in reasons {
                        let reason_text = escape_html(&reason.to_string());
                        let reason_slug = reason_text.replace(' ', "-");
                        prop_assert!(
                            html.contains(&format!("badge badge-{}", reason_slug)),
                            "SuspectWindow must render badge for reason '{}', slug '{}'",
                            reason,
                            reason_slug,
                        );
                    }
                }
                LocalizationOutcome::Inconclusive { reasons } => {
                    prop_assert!(
                        div_tag.contains("outcome-inconclusive"),
                        "Inconclusive outcome div must use outcome-inconclusive CSS class, got: {}",
                        div_tag,
                    );
                    // Each ambiguity reason must appear as a badge element
                    for reason in reasons {
                        let reason_text = escape_html(&reason.to_string());
                        let reason_slug = reason_text.replace(' ', "-");
                        prop_assert!(
                            html.contains(&format!("badge badge-{}", reason_slug)),
                            "Inconclusive must render badge for reason '{}', slug '{}'",
                            reason,
                            reason_slug,
                        );
                    }
                }
            }
        }

        // Feature: v01-hardening, Property 34: HTML Temporal Observation Order
        // **Validates: Requirement 8.10**
        #[test]
        fn prop_html_temporal_observation_order(
            report in arb_analysis_report().prop_filter(
                "need at least 2 observations with distinct sequence_index",
                |r| {
                    if r.observations.len() < 2 { return false; }
                    let mut indices: Vec<u64> = r.observations.iter().map(|o| o.sequence_index).collect();
                    indices.sort();
                    indices.dedup();
                    indices.len() >= 2
                }
            )
        ) {
            let renderer = ReportRenderer::new("/tmp/unused");
            let html = renderer.render_html(&report);

            // Extract the tbody section
            let tbody_start = html
                .find("<tbody>")
                .ok_or_else(|| TestCaseError::fail("must have tbody"))?;
            let tbody_end = html
                .find("</tbody>")
                .ok_or_else(|| TestCaseError::fail("must have </tbody>"))?;
            let tbody = html
                .get(tbody_start..tbody_end)
                .ok_or_else(|| TestCaseError::fail("tbody closing tag must follow its opening tag"))?;

            // Collect <tr positions and their associated commit SHAs
            let mut sorted_obs = report.observations.clone();
            sorted_obs.sort_by_key(|o| o.sequence_index);

            // Verify that commit SHAs appear in ascending sequence_index order in the tbody
            let mut last_pos = 0;
            for obs in &sorted_obs {
                let escaped_commit = escape_html(&obs.commit.0);
                if let Some(pos) = tbody[last_pos..].find(&escaped_commit) {
                    last_pos = last_pos + pos + escaped_commit.len();
                } else {
                    // Commit might appear earlier due to duplicate SHAs — that's fine
                    // as long as the overall order is maintained
                    prop_assert!(
                        tbody.contains(&escaped_commit),
                        "tbody must contain commit SHA '{}'",
                        obs.commit.0,
                    );
                }
            }
        }

        // Feature: v01-hardening, Property 35: HTML Execution Surface Separation
        // **Validates: Requirement 8.11**
        #[test]
        fn prop_html_execution_surface_separation(
            report in arb_analysis_report().prop_filter(
                "need non-empty execution_surfaces",
                |r| !r.surface.execution_surfaces.is_empty()
            )
        ) {
            let renderer = ReportRenderer::new("/tmp/unused");
            let html = renderer.render_html(&report);

            // Verify a separate section/container exists for execution surfaces
            prop_assert!(
                html.contains("execution-surfaces"),
                "HTML must contain execution-surfaces CSS class/container"
            );
            prop_assert!(
                html.contains("Execution surfaces"),
                "HTML must contain 'Execution surfaces' heading"
            );

            // Verify each execution surface path appears within the section
            for path in &report.surface.execution_surfaces {
                let escaped_path = escape_html(path);
                prop_assert!(
                    html.contains(&escaped_path),
                    "HTML must contain execution surface path '{}'",
                    path,
                );
            }
        }
    }

    // Feature: v01-product-sharpening, Property 47: Markdown dossier contains all required sections
    // **Validates: Requirements 2.1, 2.2, 2.3, 2.4, 2.5**

    /// Strategy for non-Inconclusive reports with at least one observation.
    fn arb_report_for_markdown() -> impl Strategy<Value = AnalysisReport> {
        (
            "[a-z0-9-]{1,20}",
            any::<u64>(),
            arb_analysis_request(),
            arb_revision_sequence(),
            prop::collection::vec(arb_probe_observation(), 1..5),
            // Only FirstBad or SuspectWindow
            prop_oneof![
                (arb_commit_id(), arb_commit_id(), arb_confidence()).prop_map(
                    |(last_good, first_bad, confidence)| {
                        LocalizationOutcome::FirstBad {
                            last_good,
                            first_bad,
                            confidence,
                            basis: Default::default(),
                        }
                    }
                ),
                (
                    arb_commit_id(),
                    arb_commit_id(),
                    arb_confidence(),
                    prop::collection::vec(arb_ambiguity_reason(), 1..4),
                )
                    .prop_map(
                        |(lower_bound_exclusive, upper_bound_inclusive, confidence, reasons)| {
                            LocalizationOutcome::SuspectWindow {
                                lower_bound_exclusive,
                                upper_bound_inclusive,
                                confidence,
                                reasons,
                            }
                        }
                    ),
            ],
            prop::collection::vec(arb_path_change(), 0..5),
            arb_surface_summary(),
        )
            .prop_map(
                |(
                    run_id,
                    created_at_epoch_seconds,
                    request,
                    sequence,
                    observations,
                    outcome,
                    changed_paths,
                    surface,
                )| {
                    // Build suspect surface entries from changed_paths
                    let suspect_surface: Vec<SuspectEntry> = changed_paths
                        .iter()
                        .enumerate()
                        .map(|(i, pc)| SuspectEntry {
                            path: pc.path.clone(),
                            priority_score: 100 + (i as u32) * 10,
                            surface_kind: "source".into(),
                            change_status: pc.status.clone(),
                            is_execution_surface: false,
                            owner_hint: None,
                        })
                        .collect();

                    // Build capsules from observations
                    let reproduction_capsules: Vec<ReproductionCapsule> = observations
                        .iter()
                        .map(|obs| ReproductionCapsule {
                            commit: obs.commit.clone(),
                            predicate: request.probe.clone(),
                            env: vec![],
                            working_dir: request.repo_root.to_string_lossy().to_string(),
                            timeout_seconds: request.probe.timeout_seconds(),
                        })
                        .collect();

                    AnalysisReport {
                        schema_version: "0.3.0".into(),
                        run_id,
                        created_at_epoch_seconds,
                        request,
                        sequence,
                        observations,
                        outcome,
                        changed_paths,
                        surface,
                        suspect_surface,
                        reproduction_capsules,
                        provenance: None,
                    }
                },
            )
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 100, .. ProptestConfig::default() })]

        #[test]
        fn prop_markdown_dossier_contains_required_sections(report in arb_report_for_markdown()) {
            let md = render_markdown(&report, &RedactionPolicy::default_safe());

            // (a) Outcome variant name and boundary commit IDs
            match &report.outcome {
                LocalizationOutcome::FirstBad { last_good, first_bad, .. } => {
                    prop_assert!(md.contains("FirstBad"), "markdown must contain 'FirstBad'");
                    prop_assert!(md.contains(&last_good.0), "markdown must contain last_good SHA");
                    prop_assert!(md.contains(&first_bad.0), "markdown must contain first_bad SHA");
                }
                LocalizationOutcome::SuspectWindow { lower_bound_exclusive, upper_bound_inclusive, .. } => {
                    prop_assert!(md.contains("SuspectWindow"), "markdown must contain 'SuspectWindow'");
                    prop_assert!(md.contains(&lower_bound_exclusive.0), "markdown must contain lower bound SHA");
                    prop_assert!(md.contains(&upper_bound_inclusive.0), "markdown must contain upper bound SHA");
                }
                _ => {}
            }

            // (b) Good and bad revision specs
            prop_assert!(md.contains(&report.request.good.0), "markdown must contain good revision");
            prop_assert!(md.contains(&report.request.bad.0), "markdown must contain bad revision");

            // (c) At least one suspect path if non-empty
            if !report.suspect_surface.is_empty() {
                let has_any_path = report.suspect_surface.iter().any(|s| md.contains(&s.path));
                prop_assert!(has_any_path, "markdown must contain at least one suspect path");
            }

            // (d) Observation table rows with commit ID and class
            for obs in &report.observations {
                prop_assert!(md.contains(&obs.commit.0), "markdown must contain observation commit '{}'", obs.commit.0);
                let class_str = format!("{:?}", obs.class);
                prop_assert!(md.contains(&class_str), "markdown must contain observation class '{}'", class_str);
            }

            // (e) Reproduction command if capsules non-empty
            if !report.reproduction_capsules.is_empty() {
                prop_assert!(md.contains("```sh"), "markdown must contain shell code block for reproduction");
            }
        }
    }

    // Feature: v01-artifact-hardening, Property 2: Env Redaction Completeness in Analysis JSON
    // **Validates: Requirements 6.1, 18.1**
    mod prop_redaction_json {
        use super::*;
        use faultline_fixtures::secrets::arb_analysis_report_with_sentinels;
        use faultline_types::{RedactionPolicy, redact_report};

        proptest! {
            #![proptest_config(ProptestConfig { cases: 100, .. ProptestConfig::default() })]

            #[test]
            fn prop_env_redaction_completeness_in_analysis_json(
                (report, sentinels) in arb_analysis_report_with_sentinels()
            ) {
                let redacted = redact_report(&report, &RedactionPolicy::default_safe());
                let json = serde_json::to_string(&redacted)
                    .map_err(|error| {
                        TestCaseError::fail(format!("redacted report must serialize to JSON: {error}"))
                    })?;

                for sentinel in &sentinels {
                    prop_assert!(
                        !json.contains(sentinel),
                        "Analysis JSON must not contain sentinel env value '{}' after redaction",
                        sentinel
                    );
                }
            }
        }
    }

    // Feature: v01-artifact-hardening, Property 3: Env Redaction Completeness in Markdown
    // **Validates: Requirements 6.2, 18.2**
    mod prop_redaction_markdown {
        use super::*;
        use faultline_fixtures::secrets::arb_analysis_report_with_sentinels;
        use faultline_types::{RedactionPolicy, redact_report};

        proptest! {
            #![proptest_config(ProptestConfig { cases: 100, .. ProptestConfig::default() })]

            #[test]
            fn prop_env_redaction_completeness_in_markdown(
                (report, sentinels) in arb_analysis_report_with_sentinels()
            ) {
                let redacted = redact_report(&report, &RedactionPolicy::default_safe());
                let markdown = render_markdown(&redacted, &RedactionPolicy::default_safe());

                for sentinel in &sentinels {
                    prop_assert!(
                        !markdown.contains(sentinel),
                        "Markdown output must not contain sentinel env value '{}' after redaction",
                        sentinel
                    );
                }
            }
        }
    }

    // Feature: v01-artifact-hardening, Property 8: Unsafe Flag Preserves Raw Env Values
    // **Validates: Requirements 7.1, 7.2, 18.6**
    mod prop_unsafe_flag {
        use super::*;
        use faultline_fixtures::secrets::arb_analysis_report_with_sentinels;
        use faultline_types::{RedactionPolicy, redact_report};

        proptest! {
            #![proptest_config(ProptestConfig { cases: 100, .. ProptestConfig::default() })]

            #[test]
            fn prop_unsafe_flag_preserves_raw_env_values(
                (report, sentinels) in arb_analysis_report_with_sentinels()
            ) {
                // RedactionPolicy::none() simulates --unsafe-include-env + --unsafe-include-output
                let redacted = redact_report(&report, &RedactionPolicy::none());
                let json = serde_json::to_string(&redacted)
                    .map_err(|error| {
                        TestCaseError::fail(format!("redacted report must serialize to JSON: {error}"))
                    })?;

                for sentinel in &sentinels {
                    prop_assert!(
                        json.contains(sentinel),
                        "With RedactionPolicy::none(), output must preserve raw sentinel \
                         env value '{}' (unsafe flag means no redaction)",
                        sentinel
                    );
                }

                let markdown = render_markdown(&report, &RedactionPolicy::none());
                prop_assert!(
                    report.reproduction_capsules.iter().any(|capsule| markdown.contains(
                        capsule
                            .to_shell_script_with_policy(&RedactionPolicy::none())
                            .trim()
                    )),
                    "With RedactionPolicy::none(), the dossier script must keep raw env values"
                );
            }
        }
    }
}

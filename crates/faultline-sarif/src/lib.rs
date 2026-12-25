//! SARIF v2.1.0 export adapter for faultline `AnalysisReport`.

use faultline_types::{AnalysisReport, LocalizationOutcome, RedactionPolicy, redact_report};
use serde::Serialize;

/// Converts an `AnalysisReport` into a SARIF v2.1.0 JSON string.
///
/// Applies `redact_report()` internally before SARIF generation,
/// ensuring shareable artifacts never contain raw secrets or env values
/// unless the policy explicitly allows it.
pub fn to_sarif(
    report: &AnalysisReport,
    policy: &RedactionPolicy,
) -> Result<String, serde_json::Error> {
    let redacted = redact_report(report, policy);
    let sarif = SarifLog {
        schema: "https://raw.githubusercontent.com/oasis-tcs/sarif-spec/main/sarif-2.1/schema/sarif-schema-2.1.0.json".into(),
        version: "2.1.0".into(),
        runs: vec![build_run(&redacted)],
    };
    serde_json::to_string_pretty(&sarif)
}

fn build_run(report: &AnalysisReport) -> SarifRun {
    let (level, message) = match &report.outcome {
        LocalizationOutcome::FirstBad {
            last_good,
            first_bad,
            ..
        } => (
            "error".to_string(),
            format!("FirstBad: regression introduced after {last_good} in {first_bad}"),
        ),
        LocalizationOutcome::SuspectWindow {
            lower_bound_exclusive,
            upper_bound_inclusive,
            ..
        } => (
            "warning".to_string(),
            format!(
                "SuspectWindow: regression between {lower_bound_exclusive} and {upper_bound_inclusive}"
            ),
        ),
        LocalizationOutcome::Inconclusive { reasons } => {
            let reason_strs: Vec<String> = reasons.iter().map(|r| r.to_string()).collect();
            (
                "note".to_string(),
                format!("Inconclusive: {}", reason_strs.join(", ")),
            )
        }
    };

    let locations: Vec<SarifLocation> = report
        .changed_paths
        .iter()
        .map(|pc| SarifLocation {
            physical_location: SarifPhysicalLocation {
                artifact_location: SarifArtifactLocation {
                    uri: path_to_uri(&pc.path),
                },
            },
        })
        .collect();

    let result = SarifResult {
        rule_id: "faultline/localization".to_string(),
        level,
        message: SarifMessage { text: message },
        locations,
    };

    SarifRun {
        tool: SarifTool {
            driver: SarifToolDriver {
                name: "faultline".to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
            },
        },
        results: {
            let mut results = vec![result];

            // Add suspect_surface entries as additional results
            if !report.suspect_surface.is_empty() {
                let suspect_locations: Vec<SarifLocation> = report
                    .suspect_surface
                    .iter()
                    .map(|entry| SarifLocation {
                        physical_location: SarifPhysicalLocation {
                            artifact_location: SarifArtifactLocation {
                                uri: path_to_uri(&entry.path),
                            },
                        },
                    })
                    .collect();

                results.push(SarifResult {
                    rule_id: "faultline/suspect-surface".to_string(),
                    level: "note".to_string(),
                    message: SarifMessage {
                        text: format!(
                            "Ranked suspect surface: {} paths",
                            report.suspect_surface.len()
                        ),
                    },
                    locations: suspect_locations,
                });
            }

            results
        },
    }
}

/// Encodes a repository path as the relative URI reference that SARIF requires.
///
/// Bytes that RFC 3986 allows in a path segment stay as they are, except `:`,
/// which would read as a scheme in the first segment.
fn path_to_uri(path: &str) -> String {
    let mut uri = String::with_capacity(path.len());
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~!$&'()*+,;=@".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri
}

// --- Internal SARIF structs ---

#[derive(Debug, Clone, Serialize)]
struct SarifLog {
    #[serde(rename = "$schema")]
    schema: String,
    version: String,
    runs: Vec<SarifRun>,
}

#[derive(Debug, Clone, Serialize)]
struct SarifRun {
    tool: SarifTool,
    results: Vec<SarifResult>,
}

#[derive(Debug, Clone, Serialize)]
struct SarifTool {
    driver: SarifToolDriver,
}

#[derive(Debug, Clone, Serialize)]
struct SarifToolDriver {
    name: String,
    version: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SarifResult {
    rule_id: String,
    level: String,
    message: SarifMessage,
    locations: Vec<SarifLocation>,
}

#[derive(Debug, Clone, Serialize)]
struct SarifMessage {
    text: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SarifLocation {
    physical_location: SarifPhysicalLocation,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SarifPhysicalLocation {
    artifact_location: SarifArtifactLocation,
}

#[derive(Debug, Clone, Serialize)]
struct SarifArtifactLocation {
    uri: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use faultline_codes::*;
    use faultline_types::*;
    use std::path::PathBuf;

    fn sample_report(outcome: LocalizationOutcome) -> AnalysisReport {
        AnalysisReport {
            schema_version: ANALYSIS_REPORT_SCHEMA_VERSION.into(),
            run_id: "run-1".into(),
            created_at_epoch_seconds: 1700000000,
            request: AnalysisRequest {
                repo_root: PathBuf::from("/tmp/repo"),
                good: RevisionSpec("abc123".into()),
                bad: RevisionSpec("def456".into()),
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
                revisions: vec![CommitId("abc123".into()), CommitId("def456".into())],
            },
            observations: vec![],
            outcome,
            changed_paths: vec![
                PathChange {
                    status: ChangeStatus::Modified,
                    path: "src/main.rs".into(),
                },
                PathChange {
                    status: ChangeStatus::Added,
                    path: "src/lib.rs".into(),
                },
            ],
            surface: SurfaceSummary {
                total_changes: 2,
                buckets: vec![],
                execution_surfaces: vec![],
            },
            suspect_surface: vec![],
            reproduction_capsules: vec![],
            provenance: None,
        }
    }

    #[test]
    fn sarif_first_bad_produces_error_level() -> serde_json::Result<()> {
        let report = sample_report(LocalizationOutcome::FirstBad {
            last_good: CommitId("abc123".into()),
            first_bad: CommitId("def456".into()),
            confidence: Confidence::high(),
            basis: Default::default(),
        });
        let json = to_sarif(&report, &RedactionPolicy::none())?;
        let v: serde_json::Value = serde_json::from_str(&json)?;
        assert_eq!(v["version"], "2.1.0");
        assert!(
            v["$schema"]
                .as_str()
                .is_some_and(|text| text.contains("sarif-schema-2.1.0"))
        );
        assert_eq!(v["runs"][0]["tool"]["driver"]["name"], "faultline");
        assert_eq!(
            v["runs"][0]["tool"]["driver"]["version"],
            env!("CARGO_PKG_VERSION")
        );
        assert_eq!(v["runs"][0]["results"][0]["level"], "error");
        assert!(
            v["runs"][0]["results"][0]["message"]["text"]
                .as_str()
                .is_some_and(|text| text.contains("FirstBad"))
        );
        assert_eq!(
            v["runs"][0]["results"][0]["locations"]
                .as_array()
                .map(Vec::len),
            Some(2)
        );
        assert_eq!(
            v["runs"][0]["results"][0]["locations"][0]["physicalLocation"]["artifactLocation"]["uri"],
            "src/main.rs"
        );
        Ok(())
    }

    #[test]
    fn sarif_suspect_window_produces_warning_level() -> serde_json::Result<()> {
        let report = sample_report(LocalizationOutcome::SuspectWindow {
            lower_bound_exclusive: CommitId("aaa".into()),
            upper_bound_inclusive: CommitId("bbb".into()),
            confidence: Confidence::medium(),
            reasons: vec![AmbiguityReason::SkippedRevision],
        });
        let json = to_sarif(&report, &RedactionPolicy::none())?;
        let v: serde_json::Value = serde_json::from_str(&json)?;
        assert_eq!(v["runs"][0]["results"][0]["level"], "warning");
        assert!(
            v["runs"][0]["results"][0]["message"]["text"]
                .as_str()
                .is_some_and(|text| text.contains("SuspectWindow"))
        );
        Ok(())
    }

    #[test]
    fn sarif_inconclusive_produces_note_level() -> serde_json::Result<()> {
        let report = sample_report(LocalizationOutcome::Inconclusive {
            reasons: vec![AmbiguityReason::MissingPassBoundary],
        });
        let json = to_sarif(&report, &RedactionPolicy::none())?;
        let v: serde_json::Value = serde_json::from_str(&json)?;
        assert_eq!(v["runs"][0]["results"][0]["level"], "note");
        assert!(
            v["runs"][0]["results"][0]["message"]["text"]
                .as_str()
                .is_some_and(|text| text.contains("Inconclusive"))
        );
        Ok(())
    }

    #[test]
    fn sarif_empty_changed_paths_produces_empty_locations() -> serde_json::Result<()> {
        let mut report = sample_report(LocalizationOutcome::Inconclusive {
            reasons: vec![AmbiguityReason::MissingFailBoundary],
        });
        report.changed_paths = vec![];
        let json = to_sarif(&report, &RedactionPolicy::none())?;
        let v: serde_json::Value = serde_json::from_str(&json)?;
        assert!(
            v["runs"][0]["results"][0]["locations"]
                .as_array()
                .is_some_and(Vec::is_empty)
        );
        Ok(())
    }

    #[test]
    fn sarif_paths_are_encoded_as_uri_references() -> serde_json::Result<()> {
        let cases = [
            ("src/main.rs", "src/main.rs"),
            ("packages/@scope/a+b.ts", "packages/@scope/a+b.ts"),
            ("docs/My Guide.md", "docs/My%20Guide.md"),
            ("src/a#b.rs", "src/a%23b.rs"),
            ("notes/100%.txt", "notes/100%25.txt"),
            ("what?.txt", "what%3F.txt"),
            ("a:b.txt", "a%3Ab.txt"),
            ("app/[id]/page.tsx", "app/%5Bid%5D/page.tsx"),
            ("back\\slash.txt", "back%5Cslash.txt"),
            ("docs/caf\u{e9}.md", "docs/caf%C3%A9.md"),
        ];
        let mut report = sample_report(LocalizationOutcome::Inconclusive {
            reasons: vec![AmbiguityReason::MissingPassBoundary],
        });
        report.changed_paths = cases
            .iter()
            .map(|(path, _)| PathChange {
                status: ChangeStatus::Modified,
                path: (*path).into(),
            })
            .collect();
        report.suspect_surface = cases
            .iter()
            .map(|(path, _)| SuspectEntry {
                path: (*path).into(),
                priority_score: 100,
                surface_kind: "other".into(),
                change_status: ChangeStatus::Modified,
                is_execution_surface: false,
                owner_hint: None,
            })
            .collect();

        let json = to_sarif(&report, &RedactionPolicy::none())?;
        let v: serde_json::Value = serde_json::from_str(&json)?;
        let expected: Vec<Option<&str>> = cases.iter().map(|(_, uri)| Some(*uri)).collect();
        for result in 0..2 {
            let uris: Option<Vec<Option<&str>>> = v
                .pointer(&format!("/runs/0/results/{result}/locations"))
                .and_then(serde_json::Value::as_array)
                .map(|locations| {
                    locations
                        .iter()
                        .map(|loc| {
                            loc.pointer("/physicalLocation/artifactLocation/uri")?
                                .as_str()
                        })
                        .collect()
                });
            assert_eq!(uris.as_ref(), Some(&expected));
        }
        Ok(())
    }

    // Feature: repo-operating-system, Property 41: SARIF Export Structural Validity
    // **Validates: Requirements 3.6**
    mod prop_tests {
        use super::super::*;
        use faultline_fixtures::arb::arb_analysis_report;
        use faultline_types::{LocalizationOutcome, RedactionPolicy};
        use proptest::prelude::*;

        proptest! {
            #![proptest_config(ProptestConfig { cases: 100, .. ProptestConfig::default() })]

            #[test]
            fn prop_sarif_export_structural_validity(report in arb_analysis_report()) {
                let json_str = to_sarif(&report, &RedactionPolicy::none())?;

                // (a) Valid JSON
                let v: serde_json::Value = serde_json::from_str(&json_str)?;

                // (b) version == "2.1.0"
                prop_assert_eq!(
                    v["version"].as_str(),
                    Some("2.1.0"),
                    "SARIF version must be 2.1.0"
                );

                // (c) $schema present
                prop_assert!(
                    v["$schema"].is_string(),
                    "$schema field must be present"
                );

                // (d) Tool name "faultline"
                let tool_name = &v["runs"][0]["tool"]["driver"]["name"];
                prop_assert_eq!(
                    tool_name.as_str(),
                    Some("faultline"),
                    "tool name must be faultline"
                );

                // (e) Result level matches outcome type
                let level = v["runs"][0]["results"][0]["level"]
                    .as_str()
                    .ok_or_else(|| TestCaseError::fail("level must be a string"))?;
                let expected_level = match &report.outcome {
                    LocalizationOutcome::FirstBad { .. } => "error",
                    LocalizationOutcome::SuspectWindow { .. } => "warning",
                    LocalizationOutcome::Inconclusive { .. } => "note",
                };
                prop_assert_eq!(
                    level,
                    expected_level,
                    "level must match outcome type"
                );
            }
        }
    }

    // Feature: v01-artifact-hardening, Property 4: Env Redaction Completeness in SARIF
    // **Validates: Requirements 6.4, 18.3**
    mod prop_redaction_sarif {
        use super::super::*;
        use faultline_fixtures::secrets::arb_analysis_report_with_sentinels;
        use faultline_types::RedactionPolicy;
        use proptest::prelude::*;

        proptest! {
            #![proptest_config(ProptestConfig { cases: 100, .. ProptestConfig::default() })]

            #[test]
            fn prop_env_redaction_completeness_in_sarif(
                (report, sentinels) in arb_analysis_report_with_sentinels()
            ) {
                let sarif_str = to_sarif(&report, &RedactionPolicy::default_safe())?;

                for sentinel in &sentinels {
                    prop_assert!(
                        !sarif_str.contains(sentinel),
                        "SARIF output must not contain sentinel env value '{}' after redaction",
                        sentinel
                    );
                }
            }
        }
    }
}

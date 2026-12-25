use faultline_codes::ProbeKind;
use faultline_ports::ProbePort;
use faultline_probe_exec::ExecProbeAdapter;
use faultline_types::{CheckedOutRevision, CommitId, ProbeSpec, ShellKind};
use std::process::Command;

const INNER: &str = "FAULTLINE_GIT_ENVIRONMENT_INNER";

/// Git's own list of repository-bound variables, minus the two that carry
/// configuration (`GIT_CONFIG_PARAMETERS`, `GIT_CONFIG_COUNT`).
const REPOSITORY_VARIABLES: [&str; 13] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_CONFIG",
    "GIT_DIR",
    "GIT_GRAFT_FILE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
    "GIT_REPLACE_REF_BASE",
    "GIT_SHALLOW_FILE",
    "GIT_WORK_TREE",
];

/// A caller such as a commit hook exports variables that bind Git to its own
/// repository. The predicate must not inherit them, but explicit probe
/// variables and Git configuration still reach it.
#[test]
fn probe_does_not_inherit_repository_git_variables() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var_os(INNER).is_none() {
        // Rerun this test in a child process, so that the polluted environment
        // is really inherited and never touches other tests.
        let mut command = Command::new(std::env::current_exe()?);
        command
            .args([
                "--exact",
                "probe_does_not_inherit_repository_git_variables",
                "--nocapture",
            ])
            .env(INNER, "1")
            .env("GIT_CONFIG_COUNT", "0");
        for variable in REPOSITORY_VARIABLES {
            command.env(variable, "leaked");
        }
        let output = command.output()?;
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }

    let dir = tempfile::tempdir()?;
    let checkout = CheckedOutRevision {
        commit: CommitId("git-environment".into()),
        path: dir.path().to_owned(),
    };
    // `set` lists the variables in both sh and cmd.exe.
    let probe = ProbeSpec::Shell {
        kind: ProbeKind::Custom,
        shell: ShellKind::Default,
        script: "set".into(),
        env: vec![("GIT_INDEX_FILE".into(), "explicit".into())],
        timeout_seconds: 30,
    };
    let stdout = ExecProbeAdapter.run(&checkout, &probe)?.stdout;
    // sh quotes the values it lists; cmd.exe does not.
    let listed: Vec<String> = stdout
        .lines()
        .filter(|line| line.starts_with("GIT_"))
        .map(|line| line.replace('\'', ""))
        .collect();
    for variable in REPOSITORY_VARIABLES {
        assert!(
            !listed.contains(&format!("{variable}=leaked")),
            "{variable} reached the predicate"
        );
    }
    assert!(
        listed.contains(&"GIT_INDEX_FILE=explicit".to_string()),
        "{listed:?}"
    );
    assert!(
        listed.contains(&"GIT_CONFIG_COUNT=0".to_string()),
        "{listed:?}"
    );
    Ok(())
}

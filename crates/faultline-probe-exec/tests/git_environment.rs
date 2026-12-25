//! Exercise the real predicate process with repository-bound settings inherited
//! from a caller. Run the polluted environment in a child, away from other tests.
use faultline_codes::ProbeKind;
use faultline_ports::ProbePort;
use faultline_probe_exec::ExecProbeAdapter;
use faultline_types::{CheckedOutRevision, CommitId, ProbeSpec, ShellKind};
use std::process::Command;

const INNER: &str = "FAULTLINE_GIT_ENVIRONMENT_INNER";
type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn probe_does_not_inherit_repository_git_variables() -> TestResult {
    let Some(root) = std::env::var_os(INNER) else {
        let repo = tempfile::tempdir()?;
        let fixture_git = || {
            let mut cmd = Command::new("git");
            cmd.current_dir(repo.path());
            for key in faultline_ports::REPOSITORY_GIT_VARIABLES {
                cmd.env_remove(key);
            }
            cmd
        };
        if !fixture_git().args(["init", "-q"]).status()?.success() {
            return Err("git init failed".into());
        }
        // HEAD would resolve to replacement bytes if the predicate enables
        // local replace refs, even when the checkout contains the real tree.
        let git = |args: &[&str]| -> TestResult {
            let result = fixture_git()
                .args([
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "commit.gpgSign=false",
                    "-c",
                    "core.hooksPath=/dev/null",
                ])
                .args(args)
                .output()?;
            if !result.status.success() {
                return Err(format!(
                    "git {args:?} failed: {}",
                    String::from_utf8_lossy(&result.stderr)
                )
                .into());
            }
            Ok(())
        };
        std::fs::write(repo.path().join("file.txt"), "replacement\n")?;
        git(&["add", "file.txt"])?;
        git(&["commit", "-qm", "old"])?;
        std::fs::write(repo.path().join("file.txt"), "tracked\n")?;
        git(&["commit", "-qam", "new"])?;
        git(&["replace", "HEAD", "HEAD~1"])?;
        let mut child = Command::new(std::env::current_exe()?);
        child
            .args([
                "--exact",
                "probe_does_not_inherit_repository_git_variables",
                "--nocapture",
            ])
            .env(INNER, repo.path())
            .env_remove("GIT_NO_REPLACE_OBJECTS")
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "faultline.fixture")
            .env("GIT_CONFIG_VALUE_0", "retained");
        for variable in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_COMMON_DIR",
        ] {
            child.env(variable, "caller-only");
        }
        let result = child.output()?;
        if !result.status.success() || !String::from_utf8_lossy(&result.stdout).contains("1 passed")
        {
            return Err(format!(
                "polluted Git child failed: {} {}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            )
            .into());
        }
        return Ok(());
    };
    let checkout = CheckedOutRevision {
        commit: CommitId("test".into()),
        path: root.into(),
    };
    for (args, expected, env) in [
        (vec!["rev-parse", "--is-inside-work-tree"], "true", vec![]),
        (
            vec!["rev-parse", "--git-path", "index"],
            "chosen-index",
            vec![("GIT_INDEX_FILE".to_owned(), "chosen-index".to_owned())],
        ),
        (vec!["config", "faultline.fixture"], "retained", vec![]),
        (vec!["show", "HEAD:file.txt"], "tracked", vec![]),
    ] {
        let executable = ProbeSpec::Exec {
            kind: ProbeKind::Custom,
            program: "git".into(),
            args: args.iter().map(ToString::to_string).collect(),
            env: env.clone(),
            timeout_seconds: 30,
        };
        let shell = ProbeSpec::Shell {
            kind: ProbeKind::Custom,
            shell: ShellKind::Default,
            script: format!("git {}", args.join(" ")),
            env,
            timeout_seconds: 30,
        };
        for spec in [executable, shell] {
            let result = ExecProbeAdapter.run(&checkout, &spec)?;
            if result.exit_code != Some(0) || result.stdout.trim() != expected {
                return Err(format!(
                    "probe {spec:?} did not return {expected:?} (exit {:?})",
                    result.exit_code
                )
                .into());
            }
        }
    }
    Ok(())
}

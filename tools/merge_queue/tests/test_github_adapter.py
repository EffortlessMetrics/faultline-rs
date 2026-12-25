"""Standard-library behavior tests for the read-only merge-queue adapter."""

from __future__ import annotations

import contextlib
import http.client
import io
import json
import os
from pathlib import Path
import sys
import tempfile
import time
import unittest
from unittest import mock

HERE = Path(__file__).resolve()
sys.path.insert(0, str(HERE.parents[1]))
import github_adapter as adapter  # noqa: E402

BASE = "1" * 40
HEAD = "2" * 40
PR_HEAD = "3" * 40
FAILED_HEAD = "4" * 40
TREE = "5" * 40
REPO = "github.com/EffortlessMetrics/example"

SAMPLE_CHECK = {
    "id": "ci",
    "probe": {
        "Shell": {
            "kind": "Test",
            "shell": "PosixSh",
            "script": "python3 scripts/test-merge-group-lifecycle.py",
            "env": [],
            "timeout_seconds": 120,
        }
    },
    "expected_failure_signature": "AssertionError",
}


class FakeClient:
    def __init__(self):
        self.pulls = {4784: {"head": {"sha": PR_HEAD}}}
        self.commits = {
            FAILED_HEAD: {"parents": [{"sha": BASE}], "commit": {"tree": {"sha": TREE}}},
            BASE: {"parents": [], "commit": {"tree": {"sha": "6" * 40}}},
        }
        self.runs = {
            FAILED_HEAD: [
                {"id": 11, "name": "ci", "status": "completed", "conclusion": "failure", "output": {"text": "AssertionError"}},
                {"id": 12, "name": "other", "status": "completed", "conclusion": "success"},
            ],
            BASE: [
                {"id": 10, "name": "ci", "status": "completed", "conclusion": "success"},
            ],
        }
        self.annotations = {11: [{"message": "AssertionError"}]}
        self.mutations = 0

    def pull_request(self, repository, number):
        assert repository == REPO
        return self.pulls[number]

    def commit(self, repository, sha):
        assert repository == REPO
        return self.commits[sha]

    def check_runs(self, repository, sha):
        assert repository == REPO
        return self.runs.get(sha, [])

    def check_run_annotations(self, repository, check_run_id):
        assert repository == REPO
        return self.annotations.get(check_run_id, [])


class ManifestTests(unittest.TestCase):
    def incident(self):
        return {
            "repository": REPO,
            "base_sha": BASE,
            "head_sha": FAILED_HEAD,
            "head_branch": "gh-readonly-queue/main/pr-4784-1111111111111111111111111111111111111111",
            "environment_fingerprint": "linux-ubuntu-24.04-python3.12",
            "checks": [SAMPLE_CHECK],
        }

    def test_event_manifest_resolves_ordered_pr_head_and_squash_strategy(self):
        client = FakeClient()
        manifest = adapter.build_manifest(
            self.incident(),
            repository_root=Path("/repo"),
            client=client,
        )
        self.assertEqual(manifest["schema_version"], "0.1.0")
        self.assertEqual(manifest["base"], BASE)
        self.assertEqual(manifest["expected_failed_commit"], FAILED_HEAD)
        self.assertEqual(manifest["entries"], [{"id": "pr-4784", "head": PR_HEAD}])
        self.assertEqual(manifest["integration_strategy"], "squash")
        self.assertEqual(manifest["queue_generation"][: len(REPO)], REPO)

    def test_explicit_entries_and_merge_strategy_do_not_need_network(self):
        incident = {
            "repository": REPO,
            "base_sha": BASE,
            "head_sha": FAILED_HEAD,
            "entries": [{"id": "pr-a", "head": PR_HEAD}, {"id": "pr-b", "head": "7" * 40}],
            "integration_strategy": "merge",
            "environment_fingerprint": "env",
            "checks": [SAMPLE_CHECK],
        }
        manifest = adapter.build_manifest(incident, repository_root=Path("/repo"))
        self.assertEqual([entry["id"] for entry in manifest["entries"]], ["pr-a", "pr-b"])
        self.assertEqual(manifest["integration_strategy"], "merge")

    def test_ambiguous_multi_pr_branch_without_entries_refuses_instead_of_guessing(self):
        incident = self.incident()
        incident.pop("head_branch")
        incident["head_branch"] = "gh-readonly-queue/main/pr-1-x"
        client = FakeClient()
        # fake client knows PR 4784 only; PR 1 lookup must fail loudly
        with self.assertRaises((KeyError, adapter.AdapterError)):
            adapter.build_manifest(incident, repository_root=Path("/repo"), client=client)
        incident["head_branch"] = "gh-readonly-queue/main/main-queue"
        with self.assertRaises(adapter.AdapterError):
            adapter.build_manifest(incident, repository_root=Path("/repo"), client=client)

    def test_collects_completed_check_run_observations_with_full_identity(self):
        client = FakeClient()
        manifest = adapter.build_manifest(
            self.incident(),
            repository_root=Path("/repo"),
            client=client,
            environment_fingerprint="linux-ubuntu-24.04-python3.12",
            collect_ci_observations=True,
        )
        observations = manifest["supplied_observations"]
        by_id = {item["id"]: item for item in observations}
        self.assertEqual(set(by_id), {"check-run-11", "check-run-10"})
        self.assertEqual(by_id["check-run-10"]["class"], "Pass")
        self.assertEqual(by_id["check-run-11"]["class"], "Fail")
        self.assertEqual(by_id["check-run-11"]["failure_signature"], "AssertionError")
        for item in observations:
            self.assertEqual(item["repository"], REPO)
            self.assertEqual(item["environment_fingerprint"], "linux-ubuntu-24.04-python3.12")
            self.assertEqual(item["check_fingerprint"], adapter.check_fingerprint(SAMPLE_CHECK))
        self.assertEqual(client.mutations, 0)

    def test_check_fingerprint_matches_rust_contract(self):
        self.assertEqual(adapter.check_fingerprint(SAMPLE_CHECK), "c1f87db69a7a4fff")

    def collected_ids(self, client):
        manifest = adapter.build_manifest(
            self.incident(),
            repository_root=Path("/repo"),
            client=client,
            environment_fingerprint="ci-env",
            collect_ci_observations=True,
        )
        return [item["id"] for item in manifest["supplied_observations"]]

    def test_inconclusive_check_runs_are_not_collected_as_failures(self):
        for conclusion in ("timed_out", "cancelled", "skipped", "neutral", "stale", None):
            with self.subTest(conclusion=conclusion):
                client = FakeClient()
                client.runs[FAILED_HEAD][0]["conclusion"] = conclusion
                self.assertEqual(self.collected_ids(client), ["check-run-10"])

    def test_contradictory_check_runs_at_one_commit_are_not_collected(self):
        rerun = {"id": 13, "name": "ci", "status": "completed", "conclusion": "success"}
        for position in (0, 2):
            with self.subTest(position=position):
                client = FakeClient()
                client.runs[FAILED_HEAD].insert(position, rerun)
                self.assertEqual(self.collected_ids(client), ["check-run-10"])

    def test_agreeing_check_runs_at_one_commit_are_all_collected(self):
        client = FakeClient()
        client.runs[BASE].append({"id": 14, "name": "ci", "status": "completed", "conclusion": "success"})
        self.assertEqual(self.collected_ids(client), ["check-run-10", "check-run-14", "check-run-11"])

    def test_collection_requires_an_explicit_environment_fingerprint(self):
        without = self.incident()
        without.pop("environment_fingerprint")
        for incident in (without, self.incident()):
            with self.subTest(incident_fingerprint=incident.get("environment_fingerprint")):
                with self.assertRaisesRegex(adapter.AdapterError, "--environment-fingerprint"):
                    adapter.build_manifest(
                        incident,
                        repository_root=Path("/repo"),
                        client=FakeClient(),
                        collect_ci_observations=True,
                    )

    def test_supplied_observations_keep_their_own_environment_fingerprint(self):
        incident = {
            "repository": "github.com/example/repo",
            "base_sha": BASE,
            "head_sha": HEAD,
            "entries": [{"id": "pr-1", "head": PR_HEAD}],
            "checks": [SAMPLE_CHECK],
            "integration_strategy": "squash",
            "supplied_observations": [{"id": "ci-1", "environment_fingerprint": "ci-image"}],
        }
        first = adapter.build_manifest(
            incident, repository_root=Path("."), environment_fingerprint="shadow-runner"
        )
        # The same must hold when the incident is already a complete manifest.
        second = adapter.build_manifest(
            first, repository_root=Path("."), environment_fingerprint="other-runner"
        )
        for manifest, probe_environment in ((first, "shadow-runner"), (second, "other-runner")):
            with self.subTest(probe_environment=probe_environment):
                self.assertEqual(manifest["environment_fingerprint"], probe_environment)
                self.assertEqual(
                    [item["environment_fingerprint"] for item in manifest["supplied_observations"]],
                    ["ci-image"],
                )

    def test_webhook_merge_group_payload_is_accepted(self):
        event = {
            "action": "checks_requested",
            "merge_group": {
                "head_sha": FAILED_HEAD,
                "head_ref": f"refs/heads/gh-readonly-queue/main/pr-4784-{BASE}",
                "base_sha": BASE,
                "base_ref": "refs/heads/main",
                "head_commit": {"id": FAILED_HEAD, "tree_id": TREE},
            },
            "repository": {"id": 1, "name": "example", "full_name": "EffortlessMetrics/example"},
            "organization": {"login": "EffortlessMetrics"},
            "sender": {"login": "github-merge-queue[bot]"},
        }
        with mock.patch.dict(os.environ):
            for name in ("GITHUB_REPOSITORY", "GITHUB_REF", "GITHUB_REF_NAME"):
                os.environ.pop(name, None)
            manifest = adapter.build_manifest(
                event, repository_root=Path("/repo"), client=FakeClient(), checks=[SAMPLE_CHECK]
            )
        self.assertEqual(manifest["repository_identity"], REPO)
        self.assertEqual(manifest["base"], BASE)
        self.assertEqual(manifest["expected_failed_commit"], FAILED_HEAD)
        self.assertEqual(manifest["entries"], [{"id": "pr-4784", "head": PR_HEAD}])

    def test_full_manifest_rejects_options_it_cannot_apply(self):
        manifest = adapter.build_manifest(self.incident(), repository_root=Path("/repo"), client=FakeClient())
        self.assertEqual(adapter.build_manifest(manifest, repository_root=Path("/repo")), manifest)
        for option, arguments in (
            ("--collect-observations", {"collect_ci_observations": True, "environment_fingerprint": "ci-env"}),
            ("--repository", {"repository_override": "other/repo"}),
            ("--queue-prs", {"queue_prs": [1]}),
        ):
            with self.subTest(option=option):
                with self.assertRaisesRegex(adapter.AdapterError, option):
                    adapter.build_manifest(
                        manifest, repository_root=Path("/repo"), client=FakeClient(), **arguments
                    )


class ClientTests(unittest.TestCase):
    def test_transport_failures_are_adapter_errors(self):
        for error in (
            ConnectionResetError("reset"),
            http.client.RemoteDisconnected("closed"),
            http.client.IncompleteRead(b"{"),
            TimeoutError("slow"),
        ):
            with self.subTest(error=type(error).__name__):
                with mock.patch.object(adapter.urllib.request, "urlopen", side_effect=error):
                    with self.assertRaises(adapter.AdapterError):
                        adapter.GitHubReadOnlyClient().commit(REPO, BASE)

    def test_check_runs_requests_every_attempt_and_refuses_a_truncated_listing(self):
        client = adapter.GitHubReadOnlyClient()
        with mock.patch.object(client, "_get", return_value={"check_runs": [{"id": 1}]}) as get:
            self.assertEqual(client.check_runs(REPO, BASE), [{"id": 1}])
        self.assertIn("filter=all", get.call_args.args[0])
        with mock.patch.object(client, "_get", return_value={"check_runs": [{"id": 1}] * 100}):
            with self.assertRaisesRegex(adapter.AdapterError, "too many check runs"):
                client.check_runs(REPO, BASE)


class WorkflowTests(unittest.TestCase):
    def test_no_checkout_persists_the_job_token(self):
        root = Path(__file__).resolve().parents[3]
        workflow = (root / ".github/workflows/merge-queue-shadow.yml").read_text(encoding="utf-8")
        steps = [step for step in workflow.split("\n      - ") if "uses: actions/checkout@" in step]
        self.assertTrue(steps)
        for step in steps:
            self.assertIn("persist-credentials: false", step)


class ShadowTests(unittest.TestCase):
    def manifest(self, tmp: Path):
        return adapter.build_manifest(
            {
                "repository": REPO,
                "base_sha": BASE,
                "head_sha": FAILED_HEAD,
                "entries": [{"id": "pr-1", "head": PR_HEAD}],
                "integration_strategy": "squash",
                "environment_fingerprint": "env",
                "queue_generation": "generation-1",
                "checks": [SAMPLE_CHECK],
            },
            repository_root=tmp,
        )

    def write_fake_cli(self, tmp: Path, *, sleep: float = 0.0, report: bool = True) -> Path:
        script = tmp / "fake_faultline.py"
        script.write_text(
            "import json, os, sys, time\n"
            f"time.sleep({sleep})\n"
            "out = sys.argv[sys.argv.index('--output') + 1]\n"
            f"report = {report!r}\n"
            "if report:\n"
            "    data = {'outcome': {'state': 'recovered'}, 'diagnosis': {'status': 'Complete'}, "
            "'schema_version': '0.2.0', 'env_keys': sorted(os.environ)}\n"
            "    open(out, 'w', encoding='utf-8').write(json.dumps(data))\n"
            "print('fake diagnosis')\n",
            encoding="utf-8",
        )
        return script

    def command(self, tmp: Path, script: Path) -> str:
        return f"{sys.executable} {script}"

    def test_shadow_invokes_cli_with_sanitized_environment_and_writes_artifact(self):
        with tempfile.TemporaryDirectory() as directory:
            tmp = Path(directory)
            manifest = self.manifest(tmp)
            script = self.write_fake_cli(tmp)
            old = os.environ.get("GITHUB_TOKEN")
            os.environ["GITHUB_TOKEN"] = "secret-sentinel"
            try:
                output = tmp / "shadow.json"
                code, artifact = adapter.run_shadow(
                    manifest,
                    faultline_command=self.command(tmp, script),
                    output_path=output,
                    state_dir=tmp / "state",
                    timeout_seconds=10,
                )
            finally:
                if old is None:
                    os.environ.pop("GITHUB_TOKEN", None)
                else:
                    os.environ["GITHUB_TOKEN"] = old
            self.assertEqual(code, 0)
            self.assertTrue(output.is_file())
            self.assertEqual(artifact["status"], "diagnosed")
            self.assertEqual(artifact["authority"], "none")
            env_keys = artifact["faultline_report"]["env_keys"]
            self.assertNotIn("GITHUB_TOKEN", env_keys)
            self.assertIn("PATH", env_keys)

    def test_configured_token_variable_never_reaches_the_child(self):
        with tempfile.TemporaryDirectory() as directory:
            tmp = Path(directory)
            incident = tmp / "incident.json"
            incident.write_text(json.dumps(self.manifest(tmp)), encoding="utf-8")
            output = tmp / "shadow.json"
            secrets = {
                "QUEUE_READER": "secret-sentinel",
                "GH_PAT": "secret-sentinel",
                "ANTHROPIC_API_KEY": "secret-sentinel",
                "AWS_ACCESS_KEY_ID": "secret-sentinel",
                "DB_PASSWD": "secret-sentinel",
            }
            with mock.patch.dict(os.environ, {**secrets, "GEM_PATH": "kept"}):
                with contextlib.redirect_stdout(io.StringIO()):
                    code = adapter.main(
                        [
                            "shadow",
                            "--incident", str(incident),
                            "--repo-root", str(tmp),
                            "--github-token-env", "QUEUE_READER",
                            "--faultline", self.command(tmp, self.write_fake_cli(tmp)),
                            "--state-dir", str(tmp / "state"),
                            "--output", str(output),
                        ]
                    )
            self.assertEqual(code, 0)
            env_keys = json.loads(output.read_text(encoding="utf-8"))["faultline_report"]["env_keys"]
            self.assertEqual(set(secrets) & set(env_keys), set())
            self.assertIn("PATH", env_keys)
            self.assertIn("GEM_PATH", env_keys)

    def test_unlaunchable_faultline_replaces_a_previous_report_and_exits_2(self):
        with tempfile.TemporaryDirectory() as directory:
            tmp = Path(directory)
            output = tmp / "shadow.json"
            output.write_text('{"status": "diagnosed"}', encoding="utf-8")
            code, artifact = adapter.run_shadow(
                self.manifest(tmp),
                faultline_command="faultline-command-that-does-not-exist",
                output_path=output,
                state_dir=tmp / "state",
                timeout_seconds=10,
            )
            self.assertEqual(code, 2)
            self.assertEqual(artifact["status"], "launch_error")
            self.assertEqual(json.loads(output.read_text(encoding="utf-8")), artifact)
            self.assertEqual(list((tmp / "state").iterdir()), [], "nothing is cached and the lock is released")

    def test_shadow_deduplicates_repeated_manifest_and_detects_stale_generation(self):
        with tempfile.TemporaryDirectory() as directory:
            tmp = Path(directory)
            manifest = self.manifest(tmp)
            counter = tmp / "count.txt"
            script = tmp / "fake_faultline.py"
            script.write_text(
                "from pathlib import Path\n"
                "import json, sys\n"
                f"p = Path({str(counter)!r})\n"
                "p.write_text(str(int(p.read_text())+1 if p.exists() else 1))\n"
                "out = sys.argv[sys.argv.index('--output') + 1]\n"
                "open(out, 'w', encoding='utf-8').write(json.dumps({'outcome': {'state': 'recovered'}}))\n",
                encoding="utf-8",
            )
            state = tmp / "state"
            output = tmp / "shadow.json"
            code, first = adapter.run_shadow(
                manifest,
                faultline_command=self.command(tmp, script),
                output_path=output,
                state_dir=state,
                timeout_seconds=10,
            )
            self.assertEqual(code, 0)
            self.assertFalse(first["deduplicated"])
            code, second = adapter.run_shadow(
                manifest,
                faultline_command=self.command(tmp, script),
                output_path=output,
                state_dir=state,
                timeout_seconds=10,
            )
            self.assertEqual(code, 0)
            self.assertTrue(second["deduplicated"])
            self.assertEqual(counter.read_text(), "1")

            stale_output = tmp / "stale.json"
            code, stale = adapter.run_shadow(
                manifest,
                faultline_command=self.command(tmp, script),
                output_path=stale_output,
                state_dir=state,
                timeout_seconds=10,
                current_generation="generation-2",
            )
            self.assertEqual(code, 3)
            self.assertEqual(stale["status"], "stale_generation")
            self.assertEqual(counter.read_text(), "1")

    def test_shadow_timeout_is_bounded_and_records_timeout_status(self):
        with tempfile.TemporaryDirectory() as directory:
            tmp = Path(directory)
            manifest = self.manifest(tmp)
            script = self.write_fake_cli(tmp, sleep=30.0)
            started = time.monotonic()
            code, artifact = adapter.run_shadow(
                manifest,
                faultline_command=self.command(tmp, script),
                output_path=tmp / "shadow.json",
                state_dir=tmp / "state",
                timeout_seconds=0.5,
            )
            elapsed = time.monotonic() - started
            self.assertEqual(code, 3)
            self.assertEqual(artifact["status"], "timed_out")
            self.assertLess(elapsed, 8.0, "timeout must kill the bounded investigation promptly")


if __name__ == "__main__":
    unittest.main(verbosity=2)

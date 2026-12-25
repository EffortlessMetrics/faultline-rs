#!/usr/bin/env python3
"""Read-only GitHub merge-queue adapter and shadow-mode runner for Faultline.

This component never mutates a pull request, merge queue, branch, check, or
tag. It converts a GitHub merge_group incident (event JSON or a captured
incident manifest) into the versioned queue manifest consumed by
`faultline-rs queue diagnose`, optionally validates previously completed CI
observations through read-only GitHub API GET requests, and runs Faultline in
shadow mode with bounded execution, deduplication, stale-generation refusal,
and sanitized environment variables.
"""

from __future__ import annotations

import argparse
import hashlib
import http.client
import json
import os
from pathlib import Path
import platform
import re
import shlex
import signal
import subprocess
import sys
import tempfile
import time
import urllib.request

SCHEMA_VERSION = "0.1.0"
DEFAULT_API_URL = "https://api.github.com"
DEFAULT_STATE_DIR = ".faultline-shadow-state"
COMMIT_SHA_RE = re.compile(r"^[0-9a-f]{40}$")
QUEUE_BRANCH_PR_RE = re.compile(r"pr-([1-9][0-9]*)-")
SENSITIVE_ENV_EXACT = {
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "ACTIONS_RUNTIME_TOKEN",
    "ACTIONS_ID_TOKEN_REQUEST_TOKEN",
    "ACTIONS_ID_TOKEN_REQUEST_URL",
    "GIT_ASKPASS",
    "SSH_AUTH_SOCK",
    "CARGO_REGISTRY_TOKEN",
    "CARGO_REGISTRIES_CRATES_IO_TOKEN",
}
SENSITIVE_ENV_MARKERS = (
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "CREDENTIAL",
    "PRIVATE_KEY",
    "API_KEY",
    "ACCESS_KEY",
)


class AdapterError(Exception):
    """An invalid incident, manifest, or adapter invocation."""


class Cancelled(Exception):
    """Raised when a shadow investigation receives a termination signal."""


def canonical_json(value) -> str:
    return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False)


def sha256_hex(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def stable_fnv1a64(data: bytes) -> str:
    """Match faultline_types::stable_hash (64-bit FNV-1a, 16 lowercase hex)."""
    value = 0xCBF29CE484222325
    for byte in data:
        value ^= byte
        value = (value * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    return f"{value:016x}"


def _probe_for_fingerprint(probe: dict):
    if not isinstance(probe, dict) or len(probe) != 1:
        raise AdapterError("probe must be an externally tagged Exec or Shell object")
    if "Shell" in probe:
        shell = probe["Shell"]
        return {
            "Shell": {
                "kind": shell["kind"],
                "shell": shell["shell"],
                "script": shell["script"],
                "env": shell.get("env", []),
                "timeout_seconds": shell["timeout_seconds"],
            }
        }
    if "Exec" in probe:
        command = probe["Exec"]
        return {
            "Exec": {
                "kind": command["kind"],
                "program": command["program"],
                "args": command.get("args", []),
                "env": command.get("env", []),
                "timeout_seconds": command["timeout_seconds"],
            }
        }
    raise AdapterError("probe must use Exec or Shell variant")


def check_fingerprint(check: dict) -> str:
    """Match queue NamedCheck::check_fingerprint for supplied observations."""
    payload = {
        "expected_failure_signature": check.get("expected_failure_signature"),
        "id": check["id"],
        "probe": _probe_for_fingerprint(check["probe"]),
    }
    # serde_json::Value uses ordered maps, so nested probe fields are sorted
    # too when the payload is stringified.
    return stable_fnv1a64(canonical_json(payload).encode("utf-8"))


def default_policy() -> dict:
    return {
        "max_diagnosis_rounds": 32,
        "max_subset_experiments": 64,
        "max_total_probes": 256,
        "require_failure_signature_match": False,
        "require_reproduction_fidelity": True,
        "require_verified_boundary": False,
        "search": {
            "flake_policy": {"retries": 0, "stability_threshold": 1.0},
            "max_probes": 64,
            "monotonicity": "off",
        },
    }


def normalize_repository_identity(value: str) -> str:
    if not isinstance(value, str) or not value.strip():
        raise AdapterError("repository identity must be a non-empty string")
    normalized = value.strip()
    if normalized.startswith("https://github.com/"):
        normalized = normalized[len("https://github.com/") :]
    elif normalized.startswith("http://github.com/"):
        normalized = normalized[len("http://github.com/") :]
    if normalized.endswith(".git"):
        normalized = normalized[: -len(".git")]
    normalized = normalized.strip("/")
    if normalized.count("/") == 1:
        normalized = "github.com/" + normalized
    if not normalized.startswith("github.com/") or normalized.count("/") != 2:
        raise AdapterError(f"unsupported repository identity: {value!r}")
    return normalized


def validate_commit(value, field: str) -> str:
    if not isinstance(value, str) or not COMMIT_SHA_RE.fullmatch(value):
        raise AdapterError(f"{field} must be a 40-character lowercase Git SHA")
    return value


def load_json(path: Path):
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except OSError as error:
        raise AdapterError(f"cannot read {path}: {error}") from error
    except json.JSONDecodeError as error:
        raise AdapterError(f"invalid JSON in {path}: {error}") from error


def write_json_atomic(path: Path, value) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    data = json.dumps(value, indent=2, sort_keys=True) + "\n"
    with tempfile.NamedTemporaryFile(
        "w", encoding="utf-8", dir=path.parent, delete=False, prefix=path.name + "."
    ) as handle:
        temporary = Path(handle.name)
        handle.write(data)
        handle.flush()
        os.fsync(handle.fileno())
    try:
        temporary.replace(path)
    finally:
        if temporary.exists():
            temporary.unlink()


class GitHubReadOnlyClient:
    """Minimal read-only GitHub REST client (GET only)."""

    def __init__(self, token: str | None = None, api_url: str = DEFAULT_API_URL):
        self.token = token
        self.api_url = api_url.rstrip("/")

    def _get(self, path: str):
        url = self.api_url + path
        request = urllib.request.Request(
            url,
            headers={
                "Accept": "application/vnd.github+json",
                "User-Agent": "faultline-merge-queue-adapter",
                **({"Authorization": f"Bearer {self.token}"} if self.token else {}),
            },
            method="GET",
        )
        try:
            with urllib.request.urlopen(request, timeout=30) as response:
                return json.load(response)
        except (OSError, http.client.HTTPException, ValueError) as error:
            # URLError and TimeoutError are OSErrors; JSON and text decoding
            # failures are ValueErrors.
            raise AdapterError(f"read-only GitHub request failed for {path}: {error}") from error

    def pull_request(self, repository: str, number: int) -> dict:
        owner_repo = repository.removeprefix("github.com/")
        return self._get(f"/repos/{owner_repo}/pulls/{number}")

    def commit(self, repository: str, sha: str) -> dict:
        owner_repo = repository.removeprefix("github.com/")
        return self._get(f"/repos/{owner_repo}/commits/{sha}")

    def check_runs(self, repository: str, sha: str) -> list[dict]:
        owner_repo = repository.removeprefix("github.com/")
        results: list[dict] = []
        # filter=all: the default "latest" hides an earlier failure that was
        # re-run in the same check suite.
        for page in range(1, 11):
            payload = self._get(
                f"/repos/{owner_repo}/commits/{sha}/check-runs?filter=all&per_page=100&page={page}"
            )
            runs = payload.get("check_runs", [])
            results.extend(runs)
            if len(runs) < 100:
                return results
        raise AdapterError(
            f"too many check runs for {sha}; a truncated listing could hide contradictory evidence"
        )

    def check_run_annotations(self, repository: str, check_run_id: int) -> list[dict]:
        owner_repo = repository.removeprefix("github.com/")
        payload = self._get(f"/repos/{owner_repo}/check-runs/{check_run_id}/annotations?per_page=100")
        if isinstance(payload, list):
            return payload
        return []


def _entries_from_incident(incident: dict):
    raw = incident.get("entries") or incident.get("queue_entries")
    if raw is None:
        return None
    if isinstance(raw, dict):
        return [{"id": str(key), "head": validate_commit(value, f"entries[{key}]")} for key, value in raw.items()]
    if isinstance(raw, list):
        entries = []
        for index, item in enumerate(raw):
            if not isinstance(item, dict) or "id" not in item or "head" not in item:
                raise AdapterError(f"entries[{index}] must contain id and head")
            entries.append({"id": str(item["id"]), "head": validate_commit(item["head"], f"entries[{index}].head")})
        return entries
    raise AdapterError("entries must be an array or object")


def _pr_numbers_from_incident(incident: dict, override: list[int] | None) -> list[int]:
    if override:
        return override
    if incident.get("pr_numbers"):
        return [int(value) for value in incident["pr_numbers"]]
    branch = (
        incident.get("head_branch")
        or incident.get("ref_name")
        or incident.get("merge_group", {}).get("head_branch")
        or incident.get("merge_group", {}).get("head_ref")
        or os.environ.get("GITHUB_REF_NAME")
        or os.environ.get("GITHUB_REF", "")
    )
    return [int(value) for value in QUEUE_BRANCH_PR_RE.findall(branch or "")]


def _resolve_strategy(strategy: str, incident: dict, repository: str, failed_commit: str, client):
    requested = strategy or incident.get("integration_strategy") or incident.get("strategy") or "auto"
    if requested in ("squash", "merge", "rebase"):
        return requested
    if requested != "auto":
        raise AdapterError(f"unsupported integration strategy: {requested!r}")
    parents = incident.get("head_parents")
    if parents is None and client is not None:
        commit = client.commit(repository, failed_commit)
        parents = [parent.get("sha") for parent in commit.get("parents", [])]
    if parents is None:
        raise AdapterError(
            "cannot infer integration strategy without commit parents; supply --strategy squash|merge|rebase"
        )
    if len(parents) > 1:
        return "merge"
    return "squash"


def collect_observations(
    client: GitHubReadOnlyClient,
    manifest: dict,
    base_tree: str | None = None,
    head_tree: str | None = None,
) -> list[dict]:
    """Collect completed check-run evidence with full identity binding.

    A failing observation without a verifiable expected failure signature is
    still emitted only when the check has no expected signature; Faultline
    records it as failure-mechanism unverified otherwise. Only `success` and
    `failure` conclusions are evidence: a timed-out or cancelled run says
    nothing about the code, so its state is left for Faultline to probe. The
    same applies when completed runs of one check disagree at one commit.
    Nothing here mutates GitHub state.
    """
    repository = manifest["repository_identity"]
    checks = {check["id"]: check for check in manifest["checks"]}
    environment = manifest.get("environment_fingerprint")
    if not environment:
        return []
    targets = []
    if base_tree:
        targets.append((manifest["base"], base_tree))
    if manifest.get("expected_failed_commit") and head_tree:
        targets.append((manifest["expected_failed_commit"], head_tree))
    observations: list[dict] = []
    for commit_sha, tree_sha in targets:
        collected: dict[str, list[dict]] = {}
        for check_run in client.check_runs(repository, commit_sha):
            name = check_run.get("name")
            if name not in checks or check_run.get("status") != "completed":
                continue
            conclusion = check_run.get("conclusion")
            if conclusion == "success":
                observation_class = "Pass"
            elif conclusion == "failure":
                observation_class = "Fail"
            else:
                continue
            check = checks[name]
            failure_signature = None
            expected = check.get("expected_failure_signature")
            if observation_class == "Fail" and expected:
                texts = []
                output = check_run.get("output") or {}
                for value in (output.get("title"), output.get("summary"), output.get("text")):
                    if isinstance(value, str):
                        texts.append(value)
                try:
                    for annotation in client.check_run_annotations(repository, check_run["id"]):
                        if isinstance(annotation.get("message"), str):
                            texts.append(annotation["message"])
                except AdapterError:
                    pass
                if any(expected in text for text in texts):
                    failure_signature = expected
            collected.setdefault(name, []).append(
                {
                    "check_fingerprint": check_fingerprint(check),
                    "check_id": name,
                    "class": observation_class,
                    "commit": commit_sha,
                    "environment_fingerprint": environment,
                    "failure_signature": failure_signature,
                    "id": f"check-run-{check_run['id']}",
                    "repository": repository,
                    "source": f"github-checks:{repository}:check-run:{check_run['id']}",
                    "tree": tree_sha,
                }
            )
        for group in collected.values():
            if len({observation["class"] for observation in group}) == 1:
                observations.extend(group)
    return observations


def build_manifest(
    incident: dict,
    *,
    repository_root: Path,
    repository_override: str | None = None,
    environment_fingerprint: str | None = None,
    strategy: str | None = None,
    checks: list[dict] | None = None,
    supplied_observations: list[dict] | None = None,
    queue_prs: list[int] | None = None,
    client: GitHubReadOnlyClient | None = None,
    collect_ci_observations: bool = False,
) -> dict:
    if not isinstance(incident, dict):
        raise AdapterError("incident must be a JSON object")

    # Accept either a full manifest or a GitHub incident/event payload.
    if incident.get("schema_version") == SCHEMA_VERSION and "base" in incident and "entries" in incident:
        unsupported = [
            option
            for option, requested in (
                ("--collect-observations", collect_ci_observations),
                ("--repository", repository_override),
                ("--queue-prs", queue_prs),
            )
            if requested
        ]
        if unsupported:
            raise AdapterError(
                f"{', '.join(unsupported)} cannot be applied to a complete queue manifest; "
                "edit the manifest or supply an incident/event payload"
            )
        manifest = json.loads(json.dumps(incident))
        manifest["repo_root"] = str(repository_root)
        if environment_fingerprint:
            manifest["environment_fingerprint"] = environment_fingerprint
        if strategy and strategy != "auto":
            manifest["integration_strategy"] = strategy
        if checks is not None:
            manifest["checks"] = checks
        if supplied_observations is not None:
            manifest["supplied_observations"] = supplied_observations
        validate_manifest(manifest)
        return manifest

    if collect_ci_observations and not environment_fingerprint:
        raise AdapterError(
            "--collect-observations requires an explicit --environment-fingerprint: it asserts that "
            "the CI check runs and the local probes share that environment"
        )

    merge_group = incident.get("merge_group", incident)
    base = validate_commit(
        merge_group.get("base_sha") or incident.get("base_sha") or incident.get("base"),
        "base_sha",
    )
    failed_commit = validate_commit(
        merge_group.get("head_sha") or incident.get("head_sha") or incident.get("expected_failed_commit"),
        "head_sha",
    )
    incident_repository = incident.get("repository")
    if isinstance(incident_repository, dict):
        # Webhook payloads carry a repository object.
        incident_repository = incident_repository.get("full_name")
    repository = normalize_repository_identity(
        repository_override
        or incident_repository
        or incident.get("repository_identity")
        or os.environ.get("GITHUB_REPOSITORY", "")
    )
    entries = _entries_from_incident(incident) or []
    if not entries:
        numbers = _pr_numbers_from_incident(incident, queue_prs)
        if not numbers:
            raise AdapterError(
                "ordered PR entries are required (explicit entries, pr_numbers, or a gh-readonly-queue branch with pr-N)"
            )
        if client is None:
            raise AdapterError("resolving PR entries from GitHub requires a read-only client/token")
        for number in numbers:
            pull = client.pull_request(repository, number)
            head = (pull.get("head") or {}).get("sha")
            entries.append({"id": f"pr-{number}", "head": validate_commit(head, f"PR #{number} head")})
    if not entries:
        raise AdapterError("queue entries must not be empty for a failed merge group")

    checks = checks if checks is not None else incident.get("checks")
    if not checks:
        raise AdapterError("at least one named check specification is required")
    resolved_strategy = _resolve_strategy(strategy, incident, repository, failed_commit, client)
    environment = (
        environment_fingerprint
        or incident.get("environment_fingerprint")
        or os.environ.get("FAULTLINE_ENVIRONMENT_FINGERPRINT")
        or f"local-{platform.system().lower()}-{platform.machine().lower()}-python{platform.python_version()}"
    )
    generation = incident.get("queue_generation") or incident.get("generation")
    if not generation:
        generation = (
            f"{repository}:{base}:{failed_commit}:"
            f"{sha256_hex(canonical_json(entries).encode('utf-8'))[:16]}"
        )
    policy = incident.get("policy") or default_policy()
    manifest = {
        "schema_version": SCHEMA_VERSION,
        "repo_root": str(repository_root),
        "base": base,
        "entries": entries,
        "checks": checks,
        "policy": policy,
        "expected_failed_commit": failed_commit,
        "integration_strategy": resolved_strategy,
        "repository_identity": repository,
        "environment_fingerprint": environment,
        "queue_generation": generation,
        "supplied_observations": [],
    }
    if supplied_observations is not None:
        manifest["supplied_observations"] = supplied_observations
    elif incident.get("supplied_observations"):
        manifest["supplied_observations"] = incident["supplied_observations"]

    if collect_ci_observations:
        if client is None:
            raise AdapterError("collecting CI observations requires a read-only client/token")
        base_tree = incident.get("base_tree")
        if not base_tree:
            base_tree = client.commit(repository, base)["commit"]["tree"]["sha"]
        head_tree = incident.get("head_tree")
        if not head_tree:
            head_tree = client.commit(repository, failed_commit)["commit"]["tree"]["sha"]
        manifest["supplied_observations"] = collect_observations(
            client, manifest, base_tree=base_tree, head_tree=head_tree
        )
    validate_manifest(manifest)
    return manifest


def validate_manifest(manifest: dict) -> None:
    if manifest.get("schema_version") != SCHEMA_VERSION:
        raise AdapterError(f"manifest schema_version must be {SCHEMA_VERSION!r}")
    validate_commit(manifest.get("base"), "base")
    if not manifest.get("entries"):
        raise AdapterError("manifest entries must not be empty")
    ids = set()
    for entry in manifest["entries"]:
        if entry["id"] in ids:
            raise AdapterError(f"duplicate queue entry id: {entry['id']}")
        ids.add(entry["id"])
        validate_commit(entry.get("head"), f"entries[{entry['id']}].head")
    if manifest.get("expected_failed_commit") is not None:
        validate_commit(manifest["expected_failed_commit"], "expected_failed_commit")
    if manifest.get("integration_strategy") not in ("squash", "merge", "rebase"):
        raise AdapterError("integration_strategy must be squash, merge, or rebase")
    if not manifest.get("checks"):
        raise AdapterError("manifest checks must not be empty")
    if not manifest.get("repository_identity"):
        raise AdapterError("manifest repository_identity is required for evidence identity")
    if not manifest.get("environment_fingerprint"):
        raise AdapterError("manifest environment_fingerprint is required for evidence identity")


def sanitize_environment(
    environment: dict[str, str] | None = None, *, token_env: str | None = None
) -> dict[str, str]:
    """Drop credential-like variables, including the configured token variable."""
    source = dict(os.environ if environment is None else environment)
    sanitized = {}
    for key, value in source.items():
        upper = key.upper()
        if upper in SENSITIVE_ENV_EXACT or (token_env and upper == token_env.upper()):
            continue
        if upper.startswith(("GITHUB_", "ACTIONS_", "INPUT_")):
            continue
        if any(marker in upper for marker in SENSITIVE_ENV_MARKERS):
            continue
        # Exact/suffix match only: a "PAT" substring would also drop PATH.
        if upper == "PAT" or upper.endswith("_PAT"):
            continue
        sanitized[key] = value
    return sanitized


def _terminate_process_tree(process: subprocess.Popen) -> None:
    if process.poll() is not None:
        return
    if os.name == "nt":
        try:
            subprocess.run(
                ["taskkill", "/PID", str(process.pid), "/T", "/F"],
                check=False,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=10,
            )
        except (OSError, subprocess.SubprocessError):
            pass
    else:
        try:
            os.killpg(process.pid, signal.SIGTERM)
        except (ProcessLookupError, PermissionError):
            process.terminate()
    try:
        process.wait(timeout=2)
    except subprocess.TimeoutExpired:
        if os.name == "nt":
            process.kill()
        else:
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError):
                process.kill()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            pass


def run_command_bounded(
    command: list[str],
    *,
    timeout_seconds: float,
    environment: dict[str, str],
    cwd: Path | None = None,
):
    """Run a command, returning (status, exit_code, stdout, stderr, duration_ms)."""
    started = time.monotonic()
    creationflags = 0
    if os.name == "nt":
        creationflags = getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0)
    process = subprocess.Popen(
        command,
        cwd=str(cwd) if cwd else None,
        env=environment,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors="replace",
        start_new_session=(os.name != "nt"),
        creationflags=creationflags,
    )

    def cancel_handler(_signum, _frame):
        raise Cancelled()

    previous_handlers = {}
    for signum in (getattr(signal, "SIGTERM", None), signal.SIGINT):
        if signum is not None:
            try:
                previous_handlers[signum] = signal.signal(signum, cancel_handler)
            except (ValueError, OSError):
                pass
    try:
        stdout, stderr = process.communicate(timeout=timeout_seconds)
        status = "completed"
        code = process.returncode
    except subprocess.TimeoutExpired:
        _terminate_process_tree(process)
        try:
            stdout, stderr = process.communicate(timeout=2)
        except (subprocess.TimeoutExpired, ValueError):
            stdout, stderr = "", ""
        status = "timed_out"
        code = None
    except (Cancelled, KeyboardInterrupt):
        _terminate_process_tree(process)
        try:
            stdout, stderr = process.communicate(timeout=2)
        except (subprocess.TimeoutExpired, ValueError):
            stdout, stderr = "", ""
        status = "cancelled"
        code = None
    finally:
        for signum, handler in previous_handlers.items():
            try:
                signal.signal(signum, handler)
            except (ValueError, OSError):
                pass
    duration_ms = int((time.monotonic() - started) * 1000)
    return status, code, stdout, stderr, duration_ms


def _artifact_base(manifest: dict, manifest_sha: str) -> dict:
    return {
        "schema_version": SCHEMA_VERSION,
        "mode": "shadow",
        "authority": "none",
        "repository_identity": manifest.get("repository_identity"),
        "queue_generation": manifest.get("queue_generation"),
        "environment_fingerprint": manifest.get("environment_fingerprint"),
        "manifest_sha256": manifest_sha,
        "faultline_report": None,
    }


def _acquire_lock(lock_path: Path, lock_ttl_seconds: float):
    lock_path.parent.mkdir(parents=True, exist_ok=True)
    try:
        descriptor = os.open(str(lock_path), os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
    except FileExistsError:
        try:
            age = time.time() - lock_path.stat().st_mtime
        except OSError:
            age = 0
        if age < lock_ttl_seconds:
            return None
        try:
            lock_path.unlink()
        except OSError:
            return None
        try:
            descriptor = os.open(str(lock_path), os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
        except FileExistsError:
            return None
    with os.fdopen(descriptor, "w", encoding="utf-8") as handle:
        handle.write(json.dumps({"pid": os.getpid(), "created": time.time()}) + "\n")
    return lock_path


def run_shadow(
    manifest: dict,
    *,
    faultline_command: str,
    output_path: Path,
    state_dir: Path,
    timeout_seconds: float,
    expected_head_sha: str | None = None,
    current_generation: str | None = None,
    force: bool = False,
    lock_ttl_seconds: float = 900,
    token_env: str | None = None,
) -> tuple[int, dict]:
    manifest_sha = sha256_hex(canonical_json(manifest).encode("utf-8"))
    artifact = _artifact_base(manifest, manifest_sha)
    if current_generation is not None and manifest.get("queue_generation") != current_generation:
        artifact.update(
            status="stale_generation",
            reason=(
                f"manifest generation {manifest.get('queue_generation')!r} does not match "
                f"current generation {current_generation!r}"
            ),
            deduplicated=False,
            exit_code=3,
        )
        write_json_atomic(output_path, artifact)
        return 3, artifact
    if expected_head_sha is not None:
        repo_root = Path(manifest["repo_root"])
        try:
            actual = subprocess.check_output(
                ["git", "rev-parse", "HEAD"], cwd=repo_root, text=True, timeout=30
            ).strip()
        except (OSError, subprocess.SubprocessError) as error:
            artifact.update(
                status="checkout_error",
                reason=f"cannot verify checked-out head: {error}",
                deduplicated=False,
                exit_code=2,
            )
            write_json_atomic(output_path, artifact)
            return 2, artifact
        if actual != expected_head_sha:
            artifact.update(
                status="stale_generation",
                reason=f"checked-out head {actual} does not match expected merge-group head {expected_head_sha}",
                deduplicated=False,
                exit_code=3,
            )
            write_json_atomic(output_path, artifact)
            return 3, artifact

    cache_path = state_dir / f"shadow-{manifest_sha}.json"
    if cache_path.is_file() and not force:
        try:
            cached = load_json(cache_path)
        except AdapterError:
            cached = None
        if isinstance(cached, dict) and cached.get("mode") == "shadow":
            cached["deduplicated"] = True
            cached["cache_path"] = str(cache_path)
            write_json_atomic(output_path, cached)
            return int(cached.get("exit_code") or 0), cached

    lock_path = _acquire_lock(state_dir / f"shadow-{manifest_sha}.lock", lock_ttl_seconds)
    if lock_path is None:
        artifact.update(
            status="already_running",
            reason="another shadow investigation holds the deduplication lock for this manifest",
            deduplicated=False,
            exit_code=1,
        )
        write_json_atomic(output_path, artifact)
        return 1, artifact

    temporary_dir = Path(tempfile.mkdtemp(prefix="faultline-shadow-"))
    manifest_path = temporary_dir / "queue-manifest.json"
    report_path = temporary_dir / "recovery-report.json"
    try:
        write_json_atomic(manifest_path, manifest)
        command = shlex.split(faultline_command, posix=(os.name != "nt")) + [
            "queue",
            "diagnose",
            "--manifest",
            str(manifest_path),
            "--output",
            str(report_path),
        ]
        try:
            status, exit_code, stdout, stderr, duration_ms = run_command_bounded(
                command,
                timeout_seconds=timeout_seconds,
                environment=sanitize_environment(token_env=token_env),
            )
        except OSError as error:
            artifact.update(
                status="launch_error",
                reason=f"cannot run faultline command {faultline_command!r}: {error}",
                deduplicated=False,
                exit_code=2,
            )
            write_json_atomic(output_path, artifact)
            return 2, artifact
        report = None
        if report_path.is_file():
            try:
                report = load_json(report_path)
            except AdapterError:
                report = None
        if status == "completed" and exit_code is not None:
            artifact_status = "diagnosed" if report is not None else "report_missing"
        else:
            artifact_status = status
        artifact.update(
            status=artifact_status,
            deduplicated=False,
            exit_code=exit_code if exit_code is not None else 3,
            duration_ms=duration_ms,
            faultline_report=report,
            stdout_tail=stdout[-4000:],
            stderr_tail=stderr[-4000:],
        )
        write_json_atomic(output_path, artifact)
        if status == "completed" and report is not None:
            write_json_atomic(cache_path, artifact)
        return int(artifact["exit_code"]), artifact
    finally:
        try:
            lock_path.unlink()
        except OSError:
            pass
        for child in temporary_dir.glob("*"):
            try:
                child.unlink()
            except OSError:
                pass
        try:
            temporary_dir.rmdir()
        except OSError:
            pass


def _add_manifest_arguments(parser: argparse.ArgumentParser) -> None:
    parser.add_argument(
        "--incident",
        required=True,
        type=Path,
        help=(
            "Incident/event or manifest JSON. A merge_group event names only one PR; "
            "for a group with several PRs also pass --queue-prs"
        ),
    )
    parser.add_argument("--checks", type=Path, help="Named check specifications JSON")
    parser.add_argument("--repo-root", type=Path, default=Path("."))
    parser.add_argument("--repository", help="Repository identity (owner/repo or github.com/owner/repo)")
    parser.add_argument(
        "--environment-fingerprint",
        help=(
            "Identity of the environment where the local probes run. Supplied observations "
            "carry the fingerprint of the CI environment that produced them"
        ),
    )
    parser.add_argument("--strategy", default=None, choices=["auto", "squash", "merge", "rebase"])
    parser.add_argument("--queue-prs", help="Comma-separated PR numbers for ordered entries")
    parser.add_argument("--supplied-observations", type=Path, help="Supplied observations JSON array")
    parser.add_argument(
        "--collect-observations",
        action="store_true",
        help=(
            "Collect completed read-only check-run evidence. Requires --environment-fingerprint, "
            "which asserts that the CI runs and the local probes share that environment"
        ),
    )
    parser.add_argument("--github-token-env", default="GITHUB_TOKEN")
    parser.add_argument("--api-url", default=DEFAULT_API_URL)


def _manifest_from_args(args, incident):
    checks = load_json(args.checks) if args.checks else None
    observations = load_json(args.supplied_observations) if args.supplied_observations else None
    queue_prs = [int(item) for item in args.queue_prs.split(",") if item.strip()] if args.queue_prs else None
    needs_client = args.collect_observations or (not _entries_from_incident(incident) and not incident.get("schema_version"))
    token = os.environ.get(args.github_token_env)
    client = GitHubReadOnlyClient(token=token, api_url=args.api_url) if needs_client else None
    return build_manifest(
        incident,
        repository_root=args.repo_root.resolve(),
        repository_override=args.repository,
        environment_fingerprint=args.environment_fingerprint,
        strategy=args.strategy,
        checks=checks,
        supplied_observations=observations,
        queue_prs=queue_prs,
        client=client,
        collect_ci_observations=args.collect_observations,
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)
    manifest_parser = subparsers.add_parser("manifest", help="Build a queue manifest from an incident/event")
    _add_manifest_arguments(manifest_parser)
    manifest_parser.add_argument("--output", required=True, type=Path)
    shadow_parser = subparsers.add_parser("shadow", help="Run bounded shadow-mode diagnosis without queue mutation")
    _add_manifest_arguments(shadow_parser)
    shadow_parser.add_argument("--output", required=True, type=Path)
    shadow_parser.add_argument("--faultline", default="faultline-rs", help="Faultline executable (may include args)")
    shadow_parser.add_argument("--state-dir", type=Path, default=Path(DEFAULT_STATE_DIR))
    shadow_parser.add_argument("--timeout-seconds", type=float, default=600.0)
    shadow_parser.add_argument("--lock-ttl-seconds", type=float, default=900.0)
    shadow_parser.add_argument("--expected-head-sha")
    shadow_parser.add_argument("--current-generation")
    shadow_parser.add_argument("--force", action="store_true")
    args = parser.parse_args(argv)
    try:
        incident = load_json(args.incident)
        manifest = _manifest_from_args(args, incident)
        if args.command == "manifest":
            write_json_atomic(args.output.resolve(), manifest)
            return 0
        expected_head = args.expected_head_sha
        if expected_head is not None:
            validate_commit(expected_head, "expected_head_sha")
        exit_code, artifact = run_shadow(
            manifest,
            faultline_command=args.faultline,
            output_path=args.output.resolve(),
            state_dir=args.state_dir.resolve(),
            timeout_seconds=args.timeout_seconds,
            expected_head_sha=expected_head,
            current_generation=args.current_generation,
            force=args.force,
            lock_ttl_seconds=args.lock_ttl_seconds,
            token_env=args.github_token_env,
        )
        print(
            json.dumps(
                {
                    "status": artifact.get("status"),
                    "deduplicated": artifact.get("deduplicated"),
                    "exit_code": exit_code,
                    "queue_generation": artifact.get("queue_generation"),
                    "output": str(args.output.resolve()),
                },
                sort_keys=True,
            )
        )
        return exit_code
    except AdapterError as error:
        print(f"merge-queue adapter error: {error}", file=sys.stderr)
        return 4


if __name__ == "__main__":
    sys.exit(main())

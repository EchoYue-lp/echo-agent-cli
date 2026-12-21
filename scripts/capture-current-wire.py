#!/usr/bin/env python3
"""Export the current Rust responses used by the four frontend replay suites.

Run from this checkout with Python 3.9+. The last stdout line is an env file
for the frontend test process. Keep the originals outside both repositories.
"""
import hashlib
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import tempfile

CLI = Path(__file__).resolve().parents[1]
ROOT = CLI.parent
LOCAL = ROOT / ".echo-semantic/local"
NOT_RUN = ["actual_OS_GUI", "real_provider", "AppHandle_command_invocation",
           "performance_timing", "current_conversation_API", "AppHandle_IPC"]


def sha(path):
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def save(path, value):
    with path.open("x") as stream:
        json.dump(value, stream, sort_keys=True, ensure_ascii=False)
    return path


def reference(key, path):
    return {key: str(path), key + "_sha256": sha(path)}


def describe(path):
    return {"bytes": path.stat().st_size, "sha256": sha(path)}


def sources():
    result = {}
    for repo in (CLI, ROOT / "echo-agent"):
        names = subprocess.check_output(
            ["git", "ls-files", "--cached", "--others", "--exclude-standard", "-z",
             "*.rs", "*.toml", "Cargo.lock", "tauri.conf.json"], cwd=repo)
        for name in sorted(set(names.decode().split("\0")) - {""}):
            file = repo / name
            if file.is_file():
                result[str(file.relative_to(ROOT))] = sha(file)
    return result


def execute(directory, name, command, environment):
    log = directory / (name + ".log")
    with log.open("xb") as output:
        result = subprocess.run(command, cwd=CLI, env=environment, stdout=output,
                                stderr=subprocess.STDOUT)
    code = result.returncode
    receipt = save(directory / (name + ".receipt.json"), {
        "command": command, "logPath": str(log), "truncated": False,
        "exitCode": code if code >= 0 else None, "signal": -code if code < 0 else None,
    })
    if code:
        raise RuntimeError(f"{name} failed ({code}), see {log}")
    return log, receipt


def build(directory, env):
    log, _ = execute(directory, "build", [
        "cargo", "test", "--locked", "--workspace", "--lib", "--all-features",
        "--no-run", "--message-format=json"], env)
    binaries = {}
    missing = set()
    for line in log.read_text().splitlines():
        if not line.startswith("{"):
            continue
        row = json.loads(line)
        if row.get("reason") != "compiler-artifact" or not row.get("executable"):
            continue
        name = row["target"]["name"]
        if not row["profile"]["test"] or name not in ("echo_agent_cli", "echo_agent_app_core"):
            continue
        binary = Path(row["executable"]).resolve()
        deps = binary.with_suffix(".d")
        # rustc writes Makefile paths relative to Cargo's workspace.
        inputs = deps.read_text().splitlines()[0].split(": ", 1)[1]
        missing.update(p for p in shlex.split(inputs) if not (CLI / p).is_file())
        for src in (binary, deps):
            shutil.copy2(src, directory / src.name)
            if sha(src) != sha(directory / src.name):
                raise RuntimeError(f"artifact changed while copying {src}")
        binaries[name] = directory / binary.name
    if missing or set(binaries) != {"echo_agent_cli", "echo_agent_app_core"}:
        raise RuntimeError(f"missing inputs {sorted(missing)} or binaries {list(binaries)}")
    return binaries, missing


def main():
    LOCAL.mkdir(parents=True, exist_ok=True)
    if LOCAL.resolve() != LOCAL:
        raise RuntimeError("capture root must be canonical")
    out = Path(tempfile.mkdtemp(dir=LOCAL, prefix="frontend-wire-"))
    env = os.environ.copy()
    for name in ("EKO_DATA_DIR", "ECHO_DATA_DIR", "TMPDIR", "TS_RS_EXPORT_DIR"):
        path = out / ("data" if name.endswith("_DATA_DIR") else name.lower())
        path.mkdir(exist_ok=True)
        env[name] = str(path)
    env.setdefault("CARGO_TARGET_DIR", str(out / "target"))
    env.setdefault("CARGO_BUILD_JOBS", "2")
    env.setdefault("CARGO_INCREMENTAL", "0")
    for profile in ("DEV", "TEST"):
        env.setdefault(f"CARGO_PROFILE_{profile}_DEBUG", "0")
    before = sources()
    freeze = save(out / "sources.json", {"files": [
        {"path": name, "sha256": digest} for name, digest in before.items()]})
    binaries, missing = build(out, env)
    cli = binaries["echo_agent_cli"]
    core = binaries["echo_agent_app_core"]
    programs = {p: sha(p) for p in binaries.values()}
    selectors = {}
    for binary in binaries.values():
        log, _ = execute(out, binary.name + "-tests", [str(binary), "--list"], env)
        selectors[binary] = [line.removesuffix(": test") for line in log.read_text().splitlines()
                             if line.endswith(": test")]

    def capture(binary, suffix, key, path, *, ignored=False):
        [selector] = [s for s in selectors[binary] if s.endswith("::" + suffix)]
        command = [str(binary), selector, "--exact"]
        if ignored:
            command.append("--ignored")
        command.extend(["--nocapture", "--test-threads=1"])
        # The ignored history exporter builds every scenario in a single
        # libtest thread. Reserve extra stack only for that exporter.
        capture_env = env | {key: str(path)}
        if suffix == "export_history_ipc_wire_fixture":
            capture_env["RUST_MIN_STACK"] = str(8 * 1024 * 1024)
        log, receipt = execute(out, suffix, command, capture_env)
        if "test result: ok. 1 passed; 0 failed;" not in log.read_text():
            raise RuntimeError(f"expected exactly one passing test in {log}")
        return log, reference("export_receipt", receipt)

    native = out / "native"
    log, native_receipt = capture(cli, "native_unknown_actual_backend_replay_capture",
                                  "EKO_NATIVE_TIMELINE_CAPTURE_DIR", native, ignored=True)
    marker = "EKO_NATIVE_TIMELINE_CAPTURE_INDEX:"
    [index] = [json.loads(line.split(marker, 1)[1]) for line in log.read_text().splitlines()
               if marker in line]
    history = out / "history.json"
    _, history_receipt = capture(cli, "export_history_ipc_wire_fixture",
                                 "ECHO_HISTORY_WIRE_FIXTURE_PATH", history, ignored=True)
    ordinary = out / "ordinary"
    captures = {}
    for selector, cases in [
        ("public_driver_coordinator_completes_ordinary_todo_without_dag", ["coordinator-todo"]),
        ("public_driver_one_todo_multiple_calls_and_same_child_session_without_dag",
         ["ordinary-multiple-calls", "ordinary-new-parent-continuation"]),
    ]:
        _, receipt = capture(core, selector, "ECHO_SQLITE_RELATIONSHIP_WIRE_DIR", ordinary)
        for case in cases:
            captures[case] = describe(ordinary / f"{case}.json") | receipt
    for scope, prefix in (("global", ""), ("workspace", "workspace_")):
        wire = out / f"preview-{scope}.json"
        _, receipt = capture(cli, f"real_{prefix}provider_preview_reaches_tauri_before_eof_and_critic",
                             f"ECHO_PREVIEW_{prefix.upper()}WIRE_FIXTURE_PATH", wire)
        save(wire.with_suffix(".provenance.json"), {
            "schema": "echo-preview-current-wire-provenance-v1", **describe(wire), **receipt,
            "producer_executable_sha256": programs[cli], "not_exercised": NOT_RUN,
            "producer_source_sha256": {
                name: sha(CLI / "src/tauri/commands" / f"{name}.rs")
                for name in ("chat", "chat_preview_tests")},
        })
    after = sources()
    drift = sorted(k for k in before.keys() | after.keys() if before.get(k) != after.get(k))
    binding = save(out / "binding.json", {
        "source_manifest_sha256": sha(freeze), "source_drift": drift,
        "unexpected_missing_dependencies": sorted(missing),
        "artifacts": [{"retained": str(p), "sha256": sha(p)}
                      for binary in binaries.values() for p in (binary, binary.with_suffix(".d"))],
    })
    if drift or any(sha(p) != h for p, h in programs.items()):
        raise RuntimeError(f"producer inputs changed, see {binding}")
    shared = {**reference("producer_binding", binding), **reference("producer_source_freeze", freeze),
              "not_exercised": NOT_RUN, "producer_executable_sha256": programs[cli]}
    native_proof = save(out / "native.provenance.json", {
        "schema": "echo-native-backend-current-capture-provenance-v1", **shared,
        **native_receipt, "index": index, "stdout": {"path": str(log), **describe(log)},
    })
    history_proof = save(out / "history.provenance.json", {
        "schema": "echo-history-current-ipc-provenance-v1", **shared, **history_receipt,
        **describe(history), "producer_sha256": json.loads(history.read_bytes())["source_sha256"],
    })
    save(ordinary / "provenance.json", {
        "schema": "echo-ordinary-work-current-ipc-provenance-v1", **shared,
        "producer_executable_sha256": programs[core], "captures": captures,
    })
    exports = {
        "ECHO_NATIVE_TIMELINE_CURRENT_CAPTURE_DIR": native,
        "ECHO_NATIVE_TIMELINE_CURRENT_PROVENANCE_PATH": native_proof,
        "ECHO_HISTORY_CURRENT_WIRE_PATH": history,
        "ECHO_HISTORY_CURRENT_PROVENANCE_PATH": history_proof,
        "ECHO_ORDINARY_WORK_CURRENT_WIRE_DIR": ordinary,
        "ECHO_PREVIEW_CURRENT_CAPTURE_DIR": out,
    }
    output = out / "frontend.env"
    with output.open("x") as stream:
        for key, path in exports.items():
            print(f"{key}={path}", file=stream)
    print(output)


if __name__ == "__main__":
    main()

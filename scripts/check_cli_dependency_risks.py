"""Echo CLI 的在线审计与风险核对。原始扫描输出和退出码单独保留。"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
from datetime import datetime
from pathlib import Path
import subprocess
import sys

if sys.version_info < (3, 11):
    raise SystemExit("CLI dependency risk tooling requires Python 3.11 or newer")

import tomllib


ROOT = Path(__file__).resolve().parents[1]
POLICY_PATH = ROOT / ".cargo/accepted-dependency-risks.json"
IDENTITY_FIELDS = ("name", "version", "source", "checksum")


def reject_audit_overrides(root: Path) -> None:
    # These options are not all echoed in cargo-audit's JSON settings. An
    # unreviewed config must not silently disable fetch/yanked or change DB URL.
    home_value = os.environ.get("HOME")
    home = Path(home_value) if home_value is not None else Path.home()
    cargo_home = Path(os.environ.get("CARGO_HOME") or home / ".cargo")
    if not cargo_home.is_absolute():
        cargo_home = root / cargo_home
    for config in (root / ".cargo/audit.toml", cargo_home / "audit.toml"):
        if config.exists() or config.is_symlink():
            raise ValueError(f"unaccepted cargo-audit configuration: {config}")


def consumer_files(root: Path) -> list[str]:
    paths = {"Cargo.toml", "echo-agent-app-core/Cargo.toml", ".cargo/config.toml"}
    for directory in ("src", "echo-agent-app-core/src", "src-tauri"):
        base = root / directory
        if base.is_symlink() or not base.is_dir():
            raise ValueError(f"invalid consumer directory: {directory}")
        for folder, directories, files in os.walk(base, onerror=raise_walk_error):
            if any((Path(folder) / name).is_symlink() for name in directories):
                raise ValueError("cannot verify symlinked source directory")
            paths.update((Path(folder) / name).relative_to(root).as_posix()
                         for name in files if name.endswith(".rs"))
    for name in ("build.rs", "echo-agent-app-core/build.rs", ".cargo/config"):
        if (root / name).exists() or (root / name).is_symlink():
            paths.add(name)
    return sorted(paths)


def raise_walk_error(error: OSError) -> None:
    raise error


# 这些调用及别名、平台入口和构建条件的变化需要重新核对。普通业务代码
# 的摘要单独记录。静态匹配不能判断间接调用的数据来源，合并前仍需复核差异。
EXPOSURE = re.compile(
    r"\b(?:glib|glib_sys|gtk|gtk_sys|gdk|gio|VariantStrIter|str_iter|proc_macro_error|"
    r"zbus|zbus_names|zvariant|zvariant_derive|chrono|chrono_tz|DateTime|NaiveDateTime|"
    r"FixedOffset|Local|Utc|TimeZone|tauri|tauri_plugin_\w+|include|include_str|"
    r"include_bytes|unsafe|extern|cfg_attr|cfg|macro_rules)\b"
)


def input_digests(root: Path) -> tuple[str, str]:
    consumer = hashlib.sha256()
    exposure = hashlib.sha256()
    for name in consumer_files(root):
        path = root / name
        if path.is_symlink() or not path.is_file() or path.resolve() != root.resolve() / name:
            raise ValueError(f"invalid consumer input: {name}")
        data = path.read_bytes()
        identity = name.encode() + b"\0" + hashlib.sha256(data).digest()
        consumer.update(identity)
        # 风险相关文件整体核对，避免漏掉多行参数、别名和同文件内的调用变化。
        if not name.endswith(".rs") or path.name == "build.rs" or EXPOSURE.search(data.decode()):
            exposure.update(identity)
    return consumer.hexdigest(), exposure.hexdigest()


def consumer_digest(root: Path) -> str:
    return input_digests(root)[0]


def risk_digest(policy: dict) -> str:
    rows = sorted(policy["accepted"], key=lambda row: row["advisory"])
    return hashlib.sha256(json.dumps(rows, sort_keys=True, separators=(",", ":")).encode()).hexdigest()


def read_json(data: bytes) -> dict:
    def unique(pairs):
        obj = {}
        for key, value in pairs:
            if key in obj:
                raise ValueError(f"duplicate JSON key: {key}")
            obj[key] = value
        return obj

    value = json.loads(data, object_pairs_hook=unique)
    if not isinstance(value, dict):
        raise ValueError("expected JSON object")
    return value


def verify_inputs(root: Path, policy: dict) -> list[dict]:
    reject_audit_overrides(root)
    if policy.get("schema_version") != 1:
        raise ValueError("unsupported accepted-risk policy")
    lock = (root / "Cargo.lock").read_bytes()
    if hashlib.sha256(lock).hexdigest() != policy["lock_sha256"]:
        raise ValueError("actual lock changed; human risk reassessment required")
    packages = tomllib.loads(lock.decode())["package"]
    risks = policy["accepted"]
    if len(risks) != 6 or len({r["advisory"] for r in risks}) != 6:
        raise ValueError("expected six distinct risks in the current exact binding")
    for risk in risks:
        matches = [p for p in packages if all(p.get(k) == risk[k] for k in IDENTITY_FIELDS)]
        if len(matches) != 1:
            raise ValueError(f"accepted package identity missing or ambiguous: {risk['name']}")
    return packages


def verify_exposure(root: Path, policy: dict, exposure: str) -> dict:
    # 合并前根据实际变更核对暴露范围。没有完成核对时不可把源码变化推定为安全。
    review = read_json((root / ".cargo/cli-dependency-exposure.json").read_bytes())
    if (review.get("schema_version") != 1 or review.get("outcome") != "unchanged"
            or review.get("exposure_sha256") != exposure
            or review.get("lock_sha256") != policy["lock_sha256"]
            or review.get("risks_sha256") != risk_digest(policy)):
        raise ValueError("missing or stale exposure review; assess changes before reuse")
    reasons = review.get("assessment")
    if not isinstance(reasons, dict) or set(reasons) != {r["name"] for r in policy["accepted"]}:
        raise ValueError("exposure review must cover every accepted dependency")
    if any(not isinstance(reason, str) or not reason.strip() for reason in reasons.values()):
        raise ValueError("missing exposure assessment")
    return review


def verify_report(report: dict, scanner_exit: int, policy: dict, package_count: int) -> list[str]:
    risks = policy["accepted"]
    if len(risks) != 6 or len({r["advisory"] for r in risks}) != 6:
        raise ValueError("expected six distinct risks in the current exact binding")
    if set(report) != {"database", "lockfile", "settings", "vulnerabilities", "warnings"}:
        raise ValueError("unexpected cargo-audit report schema")
    database = report["database"]
    if (type(database.get("advisory-count")) is not int or database["advisory-count"] <= 0
            or not re.fullmatch(r"[a-f0-9]{40}", database["last-commit"])
            or datetime.fromisoformat(database["last-updated"]).tzinfo is None):
        raise ValueError("missing advisory database metadata")
    if report["lockfile"] != {"dependency-count": package_count}:
        raise ValueError("scanner lock population differs from actual lock")
    if report["settings"] != {
        "target_arch": [], "target_os": [], "severity": None, "ignore": [],
        "informational_warnings": ["unmaintained", "unsound", "notice"],
    }:
        raise ValueError("scanner filters/ignores or warning settings changed")
    if (report["vulnerabilities"].get("found") is not False or
            type(report["vulnerabilities"].get("count")) is not int or
            report["vulnerabilities"] != {"found": False, "count": 0, "list": []}):
        raise ValueError("vulnerability findings are never accepted")
    warnings = report["warnings"]
    if not isinstance(warnings, dict) or set(warnings) - {"unmaintained", "unsound", "notice"}:
        raise ValueError("unknown/yanked warning category")
    accepted = []
    for category, entries in warnings.items():
        if not isinstance(entries, list):
            raise ValueError("malformed warning entries")
        for entry in entries:
            package, advisory = entry["package"], entry["advisory"]
            matches = [r for r in policy["accepted"] if
                       r["advisory"] == advisory["id"] and r["kind"] == category and
                       all(package.get(k) == r[k] for k in IDENTITY_FIELDS)]
            if (len(matches) != 1 or entry["kind"] != category or
                    advisory["informational"] != category or advisory["package"] != package["name"] or
                    advisory["withdrawn"] is not None or package["replace"] is not None):
                raise ValueError(f"unaccepted warning or changed identity: {advisory.get('id')}")
            if advisory["id"] in accepted:
                raise ValueError("duplicate advisory finding")
            accepted.append(advisory["id"])
    expected = {risk["advisory"] for risk in risks}
    if set(accepted) != expected:
        raise ValueError(f"exact warning set differs; missing={sorted(expected - set(accepted))}")
    if scanner_exit != (1 if accepted else 0):
        raise ValueError(f"scanner failed or exit/report disagree: {scanner_exit}")
    return sorted(accepted)


def merge_gate(prefix: Path) -> int:
    # 两次独立在线扫描共用同一份已核对的输入，任一失败仍保留另一份原始结果。
    summary = {"gate": "failed", "scans": {}}
    try:
        policy = read_json(POLICY_PATH.read_bytes())
        consumer, exposure = input_digests(ROOT)
        review = verify_exposure(ROOT, policy, exposure)
        for label, flags in (("actual", []), ("origin", ["--registry-origins"])):
            path = str(prefix) + "." + label
            status = subprocess.run([sys.executable, "-B", __file__, "--report-prefix", path, *flags],
                                    cwd=ROOT, check=False).returncode
            summary["scans"][label] = status
        if any(summary["scans"].values()):
            raise ValueError("both online audits must succeed")
        for label in summary["scans"]:
            evidence = read_json(Path(f"{prefix}.{label}.gate.json").read_bytes())
            if (evidence["gate"] != "passed" or evidence["noFetch"] is not False
                    or evidence["registryOrigins"] is not (label == "origin")
                    or evidence["consumerSha256"] != consumer
                    or evidence["exposureSha256"] != exposure
                    or evidence["accepted"] != sorted(r["advisory"] for r in policy["accepted"])
                    or evidence["scannerExit"] != 1 or evidence["exposure"] != "unchanged"
                    or evidence["lockSha256"] != policy["lock_sha256"]
                    or evidence["risksSha256"] != review["risks_sha256"]):
                raise ValueError("inconsistent online audit evidence")
        verify_inputs(ROOT, policy)
        if (input_digests(ROOT) != (consumer, exposure) or read_json(POLICY_PATH.read_bytes()) != policy
                or verify_exposure(ROOT, policy, exposure) != review):
            raise ValueError("inputs changed between online scans")
        summary.update(gate="passed", consumerSha256=consumer, exposureSha256=exposure, risksSha256=review["risks_sha256"],
                       lockSha256=policy["lock_sha256"], exposure=review["outcome"])
    except (ValueError, KeyError, TypeError, AttributeError, OSError) as error:
        summary["error"] = str(error)
    Path(f"{prefix}.merge.json").write_text(json.dumps(summary, indent=2) + "\n")
    print(json.dumps(summary))
    return 0 if summary["gate"] == "passed" else 1


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--report-prefix", type=Path, required=True)
    parser.add_argument("--merge", action="store_true", help="require both fresh audits for merge")
    parser.add_argument("--registry-origins", action="store_true",
                        help="generate fresh view with the sibling framework's canonical helper")
    parser.add_argument("--no-fetch", action="store_true", help="local cached-DB diagnostics only")
    args = parser.parse_args()
    prefix = args.report_prefix.resolve()
    prefix.parent.mkdir(parents=True, exist_ok=True)
    if args.merge:
        if args.registry_origins or args.no_fetch:
            parser.error("--merge always runs both online scans")
        return merge_gate(prefix)
    result = {"gate": "failed", "scannerExit": None, "accepted": [], "noFetch": args.no_fetch}
    try:
        policy = read_json(POLICY_PATH.read_bytes())
        packages = verify_inputs(ROOT, policy)
        consumer, exposure = input_digests(ROOT)
        result.update(consumerSha256=consumer, exposureSha256=exposure, lockSha256=policy["lock_sha256"],
                      risksSha256=risk_digest(policy), registryOrigins=args.registry_origins)
        review = verify_exposure(ROOT, policy, exposure)
        result["exposure"] = review["outcome"]
        lockfile = ROOT / "Cargo.lock"
        if args.registry_origins:
            lockfile = Path(str(prefix) + ".registry-origin.lock")
            # The canonical framework helper owns this projection; never copy
            # its parser, substitute its build lock, or edit the CLI build lock.
            helper = ROOT.parent / "echo-agent/scripts/generate-vendored-media-audit-lock.py"
            generated = subprocess.run([sys.executable, "-B", str(helper), "--lockfile",
                                        str(ROOT / "Cargo.lock"), "--output", str(lockfile)],
                                       capture_output=True)
            Path(str(prefix) + ".origin.stdout").write_bytes(generated.stdout)
            Path(str(prefix) + ".origin.stderr").write_bytes(generated.stderr)
            if generated.returncode:
                raise ValueError(f"canonical registry-origin helper failed: {generated.returncode}")
        scanned_sha = hashlib.sha256(lockfile.read_bytes()).hexdigest()
        expected = review["origin_lock_sha256"] if args.registry_origins else policy["lock_sha256"]
        if scanned_sha != expected:
            raise ValueError("audit lock differs from reviewed source identities")
        result["scannedLockSha256"] = scanned_sha
        command = ["cargo", "audit", "--json", "--deny", "warnings",
                   "--url", "https://github.com/RustSec/advisory-db.git", "--file", str(lockfile)]
        if args.no_fetch:
            command.append("--no-fetch")
        result["command"] = command
        scan = subprocess.run(command, cwd=ROOT, capture_output=True)
        result["scannerExit"] = scan.returncode
        Path(str(prefix) + ".audit.json").write_bytes(scan.stdout)
        Path(str(prefix) + ".audit.stderr").write_bytes(scan.stderr)
        # Complete official output is also retained in CI logs on rejection.
        sys.stdout.buffer.write(scan.stdout)
        sys.stderr.buffer.write(scan.stderr)
        if scan.stderr.strip():
            raise ValueError("unexpected scanner diagnostics; online status unconfirmed")
        report = read_json(scan.stdout)
        result["accepted"] = verify_report(report, scan.returncode, policy, len(packages))
        result["database"] = report["database"]
        verify_inputs(ROOT, policy)
        if (input_digests(ROOT) != (consumer, exposure) or policy != read_json(POLICY_PATH.read_bytes())
                or verify_exposure(ROOT, policy, exposure) != review
                or hashlib.sha256(lockfile.read_bytes()).hexdigest() != scanned_sha):
            raise ValueError("audit inputs changed during scan")
        result["gate"] = "diagnostic" if args.no_fetch else "passed"
    except (ValueError, KeyError, TypeError, AttributeError, OSError) as error:
        result["error"] = str(error)
    Path(str(prefix) + ".gate.json").write_text(json.dumps(result, indent=2) + "\n")
    print("\nExact accepted-risk gate (separate from cargo-audit): " + json.dumps(result), flush=True)
    return 0 if result["gate"] in ("passed", "diagnostic") else 1


if __name__ == "__main__":
    raise SystemExit(main())

"""Regression cases for exact acceptance; no scanner or network is mocked green."""
from __future__ import annotations

import copy
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import check_cli_dependency_risks as gate


POLICY = json.loads(gate.POLICY_PATH.read_text())


def report_for(risks: list[dict]) -> dict:
    report = {
        "database": {"advisory-count": 1, "last-commit": "a" * 40,
                     "last-updated": "2026-12-15T09:00:00Z"}, "lockfile": {"dependency-count": 800},
        "settings": {"target_arch": [], "target_os": [], "severity": None, "ignore": [],
                     "informational_warnings": ["unmaintained", "unsound", "notice"]},
        "vulnerabilities": {"found": False, "count": 0, "list": []}, "warnings": {},
    }
    for risk in risks:
        report["warnings"].setdefault(risk["kind"], []).append({
            "kind": risk["kind"], "package": {**{k: risk[k] for k in gate.IDENTITY_FIELDS}, "replace": None},
            "advisory": {"id": risk["advisory"], "package": risk["name"],
                         "informational": risk["kind"], "withdrawn": None},
        })
    return report


class AcceptedRiskTests(unittest.TestCase):
    def test_exact_six_and_clean_official_results(self):
        self.assertEqual(len(gate.verify_report(report_for(POLICY["accepted"]), 1, POLICY, 800)), 6)
        with self.assertRaises(ValueError):
            gate.verify_report(report_for([]), 0, POLICY, 800)
        self.assertEqual(len(gate.verify_inputs(gate.ROOT, POLICY)), 800)

    def test_added_advisory_and_changed_identity_never_inherit_acceptance(self):
        for field in (*gate.IDENTITY_FIELDS, "advisory", "kind"):
            with self.subTest(field=field):
                risks = copy.deepcopy(POLICY["accepted"])
                risks[0][field] += "-changed"
                with self.assertRaises(ValueError):
                    gate.verify_report(report_for(risks), 1, POLICY, 800)
        report = report_for(POLICY["accepted"])
        extra = copy.deepcopy(report["warnings"]["unsound"][0])
        extra["advisory"]["id"] = "RUSTSEC-2099-0001"
        report["warnings"]["unsound"].append(extra)
        with self.assertRaises(ValueError):
            gate.verify_report(report, 1, POLICY, 800)

    def test_vulnerability_yank_filters_schema_and_scanner_failure_block(self):
        alterations = [
            ("vulnerabilities", {"found": True, "count": 1, "list": [{}]}),
            ("warnings", {"yanked": [{}]}),
            ("warnings", {"notice": [{}]}),
            ("settings", {"ignore": ["RUSTSEC-2024-0429"]}),
            ("database", {"advisory-count": 0}),
            ("lockfile", {"dependency-count": 799}),
        ]
        for key, value in alterations:
            with self.subTest(key=key, value=value):
                report = report_for(POLICY["accepted"])
                report[key] = value
                with self.assertRaises((ValueError, KeyError)):
                    gate.verify_report(report, 1, POLICY, 800)
        for code in (-9, 0, 2, 101):
            with self.subTest(scanner_exit=code), self.assertRaises(ValueError):
                gate.verify_report(report_for(POLICY["accepted"]), code, POLICY, 800)
        with self.assertRaises(ValueError):
            gate.verify_report({"error": "database fetch failed"}, 1, POLICY, 800)
        with self.assertRaises(ValueError):
            gate.verify_report(report_for([]), 1, POLICY, 800)

    def make_consumer(self, root: Path) -> dict:
        for name in ("src", "src-tauri", "echo-agent-app-core/src", ".cargo", "scripts"):
            (root / name).mkdir(parents=True, exist_ok=True)
        for name in ("Cargo.toml", "echo-agent-app-core/Cargo.toml", ".cargo/config.toml"):
            (root / name).write_text("# fixture\n")
        shutil.copyfile(gate.ROOT / "Cargo.lock", root / "Cargo.lock")
        policy = copy.deepcopy(POLICY)
        (root / ".cargo/accepted-dependency-risks.json").write_text(json.dumps(policy))
        self.review(root, policy)
        return policy

    def review(self, root, policy):
        review = {
            "schema_version": 1, "outcome": "unchanged",
            "exposure_sha256": gate.input_digests(root)[1],
            "risks_sha256": gate.risk_digest(policy),
            "lock_sha256": policy["lock_sha256"],
            "origin_lock_sha256": policy["lock_sha256"],
            "assessment": {r["name"]: "fixture only" for r in policy["accepted"]},
        }
        (root / ".cargo/cli-dependency-exposure.json").write_text(json.dumps(review))
        return review

    def test_source_review_is_independent_of_the_original_authorization(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            policy = self.make_consumer(root)
            self.assertEqual(len(gate.verify_inputs(root, policy)), 800)
            self.assertNotEqual(gate.consumer_digest(root), policy["consumer_inputs_sha256"])
            gate.verify_exposure(root, policy, gate.input_digests(root)[1])
            before = gate.consumer_digest(root)
            (root / "src/lib.rs").write_text("fn display() {}")
            self.assertNotEqual(gate.consumer_digest(root), before)
            self.assertEqual(len(gate.verify_inputs(root, policy)), 800)
            gate.verify_exposure(root, policy, gate.input_digests(root)[1])
            (root / "src/lib.rs").write_text("use chrono::Local;")
            with self.assertRaises(ValueError):
                gate.verify_exposure(root, policy, gate.input_digests(root)[1])
            self.assertEqual(policy, POLICY)

    def test_unchanged_lock_alone_cannot_authorize_unknown_or_expanded_exposure(self):
        for name in ("Cargo.lock", "Cargo.toml", ".cargo/config.toml", "src/new_consumer.rs",
                     "src-tauri/new_consumer.rs", "echo-agent-app-core/src/new_consumer.rs",
                     "build.rs", "echo-agent-app-core/build.rs"):
            with self.subTest(name=name), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                policy = self.make_consumer(root)
                path = root / name
                path.write_bytes((path.read_bytes() if path.exists() else b"") + b"\nuse glib::VariantStrIter;\n")
                with self.assertRaises(ValueError):
                    gate.verify_inputs(root, policy)
                    gate.verify_exposure(root, policy, gate.input_digests(root)[1])
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            policy = self.make_consumer(root)
            path = root / ".cargo/cli-dependency-exposure.json"
            review = self.review(root, policy)
            for key, value in (("outcome", "expanded"), ("outcome", "unknown"),
                               ("assessment", {}), ("assessment", dict(review["assessment"], glib=" ")),
                               ("lock_sha256", "f" * 64), ("risks_sha256", "0" * 64)):
                with self.subTest(key=key, value=value):
                    path.write_text(json.dumps({**review, key: value}))
                    with self.assertRaises(ValueError):
                        gate.verify_exposure(root, policy, gate.input_digests(root)[1])
            path.unlink()
            with self.assertRaises(OSError):
                gate.verify_exposure(root, policy, gate.input_digests(root)[1])
        changed = copy.deepcopy(POLICY)
        changed["accepted"][0]["checksum"] = "0" * 64
        with self.assertRaises(ValueError):
            gate.verify_inputs(gate.ROOT, changed)

    def test_process_adapter_retains_raw_failed_scan_and_separate_gate(self):
        # Run the real adapter with a tiny scanner process. This tests output
        # retention/error handling, not actual RustSec or network qualification.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.make_consumer(root)
            shutil.copyfile(Path(gate.__file__), root / "scripts/check_cli_dependency_risks.py")
            cargo = root / "cargo"
            report = report_for(POLICY["accepted"])
            for case, stdout, code in (("accepted", json.dumps(report), 1),
                                       ("fetch-error", "not JSON: offline", 1),
                                       ("crash", json.dumps(report), 101)):
                with self.subTest(case=case):
                    cargo.write_text(f"#!{sys.executable}\nimport sys\nsys.stdout.write({stdout!r})\nsys.exit({code})\n")
                    cargo.chmod(0o755)
                    prefix = root / case
                    completed = subprocess.run([sys.executable, "-B", str(root / "scripts/check_cli_dependency_risks.py"),
                                                "--report-prefix", str(prefix), "--no-fetch"],
                                               capture_output=True, env={**os.environ, "PATH": str(root) + os.pathsep + os.environ["PATH"]})
                    result = json.loads(Path(str(prefix) + ".gate.json").read_text())
                    self.assertEqual(result["scannerExit"], code)
                    self.assertEqual(result["gate"], "diagnostic" if case == "accepted" else "failed")
                    self.assertEqual(result["consumerSha256"], gate.consumer_digest(root))
                    self.assertEqual(Path(str(prefix) + ".audit.json").read_text(), stdout)
                    self.assertEqual(completed.returncode, 0 if case == "accepted" else 1)
                    self.assertIn(b"separate from cargo-audit", completed.stdout)

    def test_merge_requires_both_fresh_reports_and_stable_inputs(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "cli"
            self.make_consumer(root)
            script = root / "scripts/check_cli_dependency_risks.py"
            shutil.copyfile(gate.__file__, script)
            helper = root.parent / "echo-agent/scripts/generate-vendored-media-audit-lock.py"
            helper.parent.mkdir(parents=True)
            helper.write_text("import shutil,sys\nshutil.copyfile(sys.argv[2],sys.argv[4])\n")
            cargo = root / "cargo"
            cargo.write_text(f"""#!{sys.executable}
import os,sys
from pathlib import Path
assert '--no-fetch' not in sys.argv
origin = sys.argv[-1].endswith('.registry-origin.lock')
case = os.environ['CASE']
if (case == 'origin' and origin) or (case == 'actual' and not origin):
    sys.exit(1)
if case == 'mutate' and origin:
    Path('src/added.rs').write_text('fn new_caller() {{}}')
if case == 'diagnostics':
    print('index update failed', file=sys.stderr)
print({json.dumps(report_for(POLICY['accepted']))!r})
sys.exit(1)
""")
            cargo.chmod(0o755)
            for case in ("accepted", "actual", "origin", "diagnostics", "mutate"):
                with self.subTest(case=case):
                    prefix = root / case
                    cmd = [sys.executable, "-B", str(script), "--merge", "--report-prefix", str(prefix)]
                    env = dict(os.environ, CASE=case, PATH=str(root) + os.pathsep + os.environ["PATH"])
                    result = subprocess.run(cmd, capture_output=True, env=env)
                    evidence = json.loads(Path(f"{prefix}.merge.json").read_text())
                    self.assertEqual(result.returncode, 0 if case == "accepted" else 1, result.stderr)
                    self.assertEqual(evidence["gate"], "passed" if case == "accepted" else "failed")
                    self.assertEqual(set(evidence["scans"]), {"actual", "origin"})
                    for view in ("actual", "origin"):
                        self.assertTrue(Path(f"{prefix}.{view}.audit.json").exists())
            for option in ("--no-fetch", "--registry-origins"):
                self.assertNotEqual(subprocess.run(cmd + [option], capture_output=True).returncode, 0)

    def test_incomplete_database_or_ambiguous_report_is_rejected(self):
        for field in ("last-commit", "last-updated", "advisory-count"):
            report = report_for(POLICY["accepted"])
            del report["database"][field]
            with self.assertRaises((KeyError, ValueError)):
                gate.verify_report(report, 1, POLICY, 800)
        with self.assertRaises(ValueError):
            gate.read_json(b'{"warnings": {}, "warnings": {}}')

    def test_effective_audit_config_cannot_disable_fetch_or_yanked(self):
        for location in ("repository", "cargo-home", "relative-cargo-home", "broken-symlink"):
            with self.subTest(location=location), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp) / "consumer"
                policy = self.make_consumer(root)
                cargo_home = root / "cargo-home"
                cargo_home.mkdir()
                config = (root / ".cargo" if location in ("repository", "broken-symlink") else cargo_home) / "audit.toml"
                config.write_text('[database]\nfetch=false\nstale=true\nurl="https://example.invalid/db"\n'
                                  '[yanked]\nenabled=false\nupdate_index=false\n')
                if location == "broken-symlink":
                    config.unlink()
                    config.symlink_to(root / "absent-audit-config")
                cargo_home_env = "cargo-home" if location == "relative-cargo-home" else str(cargo_home)
                with patch.dict(os.environ, {"CARGO_HOME": cargo_home_env}), self.assertRaises(ValueError):
                    gate.verify_inputs(root, policy)
                shutil.copyfile(Path(gate.__file__), root / "scripts/check_cli_dependency_risks.py")
                prefix = root / "config-rejection"
                completed = subprocess.run([sys.executable, "-B", str(root / "scripts/check_cli_dependency_risks.py"),
                                            "--report-prefix", str(prefix)], capture_output=True,
                                           cwd=Path(tmp),
                                           env={**os.environ, "CARGO_HOME": cargo_home_env, "PATH": ""})
                result = json.loads(Path(str(prefix) + ".gate.json").read_text())
                self.assertEqual(completed.returncode, 1)
                self.assertIsNone(result["scannerExit"])
                self.assertIn("unaccepted cargo-audit configuration", result["error"])

    def test_missing_duplicate_and_changed_baseline_cardinality_block(self):
        for omitted in POLICY["accepted"]:
            with self.subTest(missing=omitted["advisory"]):
                retained = [risk for risk in POLICY["accepted"] if risk != omitted]
                with self.assertRaises(ValueError):
                    gate.verify_report(report_for(retained), 1, POLICY, 800)
        duplicated = report_for(POLICY["accepted"])
        duplicated["warnings"]["unsound"].append(
            copy.deepcopy(duplicated["warnings"]["unsound"][0])
        )
        with self.assertRaises(ValueError):
            gate.verify_report(duplicated, 1, POLICY, 800)
        for count in (4, 6):
            changed = copy.deepcopy(POLICY)
            changed["accepted"] = changed["accepted"][:count]
            if count == 6:
                extra = copy.deepcopy(changed["accepted"][0])
                extra["advisory"] = "RUSTSEC-2099-0001"
                changed["accepted"].append(extra)
            with self.subTest(policy_count=count):
                with self.assertRaises(ValueError):
                    gate.verify_report(report_for(changed["accepted"]), 1, changed, 800)
                with self.assertRaises(ValueError):
                    gate.verify_inputs(gate.ROOT, changed)
        changed = copy.deepcopy(POLICY)
        changed["accepted"][-1] = copy.deepcopy(changed["accepted"][0])
        with self.assertRaises(ValueError):
            gate.verify_inputs(gate.ROOT, changed)
        with self.assertRaises(ValueError):
            gate.verify_report(report_for(changed["accepted"]), 1, changed, 800)

    def test_each_official_setting_and_withdrawal_change_blocks(self):
        settings = {
            "target_arch": ["aarch64"],
            "target_os": ["macos"],
            "severity": "high",
            "ignore": [POLICY["accepted"][0]["advisory"]],
            "informational_warnings": ["unmaintained", "unsound"],
            "unexpected_setting": True,
        }
        for field, value in settings.items():
            altered = report_for(POLICY["accepted"])
            altered["settings"][field] = value
            with self.subTest(setting=field), self.assertRaises(ValueError):
                gate.verify_report(altered, 1, POLICY, 800)
        for field in report_for(POLICY["accepted"])["settings"]:
            altered = report_for(POLICY["accepted"])
            del altered["settings"][field]
            with self.subTest(missing_setting=field), self.assertRaises(ValueError):
                gate.verify_report(altered, 1, POLICY, 800)
        withdrawn = report_for(POLICY["accepted"])
        withdrawn["warnings"]["unsound"][0]["advisory"]["withdrawn"] = "2026-10-28"
        with self.assertRaises(ValueError):
            gate.verify_report(withdrawn, 1, POLICY, 800)


if __name__ == "__main__":
    unittest.main()

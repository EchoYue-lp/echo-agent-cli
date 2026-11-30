"""正式纯native合同的合成小文件控制；无Root归档、程序或App执行。"""
import copy
import hashlib
import json
import re
from pathlib import Path
import tempfile
import unittest
from unittest import mock
from test_performance_baseline_provenance import REPORT, ref, write

class NativeCaptureContractControls(unittest.TestCase):
    def test_public_bijection_validator_accepts_valid_and_rejects_both_duplicate_counterexamples(self):
        native = REPORT.native_contract();api = REPORT._native_api()
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory);cases=[];markers=[]
            for name in ('normal-unknown-1','normal-unknown-2','guard-unknown-1','guard-unknown-2','tool-progress-signed'):
                case={'case_id':name};folder=root/name;folder.mkdir()
                for number in range(8):
                    path=folder/(str(number)+'.json');value=write(path,{'synthetic_reader_control_only':True,'case':name,'member':number})
                    case['member'+str(number)]=value;markers.append(value)
                cases.append(case)
            index_path=root/'capture-index.json';index={'cases':cases};markers.append(write(index_path,index))
            native.validate_capture_members(api,index_path,index,markers)
            for cross_case in (True,False):
                bad=copy.deepcopy(index)
                if cross_case:
                    for number in range(8):bad['cases'][1]['member'+str(number)]=copy.deepcopy(index['cases'][0]['member'+str(number)])
                else:bad['cases'][0]['member1']=copy.deepcopy(index['cases'][0]['member0'])
                with self.subTest(cross_case=cross_case),self.assertRaises(REPORT.InvalidEvidence):
                    native.validate_capture_members(api,index_path,bad,markers)


    def test_outer_success_does_not_hide_failed_or_rebound_child(self):
        native=REPORT.native_contract();api=REPORT._native_api()
        with tempfile.TemporaryDirectory() as directory:
            binary=Path(directory)/'synthetic-program-not-executed';binary.write_text('control only')
            retained={str(binary):ref(binary)['sha256']}
            args=[str(binary),'tauri::commands::conversations::native_history_tests::native_timeline_actual_backend_capture::native_unknown_actual_backend_replay_capture','--exact','--ignored','--nocapture','--test-threads=1']
            start={'argv':args,'binary':{'path':str(binary),'sha256':retained[str(binary)]}}
            process={'args':args,'exit':0};native.validate_original707_child(api,{'exitCode':0},process,start,retained)
            for change in ('exit','args','binary'):
                bad=copy.deepcopy(process)
                if change=='exit':bad['exit']=1
                elif change=='args':bad['args'][1]='wrong-selector'
                else:bad['args'][0]=str(binary)+'.wrong'
                with self.subTest(change=change),self.assertRaises(REPORT.InvalidEvidence):native.validate_original707_child(api,{'exitCode':0},bad,start,retained)

    def test_unknown_capture_wrapper_does_not_select_a_fallback(self):
        with self.assertRaises(REPORT.InvalidEvidence):
            REPORT.native_contract().qualify_original707_capture(REPORT._native_api(),Path(__file__),{'execution_kind':'any-python-wrapper'},{},Path('/not-used'),{},set())

def ordinary_fixture(count):
    """Synthetic parser input only; never claimed as a Rust capture."""
    native = REPORT.native_contract()
    goal = "synthetic parser control 中文"
    owner = {"database_id": "synthetic-db", "product_data_generation": "synthetic-generation",
             "scope_id": "baseline", "scope_generation": "synthetic-generation",
             "owner_run_id": "gui-run", "owner_conversation_id": "gui-conversation"}
    snapshots = []
    for position, stage in enumerate(("initial", "single-row", "batch", "run-state")):
        todos = []
        for index in range(count):
            content = f"基准任务 {index:03} 🧪：核验文件与工作安排"
            if position == 1 and index == 0:
                content += " · single-row"
            elif position >= 2:
                content += " · batch"
            revision = "1" if position == 0 or (position == 1 and index > 0) else (
                "2" if position == 1 or index > 0 else "3")
            todos.append({"owner": copy.deepcopy(owner), "revision": revision, "todo_id": f"task-{index:03}",
                          "content": content, "status": "pending"})
        snapshots.append({"stage": stage, "run": {"run_id": "gui-run", "conversation_id": "gui-conversation",
            "workspace_id": "baseline", "status": "running" if position == 3 else "paused", "goal": goal,
            "goal_sha256": hashlib.sha256(goal.encode()).hexdigest(), "goal_revision": 1,
            "created_at": "synthetic-created", "updated_at": "synthetic-updated"}, "todos": todos})
    return {"schema_version": 2, "model": native.GUI_MODEL, "qualification": native.GUI_QUALIFICATION,
            "objects": count, "work_todos": count, "ordinary_invocation_history": 0,
            "event_history_axis": "not varied", "snapshots": snapshots,
            "update_workload": {"single_row": 1, "batch_rows": count, "atomicity": "one original CAS per Todo"}}


def actual_protocol_literal():
    # Read only the existing data literal; no Node or benchmark entry executes.
    text = Path(__file__).with_name("performance-baseline.mjs").read_text()
    start = text.index("export const protocol = Object.freeze(") + len("export const protocol = Object.freeze(")
    end = text.index("\n});\n\nexport function sha256", start) + 2
    literal = text[start:end].replace("Object.freeze(", "").replace("})", "}")
    literal = re.sub(r'(?m)^(\s*)([A-Za-z_][A-Za-z0-9_]*)\s*:', r'\1"\2":', literal)
    return json.loads(re.sub(r",\s*([}\]])", r"\1", literal))


def producer_control(root):
    """Bound synthetic small files. The mocked compile delegate is explicit."""
    native = REPORT.native_contract()
    workspace = root / "workspace"; workspace.mkdir()
    snapshot = root / "snapshot"; snapshot.mkdir()
    fixture_path = snapshot / "gui.json"; fixture_ref = write(fixture_path, ordinary_fixture(10))
    source_root = root / "source"; producer = source_root / native.GUI_PRODUCER
    producer.parent.mkdir(parents=True); producer.write_text("// synthetic source; no compilation\n")
    binary = root / "synthetic-program-never-executed"; binary.write_text("parser control only\n")
    source = {"eko": {"root": str(source_root), "sha256": "2" * 64, "files": [{"path": native.GUI_PRODUCER, "sha256": ref(producer)["sha256"]}]},
              "framework": {"root": str(root / "framework"), "sha256": "3" * 64},
              "profiles": {"profile": "synthetic-profile", "features": ["synthetic-feature"],
                           "compile_receipt": {"synthetic_control_only": True},
                           "retained_binaries": {str(binary): ref(binary)["sha256"]}}}
    source["source_sha256"] = REPORT.canonical_sha256({"framework": source["framework"]["sha256"], "eko": source["eko"]["sha256"], "profiles": source["profiles"]})
    metadata = {"source": source}; metadata_ref = write(root / "metadata.json", metadata)
    env = {"EKO_PERF_ACTION": "seed", "EKO_PERF_CASE": "gui", "EKO_PERF_OBJECTS": "10",
           "EKO_PERF_HISTORY": "0", "EKO_PERF_EVENTS": "10000", "EKO_PERF_TAIL": "0", "EKO_PERF_CHECKPOINT": "valid"}
    qualification = {"schema_version": 2, "model": native.GUI_MODEL, "selector": native.GUI_SELECTOR,
        "source_sha256": source["source_sha256"], "metadata_document": metadata_ref,
        "fixture": fixture_ref, "producer_source": ref(producer), "binary": ref(binary), "seed_environment": env}
    for action, key in (("seed", "seed_process"), ("validate", "validation_process")):
        folder = root / action; folder.mkdir()
        stdout = folder / "stdout.log"
        marker = {"schema_version": 2, "model": native.GUI_MODEL, "path": str(workspace / "gui.json"),
                  "bytes": fixture_path.stat().st_size, "sha256": fixture_ref["sha256"]}
        body = native.GUI_MARKER + json.dumps(marker) + "\nok" if action == "seed" else "ok"
        stdout.write_text("running 1 test\ntest performance_baseline_eko ... " + body + "\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;\n")
        stderr = folder / "stderr.log"; stderr.write_bytes(b"")
        receipt = {"schema_version": 2, "cwd": str(workspace.parent),
            "args": [str(binary), native.GUI_SELECTOR, "--exact", "--ignored", "--nocapture", "--test-threads=1"],
            "environment_overrides": {"EKO_PERF_ROOT": str(workspace), "EKO_PERF_FIXED_ROOT": str(workspace),
                "EKO_DATA_DIR": str(workspace / "global-data"), "RUST_TEST_THREADS": "1", **env, "EKO_PERF_ACTION": action},
            "exit": 0, "stdout": ref(stdout), "stderr": ref(stderr),
            "wall_including_launch_setup_and_validation_ns": "1", "user_cpu_seconds": 0.0, "system_cpu_seconds": 0.0,
            "peak_rss_bytes": 1, "scope": "child process and waited descendants; includes setup/harness", "input_block_operations": 0, "output_block_operations": 0,
            "block_io_limit": "OS operation counters; not physical byte throughput; may be zero on macOS/APFS", "load_before": [0.0, 0.0, 0.0], "load_after": [0.0, 0.0, 0.0]}
        qualification[key] = write(folder / "process.json", receipt)
    dataset = {"metadata": metadata, "fixed_workspace": str(workspace), "generation": {
        "case": "gui", "fixture_facts": {"objects": 10, "case": "gui", "fixed_root": str(workspace)}, "fixture_qualification": qualification}}
    api = REPORT._native_api()
    api.compile_qualification = mock.Mock(return_value={"status": "recognized_success"})
    return native, api, dataset, root / "manifest.json", fixture_path, fixture_ref["sha256"]


class OrdinaryGuiContractControls(unittest.TestCase):
    def test_public_fixture_qualifier_binds_actual_protocol_and_original_marker(self):
        with tempfile.TemporaryDirectory() as directory:
            native, api, dataset, path, fixture, sha = producer_control(Path(directory))
            protocol = actual_protocol_literal()
            self.assertEqual(REPORT.canonical_sha256(protocol), native.PROTOCOL_SHA)
            self.assertEqual((protocol["warmup"], protocol["hotSamples"], protocol["processColdSamples"]), (5, 30, 10))
            dataset.update({"protocol": protocol, "protocol_sha256": native.PROTOCOL_SHA, "snapshot": str(fixture.parent),
                            "files": [{"path": "gui.json", "sha256": sha, "bytes": fixture.stat().st_size}]})
            result = native.qualify_fixture(api, dataset, path, set())
            self.assertEqual(result["schema_version"], 2)
            self.assertEqual(result["model"], "echo-ordinary-work-v1")
            self.assertEqual(result["sha256"], sha)
            bad = copy.deepcopy(dataset); bad["protocol_sha256"] = native.LEGACY_GRAPH_PROTOCOL_SHA
            with self.assertRaises(REPORT.InvalidEvidence):
                native.qualify_fixture(api, bad, path, set())
            bad = copy.deepcopy(dataset); bad["protocol"]["hotSamples"] = 29
            with self.assertRaises(REPORT.InvalidEvidence):
                native.qualify_fixture(api, bad, path, set())

    def test_all_original_workload_sizes_and_four_row_cas_stages(self):
        native = REPORT.native_contract()
        for count in (1, 10, 50, 100):
            with self.subTest(count=count):
                result = native.validate_gui_fixture(REPORT._native_api(), ordinary_fixture(count))
                self.assertEqual(list(result), ["initial", "single-row", "batch", "run-state"])
                self.assertTrue(all(len(stage["todos"]) == count for stage in result.values()))

    def test_old_graph_wire_and_new_wire_mutations_are_rejected(self):
        native = REPORT.native_contract(); original = ordinary_fixture(10)
        for change in ("version", "model", "qualification", "graph", "count", "stage", "owner", "database",
                       "goal_sha", "run", "revision", "content", "status", "duplicate", "workload"):
            bad = copy.deepcopy(original)
            if change == "version": bad["schema_version"] = 1
            elif change == "model": bad["model"] = "retired-graph"
            elif change == "qualification": bad["qualification"] = "commit_task_plan + TaskRevisionService.apply_patch"
            elif change == "graph": bad["graph_depth"] = 1
            elif change == "count": bad["work_todos"] = 1
            elif change == "stage": bad["snapshots"].pop()
            elif change == "owner": bad["snapshots"][0]["todos"][0]["owner"]["owner_run_id"] = "foreign"
            elif change == "database": bad["snapshots"][1]["todos"][0]["owner"]["database_id"] = "foreign"
            elif change == "goal_sha": bad["snapshots"][0]["run"]["goal_sha256"] = "0" * 64
            elif change == "run": bad["snapshots"][3]["run"]["status"] = "completed"
            elif change == "revision": bad["snapshots"][2]["todos"][0]["revision"] = "2"
            elif change == "content": bad["snapshots"][1]["todos"][0]["content"] = "unchanged"
            elif change == "status": bad["snapshots"][0]["todos"][0]["status"] = "completed"
            elif change == "duplicate": bad["snapshots"][0]["todos"][1] = copy.deepcopy(bad["snapshots"][0]["todos"][0])
            elif change == "workload": bad["update_workload"]["batch_rows"] = 1
            with self.subTest(change=change), self.assertRaises(REPORT.InvalidEvidence):
                native.validate_gui_fixture(REPORT._native_api(), bad)

    def test_producer_preserves_raw_inputs_and_delegates_exact_binary_profile(self):
        with tempfile.TemporaryDirectory() as directory:
            native, api, dataset, path, fixture, sha = producer_control(Path(directory))
            inputs = set(); native.qualify_gui_producer(api, dataset, path, fixture, sha, inputs)
            api.compile_qualification.assert_called_once()
            source = dataset["metadata"]["source"]
            self.assertEqual(api.compile_qualification.call_args.args[3], source["profiles"])
            self.assertEqual(api.compile_qualification.call_args.kwargs["binary_path"],
                             Path(dataset["generation"]["fixture_qualification"]["binary"]["path"]))
            self.assertEqual(api.compile_qualification.call_args.kwargs["binary_sha"],
                             dataset["generation"]["fixture_qualification"]["binary"]["sha256"])
    def test_unqualified_compile_cannot_be_replaced_by_version_or_sidecar(self):
        with tempfile.TemporaryDirectory() as directory:
            native, api, dataset, path, fixture, sha = producer_control(Path(directory))
            api.compile_qualification.return_value = {"status": "unrecognized"}
            with self.assertRaises(REPORT.InvalidEvidence):
                native.qualify_gui_producer(api, dataset, path, fixture, sha, set())

    def test_original_rust_marker_is_unique_and_binds_actual_bytes(self):
        for change in ("missing", "duplicate", "version", "model", "path", "bytes", "sha256"):
            with self.subTest(change=change), tempfile.TemporaryDirectory() as directory:
                native, api, dataset, path, fixture, sha = producer_control(Path(directory))
                proof = dataset["generation"]["fixture_qualification"]
                process_path = Path(proof["seed_process"]["path"])
                receipt = json.loads(process_path.read_text())
                stdout = Path(receipt["stdout"]["path"])
                text = stdout.read_text()
                line = next(line for line in text.splitlines() if native.GUI_MARKER in line)
                marker = json.loads(line.split(native.GUI_MARKER, 1)[1])
                if change == "missing": text = text.replace(native.GUI_MARKER + json.dumps(marker), "")
                elif change == "duplicate": text += native.GUI_MARKER + json.dumps(marker) + "\n"
                else:
                    if change == "version": marker["schema_version"] = 1
                    elif change == "model": marker["model"] = "retired-graph"
                    elif change == "path": marker["path"] += ".other"
                    elif change == "bytes": marker["bytes"] += 1
                    elif change == "sha256": marker["sha256"] = "0" * 64
                    text = text.replace(line, line.split(native.GUI_MARKER, 1)[0] + native.GUI_MARKER + json.dumps(marker))
                stdout.write_text(text); receipt["stdout"] = ref(stdout)
                proof["seed_process"] = write(process_path, receipt)
                with self.assertRaises(REPORT.InvalidEvidence):
                    native.qualify_gui_producer(api, dataset, path, fixture, sha, set())

    def test_old_source_receipts_raw_failures_and_workload_rebinding_are_rejected(self):
        for change in ("source", "fixture_hash", "producer_hash", "binary_hash", "metadata", "old_receipt", "exit", "args", "env", "stdout", "stderr", "raw_hash"):
            with self.subTest(change=change), tempfile.TemporaryDirectory() as directory:
                native, api, dataset, path, fixture, sha = producer_control(Path(directory))
                qualification = dataset["generation"]["fixture_qualification"]
                if change == "source": qualification["source_sha256"] = "0" * 64
                elif change == "fixture_hash": qualification["fixture"]["sha256"] = "0" * 64
                elif change == "producer_hash": qualification["producer_source"]["sha256"] = "0" * 64
                elif change == "binary_hash": qualification["binary"]["sha256"] = "0" * 64
                elif change == "metadata": qualification["metadata_document"]["sha256"] = "0" * 64
                else:
                    receipt_path = Path(qualification["seed_process"]["path"])
                    receipt = json.loads(receipt_path.read_text())
                    if change == "old_receipt": del receipt["schema_version"]
                    elif change == "exit": receipt["exit"] = 1
                    elif change == "args": receipt["args"][1] = "another_test"
                    elif change == "env": receipt["environment_overrides"]["EKO_PERF_OBJECTS"] = "1"
                    elif change == "stdout":
                        stream = Path(receipt["stdout"]["path"]); stream.write_text("test result: ok. 0 passed; 0 failed; 1 ignored; 0 measured;\n"); receipt["stdout"] = ref(stream)
                    elif change == "stderr":
                        stream = Path(receipt["stderr"]["path"]); stream.write_text("original warning\n"); receipt["stderr"] = ref(stream)
                    elif change == "raw_hash": receipt["stdout"]["sha256"] = "0" * 64
                    qualification["seed_process"] = write(receipt_path, receipt)
                with self.assertRaises(REPORT.InvalidEvidence):
                    native.qualify_gui_producer(api, dataset, path, fixture, sha, set())


if __name__=='__main__':unittest.main()

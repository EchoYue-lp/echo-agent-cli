"""驱动独立 Echo 进程和本地 SSE 模型。拒绝、允许和重连均核对实际效果。"""

import json
import os
import queue
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

BINARY = Path(sys.argv[1]).resolve()
KEY = "fixture-credential-must-not-be-logged"


class Model(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        self.server.requests.append(body)
        num = len(self.server.requests)
        assert self.headers.get("Authorization") == "Bearer " + KEY
        delta = {"role": "assistant", "content": "消息 " + str(num)}
        finish = "stop"
        if num in (1, 3):
            name = "denied.txt" if num == 1 else "approved.txt"
            assert "write_file" in {tool["function"]["name"] for tool in body["tools"]}
            call = {
                "name": "write_file",
                "arguments": json.dumps({"path": name, "content": "result"}),
            }
            delta = {
                "role": "assistant",
                "tool_calls": [
                    {"index": 0, "id": "tool_" + str(num), "type": "function", "function": call}
                ],
            }
            finish = "tool_calls"
        if num == 6:
            self.server.parked.set()
            self.server.release.wait(12)
        event = {
            "id": "test",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
        }
        data = ("data: " + json.dumps(event) + "\n\ndata: [DONE]\n\n").encode()
        try:
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
        except (BrokenPipeError, ConnectionResetError):
            pass


class Client:
    def __init__(self, root):
        env = {k: os.environ[k] for k in ("PATH", "SystemRoot") if k in os.environ}
        env.update(
            HOME=str(root),
            EKO_DATA_DIR=str(root / "unused"),
            ACP_TEST_KEY=KEY,
            NO_PROXY="127.0.0.1",
            no_proxy="127.0.0.1",
            TMPDIR=str(root),
        )
        self.proc = subprocess.Popen(
            [str(BINARY), "--config", str(root / "agent.json")],
            env=env,
            cwd=root,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        self.lines = queue.Queue()
        self.events = []
        self.next_id = 0
        self.approvals = []
        self.stderr = []

        def read():
            for line in self.proc.stdout:
                self.lines.put(line)
            self.lines.put(None)

        threading.Thread(target=read, daemon=True).start()
        threading.Thread(
            target=lambda: self.stderr.extend(self.proc.stderr), daemon=True
        ).start()

    def send(self, **fields):
        wire = json.dumps({"jsonrpc": "2.0", **fields})
        self.proc.stdin.write(wire + "\n")
        self.proc.stdin.flush()

    def request(self, method, params, option=None, fail=False, cancel=None):
        self.next_id += 1
        self.send(id=self.next_id, method=method, params=params)
        if cancel:
            assert cancel.wait(8)
            self.send(method="session/cancel", params={"sessionId": params["sessionId"]})
        while True:
            raw = self.lines.get(timeout=15)
            assert raw and KEY not in raw, (self.proc.poll(), self.stderr[-3:])
            response = json.loads(raw)
            assert response["jsonrpc"] == "2.0"
            if response.get("method") == "auth/status_update":
                assert response["params"]["state"] in ("authenticated", "unauthenticated")
                continue
            if response.get("method") == "session/update":
                self.events.append(response["params"])
                continue
            if response.get("method") == "session/request_permission":
                assert option in {o["optionId"] for o in response["params"]["options"]}
                assert response["params"]["sessionId"] == params["sessionId"]
                self.approvals.append(response["params"])
                self.send(
                    id=response["id"],
                    result={"outcome": {"outcome": "selected", "optionId": option}},
                )
                continue
            assert response["id"] == self.next_id, response
            assert ("error" in response) == fail, (method, response)
            return response.get("result", response.get("error"))

    def __enter__(self):
        return self

    def __exit__(self, kind, *_):
        if self.proc.stdin:
            self.proc.stdin.close()
        try:
            status = self.proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait()
            raise
        if kind is None:
            assert status == 0, (status, self.stderr[-3:])
        assert all(KEY not in line for line in self.stderr)


def run(root, server):
    work = root / "workspace"
    work.mkdir()
    additional = root / "reference"
    additional.mkdir()
    config = dict(
        profile="test",
        state_root=str(root / "data"),
        workspaces=[str(work), str(additional)],
        allow_additional_directories=True,
        provider="fixture",
        endpoint=f"http://127.0.0.1:{server.server_port}/v1/chat/completions",
        protocol="chat_completions",
        models=["mock-first", "mock-second"],
        allow_edits=True,
        api_key_env="ACP_TEST_KEY",
        require_authentication=True,
    )
    (root / "agent.json").write_text(json.dumps(config))
    init = {"protocolVersion": 1, "clientCapabilities": {}}
    opening = {"cwd": str(work), "mcpServers": []}

    def connect(client):
        info = client.request("initialize", init)
        assert info["protocolVersion"] == 1
        caps = info["agentCapabilities"]
        assert caps["loadSession"] and "status" in caps["auth"]
        assert {"options", "title", "close", "delete", "list", "resume"} <= caps[
            "sessionCapabilities"
        ].keys()
        assert client.request("auth/status", {})["state"] == "unauthenticated"
        assert info["authMethods"][0]["id"] == "environment"
        client.request("session/new", opening, fail=True)
        client.request("authenticate", {"methodId": "environment"})
        assert client.request("auth/status", {})["state"] == "authenticated"

    def ask(client, text, **kwargs):
        p = dict(sessionId=session, prompt=[dict(type="text", text=text)])
        return client.request("session/prompt", p, **kwargs)["stopReason"]

    with Client(root) as client:
        connect(client)
        client.request("session/new", {**opening, "cwd": str(root)}, fail=True)
        client.request(
            "session/new",
            {
                **opening,
                "mcpServers": [
                    {"name": "unknown", "command": "/not/available", "args": [], "env": []}
                ],
            },
            fail=True,
        )
        preview = client.request("session/options", {"cwd": str(work)})
        assert preview["configOptions"] and not client.request("session/list", {})["sessions"]
        client.request(
            "session/new",
            dict(opening, configOptions=[{"configId": "model", "value": "absent"}]),
            fail=True,
        )
        client.request(
            "session/new",
            dict(opening, systemPrompt={"mode": "replace", "content": []}),
            fail=True,
        )
        opened = client.request(
            "session/new",
            dict(
                opening,
                configOptions=[{"configId": "mode", "value": "read-only"}],
                systemPrompt={
                    "mode": "append",
                    "content": [{"type": "text", "text": "ACP-PERSONA"}],
                },
            ),
        )
        assert opened["modes"]["currentModeId"] == "read-only"
        session = opened["sessionId"]
        client.request(
            "session/new", dict(opening, additionalDirectories=[str(root)]), fail=True
        )
        client.request("session/set_title", dict(sessionId=session, title="  "), fail=True)
        assert (
            client.request("session/set_title", dict(sessionId=session, title="  审批回归  "))[
                "title"
            ]
            == "审批回归"
        )
        client.request("session/set_mode", dict(sessionId=session, modeId="ask"))
        client.request(
            "session/set_config_option",
            dict(sessionId=session, configId="model", value="mock-second"),
        )
        assert ask(client, "拒绝本次操作", option="reject-once") == "end_turn"
        assert len(client.approvals) == 1 and not (work / "denied.txt").exists()
        assert ask(client, "允许本次操作", option="allow-once") == "end_turn"
        assert len(client.approvals) == 2 and (work / "approved.txt").read_text() == "result"
        assert all(request["model"] == "mock-second" for request in server.requests)
        assert len(server.requests) == 4
        with Client(root) as second:
            connect(second)
            second.request("session/load", dict(opening, sessionId=session), fail=True)
            second.request("session/delete", dict(sessionId=session), fail=True)
            assert second.request("session/list", {})["sessions"][0]["title"] == "审批回归"
    with Client(root) as client:
        connect(client)
        assert client.request("session/list", {})["sessions"][0]["title"] == "审批回归"
        assert (
            client.request("session/options", dict(cwd=str(work), sessionId=session))["modes"][
                "currentModeId"
            ]
            == "ask"
        )
        client.request(
            "session/load",
            dict(opening, sessionId=session, additionalDirectories=[str(additional)]),
        )
        assert client.request("session/list", {})["sessions"][0]["additionalDirectories"] == [
            str(additional)
        ]
        assert "消息 4" in json.dumps(client.events, ensure_ascii=False)
        assert ask(client, "继续对话") == "end_turn"
        assert "拒绝本次操作" in json.dumps(server.requests[-1]["messages"], ensure_ascii=False)
        assert len(server.requests) == 5
        assert any(
            tool["function"]["name"] == "reference_directory"
            for tool in server.requests[-1]["tools"]
        )
        assert all(
            tool["function"]["name"] != "reference_directory"
            for tool in server.requests[0]["tools"]
        )
        client.request("session/close", dict(sessionId=session))
        client.request("session/resume", dict(opening, sessionId=session))
        assert not client.request("session/list", {})["sessions"][0].get(
            "additionalDirectories"
        )
        assert all(
            json.dumps(req["messages"]).count("ACP-PERSONA") == 1 for req in server.requests
        )
        assert ask(client, "取消对话", cancel=server.parked) == "cancelled"
        server.release.set()
        client.request("session/close", dict(sessionId=session))
        client.request("session/delete", dict(sessionId=session))
        assert not client.request("session/list", {})["sessions"]
    config.update(allow_edits=False, profile="different-owner")
    (root / "agent.json").write_text(json.dumps(config))
    with Client(root) as client:
        connect(client)
        owner_session = client.request("session/new", opening)["sessionId"]
        client.request(
            "session/set_mode", dict(sessionId=owner_session, modeId="ask"), fail=True
        )
        client.request(
            "session/prompt",
            dict(
                sessionId=owner_session,
                prompt=[dict(type="image", mimeType="image/png", data="aGk=")],
            ),
            fail=True,
        )
        client.request("session/delete", dict(sessionId="../session"), fail=True)
        assert len(server.requests) == 6
    config.update(profile="original-owner")
    (root / "agent.json").write_text(json.dumps(config))
    with Client(root) as client:
        connect(client)
        assert not client.request("session/list", {})["sessions"]
        client.request("session/resume", dict(opening, sessionId=owner_session), fail=True)
        ids = set()
        for _ in range(51):
            new_id = client.request("session/new", opening)["sessionId"]
            client.request("session/close", {"sessionId": new_id})
            ids.add(new_id)
        first = client.request("session/list", dict(cwd=str(work)))
        assert len(first["sessions"]) == 50 and first.get("nextCursor")
        second = client.request("session/list", dict(cwd=str(work), cursor=first["nextCursor"]))
        assert len(second["sessions"]) == 1 and not second.get("nextCursor")
        assert {item["sessionId"] for item in first["sessions"] + second["sessions"]} == ids
        assert not client.request("session/list", dict(cwd=str(additional)))["sessions"]
        client.request("session/list", {"cursor": "invalid"}, fail=True)
        client.request("session/set_title", {"sessionId": new_id, "title": "归档标题"})
        assert client.request("session/list", {})["sessions"][0]["title"] == "归档标题"
        client.request(
            "session/resume",
            dict(cwd=str(additional), mcpServers=[], sessionId=new_id),
            fail=True,
        )
        client.request("session/close", dict(sessionId=new_id))
        client.request("session/close", dict(sessionId=new_id))
        assert len(server.requests) == 6
    assert not (root / "unused").exists()
    print(
        "PASS ACP stdio: 5 processes, local SSE model, approvals deny/allow, history, cancellation, delete, cross-owner isolation, 51-session pagination"
    )


if __name__ == "__main__":
    with (
        tempfile.TemporaryDirectory() as tmp,
        ThreadingHTTPServer(("127.0.0.1", 0), Model) as server,
    ):
        server.requests = []
        server.parked = threading.Event()
        server.release = threading.Event()
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            run(Path(tmp).resolve(), server)
        finally:
            server.release.set()
            server.shutdown()

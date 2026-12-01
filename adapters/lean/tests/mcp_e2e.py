"""Exercise concurrent Lean edits over the SACE server MCP endpoint."""
import argparse
import json
from pathlib import Path
import socket
import subprocess
import tempfile
import time
from urllib import request


class Session:
    def __init__(self, endpoint, token):
        self.endpoint = endpoint
        self.headers = {
            "Authorization": f"Bearer {token}",
            "Content-Type": "application/json",
            "Accept": "application/json, text/event-stream",
        }
        self.counter = 0
        result = self.call(
            "initialize",
            {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "sace-lean-e2e", "version": "1"},
            },
        )
        self.headers["MCP-Protocol-Version"] = result["protocolVersion"]
        self.call("notifications/initialized", {}, notification=True)

    def call(self, method, params, *, notification=False):
        self.counter += 1
        message = {"jsonrpc": "2.0", "method": method, "params": params}
        if not notification:
            message["id"] = self.counter
        req = request.Request(
            self.endpoint,
            data=json.dumps(message).encode(),
            headers=self.headers,
            method="POST",
        )
        with request.urlopen(req, timeout=30) as response:
            session = response.headers.get("Mcp-Session-Id")
            if session:
                self.headers["Mcp-Session-Id"] = session
            if notification:
                return None
            if "text/event-stream" in response.headers.get("Content-Type", ""):
                for line in response:
                    if line.startswith(b"data:"):
                        reply = json.loads(line[5:])
                        if reply.get("id") == self.counter:
                            break
                else:
                    raise AssertionError("MCP stream ended without a response")
            else:
                reply = json.load(response)
        assert "error" not in reply, reply
        return reply["result"]

    def tool(self, name, *, ok=True, **arguments):
        message = self.call("tools/call", {"name": name, "arguments": arguments})
        response = json.loads(message["content"][0]["text"])
        assert response["ok"] == ok, response
        return response["result"]



def port_for_fixture():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]



def boot(server, data, port):
    process = subprocess.Popen(
        [
            server, "serve", "--data-dir", data, "--insecure-http",
            "--bind", f"127.0.0.1:{port}", "--workers", "1",
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        for _ in range(100):
            assert process.poll() is None, "fixture server exited at startup"
            try:
                with socket.create_connection(("127.0.0.1", port), timeout=0.2):
                    return process
            except OSError:
                time.sleep(0.05)
        raise AssertionError("fixture server did not start")
    except BaseException:
        stop(process)
        raise



def stop(process):
    if process.poll() is None:
        process.terminate()
    try:
        process.wait(timeout=5)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait()



def check(endpoint, token, source):
    left = Session(endpoint, token)
    right = Session(endpoint, token)
    outline = left.tool("read_container", path="Sample.lean")["outline"]
    ids = {item["name"]: item["symbol_id"] for item in outline}
    proof_one = "theorem one : True := by\n  exact True.intro\n\n"
    proof_two = "theorem two : True := by\n  exact True.intro\n"
    left_tx = left.tool("begin_tx", ref="main")["tx_id"]
    right_tx = right.tool("begin_tx", ref="main")["tx_id"]
    left.tool("write_symbol", tx_id=left_tx, symbol_id=ids["one"], body=proof_one)
    right.tool("write_symbol", tx_id=right_tx, symbol_id=ids["two"], body=proof_two)
    left.tool("commit", tx_id=left_tx)
    rebase = right.tool("rebase_tx", tx_id=right_tx)
    assert not rebase["conflicting_symbols"] and not rebase["conflicting_containers"], rebase
    right.tool("commit", tx_id=right_tx)
    source_after = left.tool("read_container", path="Sample.lean", bodies=True)
    assert source_after["files"]["Sample.lean"] == proof_one + proof_two, source_after

    bad = left.tool("begin_tx", ref="main")["tx_id"]
    left.tool("write_symbol", tx_id=bad, symbol_id=ids["one"],
              body="theorem one : True := by\n  exact 7\n\n")
    rejected = left.tool("commit", tx_id=bad, ok=False)
    assert any(d["symbol_id"] == ids["one"] and d["line"] == 2
               for d in rejected.get("diagnostics", [])), rejected
    assert source.read_text() == "theorem one : True := by\n  trivial\n\ntheorem two : True := by\n  trivial\n"
    print("Both concurrent theorem edits committed. Lake rejected the type error at theorem one, line 2.")



def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server", required=True, type=Path)
    parser.add_argument("--adapter", required=True, type=Path)
    args = parser.parse_args()
    toolchain = Path("proofs/lean-toolchain").read_text()
    with tempfile.TemporaryDirectory(prefix="sace-lean-mcp-") as directory:
        base = Path(directory)
        data = base / "data"
        root = base / "proofs"
        root.mkdir()
        (root / "lean-toolchain").write_text(toolchain)
        (root / "lakefile.toml").write_text(
            'name = "sample"\ndefaultTargets = ["Sample"]\n\n[[lean_lib]]\nname = "Sample"\n'
        )
        source = root / "Sample.lean"
        source.write_text("theorem one : True := by\n  trivial\n\ntheorem two : True := by\n  trivial\n")
        subprocess.run(
            [args.server, "repo", "register", "--data-dir", data, "--id", "lean-fixture",
             "--root", root, "--adapter", "lean=" + json.dumps([str(args.adapter.resolve())]), "--import"],
            stdout=subprocess.DEVNULL,
            check=True,
        )
        output = subprocess.run(
            [args.server, "token", "create", "--data-dir", data, "--agent", "tester",
             "--role", "admin", "--repo", "lean-fixture"],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            check=True,
        )
        token = json.loads(output.stdout)["token"]
        port = port_for_fixture()
        process = boot(args.server, data, port)
        try:
            check(f"http://127.0.0.1:{port}/v1/repos/lean-fixture/mcp", token, source)
        finally:
            stop(process)



if __name__ == "__main__":
    main()


#!/usr/bin/env python3
"""Exercise fatal worker loss and bounded replacement over one live MCP session (Unix)."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import runpy
import signal
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

SCRIPTS = Path(__file__).resolve().parent
post = runpy.run_path(str(SCRIPTS / "replay-heap-fixture.py"))["post"]


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def wait_until(predicate):
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        try:
            if predicate():
                return
        except (ConnectionError, urllib.error.URLError):
            pass
        time.sleep(0.05)
    raise AssertionError(f"Timed out waiting for {predicate}")


def children(pid):
    rows = subprocess.check_output(["ps", "-eo", "pid=,ppid="], text=True)
    return {int(child) for child, parent in map(str.split, rows.splitlines()) if int(parent) == pid}


def test(binary, directory):
    port, metrics_port = free_port(), free_port()
    base = f"http://127.0.0.1:{port}"
    assets = directory / "assets"
    assets.symlink_to(SCRIPTS.parent / "node_modules/pyodide")
    config = directory / "config.toml"
    config.write_text(f'''bind_addr="127.0.0.1:{port}"
asset_dir={json.dumps(str(assets))}
runtime_package_installation=false
[workers]
max_workers=2
prewarmed_workers=2
[input_limits]
max_file_kb=40000
max_total_file_kb=50000
[integrations.prometheus]
enabled=true
port={metrics_port}
''')
    subprocess.run([sys.executable, SCRIPTS / "generate-heap-fixture.py", directory], check=True)
    request = json.loads((directory / "request.json").read_bytes())
    # Hold both workers after mounting the full fixture, then enqueue a third call.
    request["params"]["arguments"]["code"] = """import time
with open('/workspace/data.csv', 'rb') as f:
    assert len(f.read()) == 31957070
start = time.monotonic()
while time.monotonic() - start < 6: pass
print(42)"""
    with open(directory / "server.log", "w+") as log:
        proc = subprocess.Popen([binary, "--config", config], stdout=log, stderr=log)
        try:
            wait_until(lambda: urllib.request.urlopen(base + "/readyz").status == 200)
            original = children(proc.pid)
            assert len(original) == 2, original
            url = base + "/mcp"
            _, session = post(url, json.dumps({"jsonrpc": "2.0", "id": 0, "method": "initialize",
                "params": {"protocolVersion": "2025-11-25", "capabilities": {},
                           "clientInfo": {"name": "worker-test", "version": "1"}}}).encode())
            post(url, b'{"jsonrpc":"2.0","method":"notifications/initialized"}', session)

            def call(number, args):
                body = dict(request, id=number, params=dict(request["params"], arguments=args))
                reply, _ = post(url, json.dumps(body, separators=(",", ":")).encode(), session)
                return reply["result"]["structuredContent"]

            def metric(line):
                return line in urllib.request.urlopen(f"http://127.0.0.1:{metrics_port}/metrics").read().decode().splitlines()

            small = {"code": "print(42)"}
            with ThreadPoolExecutor(max_workers=3) as pool:
                active = [pool.submit(call, n, request["params"]["arguments"]) for n in (1, 2)]
                wait_until(lambda: metric('code_interpreter_mcp_workers{state="executing"} 2'))
                queued = pool.submit(call, 3, small)
                wait_until(lambda: metric("code_interpreter_mcp_execution_queue_depth 1"))
                os.kill(min(original), signal.SIGKILL)
                outcomes = [future.result() for future in active]
                assert sorted(out["success"] for out in outcomes) == [False, True], outcomes
                error = next(out["error"] for out in outcomes if not out["success"])
                assert error["kind"] == "runtime" and "worker" in error["message"], error
                assert queued.result()["stdout"] == "42\n"
            wait_until(lambda: len(children(proc.pid) - original) == 1)
            assert call(4, small)["stdout"] == "42\n"

            # Every subsequent startup must fail its asset check.
            wait_until(lambda: metric('code_interpreter_mcp_workers{state="idle"} 2'))
            assets.unlink()
            for pid in children(proc.pid):
                os.kill(pid, signal.SIGKILL)
            def retired():
                return (not children(proc.pid)
                        and (directory / "server.log").read_text().count("Replacement worker initialization failed") == 6)

            wait_until(retired)
            assert proc.poll() is None
            try:
                urllib.request.urlopen(base + "/readyz")
            except urllib.error.HTTPError as error:
                assert error.code == 503
            else:
                raise AssertionError("pool accepted work after exhausting replacements")
        except BaseException:
            log.seek(0)
            print(log.read()[-5000:], file=sys.stderr)
            raise
        finally:
            proc.terminate()
            proc.wait(timeout=35)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    with tempfile.TemporaryDirectory() as directory:
        test(parser.parse_args().binary.resolve(), Path(directory))

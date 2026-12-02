#!/usr/bin/env python3
"""Replay generate-heap-fixture.py's synthetic request against an MCP server."""
import argparse
import json
import statistics
import time
from pathlib import Path
import urllib.request


def post(url, body, session=None):
    headers = {"Content-Type": "application/json", "Accept": "application/json, text/event-stream"}
    if session:
        headers["Mcp-Session-Id"] = session
        headers["MCP-Protocol-Version"] = "2025-11-25"
    with urllib.request.urlopen(urllib.request.Request(url, data=body, headers=headers), timeout=180) as response:
        text = response.read().decode()
        if response.headers.get_content_type() == "text/event-stream":
            messages = [json.loads(line[6:]) for line in text.splitlines() if line.startswith("data: ") and line[6:].strip()]
            result = next((item for item in messages if "id" in item), None)
        else:
            result = json.loads(text) if text else None
        return result, response.headers.get("Mcp-Session-Id")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("request", type=Path)
    parser.add_argument("--url", default="http://127.0.0.1:8000/mcp")
    parser.add_argument("--samples", type=int, default=1, help="number of timed MCP calls")
    parser.add_argument("--settle", type=float, default=0, help="seconds for warm-worker replenishment between calls")
    parser.add_argument("--read-only", action="store_true", help="measure mounting and reading the entire CSV without importing pandas")
    args = parser.parse_args()
    if args.samples < 1 or args.settle < 0:
        parser.error("samples must be positive and settle must be nonnegative")
    _, session = post(args.url, json.dumps({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
        "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "synthetic-heap-replay", "version": "1"}
    }}).encode())
    post(args.url, b'{"jsonrpc":"2.0","method":"notifications/initialized"}', session)
    body = args.request.read_bytes()
    if args.read_only:
        envelope = json.loads(body)
        envelope["params"]["arguments"]["code"] = "with open('/workspace/data.csv', 'rb') as f:\n print(len(f.read()))"
        body = json.dumps(envelope, separators=(",", ":")).encode()
    durations = []
    for sample in range(args.samples):
        if sample:
            time.sleep(args.settle)
        start = time.monotonic()
        result, _ = post(args.url, body, session)
        durations.append((time.monotonic() - start) * 1000)
        if args.samples == 1:
            print(json.dumps(result, indent=2))
        if not result or "error" in result or result.get("result", {}).get("isError"):
            raise SystemExit(f"call failed: {result}")
        output = result["result"].get("structuredContent")
        if output is not None and not output.get("success", False):
            raise SystemExit(f"execution failed: {output.get('error')}")
    if args.samples > 1:
        print(json.dumps({"latency_ms": durations, "median_ms": statistics.median(durations)}))


if __name__ == "__main__":
    main()

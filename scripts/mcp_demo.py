#!/usr/bin/env python3
"""End-to-end MCP demo against a real Android AVD.

Drives the `aemu mcp-stdio` server over newline-delimited JSON-RPC:
install a small APK, launch it, read the UI tree, tap, type, screenshot,
snapshot, stop, restore, and verify state survived.

Usage:
  scripts/mcp_demo.py --name aemu-demo --apk /tmp/AemuHello.apk
                     [--aemu target/debug/aemu] [--out artifacts/demo]
"""
from __future__ import annotations

import argparse
import base64
import json
import os
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


class McpClient:
    def __init__(self, binary: str, env: dict[str, str], log_path: Path):
        self._log = log_path.open("wb")
        self.proc = subprocess.Popen(
            [binary, "mcp-stdio"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=self._log,
            env=env,
            cwd=str(ROOT),
        )
        self._next_id = 0

    def notify(self, method: str, params: dict | None = None) -> None:
        msg = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            msg["params"] = params
        self._send(msg)

    def call(self, method: str, params: dict | None = None, timeout: float = 180.0) -> dict:
        self._next_id += 1
        rid = self._next_id
        msg = {"jsonrpc": "2.0", "id": rid, "method": method}
        if params is not None:
            msg["params"] = params
        self._send(msg)
        deadline = time.time() + timeout
        while time.time() < deadline:
            line = self.proc.stdout.readline()
            if not line:
                raise RuntimeError("MCP server closed stdout")
            obj = json.loads(line)
            if obj.get("id") == rid:
                if "error" in obj:
                    raise RuntimeError(f"{method} failed: {obj['error']}")
                return obj["result"]
        raise TimeoutError(f"{method} timed out")

    def close(self) -> None:
        try:
            self.proc.stdin.close()
        except Exception:
            pass
        try:
            self.proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.proc.kill()
        self._log.close()

    def _send(self, msg: dict) -> None:
        assert self.proc.stdin is not None
        self.proc.stdin.write((json.dumps(msg) + "\n").encode())
        self.proc.stdin.flush()


def call_tool(client: McpClient, name: str, args: dict, timeout: float = 180.0) -> dict:
    res = client.call("tools/call", {"name": name, "arguments": args}, timeout=timeout)
    if res.get("isError"):
        raise RuntimeError(f"{name} tool error: {res.get('structuredContent') or res}")
    return res


def structured(res: dict) -> dict:
    return res.get("structuredContent") or json.loads(res["content"][0]["text"])


def save_image(res: dict, path: Path) -> tuple[int, int, int]:
    block = next(c for c in res["content"] if c.get("type") == "image")
    data = base64.b64decode(block["data"])
    path.write_bytes(data)
    meta = structured(res)
    return meta.get("width", 0), meta.get("height", 0), len(data)


def find_node(nodes: list[dict], **match) -> dict | None:
    for node in nodes:
        if all(node.get(k) == v for k, v in match.items()):
            return node
        child = find_node(node.get("children", []), **match)
        if child:
            return child
    return None


def center(node: dict) -> tuple[float, float]:
    b = node["bounds"]
    return ((b["left"] + b["right"]) / 2.0, (b["top"] + b["bottom"]) / 2.0)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--name", default="aemu-demo")
    ap.add_argument("--apk", required=True)
    ap.add_argument("--package", default="com.example.aemuhello")
    ap.add_argument("--aemu", default=str(ROOT / "target/debug/aemu"))
    ap.add_argument("--out", default=str(ROOT / "artifacts/demo"))
    ap.add_argument("--data-dir", default=os.environ.get("AEMU_DATA_DIR"))
    ap.add_argument("--snapshot-name", default="demo-ready")
    args = ap.parse_args()

    assert args.data_dir, "AEMU_DATA_DIR must be set or passed with --data-dir"
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    env = os.environ.copy()
    env["AEMU_DATA_DIR"] = args.data_dir
    evidence: dict = {"instance": args.name, "steps": []}

    def step(label: str, **data) -> None:
        entry = {"step": label, "t": round(time.time(), 3), **data}
        evidence["steps"].append(entry)
        print(f"[demo] {label}: {json.dumps(data)[:300]}", flush=True)

    client = McpClient(args.aemu, env, out / "mcp1.stderr.log")
    try:
        init = client.call(
            "initialize",
            {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "aemu-demo", "version": "0.1.0"},
            },
        )
        step("initialize", server=init["serverInfo"], protocol=init["protocolVersion"])
        client.notify("notifications/initialized")
        tools = client.call("tools/list")
        step("tools_list", count=len(tools["tools"]))
        assert len(tools["tools"]) >= 40

        status = structured(call_tool(client, "get_instance", {"id": args.name}))
        step("get_instance", state=status["state"], booted=status["booted"], pid=status.get("pid"))
        assert status["state"] == "running" and status["booted"]

        # Make reruns deterministic: remove any prior install (ignore not-installed).
        try:
            call_tool(client, "uninstall_package", {"id": args.name, "package": args.package})
            time.sleep(1.0)
        except RuntimeError:
            pass

        apk_b64 = base64.b64encode(Path(args.apk).read_bytes()).decode()
        installed = structured(
            call_tool(
                client,
                "install_apk",
                {"id": args.name, "apk_base64": apk_b64, "replace": True},
                timeout=180,
            )
        )
        step("install_apk", **installed)
        assert installed["success"], installed

        launch = structured(
            call_tool(
                client,
                "launch_app",
                {"id": args.name, "package": args.package, "wait": True},
                timeout=120,
            )
        )
        step("launch_app", **launch)
        assert launch["resumed"], launch

        wait = structured(
            call_tool(
                client,
                "wait_for",
                {
                    "id": args.name,
                    "condition": {"type": "ui_node_exists", "text": "Tap Me"},
                    "timeout_ms": 30000,
                },
            )
        )
        step("wait_button", satisfied=wait["satisfied"], waited_ms=wait["waited_ms"])
        assert wait["satisfied"], wait

        ui = structured(call_tool(client, "ui_hierarchy", {"id": args.name, "compressed": True}))
        (out / "ui_before.json").write_text(json.dumps(ui, indent=2))
        button = find_node(ui["nodes"], text="Tap Me")
        assert button, "Tap Me button missing from UI hierarchy"
        bx, by = center(button)
        step("ui_hierarchy", nodes=len(ui["nodes"]), button_bounds=button["bounds"])

        shot = call_tool(client, "screenshot", {"id": args.name, "format": "png", "max_dim": 720})
        w, h, n = save_image(shot, out / "01_launched.png")
        step("screenshot_launched", width=w, height=h, bytes=n)

        t0 = time.time()
        call_tool(client, "tap", {"id": args.name, "x": bx, "y": by})
        tap_ms = round((time.time() - t0) * 1000, 1)
        wait_tap = structured(
            call_tool(
                client,
                "wait_for",
                {
                    "id": args.name,
                    "condition": {"type": "ui_node_exists", "text": "taps=1"},
                    "timeout_ms": 15000,
                },
            )
        )
        step("tap_button", x=bx, y=by, tap_rpc_ms=tap_ms, satisfied=wait_tap["satisfied"], waited_ms=wait_tap["waited_ms"])
        assert wait_tap["satisfied"], wait_tap

        ui2 = structured(call_tool(client, "ui_hierarchy", {"id": args.name, "compressed": True}))
        edit = find_node(ui2["nodes"], **{"class": "android.widget.EditText"})
        assert edit, "EditText missing from UI hierarchy"
        ex, ey = center(edit)
        call_tool(client, "tap", {"id": args.name, "x": ex, "y": ey})
        time.sleep(0.6)
        call_tool(client, "type_text", {"id": args.name, "text": "hello agent", "submit": False})
        time.sleep(0.8)
        ui3 = structured(call_tool(client, "ui_hierarchy", {"id": args.name, "compressed": True}))
        step("type_text", found=find_node(ui3["nodes"], text="hello agent") is not None)
        assert find_node(ui3["nodes"], text="hello agent"), "typed text missing from EditText"

        shot = call_tool(client, "screenshot", {"id": args.name, "format": "png", "max_dim": 720})
        w, h, n = save_image(shot, out / "02_interacted.png")
        step("screenshot_interacted", width=w, height=h, bytes=n)

        shell = structured(call_tool(client, "shell", {"id": args.name, "command": "getprop sys.boot_completed"}))
        step("shell_boot_prop", exit_code=shell["exit_code"], stdout=shell["stdout"].strip())
        assert shell["stdout"].strip() == "1"

        logs = structured(call_tool(client, "read_logs", {"id": args.name, "package": args.package, "lines": 20}))
        step("read_logs", entries=len(logs.get("entries", [])))
        failures = structured(call_tool(client, "observe_failures", {"id": args.name}))
        failed = failures.get("failures", []) if isinstance(failures, dict) else failures
        step("observe_failures", count=len(failed), failures=failed[:2])

        snap = structured(
            call_tool(
                client,
                "snapshot_create",
                {"id": args.name, "name": args.snapshot_name, "description": "app launched, one tap, text typed"},
                timeout=300,
            )
        )
        step("snapshot_create", **{k: snap[k] for k in ("name", "size_bytes", "bootable") if k in snap})

        snap_payload = structured(call_tool(client, "snapshot_list", {"id": args.name}))
        snaps = snap_payload.get("snapshots", []) if isinstance(snap_payload, dict) else snap_payload
        step("snapshot_list", names=[s["name"] for s in snaps])

        stop_t0 = time.time()
        stop = structured(call_tool(client, "stop_instance", {"id": args.name, "force": False}, timeout=120))
        step("stop_instance", state=stop["status"]["state"], stop_ms=round((time.time() - stop_t0) * 1000))
        assert stop["status"]["state"] == "stopped"
    finally:
        client.close()

    # New MCP server process: exercises persisted state and snapshot restore.
    client2 = McpClient(args.aemu, env, out / "mcp2.stderr.log")
    try:
        client2.call(
            "initialize",
            {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "aemu-demo-2", "version": "0.1.0"},
            },
        )
        client2.notify("notifications/initialized")
        listed = client2.call("tools/call", {"name": "list_instances", "arguments": {}})
        inst_payload = structured(listed)
        insts = inst_payload.get("instances", []) if isinstance(inst_payload, dict) else inst_payload
        assert any(i["id"] == args.name and i["state"] == "stopped" for i in insts), insts
        step("fresh_process_sees_stopped", instances=len(insts))

        restore_t0 = time.time()
        restored = structured(
            call_tool(
                client2,
                "snapshot_restore",
                {"id": args.name, "name": args.snapshot_name},
                timeout=300,
            )
        )
        restore_ms = round((time.time() - restore_t0) * 1000)
        step("snapshot_restore", state=restored["status"]["state"], quick_boot_used=restored.get("quick_boot_used"), restore_ms=restore_ms, boot_ms=restored.get("boot_ms"))
        assert restored["status"]["state"] == "running"

        wait = structured(
            call_tool(
                client2,
                "wait_for",
                {"id": args.name, "condition": {"type": "boot_completed"}, "timeout_ms": 60000},
            )
        )
        assert wait["satisfied"], wait
        ui = structured(call_tool(client2, "ui_hierarchy", {"id": args.name, "compressed": True}))
        taps = find_node(ui["nodes"], text="taps=1")
        typed = find_node(ui["nodes"], text="hello agent")
        step("restored_ui_state", taps_preserved=taps is not None, text_preserved=typed is not None, package=ui.get("package"), activity=ui.get("activity"))
        shot = call_tool(client2, "screenshot", {"id": args.name, "format": "png", "max_dim": 720})
        w, h, n = save_image(shot, out / "03_restored.png")
        step("screenshot_restored", width=w, height=h, bytes=n)
        assert taps is not None and typed is not None, "snapshot did not restore app state"

        (out / "evidence.json").write_text(json.dumps(evidence, indent=2))
        (out / "ui_restored.json").write_text(json.dumps(ui, indent=2))
    finally:
        client2.close()

    print(f"[demo] PASS — evidence in {out / 'evidence.json'}")
    return 0


if __name__ == "__main__":
    sys.exit(main())

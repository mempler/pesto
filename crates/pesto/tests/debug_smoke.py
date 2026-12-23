"""Run an analysis-only Bazel build through the actual Pesto debug adapter."""

import argparse
import json
import queue
import subprocess
import tempfile
import threading
import time
from pathlib import Path


class Client:
    def __init__(self, process):
        self.process = process
        self.messages = queue.Queue()
        self.pending = []
        self.sequence = 0
        self.received = 0
        threading.Thread(target=self.read, daemon=True).start()

    def read(self):
        stream = self.process.stdout
        try:
            while line := stream.readline():
                length = int(line.split(b":", 1)[1])
                assert stream.readline() == b"\r\n"
                self.messages.put(json.loads(stream.read(length)))
        finally:
            self.messages.put(None)

    def wait(self, key, value, timeout=90):
        end = time.monotonic() + timeout
        while True:
            for i, message in enumerate(self.pending):
                if message.get(key) == value:
                    return self.pending.pop(i)
            try:
                message = self.messages.get(timeout=max(0, end - time.monotonic()))
            except queue.Empty:
                raise TimeoutError(f"waiting for {key} {value}") from None
            if message is None:
                raise EOFError(f"adapter stopped while waiting for {key} {value}")
            self.received += 1
            assert message["seq"] == self.received, message
            if message.get("event") == "output":
                print(message["body"]["output"], end="", flush=True)
            elif message.get("event") == "terminated" and key == "event" and value != "terminated":
                raise RuntimeError(f"Bazel terminated before {value}")
            else:
                self.pending.append(message)

    def request(self, command, **arguments):
        self.sequence += 1
        data = json.dumps(dict(type="request", seq=self.sequence, command=command,
                               arguments=arguments)).encode()
        self.process.stdin.write(b"Content-Length: %d\r\n\r\n" % len(data) + data)
        self.process.stdin.flush()
        msg = self.wait("request_seq", self.sequence, 5 if command == "disconnect" else 90)
        assert msg["success"], msg
        return msg.get("body", {})


def exercise(args, workspace, target, file, line, expression):
    source = workspace / file
    flags = ["--lockfile_mode=error"] if args.workspace else ["--lockfile_mode=off"]
    if args.platforms:
        flags.append(f"--override_repository=platforms={args.platforms.resolve(strict=True)}")
    if args.offline:
        flags.append("--repository_disable_download")
    with subprocess.Popen([args.pesto, "dap"], cwd=workspace,
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE) as process:
        client = Client(process)
        try:
            client.request("initialize", adapterID="starlark", pathFormat="path")
            if args.attach_port:
                client.request("attach", port=args.attach_port, connectTimeoutMs=60000)
            else:
                client.request("launch", cwd=str(workspace), bazelPath=args.bazel,
                               startupArgs=[] if args.workspace else ["--batch", "--ignore_all_rc_files"],
                               target=target, nobuild=True, bazelArgs=flags, connectTimeoutMs=60000)
            client.wait("event", "initialized")
            result = client.request("setBreakpoints", source={"path": str(source)},
                                    breakpoints=[{"line": line, "condition": "True"}])
            bp = result["breakpoints"][0]
            print("Requested breakpoint", bp, flush=True)
            client.request("configurationDone")
            stopped = client.wait("event", "stopped")["body"]
            assert stopped["reason"] == "breakpoint", stopped
            thread = stopped["threadId"]
            trace = client.request("stackTrace", threadId=thread, levels=0)
            frame = trace["stackFrames"][0]
            print("Stopped", frame, flush=True)
            assert Path(frame["source"]["path"]).resolve() == source.resolve()
            assert frame["line"] == line, frame
            assert not bp["verified"], bp
            confirmed = client.wait("event", "breakpoint", 3)["body"]["breakpoint"]
            assert confirmed["id"] == bp["id"] and confirmed["verified"], confirmed
            scopes = client.request("scopes", frameId=frame["id"])["scopes"]
            assert scopes
            values = client.request("variables", variablesReference=scopes[0]["variablesReference"])
            print("Scope", scopes[0]["name"], "variables", len(values["variables"]))
            arithmetic = client.request("evaluate", frameId=frame["id"], expression="1 + 1")
            assert arithmetic["result"] == "2", arithmetic
            result = client.request("evaluate", frameId=frame["id"], expression=expression)
            print("Evaluate", expression, result, flush=True)
            if result["variablesReference"]:
                children = client.request("variables", variablesReference=result["variablesReference"])
                assert children["variables"]
                print("Children", len(children["variables"]), flush=True)
            if not args.workspace:
                assert "probe" in result["result"]
            if not args.workspace or args.step:
                client.request("next", threadId=thread)
                step = client.wait("event", "stopped")["body"]
                assert step["reason"] == "step", step
                print("Stepped", step)
            result = client.request("continue", threadId=thread)
            assert result["allThreadsContinued"]
            if not args.attach_port:
                exit_status = client.wait("event", "exited")["body"]["exitCode"]
                assert exit_status == 0, exit_status
            client.wait("event", "terminated")
            print("Completed", target, flush=True)
        finally:
            try:
                client.request("disconnect")
                assert process.wait(timeout=5) == 0
            finally:
                if process.poll() is None:
                    process.kill()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("pesto", type=Path)
    parser.add_argument("--bazel", default="bazel")
    parser.add_argument("--offline", action="store_true")
    parser.add_argument("--platforms", type=Path, help="Local copy of @platforms for offline fixtures")
    parser.add_argument("--workspace", type=Path)
    parser.add_argument("--target")
    parser.add_argument("--attach-port", type=int, help="Use a separately started Bazel debug server")
    parser.add_argument("--step", action="store_true", help="Step once before resuming")
    parser.add_argument("--source")
    parser.add_argument("--line", type=int)
    parser.add_argument("--expression", default="ctx")
    args = parser.parse_args()
    if args.workspace and not (args.source and args.target and args.line):
        parser.error("--workspace requires --source, --target and --line")
    if args.attach_port and not args.workspace:
        parser.error("--attach-port requires --workspace")
    args.pesto = args.pesto.resolve(strict=True)
    if args.workspace:
        exercise(args, args.workspace.resolve(), args.target, args.source, args.line, args.expression)
        return
    with tempfile.TemporaryDirectory(prefix="pesto-dap-") as directory:
        root = Path(directory).resolve()
        (root / "MODULE.bazel").write_text('module(name = "pesto_debug")\nbazel_dep(name = "platforms", version = "1.1.0")\n')
        (root / "BUILD.bazel").write_text('load(":rule.bzl", "example")\nexample(name = "probe")\n')
        (root / "rule.bzl").write_text(
            'def _impl(ctx):\n'
            '    name = ctx.label.name\n'
            '    out = ctx.actions.declare_file(name + ".txt")\n'
            '    ctx.actions.write(out, name)\n'
            '    return [DefaultInfo(files = depset([out]))]\n'
            'example = rule(implementation = _impl)\n'
        )
        exercise(args, root, "//:probe", "rule.bzl", 3, "name")


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Regression checks for CI mirror selection and dependency fetching.

Run the workflow preparation script against a local fake mirror, without
installing Rust. Stub Cargo to check fallback after the probes have passed.
"""

import http.server
import os
import pathlib
import shutil
import subprocess
import sys
import tempfile
import threading
import tomllib

ROOT = pathlib.Path(__file__).resolve().parent.parent
PREPARE = ROOT / "contrib" / "prepare-rust-env.sh"

# Scenario name -> (GET config.json behaviour, HEAD/GET of download host ok?,
# expect mirror config written?)
SCENARIOS = {
    "healthy": ("ok", True, True),
    "head-200-get-503": ("503", True, False),
    "head-200-get-disconnect": ("disconnect", True, False),
    "head-200-get-garbage": ("garbage", True, False),
    "download-host-404": ("ok", False, False),
}


def make_handler(mode, dl_ok, port):
    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def _config_body(self):
            if mode == "garbage":
                return b"<html>not json</html>"
            return (
                '{"dl": "http://127.0.0.1:%d/api/v1/crates", "api": "x"}' % port
            ).encode()

        def do_HEAD(self):
            self._respond(head=True)

        def do_GET(self):
            self._respond(head=False)

        def _respond(self, head):
            self.server.probes.append(self.path)
            if self.path == "/config.json":
                if head:
                    return self._send(200, b"")
                if mode == "503":
                    return self._send(503, b"unavailable")
                if mode == "disconnect":
                    self.close_connection = True
                    return  # no response written: client sees an empty reply
                return self._send(200, self._config_body())
            if self.path.startswith("/api/v1/crates/serde/1.0.0/download"):
                return self._send(200 if dl_ok else 404, b"" if head else b"x")
            self._send(404, b"")

        def _send(self, code, body):
            self.send_response(code)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            if not self.command == "HEAD":
                self.wfile.write(body)

    return Handler


def run_scenario(name, mode, dl_ok, expect_mirror, tmp, use_mirrors=True):
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), None)
    server.probes = []
    port = server.server_address[1]
    server.RequestHandlerClass = make_handler(mode, dl_ok, port)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        work = tmp / name
        runner_temp = work / "runner"
        runner_temp.mkdir(parents=True)
        (work / "repo").mkdir()
        shutil.copy(ROOT / "rust-toolchain.toml", work / "repo" / "rust-toolchain.toml")
        env = {
            "PATH": os.environ["PATH"],
            "HOME": str(work),
            "RUNNER_TEMP": str(runner_temp),
            "GITHUB_ENV": str(work / "github_env"),
            "GITHUB_OUTPUT": str(work / "github_output"),
            "RUST_MIRROR": "" if use_mirrors else f"http://127.0.0.1:{port}",
            "CRATES_MIRROR": f"http://127.0.0.1:{port}/",
        }
        command = ["bash", str(PREPARE)]
        if use_mirrors:
            command.append("--use-mirrors")
        result = subprocess.run(
            command,
            cwd=work / "repo",
            env=env,
            capture_output=True,
            text=True,
            timeout=120,
        )
        errors = []
        if result.returncode != 0:
            errors.append(f"exit {result.returncode}")
        exports = dict(
            line.split("=", 1) for line in (work / "github_env").read_text().splitlines()
        )
        outputs = dict(
            line.split("=", 1) for line in (work / "github_output").read_text().splitlines()
        )
        pin = tomllib.loads((work / "repo" / "rust-toolchain.toml").read_text())["toolchain"]
        if outputs["channel"] != pin["channel"] or outputs["components"].split(",") != pin["components"]:
            errors.append("setup inputs do not match rust-toolchain.toml")
        home = pathlib.Path(outputs["home"])
        if home.parent != runner_temp or not home.is_dir() or "HOME" in exports:
            errors.append("setup HOME must be temporary and scoped to the action")
        if not use_mirrors and (
            server.probes or "RUSTUP_DIST_SERVER" in exports or "RUSTUP_UPDATE_ROOT" in exports
        ):
            errors.append("release preparation used inherited mirrors")
        cargo_cfg = pathlib.Path(exports["CARGO_HOME"]) / "config.toml"
        written = cargo_cfg.exists()
        if written != expect_mirror:
            errors.append(f"mirror config written={written}, expected {expect_mirror}")
        if written and f"127.0.0.1:{port}" not in cargo_cfg.read_text():
            errors.append("mirror config does not point at the mirror")
        status = "PASS" if not errors else "FAIL"
        print(f"{status} {name}")
        if errors:
            print("  " + "; ".join(errors))
            print("  stdout:\n" + result.stdout)
            print("  stderr:\n" + result.stderr)
        return not errors
    finally:
        server.shutdown()
        server.server_close()


def check_fetch(tmp, mirror, official, expected):
    """Exercise the real fetch script without contacting either registry."""
    work = tmp / f"fetch-{mirror}-{official}"
    work.mkdir()
    config = work / "config.toml"
    if mirror != "disabled":
        config.write_text('[source.crates-io]\nreplace-with = "forge-bot-mirror"\n')
    stubs = {
        "rustc": "echo 'host: test-host'",
        "cargo": """
[[ "$*" == 'fetch --locked --target test-host' ]] || exit 2
if [[ -f "$CARGO_HOME/config.toml" ]]; then
    echo mirror
    if [[ "$MIRROR" == stall ]]; then sleep 10; fi
    exit "$MIRROR"
fi
echo official
exit "$OFFICIAL"
""",
        # Exercise the real timeout with a shorter deadline.
        "timeout": '[[ "$1" == 60s ]] || exit 2; shift; exec "$REAL_TIMEOUT" 0.5s "$@"',
    }
    for name, body in stubs.items():
        path = work / name
        path.write_text("#!/usr/bin/env bash\n" + body + "\n")
        path.chmod(0o755)
    result = subprocess.run(
        ["bash", str(ROOT / "contrib" / "fetch-ci-crates.sh")],
        env={
            "PATH": f"{work}:{os.environ['PATH']}",
            "CARGO_HOME": str(work),
            "MIRROR": mirror,
            "OFFICIAL": official,
            "REAL_TIMEOUT": shutil.which("timeout"),
        },
        capture_output=True,
        text=True,
        timeout=5,
    )
    calls = [line for line in result.stdout.splitlines() if line in ("mirror", "official")]
    ok = (
        calls == expected
        and result.returncode == int(official)
        and config.exists() == (mirror == "0")
    )
    print("PASS" if ok else "FAIL", work.name)
    if not ok:
        print(result.stdout, result.stderr)
    return ok


def main():
    tmp = pathlib.Path(tempfile.mkdtemp(prefix="crates-mirror-test."))
    try:
        results = [
            run_scenario(name, *params, tmp)
            for name, params in SCENARIOS.items()
        ]
        results.append(
            run_scenario("release-inherited-mirrors", "ok", True, False, tmp, use_mirrors=False)
        )
        results.extend([
            check_fetch(tmp, "0", "0", ["mirror"]),
            check_fetch(tmp, "1", "0", ["mirror", "official"]),
            check_fetch(tmp, "stall", "0", ["mirror", "official"]),
            check_fetch(tmp, "1", "42", ["mirror", "official"]),
            check_fetch(tmp, "disabled", "0", ["official"]),
        ])
    finally:
        shutil.rmtree(tmp, ignore_errors=True)
    return 0 if all(results) else 1


if __name__ == "__main__":
    sys.exit(main())

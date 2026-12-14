"""Exercise register-webhook.sh with fj 0.7 and disposable local logins."""

import json
import os
import subprocess
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

SCRIPT = Path(__file__).resolve().with_name("register-webhook.sh")


class Listener(BaseHTTPRequestHandler):
    def do_GET(self):
        self.server.requests.append((self.path, self.headers.get("Authorization")))
        self.send_response(201 if self.path.startswith("/Team/") else 404)
        self.end_headers()

    do_POST = do_GET


class Registration(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.home = Path(temp.name)
        self.env = dict(HOME=temp.name, XDG_DATA_HOME=temp.name,
                        PATH=os.environ["PATH"], FORGEJO_WEBHOOK_SECRET="secret")
        self.keys = self.home / "forgejo-cli/keys.json"
        self.keys.parent.mkdir()
        self.server = HTTPServer(("127.0.0.1", 0), Listener)
        self.server.requests = []
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)
        threading.Thread(target=self.server.serve_forever, args=(0.02,), daemon=True).start()
        self.host = f"localhost:{self.server.server_port}/Team"

    def register(self, url, host, **login):
        self.keys.write_text(json.dumps({"hosts": {host: login}}))
        return subprocess.run([SCRIPT], cwd=self.home, capture_output=True, text=True,
                              env={**self.env, "FORGEJO_URL": url}, timeout=10)

    def test_missing_scheme(self):
        result = self.register(self.host, self.host, type="Application", token="test")
        self.assertEqual(result.returncode, 2)
        self.assertFalse(self.server.requests)

    def test_subpath_oauth(self):
        # Enable refresh so a regression would also issue a POST for expired logins.
        config = self.home / ".config/forgejo-cli"
        config.mkdir(parents=True)
        (config / "client_ids").write_text(f"{self.host} test-client\n")
        for year in (2000, 2099):
            result = self.register(f"http://{self.host}/", self.host, type="OAuth",
                                   token="test", refresh_token="refresh",
                                   expires_at=[year, 1, 0, 0, 0, 0, 0, 0, 0])
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("auth add-token", result.stderr)
            self.assertFalse(self.server.requests)

    def test_subpath_application(self):
        url = f"http://LocalHost:{self.server.server_port}/Team/"
        result = self.register(url, self.host, type="Application", token="test")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.server.requests, [("/Team/api/v1/user/hooks", "token test")])

    def test_default_ports(self):
        # Verify curl's destination without connecting to ports 80 or 443.
        curl = self.home / "curl"
        curl.write_text('#!/bin/bash\necho "${!#}" > destination\necho 201\n')
        curl.chmod(0o700)
        self.env["PATH"] = f"{self.home}:{self.env['PATH']}"
        for scheme, port in (("https", 443), ("http", 80)):
            result = self.register(f"{scheme}://LocalHost:{port}/Team/", "localhost/Team",
                                   type="Application", token="test")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual((self.home / "destination").read_text().strip(),
                             f"{scheme}://localhost/Team/api/v1/user/hooks")


if __name__ == "__main__":
    unittest.main()

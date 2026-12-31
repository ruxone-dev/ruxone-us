"""registries.sh with a server that answers like COPR and the Build Service."""

import http.server
import os
import pathlib
import subprocess
import threading
import unittest

SCRIPT = pathlib.Path(__file__).resolve().parents[1] / "registries.sh"
SOURCE = "/public/source/home:vectorwpl:ruxone/ruxone-us"
OK = '<status code="ok"/>'


def state(code, error=""):
    return 200, f'<directory name="ruxone-us">\n  <serviceinfo code="{code}">{error}</serviceinfo>\n</directory>'


def files(version):
    name = f"_service:extract_file:ruxone-us_{version}-1.dsc"
    return 200, f'<directory>\n  <serviceinfo code="succeeded"/>\n  <entry name="{name}"/>\n</directory>'


class Registries(unittest.TestCase):
    def setUp(self):
        self.answers = {}
        self.calls = []
        test = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def answer(self):
                body = self.rfile.read(int(self.headers.get("Content-Length") or 0)).decode()
                test.calls.append((self.command, self.path, self.headers.get("Authorization"), body))
                waiting = test.answers.get(self.path, [(404, "nothing here")])
                status, text = waiting.pop(0) if len(waiting) > 1 else waiting[0]
                self.send_response(status)
                self.end_headers()
                self.wfile.write(text.encode())

            do_GET = do_POST = answer

            def log_message(self, *args):
                pass

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.address = f"http://127.0.0.1:{self.server.server_port}"
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)

    def run_script(self, *args, **secrets):
        env = {k: v for k, v in os.environ.items() if k not in ("COPR_WEBHOOK", "OBS_TOKEN", "GITHUB_STEP_SUMMARY")}
        env |= {"no_proxy": "127.0.0.1", "RUXONE_TEST_API": self.address, "RUXONE_TEST_PAUSE": "0.1", "RUXONE_TEST_PATIENCE": "2", **secrets}
        result = subprocess.run([SCRIPT, *args], env=env, capture_output=True, text=True, check=False)
        self.assertNotIn("secret", (result.stdout + result.stderr).replace("The secret ", ""))
        return result.returncode, result.stdout

    def copr(self, *answer):
        self.answers["/webhooks/custom/7/secret/ruxone-us/"] = [answer]
        return self.run_script("copr", "ruxone-us", "1.2.3", COPR_WEBHOOK=f"{self.address}/webhooks/custom/7/secret/")

    def obs(self, *states, trigger=(200, OK), expanded=()):
        self.answers["/trigger/runservice"] = [trigger]
        self.answers[SOURCE] = list(states)
        self.answers[f"{SOURCE}?expand=1"] = list(expanded) or [files("1.2.3")]
        return self.run_script("obs", "ruxone-us", "1.2.3", OBS_TOKEN="secret")

    def test_copr(self):
        code, out = self.copr(200, "4711\n")
        self.assertEqual(code, 0)
        self.assertIn("coprs/build/4711", out)
        self.assertEqual(self.calls, [("POST", "/webhooks/custom/7/secret/ruxone-us/", None, "1.2.3")])

    def test_copr_name_of_a_kernel_driver(self):
        self.answers["/hook/ruxone-c-dkms/"] = [(200, "4711\n")]
        code, _ = self.run_script("copr", "ruxone-c", "1.2.3", COPR_WEBHOOK=f"{self.address}/hook/")
        self.assertEqual(code, 0)

    def test_copr_refuses(self):
        for status, body, text in [
            (403, "BAD_UUID\n", "not accept the address"),
            (404, "PACKAGE_NOT_FOUND\n", "does not know"),
            (500, "BUILD_REQUEST_ERROR\n", "answered 500 (BUILD_REQUEST_ERROR"),
            (200, "<html>", "answered 200"),
        ]:
            code, out = self.copr(status, body)
            self.assertEqual(code, 1)
            self.assertIn("::error title=Fedora COPR::", out)
            self.assertIn(text, out)
            self.assertIn("release is not affected", out)

    def test_obs(self):
        code, out = self.obs(state("running"), state("succeeded"))
        self.assertEqual(code, 0)
        self.assertIn("is there and will be built", out)
        self.assertEqual(self.calls[0], ("POST", "/trigger/runservice", "Token secret", ""))
        # The token goes to the trigger only.
        self.assertEqual({call[2] for call in self.calls[1:]}, {None})

    def test_obs_waits_for_the_new_version(self):
        code, _ = self.obs(state("succeeded"), expanded=[files("1.2.2"), files("1.2.3")])
        self.assertEqual(code, 0)
        code, out = self.obs(state("succeeded"), expanded=[files("1.2.2")])
        self.assertEqual(code, 1)
        self.assertIn("still has no ruxone-us 1.2.3", out)

    def test_obs_refuses(self):
        for status, text in [(403, "not accept the token"), (404, "cannot fetch releases"), (500, "answered 500")]:
            code, out = self.obs(state("succeeded"), trigger=(status, "why"))
            self.assertEqual(code, 1)
            self.assertIn(text, out)
            self.assertEqual(len(self.calls), 1)
            self.calls.clear()

    def test_obs_cannot_fetch(self):
        code, out = self.obs(state("failed", "\n<error>service error: 404 Not Found</error>\n"))
        self.assertEqual(code, 1)
        self.assertIn("could not fetch the files: service error: 404 Not Found", out)

    def test_obs_that_does_not_show_its_files(self):
        code, out = self.obs((500, ""))
        self.assertEqual(code, 0)
        self.assertIn("::warning", out)

    def test_not_set_up(self):
        for registry in ("copr", "obs"):
            code, out = self.run_script(registry, "ruxone-us", "1.2.3")
            self.assertEqual(code, 0)
            self.assertIn("::notice", out)
            self.assertIn("is missing", out)
        self.assertEqual(self.calls, [])

    def test_wrong_input_is_not_sent(self):
        for args, secrets in [
            (("obs", "ruxone-us", "1.2.3"), {"OBS_TOKEN": 'x"\nurl = "file:///etc/passwd'}),
            (("copr", "ruxone-us", "1.2.3"), {"COPR_WEBHOOK": "4711"}),
            (("copr", "ruxone-us", "v1.2.3"), {"COPR_WEBHOOK": f"{self.address}/"}),
            (("aur", "ruxone-us", "1.2.3"), {}),
        ]:
            self.assertNotEqual(self.run_script(*args, **secrets)[0], 0)
        self.assertEqual(self.calls, [])


if __name__ == "__main__":
    unittest.main()

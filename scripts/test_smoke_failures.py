"""Negative smoke scenarios must reject an unrelated check failure."""

import contextlib
import io
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.dont_write_bytecode = True


class SmokeFailures(unittest.TestCase):
    def driver(self, name):
        return runpy.run_path(str(Path(__file__).with_name(f"smoke-{name}.py")))

    def setUp(self):
        scratch = tempfile.TemporaryDirectory(dir=Path(__file__).resolve().parent.parent)
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        self.enterContext(contextlib.redirect_stdout(io.StringIO()))

    def test_docs(self):
        driver = self.driver("parallel-direct")
        command = 'failing command: cargo test --doc # sweep "docs"'
        verdict = "FAILED src/lib.rs - add (line 3) deliberate docs failure"
        for output, wanted in [
            ("configuration error", 1),
            (command + "\nFAILED other", 1),
            (command + "\nFAILED src/lib.rs - add (line 3) build failed", 1),
            (command.replace("docs", "sequential") + "\n" + verdict, 1),
            (command + "\n" + verdict, 0),
        ]:
            with self.subTest(output=output):
                runs = [
                    subprocess.CompletedProcess([], 0),
                    subprocess.CompletedProcess([], 0),
                    subprocess.CompletedProcess([], 1, output, ""),
                ]
                # The driver bound the name when it was loaded, so replace it there.
                main = driver["main"]
                stub = {"setup": lambda *_: ("stub", self.root)}
                with patch.dict(main.__globals__, stub), patch("subprocess.run", side_effect=runs):
                    self.assertEqual(main(), wanted)

    def test_nextest(self):
        red = self.driver("nextest-lane")["expect_red"]
        verdict = "FAIL nx: nsmoke [lib nsmoke]::red::goes_red (1ms): failure"
        message = "deliberate failure for the smoke"
        for output, attempts, wanted in [
            ("build failed", b"", 1),
            (verdict.replace("nx:", "lt:") + message, b"x", 1),
            (verdict + message, b"xxx", 1),
            (verdict + message, b"x", 0),
        ]:
            def stub(*args, **kwargs):
                (self.root / "attempts").write_bytes(attempts)
                return subprocess.CompletedProcess([], 1, output, "")

            with patch.dict(red.__globals__, BROKKR="stub", SMOKE=self.root), patch(
                "subprocess.run", side_effect=stub
            ):
                self.assertEqual(red(), wanted)


if __name__ == "__main__":
    unittest.main()

import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


BENCH = Path(__file__).resolve().parents[1] / "tools" / "nexa-bench"


class BenchmarkTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.source = self.root / "my program.ts"
        self.source.write_text("function main(): number { return 0; }", encoding="utf-8")
        self.compiler = self.root / "fake compiler"
        self.compiler.write_text(
            "#!/usr/bin/env python3\n"
            "import os, pathlib, sys\n"
            "if os.environ.get('BUILD_FAIL'): sys.exit(2)\n"
            "out = pathlib.Path(sys.argv[sys.argv.index('-o') + 1])\n"
            "out.write_text('#!/bin/sh\\nexit ' + os.environ.get('PROGRAM_EXIT', '0') + '\\n')\n"
            "out.chmod(0o755)\n",
            encoding="utf-8",
        )
        self.compiler.chmod(0o755)

    def invoke(self, *args, **env):
        return subprocess.run(
            [sys.executable, str(BENCH), str(self.source), "--compiler", str(self.compiler), *args],
            cwd=self.root, env={**os.environ, **env}, capture_output=True, text=True,
        )

    def test_report_and_runs(self):
        result = self.invoke("--runs", "3")
        self.assertEqual(result.returncode, 0, result.stderr)
        report = (self.root / "benchmark_my program.txt").read_text(encoding="utf-8")
        self.assertIn("Run 3:", report)
        self.assertIn("Median:", report)
        self.assertIn("compilation excluded", report)

    def test_failed_program_is_recorded(self):
        result = self.invoke("--runs", "1", "--output", "custom.txt", PROGRAM_EXIT="7")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("exit 7", (self.root / "custom.txt").read_text(encoding="utf-8"))

    def test_failed_build_does_not_write_report(self):
        result = self.invoke("--runs", "1", BUILD_FAIL="1")
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse((self.root / "benchmark_my program.txt").exists())

    def test_invalid_run_count(self):
        self.assertNotEqual(self.invoke("--runs", "0").returncode, 0)


if __name__ == "__main__":
    unittest.main()

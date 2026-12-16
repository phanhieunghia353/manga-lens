"""Tests for QA app process identity guards in app.ps1 and harness.mjs."""
import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def strip_ps_comments(text: str) -> str:
    return '\n'.join(line.split('#', 1)[0] for line in text.splitlines())


class QaProcessIdentityTests(unittest.TestCase):
    def setUp(self):
        app_raw = (ROOT / 'tests/qa/app.ps1').read_text(encoding='utf-8-sig')
        self.app_code = strip_ps_comments(app_raw)
        self.harness = (ROOT / 'tests/qa/harness.mjs').read_text(encoding='utf-8')

    def test_start_stops_its_own_process_before_throwing(self):
        start = self.app_code[self.app_code.index("'start' {"):self.app_code.index("'pick' {")]
        match = re.search(r'if\s*\(-not\s*\(Window\)\)\s*\{(?P<body>[\s\S]*?)\bthrow\b', start)
        self.assertIsNotNone(match, 'start must handle missing window with throw')
        body = match.group('body')
        self.assertRegex(
            body,
            r'(?:Stop-Process\b[^\n;]*-Id\s+\$process\.Id\b|\$process\.Kill\(\))',
            'start must stop its own started process by id before throwing',
        )
        self.assertNotRegex(start, r'Stop-Process\b[^\n;]*-Name\b', 'start must never stop a process by name')

    def test_start_prints_process_start_time_with_pid(self):
        start = self.app_code[self.app_code.index("'start' {"):self.app_code.index("'pick' {")]
        self.assertRegex(
            start,
            r'\$process\.StartTime\.ToFileTimeUtc\(\)',
            'start must read $process.StartTime.ToFileTimeUtc()',
        )
        self.assertRegex(
            start,
            r'"started pid \$[^"\r\n]+ at \$[^"\r\n]+"',
            'start must print "started pid <N> at <T>"',
        )

    def test_window_requires_matching_start_time(self):
        window = self.app_code[self.app_code.index('function Window'):self.app_code.index('function Shown')]
        self.assertRegex(
            window,
            r'if\s*\([^\n]*-not\s+\$env:MANGA_LENS_QA_START\b[^\n]*\)\s*\{\s*throw\b',
            'Window must throw when MANGA_LENS_QA_START is not set',
        )
        self.assertRegex(
            window,
            r'Get-Process\b[^\n]*-Id\b',
            'Window must look up the live process by PID',
        )
        self.assertRegex(
            window,
            r'StartTime\.ToFileTimeUtc\(\)',
            'Window must check StartTime.ToFileTimeUtc() on the live process',
        )
        self.assertIn(
            '$env:MANGA_LENS_QA_START',
            window,
            'Window must compare against $env:MANGA_LENS_QA_START',
        )

    def test_harness_tracks_pid_and_start_time(self):
        app_run_start = self.harness.index('const appRun')
        app_run = self.harness[app_run_start:self.harness.index('};', app_run_start) + 2]
        exec_pos = app_run.index('execFileSync(')
        before_exec = app_run[:exec_pos]
        after_exec = app_run[exec_pos:]

        self.assertRegex(
            before_exec,
            r'delete\s+process\.env\.MANGA_LENS_QA_PID\b',
            'harness must delete MANGA_LENS_QA_PID before start',
        )
        self.assertRegex(
            before_exec,
            r'delete\s+process\.env\.MANGA_LENS_QA_START\b',
            'harness must delete MANGA_LENS_QA_START before start',
        )
        self.assertRegex(
            after_exec,
            r'started pid \(\\d\+\) at \(\\d\+\)',
            'harness must require "started pid <N> at <T>" from start',
        )
        self.assertRegex(
            after_exec,
            r'process\.env\.MANGA_LENS_QA_PID\s*=',
            'harness must set MANGA_LENS_QA_PID after start',
        )
        self.assertRegex(
            after_exec,
            r'process\.env\.MANGA_LENS_QA_START\s*=',
            'harness must set MANGA_LENS_QA_START after start',
        )
        self.assertRegex(
            after_exec,
            r'throw\s+new\s+Error\(',
            'harness must throw when start output lacks pid and time',
        )


if __name__ == '__main__':
    unittest.main()

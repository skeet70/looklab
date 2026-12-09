# SPDX-License-Identifier: AGPL-3.0-or-later
"""Checks the native CI public failure diagnostic boundary."""

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import ci_failures  # noqa: E402


class CiFailures(unittest.TestCase):
    def test_failed_tests_and_targets_without_panic_content(self):
        lines = [
            'test body_draft::tests::x100vi_derives_the_manual_domains ... FAILED\n',
            'test ok::works ... ok\n',
            'test body_draft::tests::x100vi_derives_the_manual_domains ... FAILED\n',
            'test crates/foo/src/lib.rs - Foo::method (line 14) ... FAILED\n',
            'thread panicked at /tmp/private: token=SECRET\n',
            '::error::injected workflow command\n',
            'error: test failed, to rerun pass `-p looklab-server --lib`\n',
            'error: doctest failed, to rerun pass `-p looklab-schema --doc`\n',
            'error: test failed, to rerun pass `-p looklab-server --test server`\n',
        ]
        self.assertEqual(
            ci_failures.annotation(lines),
            '::error title=Native test failures::'
            'test: body_draft::tests::x100vi_derives_the_manual_domains%0A'
            'test: crates/foo/src/lib.rs - Foo::method (line 14)%0A'
            'rerun: -p looklab-server --lib%0A'
            'rerun: -p looklab-schema --doc%0A'
            'rerun: -p looklab-server --test server',
        )

    def test_compile_failure_is_only_code_and_target(self):
        self.assertEqual(
            list(ci_failures.failure_lines([
                'error[E0599]: no method named `PRIVATE`\n',
                'error: could not compile `looklab-web` (lib) due to 1 previous error\n',
            ])),
            ['compiler error: E0599', 'compile target: looklab-web'],
        )

    def test_unknown_output_remains_diagnostic_not_public_log(self):
        result = ci_failures.annotation(['SECRET private source bytes\n'])
        self.assertNotIn('SECRET', result)
        self.assertIn('without a recognized test name', result)


if __name__ == '__main__':
    unittest.main()

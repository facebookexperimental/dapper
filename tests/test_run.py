# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

import json
import os
import unittest
from pathlib import Path

from . import run


class RunTest(unittest.TestCase):
    def test_all_e2e_sources_are_registered(self) -> None:
        raw_sources = os.environ.get("DAPPER_TEST_E2E_SOURCES")
        sources = (
            [Path(entry) for entry in json.loads(raw_sources)]
            if raw_sources is not None
            else None
        )
        run.validate_test_specs(sources)
        self.assertEqual(len(run.TEST_SPECS), len(set(run.TEST_SPECS)))

    def test_validate_test_specs_reports_missing_and_unknown(self) -> None:
        registered_paths = [Path(f"{name}.rs") for name in run.TEST_NAMES]
        with self.assertRaisesRegex(
            RuntimeError, "missing from TEST_SPECS: unregistered_suite"
        ):
            run.validate_test_specs([*registered_paths, Path("unregistered_suite.rs")])

        dropped = run.TEST_NAMES[0]
        with self.assertRaisesRegex(RuntimeError, f"no source file.*{dropped}"):
            run.validate_test_specs(registered_paths[1:])

    def test_require_profile_accepts_all_profiles(self) -> None:
        options = run._parse_options(
            ["--require-profile", "none", "--require-profile", "fake"]
        )
        self.assertEqual(
            options.required_profiles,
            frozenset({run.AdapterProfile.NONE, run.AdapterProfile.FAKE}),
        )

        mismatched = run._parse_options(
            ["--adapter", "none", "--require-profile", "fake"]
        )
        selected = run._selected_tests(mismatched)
        with self.assertRaisesRegex(
            RuntimeError, "no selected tests use required profile"
        ):
            run._resolve_profiles(mismatched, selected)

"""Check the publication boundary offline, with the actual local CLI source."""

import copy
from pathlib import Path
import re
import runpy
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
gate = runpy.run_path(str(ROOT / "scripts/check-chat-release.py"))
distributed = gate["distributed"]
verify = gate["verify"]


class ChatGate(unittest.TestCase):
    def setUp(self):
        rows = [
            {"draft": draft, "published_at": f"2026-01-0{i}", "id": i,
             "prerelease": preview, "tag_name": f"v0.1.{i}"}
            for i, draft, preview in [(2, False, False), (4, True, True),
                                      (1, False, False), (3, False, True)]
        ]
        with patch.dict(distributed.__globals__, {"api": lambda path:
                        rows if path.startswith("releases") else {"sha": "a" * 40}}):
            self.contract = {"cli": gate["candidate"](ROOT, "v1.2.3"), "chat": distributed()}
        self.record = {"contract": copy.deepcopy(self.contract),
                       "passed": dict.fromkeys(["migration", "daemon", "engine",
                                                "onboarding", "continuity"], True),
                       "evidence": "https://github.com/OpenCoven/chat/issues/937"}

    def test_matching_channels(self):
        self.assertEqual(self.contract["chat"]["stable"]["releaseId"], 2)
        self.assertEqual(self.contract["chat"]["preview"]["releaseId"], 3)
        verify(self.contract, self.record)

    def test_drift(self):
        for section, values in self.contract.items():
            for key in values:
                with self.subTest(section=section, key=key):
                    record = copy.deepcopy(self.record)
                    del record["contract"][section][key]
                    with self.assertRaises(ValueError):
                        verify(self.contract, record)

    def test_missing_evidence(self):
        for key in self.record["passed"]:
            record = copy.deepcopy(self.record)
            record["passed"][key] = "false"
            with self.assertRaises(ValueError):
                verify(self.contract, record)
        self.record["evidence"] = ""
        with self.assertRaises(ValueError):
            verify(self.contract, self.record)

    def test_publication_jobs(self):
        for workflow, job in [("npm", "verify"), ("npm", "npm-publish"),
                              ("github", "verify-release")]:
            body = (ROOT / f".github/workflows/release-{workflow}.yml").read_text()
            steps = body.split(f"\n  {job}:\n")[1]
            steps = re.split(r"\n  [a-z-]+:\n", steps)[0]
            line, = [s for s in steps.splitlines() if "run: python3 scripts/check-chat-release.py" in s]
            self.assertNotIn("--describe", line)
            if workflow == "github":
                self.assertIn("--source github-release-protocol-source", line)


if __name__ == "__main__":
    unittest.main()

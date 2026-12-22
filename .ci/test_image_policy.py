from pathlib import Path
import unittest
from unittest.mock import patch

from image_policy import plan, release_tags, snapshot


def release(tag, pre=False, draft=False):
    return dict(tag_name=tag, prerelease=pre, draft=draft)


class ImagePolicy(unittest.TestCase):
    def test_matrix(self):
        for tag, history, latest, expected in [
            ("v0.2.0", [], "v0.2.0", "0.2.0 0.2 latest"),
            ("v1.2.3", [], "v1.2.3", "1.2.3 1.2 1 latest"),
            ("1.2.3", [], "v1.2.2", "1.2.3 1.2 1"),
            ("v1.1.1", ["v1.2.0"], "v1.1.1", "1.1.1 1.1"),
            ("v1.1.1", ["1.1.10"], "1.1.10", "1.1.1"),
            ("v1.10.1", ["1.9.9", "v2.0.0"], "v2.0.0", "1.10.1 1.10 1"),
            ("v1.2.0-rc.1", [], None, "1.2.0-rc.1"),
            ("nightly", [], None, "nightly"),
            ("latest", [], None, "release-latest"),
            ("v1.2.3+ci.7", [], None, "1.2.3_ci.7 1.2 1"),
        ]:
            with self.subTest(tag=tag):
                items = [release(t) for t in history + [tag, "v9.0.0-beta"]]
                items += [release("v8.0.0", pre=True), release("v9.0.0", draft=True)]
                tags = release_tags(release(tag), items, latest, "abcdef0")
                self.assertCountEqual(tags, [*expected.split(), "sha-abcdef0"])
        self.assertEqual(release_tags(release("v2.0.0", True), [], "v2.0.0", "abcdef0"),
                         ["2.0.0", "sha-abcdef0"])
        with self.assertRaises(ValueError):
            release_tags(release("v1.0.0", draft=True), [], None, "abcdef0")

    def test_snapshots(self):
        self.assertEqual(snapshot("main", "abcdef0"), ["edge", "main", "sha-abcdef0"])
        self.assertEqual(snapshot("release/x", "abcdef0"), ["release-x", "sha-abcdef0"])
        for branch in ["latest", "1.3", "1", "edge", "sha-abcdef0"]:
            self.assertTrue(snapshot(branch, "abcdef0")[0].startswith("branch-"))

    @patch("image_policy.api")
    def test_later_pages_block_rollback(self, api):
        item = release("v1.0.0")
        api.side_effect = [item, [[item], [release("v1.0.1")]], item]
        self.assertEqual(plan("v1.0.0", "abcdef0"), ["1.0.0", "sha-abcdef0"])

    @patch.dict("os.environ", GITHUB_REF_NAME="main", GITHUB_REPOSITORY="org/app", SOURCE_SHA="a" * 40)
    @patch("image_policy.api", return_value={"tag_name": "v1.0.0"})
    @patch("image_policy.subprocess.check_output")
    def test_main_tip_only(self, output, api):
        output.return_value = "a" * 40 + "\n"
        self.assertEqual(plan("", "aaaaaaa"), ["edge", "main", "sha-aaaaaaa"])
        output.return_value = "b" * 40
        self.assertEqual(plan("", "aaaaaaa"), ["sha-aaaaaaa"])

    def test_workflow_contract(self):
        workflows = Path(__file__).resolve().parents[1] / ".github/workflows"
        workflow = next(workflows.glob("docker*.yml")).read_text()
        events = workflow.split("permissions:", 1)[0]
        self.assertIn("types: [published]", events)
        self.assertNotIn("tags:", events)
        self.assertIn("ref: ${{ needs.prepare.outputs.sha }}", workflow)
        self.assertIn("python3 .ci/image_policy.py tags", workflow)
        self.assertNotIn(":latest", workflow)
        release = (workflows / "release.yml").read_text()
        self.assertIn("gh workflow run " + next(workflows.glob("docker*.yml")).name, release)


if __name__ == "__main__":
    unittest.main()

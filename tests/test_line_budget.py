"""Line limits apply to production code, including first-party desktop assets."""

from contextlib import redirect_stdout
from io import StringIO
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase
from unittest.mock import patch

import check_line_budget as budget


class LineBudget(TestCase):
    def test_exact_production_limit_passes_and_one_additional_line_fails(self):
        with TemporaryDirectory() as directory, patch.object(budget, "ROOT", Path(directory)):
            cases = {
                "zxs-server": (4_300, "src/main.rs"),
                "zxs-client": (10_550, "apps/cli/main.js"),
            }
            for project, (limit, relative) in cases.items():
                source = budget.ROOT / project / relative
                source.parent.mkdir(parents=True)
                count = limit - budget.LOCAL_VENDOR_FIX_LINES.get(project, 0)
                # Leave the per-file limit unexercised here: isolate the project budget.
                for index, start in enumerate(range(0, count, 300)):
                    part = source if not index else source.with_stem(f"part{index}")
                    part.write_text("run();\n" * min(300, count - start) + "// comment\n\n", encoding="utf-8")
            with redirect_stdout(StringIO()):
                self.assertTrue(budget.check())
            for project, (_, relative) in cases.items():
                with self.subTest(project=project):
                    source = budget.ROOT / project / relative
                    original = source.read_text(encoding="utf-8")
                    source.write_text(original + "extra();\n", encoding="utf-8")
                    with redirect_stdout(StringIO()):
                        self.assertFalse(budget.check())
                    source.write_text(original, encoding="utf-8")

    def test_single_file_limit_is_enforced_below_project_budget(self):
        with TemporaryDirectory() as directory, patch.object(budget, "ROOT", Path(directory)):
            for relative in ("zxs-server/src/server.rs", "zxs-client/crates/lib.rs", "zxs-client/apps/ui.js"):
                with self.subTest(relative=relative):
                    source = budget.ROOT / relative
                    source.parent.mkdir(parents=True, exist_ok=True)
                    contents = "run();\n" * 350 + "// comment\n\n"
                    if source.suffix == ".rs":
                        contents += "#[cfg(test)]\nmod tests {\n    fn check() {}\n}\n"
                    source.write_text(contents, encoding="utf-8")
                    with redirect_stdout(StringIO()):
                        self.assertTrue(budget.check())
                    source.write_text(contents + "extra();\n", encoding="utf-8")
                    with redirect_stdout(StringIO()) as log:
                        self.assertFalse(budget.check())
                    self.assertIn(f"{relative}: 351 / 350", log.getvalue())
                    source.unlink()

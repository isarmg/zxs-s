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
                "zxs-server": (5_000, "src/main.rs"),
                "zxs-client": (10_300, "apps/cli/main.js"),
            }
            for project, (limit, relative) in cases.items():
                source = budget.ROOT / project / relative
                source.parent.mkdir(parents=True)
                count = limit - budget.LOCAL_VENDOR_FIX_LINES.get(project, 0)
                source.write_text("run();\n" * count + "// comment\n\n", encoding="utf-8")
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

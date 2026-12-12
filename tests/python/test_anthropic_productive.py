import importlib.util
import io
import json
from pathlib import Path
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from types import SimpleNamespace
from unittest.mock import Mock, patch

SCRIPTS = Path(__file__).resolve().parents[2] / "scripts"
sys.path.insert(0, str(SCRIPTS))
spec = importlib.util.spec_from_file_location("anthropic_productive", SCRIPTS / "anthropic-productive.py")
adapter = importlib.util.module_from_spec(spec)
spec.loader.exec_module(adapter)


class AnthropicProductiveSettingsTests(unittest.TestCase):
    def settings(self):
        return {"version": 1, "host": "codinghome", "agent": "claude-print",
                "prefix": "sg-claude-anthropic-", "max_workers": 2,
                "lane_label": "subgov-anthropic-productive", "demand": {}}

    def run_demand(self, settings, backend):
        with tempfile.TemporaryDirectory() as root:
            path = Path(root) / "settings.json"
            path.write_text(json.dumps(settings))
            fake_spec = SimpleNamespace(loader=SimpleNamespace(exec_module=Mock()))
            with patch.object(sys, "argv", ["anthropic-productive.py", "--settings", str(path), "demand"]), \
                 patch.object(adapter.importlib.util, "spec_from_file_location", return_value=fake_spec) as load, \
                 patch.object(adapter.importlib.util, "module_from_spec", return_value=backend), \
                 redirect_stdout(io.StringIO()) as output:
                adapter.main()
            return load.call_count, output.getvalue()

    def test_worker_ceiling_accepts_one_two_and_six(self):
        for ceiling in (1, 2, 6):
            with self.subTest(max_workers=ceiling):
                settings = self.settings()
                settings["max_workers"] = ceiling
                backend = SimpleNamespace(demand=Mock(return_value={"workers": ceiling}))
                loads, output = self.run_demand(settings, backend)
                self.assertEqual(loads, 1)
                backend.demand.assert_called_once_with(settings)
                self.assertEqual(json.loads(output), {"workers": ceiling})

    def test_worker_ceiling_rejects_out_of_range_missing_and_non_integer(self):
        for ceiling in (0, 7, True, 2.0, "2", None, "missing"):
            with self.subTest(max_workers=ceiling):
                settings = self.settings()
                if ceiling == "missing":
                    del settings["max_workers"]
                else:
                    settings["max_workers"] = ceiling
                with self.assertRaisesRegex(ValueError, "unexpected Anthropic ownership"):
                    self.run_demand(settings, SimpleNamespace(demand=Mock()))


if __name__ == "__main__":
    unittest.main()

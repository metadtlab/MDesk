"""Prevent shipping MDesk installers without the privacy-mode component."""
import importlib.util
from pathlib import Path
import tempfile
import unittest


spec = importlib.util.spec_from_file_location(
    "portable_generate", Path(__file__).resolve().parents[1] / "libs/portable/generate.py"
)
generate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(generate)


class PrivacyPackageTests(unittest.TestCase):
    def test_mdesk_bundle_requires_nonempty_component_and_license(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            dll = root / "WindowInjection.dll"
            license_file = root / "data/licenses/privacy-window-MIT.txt"
            for contents in (None, b""):
                if contents is not None:
                    dll.write_bytes(contents)
                with self.assertRaisesRegex(ValueError, "WindowInjection.dll"):
                    generate.validate_mdesk_components(directory, "MDesk.exe")
            dll.write_bytes(b"component")
            with self.assertRaisesRegex(ValueError, "privacy-window-MIT.txt"):
                generate.validate_mdesk_components(directory, "MDesk.exe")
            license_file.parent.mkdir(parents=True)
            license_file.write_text("MIT license", encoding="utf-8")
            generate.validate_mdesk_components(directory, "MDesk.exe")

    def test_other_products_are_not_given_mdesk_requirements(self):
        with tempfile.TemporaryDirectory() as directory:
            generate.validate_mdesk_components(directory, "rustdesk.exe")


if __name__ == "__main__":
    unittest.main()

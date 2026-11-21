import contextlib
import io
import os
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from upgrade_version import sync_local_lock_versions, update_version


class VersionUpgradeTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory(prefix='mdesk-version-test-')
        self.previous_cwd = Path.cwd()
        os.chdir(self.directory.name)

    def tearDown(self):
        os.chdir(self.previous_cwd)
        self.directory.cleanup()

    def write(self, name, content):
        path = Path(name)
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(content.encode('utf-8'))

    def test_release_bump_updates_main_and_consumers_without_external_upgrades(self):
        self.write('src/version.rs', 'pub const VERSION: &str = "1.7.0";\n')
        self.write('Cargo.toml', '[package]\nname = "MDesk"\nversion = "1.7.0"\n')
        self.write('libs/portable/Cargo.toml',
                   '[package]\nname = "rustdesk-portable-packer"\nversion = "1.7.0"\n')
        self.write('flutter/pubspec.yaml', 'version: 1.7.0+1\n')
        mdesk = '[[package]]\r\nname = "MDesk"\r\nversion = "1.7.0"\r\n'
        portable = ('[[package]]\r\nname = "rustdesk-portable-packer"\r\n'
                    'version = "1.7.0"\r\n')
        external = ('[[package]]\r\nname = "dependency"\r\nversion = "1.7.0"\r\n'
                    'source = "registry+https://example.invalid/index"\r\n'
                    'checksum = "unchanged"\r\n')
        self.write('Cargo.lock', 'version = 3\r\n' + mdesk + portable + external)
        self.write('MDeskMini/Cargo.lock', 'version = 4\r\n' + mdesk + external)
        self.write('RustCLI/Cargo.lock', 'version = 4\r\n' + mdesk + external)
        self.write('libs/portable/Cargo.lock', 'version = 3\r\n' + portable + external)

        with contextlib.redirect_stdout(io.StringIO()):
            self.assertTrue(update_version('1.7.1', '2'))
        self.assertIn('version = "1.7.1"', Path('Cargo.toml').read_text())
        self.assertEqual(Path('flutter/pubspec.yaml').read_text(), 'version: 1.7.1+2\n')
        for filename in ['Cargo.lock', 'MDeskMini/Cargo.lock', 'RustCLI/Cargo.lock',
                         'libs/portable/Cargo.lock']:
            raw = Path(filename).read_bytes()
            self.assertIn(b'version = "1.7.1"\r\n', raw)
            self.assertIn(external.encode(), raw)
            self.assertTrue(raw.startswith(b'version = 3' if filename in
                            ['Cargo.lock', 'libs/portable/Cargo.lock'] else b'version = 4'))
        before = Path('Cargo.lock').read_bytes()
        sync_local_lock_versions('1.7.1')
        self.assertEqual(Path('Cargo.lock').read_bytes(), before)

    def test_only_local_qualified_dependency_references_change(self):
        local = ('[[package]]\nname = "MDesk"\nversion = "1.7.0"\n'
                 '[[package]]\nname = "rustdesk-portable-packer"\nversion = "1.7.0"\n')
        external = ('[[package]]\nname = "MDesk"\nversion = "1.7.0"\n'
                    'source = "registry+https://example.invalid/index"\n')
        self.write('Cargo.lock', 'version = 3\n' + local + external +
                   '[[package]]\nname = "consumer"\nversion = "1.0.0"\n'
                   'dependencies = [\n "MDesk 1.7.0",\n'
                   ' "MDesk 1.7.0 (registry+https://example.invalid/index)",\n]\n')
        sync_local_lock_versions('1.7.1')
        updated = Path('Cargo.lock').read_text()
        self.assertIn(' "MDesk 1.7.1",', updated)
        self.assertIn(' "MDesk 1.7.0 (registry+https://example.invalid/index)",', updated)
        self.assertIn(external, updated)

    def test_missing_local_package_fails_before_any_lockfile_is_written(self):
        original = ('version = 3\n[[package]]\nname = "MDesk"\nversion = "1.7.0"\n'
                    '[[package]]\nname = "rustdesk-portable-packer"\nversion = "1.7.0"\n')
        self.write('Cargo.lock', original)
        self.write('MDeskMini/Cargo.lock', 'version = 4\n')
        with self.assertRaisesRegex(ValueError, 'missing local package'):
            sync_local_lock_versions('1.7.1')
        self.assertEqual(Path('Cargo.lock').read_text(), original)


if __name__ == '__main__':
    unittest.main()

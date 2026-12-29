import contextlib
import hashlib
import io
import json
from pathlib import Path
import plistlib
import sys
import tempfile
import unittest
from unittest.mock import patch
import zipfile

import artifacts


class ArtifactTests(unittest.TestCase):
    version = '1.2.3'
    revision = 'a' * 40

    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.output = self.root / 'release'
        self.mac = self.root / 'Clipmini-1.2.3-arm64.zip'
        self.windows = self.root / 'Clipmini-1.2.3-windows-x64.zip'
        self.setup = self.root / 'Clipmini-1.2.3-windows-x64-setup.exe'
        self.setup.write_bytes(b'installer fixture')
        with zipfile.ZipFile(self.mac, 'w') as archive:
            info = dict(CFBundleIdentifier='com.clipmini.Clipmini', CFBundleShortVersionString=self.version,
                        ClipminiSourceRevision=self.revision[:12])
            archive.writestr('Clipmini.app/Contents/Info.plist', plistlib.dumps(info))
            archive.writestr('Clipmini.app/Contents/MacOS/clipmini', b'macos')
        with zipfile.ZipFile(self.windows, 'w') as archive:
            files = [hashlib.sha256(b'windows').hexdigest() + ' clipmini.exe']
            archive.writestr('Clipmini-build.json', json.dumps(dict(
                version=self.version, revision=self.revision, files=files)))
            archive.writestr('clipmini.exe', b'windows')
        self.receipts()

    def receipts(self):
        for filename, paths in [('macos.json', [self.mac]), ('windows.json', [self.windows, self.setup])]:
            receipt = dict(version=self.version, revision=self.revision,
                           artifacts=[artifacts.artifact(path) for path in paths])
            (self.root / filename).write_text(json.dumps(receipt))

    def combine(self):
        args = ['artifacts.py', 'combine', str(self.root), str(self.root), str(self.output)]
        report = io.StringIO()
        with patch.object(sys, 'argv', args), patch.object(artifacts, 'source', return_value=(self.version, self.revision)):
            with contextlib.redirect_stdout(report):
                artifacts.main()
        return report.getvalue()

    def test_exact_final_files_and_release_table(self):
        report = self.combine()
        self.assertIn(self.revision, report)
        expected = []
        for path in [self.mac, self.windows, self.setup]:
            digest = hashlib.sha256(path.read_bytes()).hexdigest()
            expected.append(f'{digest}  {path.name}')
            self.assertIn(f'| {path.name} | {path.stat().st_size} | {digest} |', report)
        self.assertEqual((self.output / 'SHA256SUMS.txt').read_text().splitlines(), expected)
        self.assertEqual(len(list(self.output.iterdir())), 4)
        with self.assertRaises(ValueError):
            self.combine()

    def test_mixed_revision_and_changed_bytes_leave_no_output(self):
        receipt = self.root / 'windows.json'
        receipt.write_text(receipt.read_text().replace(self.revision, 'b' * 40))
        with self.assertRaisesRegex(ValueError, 'Mixed source'):
            self.combine()
        self.receipts()
        self.setup.write_bytes(b'changed')
        with self.assertRaisesRegex(ValueError, 'digest mismatch'):
            self.combine()
        with zipfile.ZipFile(self.windows, 'a') as archive:
            archive.writestr('extra.txt', b'extra')
        self.receipts()
        with self.assertRaisesRegex(ValueError, 'staged payload'):
            self.combine()
        self.setup.unlink()
        with self.assertRaises(FileNotFoundError):
            self.combine()
        self.assertFalse(self.output.exists())

    def test_published_version_cannot_be_reused(self):
        with patch.object(artifacts, 'git', side_effect=['', 'v999.0.0']):
            with self.assertRaisesRegex(ValueError, 'Increase the version'):
                artifacts.source()

    def test_macos_unsets_rustflags_env(self):
        captured = {}

        def fake_run(cmd, env=None, check=False):
            if cmd[0] == artifacts.ROOT / 'packaging/build-app.sh':
                captured['env'] = dict(env)
                (Path(cmd[2]) / 'Clipmini.app').mkdir()
            elif cmd[0] == '/usr/bin/ditto':
                Path(cmd[-1]).write_bytes(b'zip fixture')

        dest = self.root / 'macos-out'
        dest.mkdir()
        dirty_env = {
            'RUSTFLAGS': '-C opt-level=0',
            'CARGO_ENCODED_RUSTFLAGS': '-Copt-level=0',
            'CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS': '-C target-cpu=native',
            'KEEP_ME': '1',
        }
        with patch.dict('os.environ', dirty_env, clear=False), patch.object(artifacts.subprocess, 'run', side_effect=fake_run):
            artifacts.macos(dest, self.version, self.revision)

        self.assertNotIn('RUSTFLAGS', captured['env'])
        self.assertNotIn('CARGO_ENCODED_RUSTFLAGS', captured['env'])
        self.assertNotIn('CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS', captured['env'])
        self.assertEqual(captured['env']['KEEP_ME'], '1')
        self.assertTrue((dest / 'macos.json').is_file())


if __name__ == '__main__':
    unittest.main()

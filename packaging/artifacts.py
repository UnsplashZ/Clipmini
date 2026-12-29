#!/usr/bin/env python3
"""Build the ad hoc archive or assemble both platforms' receipts without publishing."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import plistlib
import re
import shutil
import subprocess
import tempfile
import zipfile

ROOT = Path(__file__).resolve().parents[1]


def git(*args):
    return subprocess.check_output(['git', '--no-optional-locks', *args], cwd=ROOT, text=True).strip()


def source():
    if git('status', '--porcelain', '--untracked-files=all'):
        raise ValueError('Release requires a clean checkout')
    info = plistlib.loads((ROOT / 'packaging/Info.plist').read_bytes())
    version = info['CFBundleShortVersionString']
    for manifest in (ROOT / 'Cargo.toml', ROOT / 'windows/Cargo.toml'):
        match = re.search(r'^version\s*=\s*"(\d+\.\d+\.\d+)"', manifest.read_text(), re.M)
        if not match or match[1] != version:
            raise ValueError(f'Version mismatch in {manifest}')
    tags = git('tag', '--list', 'v*').splitlines()
    for tag in tags:
        if re.fullmatch(r'v\d+\.\d+\.\d+', tag) and tuple(map(int, tag[1:].split('.'))) >= tuple(map(int, version.split('.'))):
            raise ValueError(f'Increase the version beyond {tag} before packaging')
    return version, git('rev-parse', 'HEAD')


def artifact(path):
    digest = hashlib.sha256()
    with path.open('rb') as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b''):
            digest.update(chunk)
    return dict(name=path.name, size=path.stat().st_size, sha256=digest.hexdigest())


def macos(dest, version, revision):
    with tempfile.TemporaryDirectory() as work:
        env = dict(os.environ, CLIPMINI_SIGN_IDENTITY='-', CLIPMINI_PROFILE='release',
                   CARGO_TARGET_DIR=str(Path(work) / 'target'))
        # Cargo merges target arrays from --config with the repository's ARM flags.
        env.pop('CARGO_ENCODED_RUSTFLAGS', None)
        env.pop('RUSTFLAGS', None)
        env.pop('CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS', None)
        env['CLIPMINI_REMAP_FLAGS'] = json.dumps([f'--remap-path-prefix={Path.home()}=~'], ensure_ascii=False)
        subprocess.run([ROOT / 'packaging/build-app.sh', '--output-dir', work], env=env, check=True)
        archive = dest / f'Clipmini-{version}-arm64.zip'
        subprocess.run(['/usr/bin/ditto', '-c', '-k', '--keepParent', Path(work) / 'Clipmini.app', archive], check=True)
        receipt = dict(version=version, revision=revision, artifacts=[artifact(archive)])
        (dest / 'macos.json').write_text(json.dumps(receipt) + '\n')


def verify_zips(dest, version, revision):
    with zipfile.ZipFile(dest / f'Clipmini-{version}-arm64.zip') as archive:
        info = plistlib.loads(archive.read('Clipmini.app/Contents/Info.plist'))
        if (info['CFBundleIdentifier'] != 'com.clipmini.Clipmini' or
                info['CFBundleShortVersionString'] != version or
                info['ClipminiSourceRevision'] != revision[:12] or
                'Clipmini.app/Contents/MacOS/clipmini' not in archive.namelist()):
            raise ValueError('Incorrect macOS bundle identity, version or revision')
    with zipfile.ZipFile(dest / f'Clipmini-{version}-windows-x64.zip') as archive:
        build = json.loads(archive.read('Clipmini-build.json'))
        if build['version'] != version or build['revision'] != revision or 'clipmini.exe' not in archive.namelist():
            raise ValueError('Incorrect Windows package, version or revision')
        files = []
        for item in archive.infolist():
            if item.filename == 'Clipmini-build.json':
                continue
            if item.is_dir():
                files.append('dir ' + item.filename[:-1])
            else:
                files.append(hashlib.sha256(archive.read(item)).hexdigest() + ' ' + item.filename)
        if sorted(files) != sorted(build['files']):
            raise ValueError('Windows ZIP differs from the staged payload')


def combine(dest, version, revision, mac, windows):
    base = f'Clipmini-{version}'
    packages = [(mac, 'macos.json', [f'{base}-arm64.zip']),
                (windows, 'windows.json', [f'{base}-windows-x64.zip', f'{base}-windows-x64-setup.exe'])]
    rows = []
    for directory, receipt_name, names in packages:
        receipt = json.loads((directory / receipt_name).read_bytes())
        if receipt['version'] != version or receipt['revision'] != revision:
            raise ValueError(f'Mixed source revisions or versions in {receipt_name}')
        actual = []
        for name in names:
            shutil.copyfile(directory / name, dest / name)
            actual.append(artifact(dest / name))
        if actual != receipt['artifacts'] or any(not item['size'] for item in actual):
            raise ValueError(f'File name, size or digest mismatch in {receipt_name}')
        rows.extend(actual)
    verify_zips(dest, version, revision)
    sums = dest / 'SHA256SUMS.txt'
    sums.write_bytes(''.join('{sha256}  {name}\n'.format(**row) for row in rows).encode('ascii'))
    return rows + [artifact(sums)]


def report(version, revision, rows):
    print(f'Clipmini {version} · {revision}\n')
    print('| File | Bytes | SHA-256 |\n| --- | ---: | --- |')
    for item in rows:
        print('| {name} | {size} | {sha256} |'.format(**item))
    print('\nmacOS 使用 ad hoc 签名，未经公证。Windows 未签名，SmartScreen 可能显示未知发布者，受管理设备可能限制运行。')
    print('旧版中文 Windows 如无法自动升级，请退出 Clipmini，确认安装目录仅含应用文件后运行新版安装程序。便携版请完整解压到新目录再启动。请保留 %LOCALAPPDATA%\\Clipmini。')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest='command', required=True)
    commands.add_parser('macos').add_argument('output', type=Path)
    merge = commands.add_parser('combine')
    for name in ('mac', 'windows', 'output'):
        merge.add_argument(name, type=Path)
    args = parser.parse_args()
    version, revision = source()
    output = args.output.absolute()
    if output.exists() or output.is_symlink():
        raise ValueError(f'Choose a new output directory: {output}')
    output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output.parent) as work:
        dest = Path(work) / 'out'
        dest.mkdir()
        if args.command == 'macos':
            macos(dest, version, revision)
        else:
            rows = combine(dest, version, revision, args.mac, args.windows)
        if source() != (version, revision):
            raise ValueError('Source changed while packaging')
        dest.rename(output)
    if args.command == 'combine':
        report(version, revision, rows)


if __name__ == '__main__':
    try:
        main()
    except (ValueError, OSError, KeyError, zipfile.BadZipFile, subprocess.CalledProcessError) as error:
        raise SystemExit(f'artifacts: {error}') from error

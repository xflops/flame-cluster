#!/bin/sh
# Keep one rolling GitHub release and upload its checksum manifest last.
set +x
set -eu
command -v gh >/dev/null 2>&1 || { echo 'gh is required' >&2; exit 1; }
command -v python3 >/dev/null 2>&1 || { echo 'python3 is required' >&2; exit 1; }
python3 - "${1:-release}" "${2:-image-digests}" <<'PY'
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys


def require(value, message):
    if not value:
        raise ValueError(message)


def command(arguments, optional=False):
    result = subprocess.run(['gh', *arguments], text=True, capture_output=True, check=False)
    if result.returncode:
        if optional and 'HTTP 404' in result.stderr:
            return None
        raise ValueError('GitHub release request failed; check repository access and token permissions')
    return result.stdout


def api(path, optional=False):
    result = command(['api', path], optional)
    return None if result is None else json.loads(result)


def digest(path):
    checksum = hashlib.sha256()
    with path.open('rb') as source:
        for block in iter(lambda: source.read(1024 * 1024), b''):
            checksum.update(block)
    return checksum.hexdigest()


def asset_digests(release):
    require(release['tag_name'] == 'latest' and not release['draft'] and not release['prerelease'],
            'expected a published latest release')
    assets = {asset['name']: asset.get('digest') for asset in release['assets']}
    require(len(assets) == len(release['assets']) and assets.keys() <= expected_assets,
            'duplicate or unexpected release assets')
    return assets


try:
    require(os.environ.get('GH_TOKEN'), 'GH_TOKEN is required for release publication')
    revision = os.environ.get('GITHUB_SHA', '')
    repo = os.environ.get('GITHUB_REPOSITORY', '')
    require(re.fullmatch(r'[0-9a-f]{40}', revision), 'GITHUB_SHA must be a full commit SHA')
    require(re.fullmatch(r'[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+', repo), 'GITHUB_REPOSITORY is required')
    directory = Path(sys.argv[1]).resolve()
    archives = {'flmlet-linux-amd64.tar.gz', 'flmlet-linux-arm64.tar.gz', 'flame-cluster-charts.tar.gz'}
    payloads = archives | {'setup.sh'}
    expected_assets = payloads | {'SHA256SUMS'}
    require({path.name for path in directory.glob('*.tar.gz')} == archives, 'release directory must contain exactly the tested worker and chart archives')
    for name in payloads:
        path = directory / name
        require(path.is_file() and not path.is_symlink(), f'tested release asset is missing or not regular: {name}')
    checksums = {}
    for architecture in ('amd64', 'arm64'):
        for line in (directory / f'SHA256SUMS-{architecture}').read_text().splitlines():
            fields = line.split()
            require(len(fields) == 2 and re.fullmatch(r'[0-9a-fA-F]{64}', fields[0]), 'invalid architecture checksum manifest')
            name = fields[1].removeprefix('*')
            require(name in archives and name not in checksums, 'unexpected or duplicate architecture checksum entry')
            checksums[name] = fields[0].lower()
    require(set(checksums) == archives, 'architecture manifests must cover every expected archive')
    for name, checksum in checksums.items():
        require(digest(directory / name) == checksum, f'tested artifact checksum mismatch: {name}')
    checksums['setup.sh'] = digest(directory / 'setup.sh')
    images = {}
    for line in Path(sys.argv[2]).read_text().splitlines():
        match = re.fullmatch(r'# image (flame-operator|flame-cluster|flame-ui) (sha256:[0-9a-f]{64})', line)
        require(match and match[1] not in images, 'invalid or duplicate image digest')
        images[match[1]] = match[2]
    require(len(images) == 3, 'missing management image digest')
    manifest = f'# revision {revision}\n'
    manifest += ''.join(f'# image {name} {images[name]}\n' for name in sorted(images))
    manifest += ''.join(f'{checksums[name]}  {name}\n' for name in sorted(payloads))
    (directory / 'SHA256SUMS').write_text(manifest)
    checksums['SHA256SUMS'] = digest(directory / 'SHA256SUMS')
    expected = {name: f'sha256:{value}' for name, value in checksums.items()}

    require(api(f'repos/{repo}/commits/main')['sha'] == revision, 'refusing to publish a stale main revision')
    release_path = f'repos/{repo}/releases/tags/latest'
    tag_path = f'repos/{repo}/git/ref/tags/latest'
    release = api(release_path, optional=True)
    reference = api(tag_path, optional=True)
    notes = ['--target', revision, '--latest', '--title', 'Flame Cluster latest',
             '--notes', f'Tested worker binaries, Helm charts and management image digests for {revision}.',
             '--repo', repo]
    if release is None:
        require(reference is None or reference['object']['sha'] == revision,
                'latest tag without a release points to another commit')
        command(['release', 'create', 'latest', *[str(directory / name) for name in sorted(expected_assets)], *notes])
    else:
        require(reference is not None and reference['object']['type'] == 'commit',
                'expected a lightweight latest tag')
        require(not release.get('immutable'), 'latest release is immutable')
        current = asset_digests(release)
        # During an update the old manifest rejects any new archive until all
        # payloads are available. A rerun also repairs an interrupted upload.
        for name in [*sorted(payloads), 'SHA256SUMS']:
            if current.get(name) != expected[name]:
                command(['release', 'upload', 'latest', str(directory / name), '--clobber', '--repo', repo])
        if reference['object']['sha'] != revision:
            command(['api', f'repos/{repo}/git/refs/tags/latest', '--method', 'PATCH',
                     '-f', f'sha={revision}', '-F', 'force=true'])
        if release.get('target_commitish') != revision or current != expected:
            command(['release', 'edit', 'latest', *notes])
    require(api(tag_path)['object']['sha'] == revision, 'latest tag is not at the tested revision')
    require(asset_digests(api(f'repos/{repo}/releases/latest')) == expected,
            'published latest asset checksums differ from tested artifacts')
    print(f'Verified latest release for {revision}.')
except (ValueError, OSError, KeyError, TypeError) as error:
    print(f'Release publication failed: {error}', file=sys.stderr)
    sys.exit(1)
PY

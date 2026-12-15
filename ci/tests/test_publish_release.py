#!/usr/bin/env python3
"""Verify rolling publication with local artifacts and a fake GitHub CLI."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
REVISION = 'a' * 40


def manifest(directory, names):
    return ''.join(f'{hashlib.sha256((directory / name).read_bytes()).hexdigest()}  {name}\n' for name in sorted(names))


class PublishRelease(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.artifacts = self.root / 'artifacts'
        self.artifacts.mkdir()
        self.remote = self.root / 'remote'
        self.remote.mkdir()
        self.bin = self.root / 'bin'
        self.bin.mkdir()
        self.log = self.root / 'requests.jsonl'
        for name in ['flmlet-linux-amd64.tar.gz', 'flmlet-linux-arm64.tar.gz', 'flame-cluster-charts.tar.gz']:
            (self.artifacts / name).write_bytes(f'Tested {name}'.encode())
        (self.artifacts / 'setup.sh').write_text('#!/bin/sh\nexit 0\n')
        (self.artifacts / 'SHA256SUMS-amd64').write_text(manifest(self.artifacts, ['flmlet-linux-amd64.tar.gz', 'flame-cluster-charts.tar.gz']))
        (self.artifacts / 'SHA256SUMS-arm64').write_text(manifest(self.artifacts, ['flmlet-linux-arm64.tar.gz']))
        self.images = self.root / 'image-digests'
        self.images.write_text(''.join(f'# image {name} sha256:{digit * 64}\n' for digit, name in
                                      zip('123', ['flame-ui', 'flame-operator', 'flame-cluster'])))
        self.env = os.environ | {
            'PATH': f'{self.bin}:{os.environ["PATH"]}', 'GH_TOKEN': 'publisher-secret-never-print',
            'GITHUB_SHA': REVISION, 'GITHUB_REPOSITORY': 'xflops/flame-cluster',
            'TEST_REMOTE': str(self.remote), 'TEST_LOG': str(self.log),
        }
        program = self.bin / 'gh'
        program.write_text(r'''#!/usr/bin/env python3
import hashlib, json, os, shutil, sys
from pathlib import Path

args = sys.argv[1:]
remote = Path(os.environ['TEST_REMOTE'])
tag = remote.parent / 'tag'
target = remote.parent / 'target'
with open(os.environ['TEST_LOG'], 'a') as log:
    log.write(json.dumps(args) + '\n')

def missing():
    print('gh: Not Found (HTTP 404)', file=sys.stderr)
    sys.exit(1)

if os.environ.get('TEST_FORBIDDEN'):
    print('gh: Forbidden (HTTP 403)', file=sys.stderr)
    sys.exit(1)
if args[0] == 'api':
    path = args[1].removeprefix('repos/xflops/flame-cluster/')
    if path == 'commits/main':
        print(json.dumps({'sha': os.environ.get('TEST_MAIN', os.environ['GITHUB_SHA'])}))
    elif path == 'git/ref/tags/latest':
        if not tag.exists(): missing()
        print(json.dumps({'object': {'type': 'commit', 'sha': tag.read_text()}}))
    elif path == 'git/refs/tags/latest':
        assert args[2:] == ['--method', 'PATCH', '-f', 'sha=' + os.environ['GITHUB_SHA'], '-F', 'force=true']
        tag.write_text(os.environ['GITHUB_SHA'])
    elif path in ('releases/tags/latest', 'releases/latest'):
        if not target.exists(): missing()
        assets = [{'name': p.name, 'digest': 'sha256:' + hashlib.sha256(p.read_bytes()).hexdigest()} for p in remote.iterdir()]
        print(json.dumps({'tag_name': 'latest', 'target_commitish': target.read_text(), 'draft': False,
                          'prerelease': False, 'immutable': bool(os.environ.get('TEST_IMMUTABLE')), 'assets': assets}))
    else:
        sys.exit(2)
elif args[:3] == ['release', 'upload', 'latest']:
    path = Path(args[3])
    assert '--clobber' in args
    if path.name == os.environ.get('TEST_FAIL_UPLOAD'): sys.exit(1)
    shutil.copyfile(path, remote / path.name)
elif args[:3] in (['release', 'create', 'latest'], ['release', 'edit', 'latest']):
    assert '--latest' in args
    target.write_text(args[args.index('--target') + 1])
    if args[1] == 'create':
        tag.write_text(target.read_text())
        for name in args[3:args.index('--target')]:
            shutil.copyfile(name, remote / Path(name).name)
        if os.environ.get('TEST_CORRUPT'):
            (remote / 'setup.sh').write_bytes(b'broken')
else:
    sys.exit(3)
''')
        program.chmod(0o755)

    def run_publish(self, **updates):
        self.log.write_text('')
        result = subprocess.run(['sh', '-x', str(ROOT / 'ci/publish-release.sh'), str(self.artifacts), str(self.images)],
                                text=True, capture_output=True, env=self.env | updates)
        self.assertNotIn(self.env['GH_TOKEN'], result.stdout + result.stderr)
        calls = [json.loads(line) for line in self.log.read_text().splitlines()]
        return result, calls

    def publish(self, **updates):
        result, calls = self.run_publish(**updates)
        self.assertEqual(result.returncode, 0, result.stderr)
        return calls

    def test_first_publication_uses_tested_assets_and_exact_commit(self):
        calls = self.publish()
        self.assertEqual([call[:3] for call in calls if call[0] == 'release'], [['release', 'create', 'latest']])
        self.assertEqual((self.root / 'tag').read_text(), REVISION)
        names = {'flmlet-linux-amd64.tar.gz', 'flmlet-linux-arm64.tar.gz', 'flame-cluster-charts.tar.gz', 'setup.sh'}
        self.assertEqual({p.name for p in self.remote.iterdir()}, names | {'SHA256SUMS'})
        images = ''.join(sorted(self.images.read_text().splitlines(keepends=True)))
        self.assertEqual((self.remote / 'SHA256SUMS').read_text(),
                         f'# revision {REVISION}\n' + images + manifest(self.artifacts, names))

    def test_identical_release_is_verified_without_mutation(self):
        self.publish()
        calls = self.publish()
        self.assertTrue(all(call[0] == 'api' and len(call) == 2 for call in calls))

    def test_next_commit_reuses_latest_and_replaces_manifest_last(self):
        self.publish()
        (self.artifacts / 'setup.sh').write_text('#!/bin/sh\nexit 1\n')
        calls = self.publish(GITHUB_SHA='b' * 40)
        self.assertEqual([Path(call[3]).name for call in calls if call[:2] == ['release', 'upload']],
                         ['setup.sh', 'SHA256SUMS'])
        self.assertFalse(any(call[:2] == ['release', 'create'] for call in calls))
        self.assertEqual((self.root / 'tag').read_text(), 'b' * 40)
        self.assertEqual((self.root / 'target').read_text(), 'b' * 40)

    def test_interrupted_upload_does_not_advance_tag_and_rerun_repairs_it(self):
        self.publish()
        (self.remote / 'setup.sh').unlink()
        previous = (self.remote / 'SHA256SUMS').read_bytes()
        result, _ = self.run_publish(GITHUB_SHA='b' * 40, TEST_FAIL_UPLOAD='setup.sh')
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual((self.root / 'tag').read_text(), REVISION)
        self.assertEqual((self.remote / 'SHA256SUMS').read_bytes(), previous)
        self.publish(GITHUB_SHA='b' * 40)
        self.assertEqual((self.remote / 'setup.sh').read_bytes(), (self.artifacts / 'setup.sh').read_bytes())

    def test_stale_workflow_does_not_roll_back_latest(self):
        result, calls = self.run_publish(TEST_MAIN='c' * 40)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('stale', result.stderr)
        self.assertEqual(len(calls), 1)

    def test_corrupt_upload_fails_verification(self):
        result, _ = self.run_publish(TEST_CORRUPT='1')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('checksums differ', result.stderr)

    def test_immutable_release_is_untouched(self):
        self.publish()
        result, calls = self.run_publish(TEST_IMMUTABLE='1', GITHUB_SHA='b' * 40)
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(any(call[0] == 'release' for call in calls))

    def test_unexpected_published_asset_is_not_silently_accepted(self):
        self.publish()
        (self.remote / 'extra.tar.gz').write_bytes(b'unexpected')
        result, calls = self.run_publish()
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(any(call[0] == 'release' for call in calls))

    def test_local_checksum_failure_prevents_any_github_request(self):
        (self.artifacts / 'flmlet-linux-arm64.tar.gz').write_bytes(b'tampered')
        result, calls = self.run_publish()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('checksum mismatch', result.stderr)
        self.assertEqual(calls, [])

    def test_image_digest_set_must_be_complete_unique_and_well_formed(self):
        valid = self.images.read_text()
        for invalid in ['', valid + valid, valid.replace('sha256:', 'bad:')]:
            self.images.write_text(invalid)
            result, calls = self.run_publish()
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(calls, [])

    def test_github_permission_errors_do_not_create_a_release(self):
        result, calls = self.run_publish(TEST_FORBIDDEN='1')
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(any(call[0] == 'release' for call in calls))


if __name__ == '__main__':
    unittest.main()

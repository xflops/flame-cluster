#!/usr/bin/env python3
"""Exercise image publication without writing to a registry."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
COMPONENTS = ['flame-operator', 'flame-cluster', 'flame-ui']
REVISION = 'a' * 40


class PublishImages(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.work = Path(temporary.name)
        self.digests = self.work / 'image-digests'
        podman = self.work / 'podman'
        podman.write_text(r'''#!/usr/bin/env bash
set -eu
echo "$*" >> calls
case "$1 $2" in
  'load --input'|'manifest create'|'manifest add') ;;
  'image exists') [[ "$3" == *-amd64 ]] ;;
  'manifest inspect')
    arch=arm64
    if [[ "$3" == localhost/flame-ui:* ]]; then arch="$TEST_ARCH"; fi
    printf '{"manifests":[{"platform":{"os":"linux","architecture":"amd64"}},{"platform":{"os":"linux","architecture":"%s"}}]}' "$arch" ;;
  'manifest push')
    [[ "$3" == --all && "$4" == --digestfile ]]
    printf '%s' "$TEST_DIGEST" > "$5" ;;
  *) exit 2 ;;
esac
''')
        podman.chmod(0o755)

    def publish(self, arch='arm64', digest='sha256:' + 'b' * 64):
        env = dict(os.environ, PATH=f'{self.work}:{os.environ["PATH"]}', GITHUB_SHA=REVISION,
                   TEST_ARCH=arch, TEST_DIGEST=digest)
        result = subprocess.run(['bash', str(ROOT / 'ci/publish-images.sh'), str(self.digests)],
                                cwd=self.work, env=env, text=True, capture_output=True)
        self.calls = (self.work / 'calls').read_text().splitlines()
        self.pushes = [call.split()[-1] for call in self.calls if call.startswith('manifest push ')]
        return result

    def test_only_latest_is_pushed_and_each_index_digest_is_recorded(self):
        result = self.publish()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.pushes, [f'docker://docker.io/xflops/{name}:latest' for name in COMPONENTS])
        for arch, prefix in [('amd64', 'docker.io'), ('arm64', 'localhost')]:
            self.assertIn(f'load --input images/flame-images-{arch}.tar.gz', self.calls)
            for name in COMPONENTS:
                self.assertIn(f'manifest add localhost/{name}:{REVISION} '
                              f'containers-storage:{prefix}/xflops/{name}:sha-{REVISION}-{arch}', self.calls)
        self.assertEqual(self.digests.read_text().splitlines(),
                         [f'# image {name} sha256:' + 'b' * 64 for name in COMPONENTS])

    def test_invalid_last_index_prevents_all_pushes(self):
        self.assertNotEqual(self.publish(arch='amd64').returncode, 0)
        self.assertEqual(self.pushes, [])
        self.assertFalse(self.digests.exists())

    def test_missing_digest_aborts_publication(self):
        self.assertNotEqual(self.publish(digest='').returncode, 0)
        self.assertEqual(len(self.pushes), 1)
        self.assertFalse(self.digests.exists())


if __name__ == '__main__':
    unittest.main()

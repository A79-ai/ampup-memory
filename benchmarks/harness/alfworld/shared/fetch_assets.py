"""Download the ALFWorld asset archives named in assets.json, check each one's size and sha256, and lay out every
game the frozen evaluation manifest names at /work/<path>, checking each game's sha256 (as prepare.py did).

Runs at image build time. Any mismatch fails the build: there is no fallback source and no skipped check."""
import hashlib
import json
from pathlib import Path
import sys
import urllib.request
import zipfile

WORK = Path('/work')
DATA = WORK / 'data'


def main():
    assets = json.loads((WORK / 'assets.json').read_text())
    manifest = json.loads((WORK / 'evaluation-v2/manifest.json').read_text())
    DATA.mkdir(parents=True, exist_ok=True)
    verified = []
    for asset in assets:
        target = DATA / asset['url'].rsplit('/', 1)[-1]
        digest, size = hashlib.sha256(), 0
        with urllib.request.urlopen(asset['url'], timeout=600) as response, target.open('wb') as out:
            while chunk := response.read(1 << 20):
                digest.update(chunk)
                size += len(chunk)
                out.write(chunk)
        if digest.hexdigest() != asset['sha256'] or size != asset['bytes']:
            sys.exit(f"{target.name}: sha256 {digest.hexdigest()} / {size} bytes, expected "
                     f"{asset['sha256']} / {asset['bytes']} bytes")
        with zipfile.ZipFile(target) as z:
            members = len(z.namelist())
        if members != asset['total_archive_files']:
            sys.exit(f'{target.name}: {members} members, expected {asset["total_archive_files"]}')
        verified.append({'file': str(target), 'sha256': asset['sha256'], 'bytes': size, 'members': members})
        print(f'verified {target.name}: {size} bytes, {members} members, sha256 {asset["sha256"]}', flush=True)
    games = DATA / 'json_2.1.3_tw-pddl.zip'   # the archive prepare.py froze the cohorts from (assets.json[1])
    assert hashlib.sha256(games.read_bytes()).hexdigest() == assets[1]['sha256']
    count = 0
    with zipfile.ZipFile(games) as z:
        for split, tasks in manifest['splits'].items():
            for task in tasks:
                raw = z.read(task['path'].removeprefix('data/'))
                if hashlib.sha256(raw).hexdigest() != task['sha256']:
                    sys.exit(f"{task['task_id']}: game sha256 differs from the frozen manifest")
                destination = WORK / task['path']
                destination.parent.mkdir(parents=True, exist_ok=True)
                destination.write_bytes(raw)
                count += 1
    (DATA / 'assets-verified.json').write_text(json.dumps({'archives': verified, 'games_laid_out': count,
                                                           'games_checked_against': 'evaluation-v2/manifest.json'},
                                                          indent=2) + '\n')
    print(f'laid out {count} manifest games under {WORK}, each matching its frozen sha256', flush=True)


if __name__ == '__main__':
    main()

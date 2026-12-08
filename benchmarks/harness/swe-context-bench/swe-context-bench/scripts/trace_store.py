"""Losslessly pack SWE traces by session; verify before removing or restoring any files.

python swe-context-bench/scripts/trace_store.py pack results/swe-context-bench/* --remove
python swe-context-bench/scripts/trace_store.py verify results/swe-context-bench/*
python swe-context-bench/scripts/trace_store.py restore results/swe-context-bench/<session> [--arm none] [--task <id>]

An archive over PART bytes is stored as numbered parts (traces.tar.gz.part-000, ...), each under GitHub's 50 MB
warning; their concatenation is the archive, and traces.archive.json lists each part's checksum.
"""
import argparse
import gzip
import hashlib
import io
import json
from pathlib import Path, PurePosixPath
import tarfile


PART = 45 * 2**20


def sha(data):
    return hashlib.sha256(data).hexdigest()


def archive_bytes(session, meta):
    if 'parts' not in meta:
        return (session/'traces.tar.gz').read_bytes()
    chunks = []
    for part in meta['parts']:
        p = PurePosixPath(part['file'])
        if p.name != part['file'] or not p.name.startswith('traces.tar.gz.part-'):
            raise ValueError('Unsafe archive part name')
        body = (session/p.name).read_bytes()
        if len(body) != part['bytes'] or sha(body) != part['sha256']:
            raise ValueError(f'Archive part checksum mismatch: {p.name}')
        chunks.append(body)
    return b''.join(chunks)


def archive_files(session):
    session = Path(session)
    meta = json.loads((session/'traces.archive.json').read_text())
    data = archive_bytes(session, meta)
    if sha(data) != meta['archive_sha256']:
        raise ValueError('Trace archive checksum mismatch')
    with tarfile.open(fileobj=io.BytesIO(data), mode='r:gz') as tar:
        members = tar.getmembers()
        names = [m.name for m in members]
        if len(names) != len(set(names)) or any(not m.isfile() for m in members):
            raise ValueError('Archive contains duplicate names or non-regular files')
        for name in names:
            p = PurePosixPath(name)
            if p.is_absolute() or '..' in p.parts or str(p) != name:
                raise ValueError('Unsafe archive path')
        index_bytes = tar.extractfile('_manifest.json').read()
        if sha(index_bytes) != meta['file_manifest_sha256']:
            raise ValueError('File manifest checksum mismatch')
        index = json.loads(index_bytes)
        if set(names) != set(index) | {'_manifest.json'} or len(index) != meta['file_count']:
            raise ValueError('Archive file inventory differs from manifest')
        total = 0
        for name, spec in index.items():
            if not name.startswith('traces/'):
                raise ValueError('File is outside traces/')
            body = tar.extractfile(name).read(); total += len(body)
            if len(body) != spec['bytes'] or sha(body) != spec['sha256']:
                raise ValueError(f'File checksum mismatch: {name}')
            yield name, body, spec['mode']
        if total != meta['uncompressed_bytes']:
            raise ValueError('Uncompressed size differs from manifest')


def restore(session, arm=None, task=None):
    session = Path(session).resolve()
    # Validate the entire archive and every existing destination before writing.
    selected = []
    for name, data, mode in archive_files(session):
        parts = PurePosixPath(name).parts
        if (arm and parts[1] != arm) or (task and (len(parts) < 4 or parts[3] != task)):
            continue
        dest = session/name
        if not dest.resolve().is_relative_to(session) or dest.is_symlink():
            raise ValueError(f'Unsafe destination: {name}')
        if dest.exists() and (not dest.is_file() or dest.read_bytes() != data):
            raise ValueError(f'Refusing to overwrite changed trace: {name}')
        selected.append((dest, data, mode))
    if (arm or task) and not selected:
        raise ValueError('No trace files match the requested arm/task')
    for dest, data, mode in selected:
        if not dest.exists():
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_bytes(data); dest.chmod(mode)
    return len(selected)


def ensure_traces(session):
    """Reports can use packed clones or the original live-run layout."""
    if (Path(session)/'traces.archive.json').exists():
        restore(session)


def pack(session, remove=False):
    session = Path(session)
    files = sorted(p for p in (session/'traces').rglob('*') if p.is_file())
    if not files:
        raise ValueError(f'No unpacked traces in {session}')
    if any(p.is_symlink() or any(q.is_symlink() for q in p.parents if q != session.parent) for p in files):
        raise ValueError('Symlinks are not supported')
    index = {p.relative_to(session).as_posix(): {'bytes': p.stat().st_size,
             'sha256': sha(p.read_bytes()), 'mode': p.stat().st_mode & 0o777} for p in files}
    index_bytes = json.dumps(index, sort_keys=True, separators=(',', ':')).encode()
    temporary = session/'traces.tar.gz.tmp'
    with temporary.open('wb') as raw:
        with gzip.GzipFile(filename='', mode='wb', fileobj=raw, mtime=0, compresslevel=9) as zipped:
            with tarfile.open(fileobj=zipped, mode='w', format=tarfile.PAX_FORMAT) as tar:
                for name in ['_manifest.json', *index]:
                    data = index_bytes if name == '_manifest.json' else (session/name).read_bytes()
                    if name in index and sha(data) != index[name]['sha256']:
                        raise ValueError('Source changed while packing')
                    info = tarfile.TarInfo(name); info.size = len(data)
                    info.mode = 0o644 if name == '_manifest.json' else index[name]['mode']
                    tar.addfile(info, io.BytesIO(data))
    archive = temporary.read_bytes()
    for old in [session/'traces.tar.gz', *session.glob('traces.tar.gz.part-*')]:
        old.unlink(missing_ok=True)
    parts = None
    if len(archive) > PART:
        parts = []
        for i in range(0, len(archive), PART):
            name, body = f'traces.tar.gz.part-{i // PART:03d}', archive[i:i+PART]
            (session/name).write_bytes(body)
            parts.append({'file': name, 'bytes': len(body), 'sha256': sha(body)})
        temporary.unlink()
    else:
        temporary.replace(session/'traces.tar.gz')
    metadata = {'format': 'swe-context-traces-v1', 'archive': 'traces.tar.gz',
                'archive_sha256': sha(archive),
                'file_manifest_sha256': sha(index_bytes), 'file_count': len(index),
                'uncompressed_bytes': sum(x['bytes'] for x in index.values()),
                'compressed_bytes': len(archive),
                **({'parts': parts} if parts else {}),
                'arms': sorted({PurePosixPath(n).parts[1] for n in index}),
                'restore': 'python swe-context-bench/scripts/trace_store.py restore '+session.as_posix()}
    (session/'traces.archive.json').write_text(json.dumps(metadata, indent=2)+'\n')
    # Independently read the completed archive and compare every original byte.
    for name, body, _ in archive_files(session):
        if (session/name).read_bytes() != body:
            raise ValueError('Round-trip comparison failed')
    if remove:
        for p in files:
            if sha(p.read_bytes()) != index[p.relative_to(session).as_posix()]['sha256']:
                raise ValueError('Source changed before removal')
        for p in files:
            p.unlink()
        for p in sorted((session/'traces').rglob('*'), key=lambda p: len(p.parts), reverse=True):
            if p.is_dir() and not any(p.iterdir()): p.rmdir()
        if not any((session/'traces').iterdir()): (session/'traces').rmdir()
    return metadata


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('command', choices=['pack', 'verify', 'restore'])
    parser.add_argument('sessions', type=Path, nargs='+')
    parser.add_argument('--remove', action='store_true')
    parser.add_argument('--arm'); parser.add_argument('--task')
    args = parser.parse_args()
    for session in args.sessions:
        if args.command == 'pack':
            result = pack(session, args.remove)
        elif args.command == 'verify':
            result = {'verified_files': sum(1 for _ in archive_files(session))}
        else:
            result = {'restored_files': restore(session, args.arm, args.task)}
        print(json.dumps({'session': str(session), **result}))


if __name__ == '__main__':
    main()

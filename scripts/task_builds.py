"""Owned Cargo build folders: who made each one, and how its task clears it.

Used through scripts/task-worktree.py. Every check fails closed: a folder that
cannot be proven to be this task's own, idle, pure Cargo output is reported and
left alone. Age, an expired claim or a dead session only puts a folder on the
review list; none of them authorizes deletion.
"""
from datetime import date, datetime, timedelta, timezone
import errno
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import time

REVIEW_DAYS = 14
CACHE_TAG = b'Signature: 8a477f597d28d172789f06886806bc55'
LOCKS = ('.cargo-lock', '.cargo-build-lock', '.cargo-artifact-lock')
TOP_FILES = {'CACHEDIR.TAG', '.rustc_info.json', '.rustdoc_fingerprint.json', '.future-incompat-report.json'}
NOT_TRIPLES = {'debug', 'release', 'doc', 'package', 'tmp'}
PROFILE_DIRS = {'.fingerprint', 'build', 'deps', 'examples', 'incremental'}
ARTIFACT_SUFFIXES = {'.d', '.rlib', '.rmeta', '.dylib', '.so', '.a', '.dll', '.exe', '.lib', '.pdb', '.wasm', '.dwp'}
# ELF, Mach-O (thin and universal) and PE.
BINARY_MAGIC = (b'\x7fELF', b'\xcf\xfa\xed\xfe', b'\xce\xfa\xed\xfe', b'\xca\xfe\xba\xbe', b'MZ')
# Output kept as evidence belongs to whoever kept it, even in a Cargo folder.
RETAINED = re.compile(r'(^|[-_.])(evidence|artifacts?|recovery|rescue|archives?|backups?|handoffs?)$', re.I)


class Held(Exception):
    """A reason to leave the folder alone."""


def git(*args, cwd=None):
    return subprocess.check_output(['git', *args], text=True, cwd=cwd, stderr=subprocess.DEVNULL).strip()


def common_dir():
    return Path(git('rev-parse', '--path-format=absolute', '--git-common-dir'))


def worktrees():
    listing = git('worktree', 'list', '--porcelain', '-z').split('\0')
    return [Path(line[len('worktree '):]) for line in listing if line.startswith('worktree ')]


def within(path, parent):
    return path == parent or parent in path.parents


# Records

def records_dir():
    return common_dir() / 'task-builds'


def record_file(path):
    return records_dir() / (hashlib.sha256(os.fsencode(str(path))).hexdigest()[:32] + '.json')


def save(record):
    target = record_file(record['path'])
    target.parent.mkdir(mode=0o700, exist_ok=True)
    partial = target.with_name(f'{target.name}.{os.getpid()}.partial')
    with partial.open('w') as stream:
        json.dump(record, stream, indent=2)
        stream.flush()
        os.fsync(stream.fileno())
    os.replace(partial, target)


def load_all():
    """Every readable record, plus the names of those that are not."""
    records, unreadable = [], []
    for source in sorted(records_dir().glob('*.json')) if records_dir().is_dir() else []:
        try:
            record = json.loads(source.read_text())
            if record_file(record['path']) != source or record['state'] not in ('active', 'clearing', 'cleared'):
                raise ValueError
            for key in ('issue', 'familiar', 'session', 'worktree', 'agent', 'review_by', 'identity'):
                record[key]
            date.fromisoformat(record['review_by'])
            records.append(record)
        except (OSError, ValueError, KeyError, TypeError):
            unreadable.append(source.name)
    return records, unreadable


# Ownership

def caller(worktree):
    """The identity `coven claim` uses for a session in this worktree."""
    explicit = os.environ.get('COVEN_AGENT_ID', '')
    if explicit.strip():
        return explicit
    user = os.environ.get('USER', '')
    slug = re.sub(r'[^A-Za-z0-9._-]', '-', worktree.name).strip('-') or 'worktree'
    return f"{user if user.strip() else 'unknown-agent'}@{slug}"


def claim_problem(issue, agent):
    """Why `agent` does not currently hold the claim on `issue`, or None."""
    try:
        lines = (common_dir() / 'agent-claims' / f'issue-{issue}').read_text().splitlines()
        claim = dict(line.split('=', 1) for line in lines if '=' in line)
        if claim['agent_id'] != agent:
            return f'issue-{issue} is claimed by another session'
        if int(claim['expires_at']) <= time.time():
            return f'claim on issue-{issue} expired'
    except FileNotFoundError:
        return f'no claim on issue-{issue}'
    except (OSError, ValueError, KeyError):
        return f'claim on issue-{issue} is unreadable'
    return None


def require_claim(issue):
    worktree = Path(git('rev-parse', '--show-toplevel')).resolve()
    if worktree == worktrees()[0].resolve():
        raise Held('run this from the task worktree, not the shared checkout')
    agent = caller(worktree)
    problem = claim_problem(issue, agent)
    if problem:
        raise Held(f'{problem}; run: coven claim acquire issue-{issue}')
    return worktree, agent


def protected_roots():
    homes = {Path.home() / '.coven'}
    homes.update(Path(os.environ[name]) for name in ('COVEN_HOME', 'COVEN_CAVE_HOME') if os.environ.get(name))
    return {root.resolve() for root in homes}


def check_location(path):
    """Refuse any path that could hold more than one task's build output."""
    if path != Path(os.path.realpath(path)):
        raise Held('path goes through a symlink')
    if len(path.parts) < 3:  # /tmp/my-target is a normal build folder; /target is not.
        raise Held('path is too close to the filesystem root')
    for root in protected_roots():
        if within(path, root) or within(root, path):
            raise Held(f'path overlaps protected Coven state at {root}')
    if within(Path.home().resolve(), path):
        raise Held('path contains the home directory')
    kept = next((part for part in path.parts if RETAINED.search(part)), None)
    if kept:
        raise Held(f'path is inside retained material ({kept})')
    for worktree in worktrees():
        if within(worktree.resolve(), path):
            raise Held(f'path contains the checkout {worktree}')
    # Inside any checkout, the folder must be ignored and hold nothing tracked.
    parent = next(candidate for candidate in path.parents if candidate.is_dir())
    inside = subprocess.run(['git', '-C', str(parent), 'rev-parse', '--show-toplevel'],
                            capture_output=True, text=True, env=dict(os.environ, LC_ALL='C'))
    if inside.returncode != 0 and 'not a git repository' not in inside.stderr:
        raise Held('cannot tell whether the path is inside a Git checkout')
    if inside.returncode == 0:
        top = inside.stdout.strip()
        if git('-C', top, 'ls-files', '--', str(path)):
            raise Held('path holds files tracked by Git')
        if subprocess.run(['git', '-C', top, 'check-ignore', '-q', str(path) + '/']).returncode != 0:
            raise Held('path is inside a checkout but is not ignored by Git')


def normalize(path):
    """Absolute spelling with the parent resolved; the folder itself is not followed."""
    path = Path(os.path.abspath(path))
    return Path(os.path.realpath(path.parent)) / path.name


def has_cargo_tag(path):
    tag = path / 'CACHEDIR.TAG'
    try:
        if not stat.S_ISREG(tag.lstat().st_mode):
            return False
        content = tag.read_bytes()[:4096]
    except OSError:
        return False
    return content.startswith(CACHE_TAG) and b'created by cargo' in content


# Inspection

def read_at(directory, name, size):
    descriptor = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=directory)
    try:
        return os.read(descriptor, size)
    finally:
        os.close(descriptor)


def lock_profiles(root):
    """Hold every Cargo lock in the folder, so that no build can be running."""
    import fcntl  # POSIX only; nothing else here needs it.
    held, profiles = [], set()
    try:
        # A profile is directly under the folder, or one level down for a target triple.
        for pattern in ('*', '*/*'):
            for directory in sorted(root.glob(pattern)):
                first = directory.relative_to(root).parts[0]
                if directory.is_symlink() or not directory.is_dir() or (pattern == '*/*' and first in NOT_TRIPLES):
                    continue
                for name in LOCKS:
                    try:
                        descriptor = os.open(directory / name, os.O_RDWR | os.O_NOFOLLOW)
                    except FileNotFoundError:
                        continue
                    held.append(descriptor)
                    try:
                        fcntl.flock(descriptor, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    except OSError as error:
                        if error.errno in (errno.EWOULDBLOCK, errno.EACCES):
                            raise Held(f'a Cargo build holds {directory.name}/{name}') from None
                        raise
                    profiles.add(str(directory.relative_to(root)))
        if not profiles:
            raise Held('no Cargo lock to hold')
        return held, profiles
    except BaseException:
        release(held)
        raise


def release(descriptors):
    for descriptor in descriptors:
        os.close(descriptor)


def inspect(root, root_fd, profiles):
    """Walk the folder without following links. Returns what closing must weigh."""
    device = os.fstat(root_fd).st_dev
    triples = {profile.split('/')[0] for profile in profiles if '/' in profile}
    foreign, binaries, size, seen = [], [], 0, set()

    def fail(error):
        raise Held(f'cannot read {error.filename}')

    for where, directories, files, here in os.fwalk('.', dir_fd=root_fd, follow_symlinks=False, onerror=fail):
        relative = os.path.normpath(where)
        parts = () if relative == '.' else tuple(relative.split(os.sep))
        names = set(directories) | set(files)
        if '.git' in names or {'HEAD', 'objects', 'refs'} <= names:
            raise Held(f'Git metadata in {relative}')
        profile = relative in profiles
        # Inside doc/, and inside deps/, build/ and the like, Cargo owns everything.
        base = 1 if parts and parts[0] in triples else 0
        owned = parts[base:base + 1] == ('doc',) or any(
            '/'.join(parts[:depth]) in profiles and parts[depth] in PROFILE_DIRS for depth in range(1, min(3, len(parts))))
        for name in sorted(names):
            info = os.stat(name, dir_fd=here, follow_symlinks=False)
            label = name if relative == '.' else f'{relative}/{name}'
            if info.st_dev != device:
                raise Held(f'{label} is on another filesystem')
            if stat.S_ISLNK(info.st_mode):
                target = Path(os.path.realpath(root / label))
                if not within(target, root):
                    raise Held(f'symlink leaves the folder: {label}')
                if not owned and not (profile and name.endswith('.dSYM')):
                    foreign.append(label)
                continue
            if stat.S_ISDIR(info.st_mode):
                continue  # Judged by the files inside it.
            if not stat.S_ISREG(info.st_mode):
                raise Held(f'special file: {label}')
            if (info.st_dev, info.st_ino) not in seen:
                seen.add((info.st_dev, info.st_ino))
                size += info.st_blocks * 512
            if owned or (not parts and name in TOP_FILES):
                continue
            if profile and name in LOCKS:
                continue
            if profile and os.path.splitext(name)[1] in ARTIFACT_SUFFIXES | {''}:
                binary = read_at(here, name, 4).startswith(BINARY_MAGIC)
                if binary:
                    binaries.append(label)
                if binary or os.path.splitext(name)[1]:
                    continue
            foreign.append(label)
    return {'foreign': sorted(foreign), 'binaries': sorted(binaries), 'bytes': size}


def open_paths():
    """(pid, path) for every file, directory, executable and mapping in use."""
    if sys.platform.startswith('linux'):
        found = []
        for process in Path('/proc').iterdir():
            if not process.name.isdigit():
                continue
            pid = int(process.name)
            links = [process / 'cwd', process / 'exe', process / 'root']
            try:
                links.extend((process / 'fd').iterdir())
                for line in (process / 'maps').read_text(errors='surrogateescape').splitlines():
                    if '/' in line:
                        found.append((pid, line[line.index('/'):]))
            except OSError:
                pass  # Exited, or another user's process.
            for link in links:
                try:
                    found.append((pid, os.readlink(link)))
                except OSError:
                    pass
        return found
    try:
        listing = subprocess.run(['lsof', '-nP', '-F', 'pn'], capture_output=True, timeout=300).stdout
    except (OSError, subprocess.SubprocessError) as error:
        raise Held(f'cannot list open files: {error}') from None
    found, pid = [], 0
    for line in listing.decode(errors='surrogateescape').splitlines():
        if line.startswith('p'):
            pid = int(line[1:])
        elif line.startswith('n/'):
            found.append((pid, line[1:]))
    return found


def require_idle(*roots):
    """Refuse if another process uses the folder. Our own open descriptor on it
    must be listed: that proves the listing works and spells the path our way."""
    proven = False
    for pid, name in open_paths():
        if not any(name == str(root) or name.startswith(f'{root}/') for root in roots):
            continue
        if pid != os.getpid():
            raise Held(f'in use by process {pid}')
        proven = True
    if not proven:
        raise Held('the open-file listing is incomplete')


def digest(stream):
    return hashlib.file_digest(stream, 'sha256').hexdigest()


def keep_files(root, names, destination):
    """Copy files out and read both copies back before anything is removed."""
    for name in names:
        target = destination / name
        target.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        with (root / name).open('rb') as source, target.open('xb') as copy:
            shutil.copyfileobj(source, copy)
            copy.flush()
            os.fsync(copy.fileno())
    verify_kept_files(root, names, destination)


def verify_kept_files(root, names, destination):
    for name in names:
        with (root / name).open('rb') as source, (destination / name).open('rb') as copy:
            if digest(source) != digest(copy):
                raise Held(f'copy of {name} does not match')


# Commands

def register(args):
    worktree, agent = require_claim(args.issue)
    for label in ('familiar', 'session'):
        if not getattr(args, label).strip():
            raise Held(f'--{label} must not be empty')
    review_by = date.fromisoformat(args.review_by) if args.review_by else date.today() + timedelta(days=REVIEW_DAYS)
    if review_by < date.today():
        raise Held('review date is in the past')
    path = normalize(args.path or worktree / 'target')
    check_location(path)
    identity = None
    if os.path.lexists(path):
        if not path.is_dir() or not has_cargo_tag(path):
            raise Held('path exists but Cargo did not create it')
        info = path.lstat()
        identity = [info.st_dev, info.st_ino]
    records, unreadable = load_all()
    if unreadable:
        raise Held(f'unreadable build records: {", ".join(unreadable)}')
    for other in records:
        if other['state'] == 'cleared':
            continue
        claimed = Path(other['path'])
        if claimed == path and other['state'] == 'active' and (other['issue'], other['session'], other['worktree']) == (
                args.issue, args.session, str(worktree)):
            identity = other['identity'] or identity  # Re-registering never adopts a replacement.
        elif within(path, claimed) or within(claimed, path):
            raise Held(f'path overlaps a folder owned by issue-{other["issue"]}: {claimed}')
    record = dict(path=str(path), issue=args.issue, familiar=args.familiar, session=args.session,
                  worktree=str(worktree), agent=agent, review_by=review_by.isoformat(),
                  registered_at=datetime.now(timezone.utc).isoformat(), identity=identity, state='active')
    save(record)
    print(json.dumps(record, indent=2))


def review_reasons(record):
    reasons = []
    if record['state'] == 'clearing':
        reasons.append('removal was interrupted')
    if not Path(record['worktree']).is_dir():
        reasons.append('its worktree is gone')
    problem = claim_problem(record['issue'], record['agent'])
    if problem:
        reasons.append(problem)
    if date.fromisoformat(record['review_by']) <= date.today():
        reasons.append(f'review date {record["review_by"]} reached')
    return reasons


def listing():
    """Read-only inventory. Being listed for review is never permission to delete."""
    records, unreadable = load_all()
    live = [record for record in records if record['state'] != 'cleared']
    active, review = [], []
    for record in live:
        row = {key: record[key] for key in ('path', 'issue', 'familiar', 'session', 'review_by')}
        row['exists'] = os.path.lexists(record['path'])
        if record['state'] == 'clearing':
            row['remainder'] = record['remainder']
        reasons = review_reasons(record)
        (review if reasons else active).append(dict(row, reasons=reasons) if reasons else row)
    known = {record['path'] for record in live}
    unowned = [str(tree / 'target') for tree in worktrees()
               if has_cargo_tag(tree / 'target') and str((tree / 'target').resolve()) not in known]
    return {'active': active, 'review': review, 'unregistered': unowned, 'unreadable_records': unreadable}


def close_one(record, args, evidence):
    path = Path(record['path'])
    if record['state'] == 'clearing':
        raise Held(f'an earlier removal was interrupted; review {record["remainder"]}')
    if not os.path.lexists(path):
        return {'result': 'absent'}
    check_location(path)
    if not has_cargo_tag(path):
        raise Held('no Cargo CACHEDIR.TAG')
    parent_fd = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY)
    root_fd = os.open(path.name, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent_fd)
    locks = []
    try:
        info = os.fstat(root_fd)
        identity = [info.st_dev, info.st_ino]
        if record['identity'] not in (None, identity):
            raise Held('the folder was replaced after it was registered')
        if info.st_uid != os.geteuid():
            raise Held('the folder belongs to another user')
        if info.st_dev != os.fstat(parent_fd).st_dev:
            raise Held('the folder is a mount point')
        locks, profiles = lock_profiles(path)
        found = inspect(path, root_fd, profiles)
        missing = sorted(set(args.keep) - set(found['foreign']) - set(found['binaries']))
        if missing:
            raise Held(f'--keep names no foreign file or final binary here: {", ".join(missing)}')
        stray = [name for name in found['foreign'] if name not in args.keep]
        if stray:
            raise Held(f'{len(stray)} files outside Cargo\'s layout, such as: {", ".join(stray[:5])}')
        shipped = [name for name in found['binaries']
                   if name.split('/')[-2] != 'debug' and name not in args.keep]
        if shipped and not args.discard_binaries:
            raise Held(f'final binaries need --keep or --discard-binaries: {", ".join(shipped[:5])}')
        require_idle(path)
        if not args.delete:
            return {'result': 'would clear', 'bytes': found['bytes'], 'keep': args.keep}

        if args.keep:
            destination = evidence / f'build-{record_file(path).stem[:8]}-{int(time.time())}'
            keep_files(path, args.keep, destination)
        # Move it aside in place first. A build that starts now gets a fresh
        # folder at the old path, instead of one disappearing underneath it.
        aside = path.with_name(f'.{path.name}.clearing-{os.urandom(6).hex()}')
        save(dict(record, state='clearing', identity=identity, remainder=str(aside)))
        os.rename(path.name, aside.name, src_dir_fd=parent_fd, dst_dir_fd=parent_fd)
        try:
            moved = os.stat(aside.name, dir_fd=parent_fd, follow_symlinks=False)
            if [moved.st_dev, moved.st_ino] != identity:
                raise Held('the folder changed during removal')
            again = inspect(aside, root_fd, profiles)
            if (again['foreign'], again['binaries']) != (found['foreign'], found['binaries']):
                raise Held('contents changed during removal')
            require_idle(path, aside)
            # A writer may have changed a log and closed it since the copy.
            if args.keep:
                verify_kept_files(aside, args.keep, destination)
        except BaseException:
            # Nothing is deleted yet, so put it back unless the path is taken.
            if not os.path.lexists(path):
                os.rename(aside.name, path.name, src_dir_fd=parent_fd, dst_dir_fd=parent_fd)
                save(record)
            raise
        shutil.rmtree(aside.name, dir_fd=parent_fd)
        save(dict(record, state='cleared', identity=identity, bytes=found['bytes'],
                  cleared_at=datetime.now(timezone.utc).isoformat()))
        result = {'result': 'cleared', 'bytes': found['bytes']}
        return dict(result, kept_in=str(destination)) if args.keep else result
    finally:
        release([*locks, root_fd, parent_fd])


def close(args, evidence_path):
    """Clear this task's own folders. Returns 1 if any had to be left alone."""
    worktree, _ = require_claim(args.issue)
    records, unreadable = load_all()
    if unreadable:
        raise Held(f'unreadable build records: {", ".join(unreadable)}')
    own = [record for record in records if record['state'] != 'cleared' and (
        record['issue'], record['session'], record['worktree']) == (args.issue, args.session, str(worktree))]
    if args.path:
        wanted = str(normalize(args.path))
        own = [record for record in own if record['path'] == wanted]
    if not own:
        raise Held('this session registered no build folder for this task here')
    if args.keep and len(own) != 1:
        raise Held('--keep needs --path when the task has several build folders')
    evidence = evidence_path(args.issue) if args.delete and args.keep else None
    rows = []
    for record in own:
        try:
            row = close_one(record, args, evidence)
        except (Held, OSError) as error:
            row = {'result': 'skipped', 'reason': str(error)}
        rows.append(dict(path=record['path'], **row))
    print(json.dumps({'mode': 'delete' if args.delete else 'dry run', 'folders': rows}, indent=2))
    return int(any(row['result'] == 'skipped' for row in rows))

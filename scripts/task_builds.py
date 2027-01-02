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
import tempfile
import time
from types import SimpleNamespace
import unicodedata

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


def record_name(path):
    return hashlib.sha256(os.fsencode(str(path))).hexdigest()[:32] + '.json'


def record_file(path):
    return records_dir() / record_name(path)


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
    directory = records_dir()
    if directory.is_symlink():
        raise Held('indirect registry')
    try:
        sources = sorted(item for item in directory.iterdir() if item.name.endswith('.json'))
    except FileNotFoundError:
        return records, unreadable
    for source in sources:
        try:
            if source.is_symlink() or not source.is_file():
                raise ValueError('indirect registration')
            raw = source.read_bytes()
            record = json.loads(raw)
            if directory / record_name(record['path']) != source or record['state'] not in ('active', 'clearing', 'cleared'):
                raise ValueError
            for key in ('issue', 'familiar', 'session', 'worktree', 'agent', 'review_by', 'identity'):
                record[key]
            date.fromisoformat(record['review_by'])
            if (not all(isinstance(record[key], str) and record[key] for key in
                        ('path', 'worktree', 'session', 'familiar', 'agent'))
                    or not Path(record['path']).is_absolute() or type(record['issue']) is not int
                    or (record['state'] == 'clearing' and not record.get('remainder'))):
                raise ValueError
            for key in ('identity', 'parent_identity'):
                pair = record.get(key)
                if pair is not None and (not isinstance(pair, list) or len(pair) != 2
                                         or any(type(i) is not int for i in pair)):
                    raise ValueError
            if record['state'] == 'active' and record.get('generation'):
                digest = hashlib.sha256(raw).hexdigest()
                receipt = journal(source.parent, digest, 'receipt')
                if receipt is not None:
                    approval = journal(directory, digest, 'approval')
                    if (not valid_approval(approval, record, digest, receipt['at'])
                            or not released(directory, record, digest, approval, receipt['at'])
                            or receipt.get('before') != record or receipt.get('digest') != digest
                            or receipt.get('after') != dict(record, state='cleared')):
                        raise ValueError('invalid reconciliation receipt')
                    record = receipt['after']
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


def claim_problem(issue, agent, common=None):
    """Why `agent` does not currently hold the claim on `issue`, or None."""
    try:
        lines = ((common or common_dir()) / 'agent-claims' / f'issue-{issue}').read_text().splitlines()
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


def claim_start(issue, agent):
    path = common_dir() / 'agent-claims' / f'issue-{issue}'
    if path.is_symlink() or path.parent.is_symlink():
        raise Held('indirect claim')
    fields = dict(line.split('=', 1) for line in path.read_text().splitlines() if '=' in line)
    if (fields.get('agent_id') != agent or fields.get('branch') != path.name
            or not fields.get('acquired_at', '').isdigit() or int(fields.get('expires_at', 0)) <= time.time()):
        raise Held('claim changed or incomplete')
    return int(fields['acquired_at'])


def current_generation(issue):
    path = common_dir() / 'task-claim-generations' / f'issue-{issue}'
    if path.is_symlink() or path.parent.is_symlink():
        raise Held('indirect claim generation')
    generation = path.read_text()
    if not re.fullmatch('[0-9a-f]{32}', generation):
        raise Held('invalid claim generation')
    return generation


def claim_generation(issue):
    path = common_dir() / 'agent-claims' / f'issue-{issue}'
    fields = {}
    for line in path.read_text().splitlines():
        key, sep, value = line.partition('=')
        if not sep or key in fields:
            raise Held('ambiguous claim')
        fields[key] = value
    generation = fields.get('generation')
    if generation is not None and current_generation(issue) != generation:
        raise Held('claim generation mismatch')
    return generation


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
    acquired = claim_start(args.issue, agent)
    generation = claim_generation(args.issue)
    parent_identity = identity_of(path.parent) if path.parent.is_dir() else None
    for other in records:
        if other['state'] == 'cleared':
            continue
        claimed = Path(other['path'])
        if claimed == path and other['state'] == 'active' and (other['issue'], other['session'], other['worktree']) == (
                args.issue, args.session, str(worktree)):
            if other['agent'] != agent:
                raise Held('registration belongs to another agent')
            acquired = other.get('claim_start')
            generation = other.get('claim_generation')
            if other['identity']:
                parent_identity = other.get('parent_identity')
            identity = other['identity'] or identity  # Re-registering never adopts a replacement.
        elif overlapping(path, claimed):
            raise Held(f'path overlaps a folder owned by issue-{other["issue"]}: {claimed}')
    record = dict(path=str(path), issue=args.issue, familiar=args.familiar, session=args.session,
                  worktree=str(worktree), agent=agent, review_by=review_by.isoformat(),
                  registered_at=datetime.now(timezone.utc).isoformat(), identity=identity, state='active')
    record['claim_start'] = acquired
    record['claim_generation'] = generation
    record['generation'] = os.urandom(16).hex()
    record['parent_identity'] = parent_identity
    save(record)
    print(json.dumps(record, indent=2))


def review_reasons(record, common=None):
    reasons = []
    if record['state'] == 'clearing':
        reasons.append('removal was interrupted')
    if not Path(record['worktree']).is_dir():
        reasons.append('its worktree is gone')
    problem = claim_problem(record['issue'], record['agent'], common)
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


def identity_of(path):
    info = path.lstat()
    return [info.st_dev, info.st_ino]


def folded(name):
    return unicodedata.normalize('NFD', name).casefold()


def overlapping(left, right):
    left, right = Path(folded(str(left))), Path(folded(str(right)))
    return within(left, right) or within(right, left)


def observation(record):
    """An absent leaf is distinct from an unavailable parent or volume."""
    path = Path(record['path'])
    try:
        if not path.is_absolute() or path.resolve() != path:
            return 'unknown', None, 'indirect or noncanonical path'
        parent = identity_of(path.parent)
        if record.get('parent_identity') not in (None, parent):
            return 'unknown', None, 'parent identity changed'
        try:
            current = identity_of(path)
        except FileNotFoundError:
            leaf = folded(path.name)
            for item in path.parent.iterdir():
                key = folded(item.name)
                if key == leaf or key.startswith('.' + leaf + '.clearing-'):
                    return 'unknown', None, 'alias or clearing remainder'
            return 'absent', None, None
        if not path.is_dir() or path.is_symlink():
            return 'unknown', current, 'not a direct directory'
        if record['identity'] and current != record['identity']:
            return 'replaced', current, 'directory identity changed'
        return 'present', current, None
    except (OSError, RuntimeError) as exc:
        return 'unknown', None, f'cannot verify storage: {exc}'


def rows():
    common = common_dir()
    records, bad = load_all()
    for name in bad:
        yield dict(status='unknown', record=name, reasons=['unreadable record'])
    known = set()
    for record in records:
        if record['state'] == 'cleared':
            continue
        known.add(record['path'])
        reasons = review_reasons(record, common)
        status, observed, problem = observation(record)
        if problem:
            reasons.append(problem)
        if record['state'] == 'clearing' or 'remainder' in record:
            status = 'interrupted'
        elif status == 'present':
            status = 'orphaned' if not Path(record['worktree']).is_dir() or claim_problem(
                record['issue'], record['agent'], common) else 'active'
        raw = (common / 'task-builds' / record_name(record['path'])).read_bytes()
        if json.loads(raw) != record:
            raise Held('registration changed, restart the report')
        if status == 'absent' and not (record.get('generation') and record.get('parent_identity') and record['identity']):
            reasons.append('missing recorded identity, preserve for owner review')
        yield dict(record, status=status, observed=observed, reasons=reasons,
                   digest=hashlib.sha256(raw).hexdigest())
    for tree in worktrees():
        target = tree / 'target'
        if str(target) in known:
            continue
        try:
            observed = identity_of(target)
        except FileNotFoundError:
            continue
        except OSError:
            observed = None
        tagged = observed and not target.is_symlink() and has_cargo_tag(target)
        yield dict(status='unregistered' if tagged else 'unknown', worktree=str(tree),
                   path=str(target), observed=observed, reasons=['unregistered target'])


def report(args):
    if not 1 <= args.limit <= 200:
        raise Held('limit must be 1 through 200')
    selected = [r for r in rows() if (args.issue is None or r.get('issue') == args.issue)
                and (args.session is None or r.get('session') == args.session)]
    page_digest = hashlib.sha256(json.dumps([args.issue, args.session, selected], sort_keys=True).encode()).hexdigest()
    start = 0
    if args.cursor:
        prior, _, offset = args.cursor.partition(':')
        if prior != page_digest or not re.fullmatch('[0-9]{1,10}', offset) or int(offset) >= len(selected):
            raise Held('invalid or stale cursor, restart the report')
        start = int(offset)
    end = start + args.limit
    return dict(total=len(selected), rows=selected[start:end],
                next=f'{page_digest}:{end}' if end < len(selected) else None)


def warn_unresolved():
    # Do not scan every build tree or change allocator accounting.
    records, bad = load_all()
    count = sum(r['state'] != 'cleared' for r in records) + len(bad)
    if count:
        print(f'Warning: {count} unresolved build records. Review build-report before release.', file=sys.stderr)


def release_rows(issue, tree, agent):
    outstanding = [r for r in rows() if 'record' in r or r.get('issue') == issue
                   or r.get('worktree') == str(tree)]
    handoffs, unresolved = [], []
    for row in outstanding:
        if (row['status'] == 'absent' and row['issue'] == issue and row['agent'] == agent
                and row['worktree'] == str(tree)):
            request = SimpleNamespace(issue=issue, path=row['path'], session=row['session'], digest=row['digest'])
            approval = journal(records_dir(), row['digest'], 'approval')
            if (approval and row.get('claim_generation') and row['claim_generation'] == claim_generation(issue)
                    and row.get('claim_start') == claim_start(issue, agent)
                    and valid_approval(approval, absent_record(request), row['digest'], int(time.time()))):
                handoffs.append(row)
                continue
        unresolved.append(row)
    return unresolved, handoffs


def preflight(issue):
    unresolved, handoffs = release_rows(issue, *require_claim(issue))
    print(json.dumps(dict(issue=issue, unresolved=unresolved, approved=handoffs), indent=2))
    return int(bool(unresolved))


def release_manifest(issue, at):
    # Called by the locked claim client. The client alone publishes the result.
    tree = Path(git('rev-parse', '--show-toplevel')).resolve()
    agent = caller(tree)
    unresolved, handoffs = release_rows(issue, tree, agent)
    if unresolved:
        raise Held('unresolved builds, run build-preflight before release')
    if not handoffs:
        return None
    if require_claim(issue) != (tree, agent):
        raise Held('claim changed during release')
    start = claim_start(issue, agent)
    generation = claim_generation(issue)
    if not generation or any(row['claim_generation'] != generation for row in handoffs):
        raise Held('registration generation mismatch')
    bindings = {}
    for row in handoffs:
        digest = row['digest']
        approval = journal(records_dir(), digest, 'approval')
        if not approval['at'] <= at < approval['expires']:
            raise Held('approval outside release window')
        bindings[digest] = approval
    return dict(generation=generation, issue=issue, agent=agent, worktree=str(tree),
                claim_start=start, at=at, approvals=bindings)


def released(directory, record, digest, approval, at):
    generation = record.get('claim_generation')
    if not isinstance(generation, str) or not re.fullmatch('[0-9a-f]{32}', generation):
        return False
    proof = journal(directory, generation, 'release')
    return (proof is not None and proof.get('generation') == generation
            and all(proof.get(k) == record[k] for k in ('issue', 'agent', 'worktree', 'claim_start'))
            and isinstance(proof.get('approvals'), dict) and proof['approvals'].get(digest) == approval
            and type(proof.get('at')) is int and approval['at'] <= proof['at'] <= at)


def valid_approval(value, record, digest, at):
    return (isinstance(value, dict) and value.get('before') == record and value.get('digest') == digest
            and type(value.get('at')) is int and type(value.get('expires')) is int and type(at) is int
            and value['at'] <= at < value['expires'] and value['expires'] - value['at'] == 3600)


def journal(directory, digest, kind):
    path = directory / f'{digest}.{kind}'
    try:
        info = path.lstat()
    except FileNotFoundError:
        return None
    if not stat.S_ISREG(info.st_mode) or info.st_uid != os.geteuid() or stat.S_IMODE(info.st_mode) != 0o400:
        raise ValueError('invalid journal ownership or mode')
    value = json.loads(path.read_bytes())
    if not isinstance(value, dict):
        raise ValueError('invalid build journal')
    return value


def publish_once(destination, payload, recheck):
    """One exclusive link commits the decision. A leftover partial never authorizes it."""
    with tempfile.NamedTemporaryFile(dir=destination.parent, suffix='.partial') as stream:
        stream.write(json.dumps(payload, sort_keys=True).encode())
        stream.flush()
        os.fchmod(stream.fileno(), 0o400)
        os.fsync(stream.fileno())
        recheck()
        os.link(stream.name, destination)
        try:
            fd = os.open(destination.parent, os.O_RDONLY | os.O_DIRECTORY)
            try:
                os.fsync(fd)
            finally:
                os.close(fd)
        except OSError as error:
            raise Held(f'{destination.name} committed, durability uncertain, inspect before retry') from error


def absent_record(args):
    path = Path(args.path)
    source = record_file(args.path)
    if not path.is_absolute() or str(path) != args.path or source.parent.is_symlink() or source.is_symlink():
        raise Held('expected exact direct absolute path and registration')
    records, bad = load_all()
    if bad:
        raise Held('unreadable registrations')
    raw = source.read_bytes()
    record = json.loads(raw)
    if hashlib.sha256(raw).hexdigest() != args.digest or record not in records:
        raise Held('stale or already reconciled registration')
    if (record['issue'], record['session'], record['path']) != (args.issue, args.session, args.path):
        raise Held('issue, session or path mismatch')
    if record['state'] != 'active' or 'remainder' in record:
        raise Held('interrupted or retired registration')
    if not record.get('generation') or not record.get('parent_identity') or not record['identity']:
        raise Held('unverified registration or storage identity')
    if record['identity'][0] != record['parent_identity'][0]:
        raise Held('mount boundary')
    for other in records:
        if other != record and other['state'] != 'cleared':
            if overlapping(path, other['path']):
                raise Held('overlapping registration')
    if observation(record)[0] != 'absent':
        raise Held('directory absence is unproven')
    return record


def reconcile(args):
    """The owner authorizes while claimed. Only a released claim permits commit."""
    record = absent_record(args)
    directory = records_dir()
    approving = args.command == 'build-approve'
    kind = 'approval' if approving else 'receipt'
    now = int(time.time())
    binding = dict(digest=args.digest, before=record)
    if approving:
        payload = dict(binding, at=now, expires=now + 3600)
    else:
        payload = dict(binding, after=dict(record, state='cleared'), at=now)

    def validate():
        if absent_record(args) != record or journal(directory, args.digest, kind) is not None:
            raise Held('stale registration or replay')
        claim = common_dir() / 'agent-claims' / f'issue-{args.issue}'
        if not claim.parent.is_dir() or claim.parent.is_symlink() or claim.is_symlink():
            raise Held('cannot verify claim registry')
        try:
            claim.with_name(f'@{claim.name}.takeover').lstat()
        except FileNotFoundError:
            pass
        else:
            raise Held('claim takeover in progress')
        if approving:
            worktree, agent = require_claim(args.issue)
            if ((str(worktree), agent) != (record['worktree'], record['agent'])
                    or record.get('claim_start') != claim_start(args.issue, agent)
                    or not record.get('claim_generation')
                    or record['claim_generation'] != claim_generation(args.issue)):
                raise Held('only the registering owner can approve')
        else:
            try:
                claim.lstat()
            except FileNotFoundError:
                pass
            else:
                raise Held('claim still present, require explicit release')
            approval = journal(directory, args.digest, 'approval')
            if (not valid_approval(approval, record, args.digest, now)
                    or not now <= time.time() < approval['expires']):
                raise Held('missing, mismatched or expired owner approval')
            if (current_generation(args.issue) != record.get('claim_generation')
                    or not released(directory, record, args.digest, approval, now)):
                raise Held('require matching explicit release receipt')
        if observation(record)[0] != 'absent':
            raise Held('directory changed during review')

    validate()
    if args.apply:
        publish_once(directory / f'{args.digest}.{kind}', payload, validate)
    return dict(action=kind, digest=args.digest, applied=args.apply)

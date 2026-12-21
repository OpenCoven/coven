#!/usr/bin/env python3
"""Run Coven Home on a Unix PTY with a private daemon and an offline Codex fixture.

--detached-only tests local CLI sessions, a CLI reply, and an unsent TUI draft
separately on hosts where Unix sockets are unavailable.
Requires Python 3.9+, pyte, git, and home_smoke.py alongside this script.
Example: python3 home_daemon_smoke.py target/debug/coven --screenshots ./frames
"""
import argparse
import base64
import fcntl
import json
import os
from pathlib import Path
import pty
import select
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import time

sys.dont_write_bytecode = True
from home_smoke import GraphicsStream, controlling_tty, snapshot

SEED = "Review edge cases"
PROMPT = "Check this session"
REPLY = "Offline reply received."
DRAFT = "Draft remains local"

def stop_process(proc):
    if proc.poll() is None:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        proc.wait(timeout=5)


def exercise(binary, env, project, captures, detached_only=False, resume=False):
    import pyte
    cols, lines = 126, 40
    rail_width = cols // 4

    def rail_label(title, width=rail_width):
        return title if len(title) <= width - 10 else title[:width - 11] + "…"

    screen = pyte.Screen(cols, lines)
    stream = pyte.ByteStream(screen)
    graphics = env["TERM"] == "xterm-kitty"
    if graphics:
        stream = GraphicsStream(stream, screen)
    master, slave = pty.openpty()
    attrs = termios.tcgetattr(slave)
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", lines, cols, 0, 0))
    proc = None

    def send(data):
        if os.write(master, data) != len(data):
            raise RuntimeError("Short PTY write")

    # A session label can precede its lower border by a PTY read.
    # Match only frames the native loop has finished presenting.
    pending = bytearray()
    clipboard = bytearray()
    osc52 = b"\x1b]52;c;"
    frame_end = b"\x1b[?2026l"

    def pump():
        if select.select([master], [], [], 0.05)[0]:
            data = os.read(master, 65536)
            cursor_query = b"\x1b[6n" in pending[-3:] + data
            pending.extend(data)
            clipboard.extend(data)
            end = pending.rfind(frame_end)
            if end >= 0:
                boundary = end + len(frame_end)
                stream.feed(bytes(pending[:boundary]))
                del pending[:boundary]
            if cursor_query:
                send(f"\x1b[{screen.cursor.y + 1};{screen.cursor.x + 1}R".encode())

    def expect(*labels, absent=(), timeout=10):
        until = time.monotonic() + timeout
        while time.monotonic() < until:
            pump()
            grid = "\n".join(screen.display)
            if proc.poll() is not None:
                raise AssertionError(f"TUI exited with status {proc.returncode}")
            if all(t in grid for t in labels) and all(t not in grid for t in absent):
                return
        raise AssertionError(f"Timed out waiting for {labels}, excluding {absent}")

    def resize(width, height):
        # Consume queued graphics at the dimensions they were drawn for.
        # A filter key can trigger more than one synchronized frame.
        deadline = time.monotonic() + 2
        while select.select([master], [], [], 0.04)[0]:
            if time.monotonic() >= deadline:
                raise AssertionError("PTY did not settle before resize")
            pump()
        screen.resize(lines=height, columns=width)
        fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", height, width, 0, 0))

    def click(label, button=0):
        for y, line in enumerate(screen.display, 1):
            if label in line:
                x = line.index(label) + len(label) // 2 + 1
                event = f"\x1b[<{button};{x};{y}".encode()
                send(event + b"M" + event + b"m")
                return
        raise AssertionError(f"Cannot click {label!r}")

    try:
        proc = subprocess.Popen([str(binary), "tui", "--native"], cwd=project,
                                env={**env, "SSH_CONNECTION": "fixture"},
                                stdin=slave, stdout=slave, stderr=slave,
                                preexec_fn=controlling_tty)
        expect("What are we working on?", "Settings", "Message Jev")
        if resume == "stream-review":
            send(b"\x1bOR")
            expect("Recent sessions", "Stream example")
            send(b"/Stream example\r")
            expect("1 / 1", "Stream example")
            send(b"\r")
            expect("Session review", "Stream example")
            click("Activity")
            expect("Timeline · newest first", "Reported reply")
            click("Reported reply")
            expect("A readable response.", absent=("text_delta",))
            snapshot(captures, "23-stream-review", screen)
        elif resume == "reopen":
            current = rail_label("Continue this discussion")
            expect(current)
            click(current)
            expect(PROMPT, REPLY, "Continue this discussion", "Second reply received.", "Message Jev", absent=("Read only",))
            assert not any(rail_label(PROMPT) in row[:rail_width] for row in screen.display)
            snapshot(captures, "19-restored-thread", screen)
        elif resume:
            current = rail_label(PROMPT)
            expect(current)
            click(current)
            expect("You", PROMPT, REPLY, "Message Jev", "•", absent=("Read only",))
            snapshot(captures, "17-resumed-chat", screen)
            send(b"Continue this discussion\r")
            expect("Second reply received.", PROMPT, REPLY, timeout=20)
            snapshot(captures, "18-follow-up", screen)
        if resume:
            send(b"\x04")
            until = time.monotonic() + 6
            while proc.poll() is None and time.monotonic() < until:
                pump()
            assert proc.returncode == 0 and termios.tcgetattr(master) == attrs
            return
        if not detached_only:
            rail_title = rail_label(SEED)
            expect(rail_title, "◫", "/coven", absent=("All projects",))
            if graphics:
                assert sum(p[-1]=="theme-border" and p[1] in (1,2,3) and p[0] < rail_width for p in screen.placements.values()) == 8
                rail = [p for p in screen.placements.values() if p[0] < rail_width]
                paths = {p[-1] for p in rail}
                for role in ("plus", "settings"):
                    assert any(f"/{role}/idle.png" in path for path in paths), (role, paths)
                cards = [p for p in rail if p[-1].endswith("/rail/card.png")]
                assert len(cards) == 9
                assert sum(p[2] * p[3] for p in cards) == (rail_width - 2) * 4
                assert any(p[1] == 7 and p[-1] == "codex.png" for p in rail)
                assert rail_title in screen.display[7]
            else:
                assert screen.display[5][1] == "╭" and screen.display[8][1] == "╰"
                assert rail_title in screen.display[6]
            snapshot(captures, "07-daemon-session", screen)
            click(rail_title)
            expect("Read only", SEED, "No captured reply", "Settings", "•", absent=("Review in browser",))
            snapshot(captures, "16-selected-chat", screen)
            resize(60, 18)
            expect(SEED, "Read only", absent=("Settings",))
            send(b"\x1b[17~")
            expect("Settings", rail_label(SEED, 26), "•")
            click(rail_label(SEED, 26))
            expect(SEED, "Read only", absent=("Settings",))
            resize(cols, lines)
            expect("Settings", SEED, "Read only")
            send(b"\x1b")
            expect("Message Jev", absent=("Read only",))
            click(rail_title, button=2)
            expect("Review in browser", "Attach for input")
            send(b"\x1b")
            expect(rail_title, absent=("Review in browser",))
        send(b"\x1bf")
        expect("Familiar · visual profile", "Silk")
        send(b"\x1b[C\r")
        expect("Message Silk", absent=("Familiar · visual profile",))
        if detached_only:
            send(DRAFT.encode())
            expect(DRAFT, absent=(REPLY,))
            snapshot(captures, "07-local-draft", screen)
        else:
            send(PROMPT.encode())
            expect(PROMPT, rail_title)
            send(b"\r")
            expect("You", PROMPT, REPLY, "Message Silk", timeout=20)
            send(DRAFT.encode())
            expect(DRAFT, REPLY, rail_title, "Silk")
            send(b"\x1b[17~")
            expect("◫", DRAFT, REPLY, absent=("Settings", rail_title))
            snapshot(captures, "14-chat-collapsed", screen)
            click("◫")
            expect(DRAFT, REPLY, rail_title, "Settings")
            snapshot(captures, "08-daemon-reply", screen)
            current = rail_label(PROMPT)
            expect(current)
            click(rail_title)
            expect("Read only", SEED, absent=(DRAFT,))
            assert any(rail_title in line and "•" in line for line in screen.display)
            click(current)
            expect(DRAFT, REPLY, absent=("Read only",))
            assert any(current in line and "•" in line for line in screen.display)
            send(b"\x1b[20~")  # F9
            expect("Exit focus", DRAFT, PROMPT, REPLY, absent=("Settings",))
            for label in ("You", REPLY, DRAFT):
                y, line = next((i, row) for i, row in enumerate(screen.display) if label in row)
                if graphics and label in (REPLY, DRAFT):
                    # The PNG underlay owns the rim. Check every cell on the
                    # label row instead of expecting overlapping border glyphs.
                    role = "/reply/plate.png" if label == REPLY else "/composer/"
                    spans = sorted((x, x + w) for x, top, w, h, _, z, _, key
                                   in screen.placements.values() if z == -2 and role in key and top <= y < top + h)
                    edge = 0
                    for left, right in spans:
                        assert left == edge and right > left, (label, spans)
                        edge = right
                    assert edge == cols and not line.startswith("│") and not line.endswith("│"), (label, spans)
                else:
                    assert line.startswith("│") and line.endswith("│"), (label, line)
            snapshot(captures, "09-focus", screen)
            canvas = {screen.buffer[y][x].bg for y in range(2, 16) for x in range(screen.columns)}
            assert len(canvas) == 1 and "default" not in canvas, canvas
            click("Exit focus")
            expect("Settings", DRAFT, REPLY)
            send(b"\x1bOR")  # F3
            expect("Recent sessions", SEED, "Connections", "Familiars", "Chats",
                   absent=("Providers", "Accounts", "Harnesses"))
            resize(144, 48)
            expect("Workspace", "Recent sessions", SEED)
            snapshot(captures, "12-workspace", screen)
            # Inspect the OSC 52 output in the private PTY, leaving the host clipboard alone.
            y, hero = next((i, row) for i, row in enumerate(screen.display, 1)
                           if PROMPT + " · Unbound" in row)
            x = hero.index(PROMPT + " · Unbound") + 1
            clipboard.clear()
            send(f"\x1b[<35;{x};{y}M".encode())
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline and b"\x07" not in clipboard.partition(osc52)[2]:
                pump()
            payload, terminator, _ = clipboard.partition(osc52)[2].partition(b"\x07")
            assert terminator, "Missing OSC 52 clipboard response"
            assert base64.b64decode(payload, validate=True) == PROMPT.encode(), payload
            click("◫")
            expect("Recent sessions", SEED, absent=("Workspace",))
            snapshot(captures, "15-sessions-collapsed", screen)
            send(b"\x1b[17~")  # F6
            expect("Workspace", "Connections")
            click("Connections")
            expect("Local harnesses", "Codex", "OpenAI", "Installed", "Not verified",
                   "coven setup codex", "Latest session")
            snapshot(captures, "11-connections", screen)
            send(b"/openai\r")
            expect("1 / 1", "Codex", absent=("Anthropic",))
            resize(cols, lines)
            expect("1 / 1", "Connections", "openai", absent=("Workspace", "Anthropic"))
            send(b"\r")
            expect("Local harnesses", "manages sign-in", "coven setup codex")
            click("Latest session")
            expect("Recent sessions", SEED)
            send(b"\x1b[D")
            expect("Local harnesses", "coven setup codex", "manages sign-in")
            send(b"\r")
            expect("1 / 1", "openai", "Codex", absent=("Anthropic",))
            send(b"1")
            expect("Recent sessions", SEED)
            send(b"\r")
            expect("Session review", "Overview", "Changes", "Activity", "Evidence",
                   absent=("Session record", "Reading session"))
            snapshot(captures, "10-review", screen)
            if graphics:
                assert any(p[-1] == "theme-border" for p in screen.placements.values())
            send(b".")
            expect("Go to", "Saved pages")
            if graphics:
                assert sum(p[-1] == "theme-border" for p in screen.placements.values()) == 16
            snapshot(captures, "13-menu", screen)
            send(b"\x1b")
            expect("Session review", "Overview", absent=("Go to",))
            click("Changes")
            expect("Changes", "File changes", absent=("Original request",))
            snapshot(captures, "20-changes", screen)
            click("Activity")
            expect("Timeline · newest first", "Process exited · code 0")
            snapshot(captures, "21-activity", screen)
            click("Evidence")
            expect("Evidence log", "Session details")
            snapshot(captures, "22-evidence", screen)
            click("Overview")
            expect("Session review", "Activity")
            send(b"\x1bOQ")  # F2
            expect(DRAFT, REPLY, "Settings")
        send(b"\x04")
        until = time.monotonic() + 6
        while proc.poll() is None and time.monotonic() < until:
            pump()
        if proc.returncode != 0 or termios.tcgetattr(master) != attrs:
            raise AssertionError(f"Unclean TUI exit, status {proc.returncode}")
    except Exception:
        print("\n".join(screen.display), file=sys.stderr)
        raise
    finally:
        if proc:
            stop_process(proc)
        os.close(master)
        os.close(slave)


def run(binary, root, captures, detached_only, graphics):
    home, project, tools = root / "home", root / "coven", root / "bin"
    env = {"TERM": "xterm-256color", "COLORTERM": "truecolor", "LANG": "C.UTF-8",
           "GIT_CONFIG_NOSYSTEM": "1", "GIT_TERMINAL_PROMPT": "0"}
    for key, path in {
        "HOME": home, "COVEN_HOME": home / ".coven", "PATH": tools,
        "TMPDIR": root / "tmp", "XDG_RUNTIME_DIR": root / "run",
        "XDG_DATA_HOME": home / ".local/share", "XDG_CONFIG_HOME": home / ".config",
        "XDG_CACHE_HOME": home / ".cache", "XDG_STATE_HOME": home / ".local/state",
    }.items():
        path.mkdir(mode=0o700, parents=True, exist_ok=True)
        env[key] = str(path)
    if graphics:
        env["TERM"] = "xterm-kitty"
    project.mkdir()
    git = shutil.which("git", path=os.defpath)
    if not git:
        raise RuntimeError("System git required")
    (tools / "git").symlink_to(git)
    subprocess.run([git, "init", "-q"], cwd=project, env=env, check=True, timeout=10)

    codex = tools / "codex"
    codex.write_text("""#!/bin/sh
case "$1" in
  --version|-V) printf '%s\\n' 'codex-cli 0.0.1'; exit 0 ;;
esac
# Direct CLI runs supply the prompt as an argument and keep a PTY open.
# Only drain stdin for the daemon's piped prompt.
if [ "$1" = exec ] && [ ! -t 0 ]; then
 /bin/cat >> fixture-stdin.txt
fi
printf '%s\\n' "$@" >> fixture-args.txt
case " $* " in
  *" resume "*) printf '%s\\n' 'codex' 'Second reply received.' ;;
  *) printf '%s\\n' 'OpenAI Codex v1' 'session id: 12345678-1234-4123-8123-123456789abc' '--------' 'codex' 'Offline reply received.' ;;
esac
""", encoding="utf-8")
    codex.chmod(0o700)

    def cli(*args):
        p = subprocess.run([str(binary), *args], env=env, cwd=project, timeout=15,
                           capture_output=True, text=True, stdin=subprocess.DEVNULL)
        if p.returncode:
            raise RuntimeError(f"coven {args!r} failed: {p.stderr} {p.stdout}")
        return p.stdout

    cli("run", "codex", "--detach", "--title", SEED, "--", "Seed fixture")
    sessions = json.loads(cli("sessions", "--json"))["sessions"]
    if not any(s["title"] == SEED and s["project_root"] == str(project) for s in sessions):
        raise AssertionError("CLI did not return the seed session")
    if detached_only:
        result = cli("run", "codex", "--title", PROMPT, "--", PROMPT)
        if REPLY not in result:
            raise AssertionError(f"Missing offline CLI fixture reply: {result[:400]}")
        exercise(binary, env, project, captures, detached_only=True)
        args = (project / "fixture-args.txt").read_text(encoding="utf-8")
        if args.count(PROMPT) != 1 or DRAFT in args or DRAFT in cli("sessions", "--json"):
            raise AssertionError(f"Unexpected fixture invocation: {args}")
        return

    with (root / "daemon.log").open("w+") as log:
        daemon = subprocess.Popen([str(binary), "daemon", "serve"], env=env, cwd=project,
                                  stdin=subprocess.DEVNULL, stdout=log, stderr=log,
                                  start_new_session=True)
        try:
            end = time.monotonic() + 15
            while time.monotonic() < end:
                if daemon.poll() is not None:
                    raise RuntimeError(f"Daemon exited with {daemon.returncode}")
                status = json.loads(cli("daemon", "status", "--json"))
                if status.get("ok") and status.get("pid") == daemon.pid:
                    break
                time.sleep(0.1)
            else:
                raise RuntimeError(f"Daemon health timeout: {status}")
            exercise(binary, env, project, captures)
            args = (project / "fixture-args.txt").read_text(encoding="utf-8")
            stdin = (project / "fixture-stdin.txt").read_text()
            if stdin.count(PROMPT) != 1 or PROMPT in args or DRAFT in args+stdin:
                raise AssertionError(f"Unexpected fixture invocation: {args}")
            sessions = cli("sessions", "--json")
            if SEED not in sessions or PROMPT not in sessions or DRAFT in sessions:
                raise AssertionError(f"Unexpected session inventory: {sessions[:1600]}")
            exercise(binary, env, project, captures, resume=True)
            exercise(binary, env, project, captures, resume="reopen")
            args = (project / "fixture-args.txt").read_text().splitlines()
            assert args.count("resume") == 1 and args.count("12345678-1234-4123-8123-123456789abc") == 1, args
            assert (project / "fixture-stdin.txt").read_text().count("Continue this discussion") == 1
            claude = tools / "claude"
            frames = [
                {"type": "text_delta", "text": "A readable "},
                {"type": "text_delta", "text": "response."},
                {"type": "result", "subtype": "success", "is_error": False, "result": "A readable response."},
            ]
            claude.write_text("#!/bin/sh\n/bin/cat <<'END'\n" + "\n".join(map(json.dumps, frames)) + "\nEND\n")
            claude.chmod(0o700)
            cli("run", "claude", "--title", "Stream example", "--", "Test stream")
            exercise(binary, env, project, captures, resume="stream-review")
            cli("daemon", "stop")
            daemon.wait(timeout=10)
            if json.loads(cli("daemon", "status", "--json"))["status"] != "stopped":
                raise AssertionError("Daemon remained active")
        except Exception:
            log.seek(0)
            print(log.read()[-1800:], file=sys.stderr)
            raise
        finally:
            stop_process(daemon)

if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Run with Python assertions enabled")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--screenshots", type=Path)
    parser.add_argument("--kitty", action="store_true", help="check layered project and session artwork")
    parser.add_argument("--detached-only", action="store_true",
                        help="test CLI sessions and an unsent TUI draft without starting a daemon")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="cov-h-", dir="/tmp") as tmp:
        run(args.binary.resolve(strict=True), Path(tmp).resolve(), args.screenshots, args.detached_only, args.kitty)
    if args.detached_only:
        print("PASS  Detached CLI session, CLI fixture reply, Silk, unsent TUI draft, clean TTY exit")
    else:
        print("PASS  Local daemon, Git project, session menu, Silk, offline reply, unsent draft, clean shutdown")

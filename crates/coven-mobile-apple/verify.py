"""Exercise only the packaged consumer and a disposable localhost host."""

import argparse
from pathlib import Path
import subprocess
import tempfile
import time


def run(package, simulator):
    with tempfile.TemporaryDirectory(prefix="coven-loopback-") as directory:
        fixture = Path(directory) / "fixture.json"
        command = [str(package / "mac")]
        if simulator:
            command = ["xcrun", "simctl", "spawn", simulator, str(package / "sim")]
        with subprocess.Popen([package / "host", fixture]) as host:
            try:
                deadline = time.monotonic() + 10
                while not fixture.exists():
                    if host.poll() is not None or time.monotonic() >= deadline:
                        raise RuntimeError("host fixture unavailable")
                    time.sleep(0.05)
                result = subprocess.run(
                    [*command, fixture], check=True, timeout=90, text=True, stdout=subprocess.PIPE
                )
                print(result.stdout, end="")
                if host.wait(timeout=10) or result.stdout.splitlines() != [
                    "PASS " + case for case in (
                        "wrong-pin", "wrong-device", "wrong-grant", "stale", "revoked",
                        "malformed", "persist", "cancel", "direct", "lost", "relay", "bad-reply",
                    )
                ] + ["PASS reconnect"] * 40:
                    raise RuntimeError("incomplete exchange")
            finally:
                if host.poll() is None:
                    host.kill()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("package", type=Path)
    parser.add_argument("--simulator", help="UDID of a booted disposable ARM64 simulator")
    args = parser.parse_args()
    run(args.package.resolve(), args.simulator)

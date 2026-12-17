"""Qualify the owner-local event subscription against installed Coven and Psyche binaries."""
import argparse
import hashlib
import json
from pathlib import Path
import runpy
import sqlite3
import subprocess
import tempfile
from contextlib import closing

HISTORICAL_SCHEMA_REFUSAL = "unsupported ward_audit schema fingerprint"


def checkpoint(db_path, key):
    with closing(sqlite3.connect(db_path.as_uri() + "?mode=ro", uri=True)) as db:
        return db.execute(
            "SELECT stream_id, sequence, epoch, checksum FROM coven_psyche_event_cursors_v1 WHERE adoption_key=?",
            (key,),
        ).fetchone()


def historical_issuer_refusal(home, previous_coven):
    """Prove that the former issuer refuses a store initialized by the current issuer."""
    refused = subprocess.run([previous_coven, "daemon", "serve"], env=home.env, cwd=home.root,
                             capture_output=True, timeout=15, check=False)
    expected = f"Error: {HISTORICAL_SCHEMA_REFUSAL}\n".encode()
    if refused.returncode != 1 or refused.stdout or refused.stderr != expected:
        raise AssertionError(f"unexpected historical issuer response (exit {refused.returncode})")
    return HISTORICAL_SCHEMA_REFUSAL


def qualify_predecessors(home, previous_coven, previous_psyche, coven, profile, query, dispatch, result):
    refusal = None
    if previous_coven:
        refusal = historical_issuer_refusal(home, previous_coven.resolve(strict=True))
    legacy_host = bool(previous_psyche)
    if previous_psyche:
        # The current issuer owns this current-generation store. Only the earlier
        # Psyche host is substituted to prove that event pages are negotiated.
        assert home.coven == coven
        legacy = previous_psyche.resolve(strict=True)
        profile["write_private"](home.bridge / "integration.json", json.dumps(
            {"executable": str(legacy), "executableSha256": profile["digest"](legacy)}))
        with home.running():
            assert home.action(query, 422) == "CAPABILITY_UNSUPPORTED"
            assert home.action(dispatch)["result"] == result and home.count() == 1
    return refusal, legacy_host


def main():
    if not __debug__:
        raise RuntimeError("event qualification requires Python assertions")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--profile", type=Path, required=True, help="Psyche's qualify_installed.py")
    parser.add_argument("--coven", type=Path, required=True)
    parser.add_argument("--psyche", type=Path, required=True)
    parser.add_argument("--previous-coven", type=Path, help="Earlier issuer that must refuse the current store")
    parser.add_argument("--previous-psyche", type=Path, help="Earlier digest-only binary to verify negotiation")
    args = parser.parse_args()
    profile = runpy.run_path(str(args.profile.resolve(strict=True)))
    coven = args.coven.resolve(strict=True)
    psyche = args.psyche.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="p97-", dir="/tmp") as tmp:
        root = Path(tmp)
        home = profile["Home"](root, coven, psyche)
        home.setup()
        key = profile["KEY"]
        db_path = home.home / "coven.sqlite3"
        with home.running() as original_pid:
            home.provision()
            counts = [home.count()]
            result = home.action(home.dispatch)["result"]
            counts.append(home.count())
            execution = result["executionId"]
            query = profile["command"]("events", adoptionKey=key, executionId=execution, limit=1, reset=False)
            first = home.action(query)
            assert first["checkpoint"]["sequence"] == 1 and first["observations"] == ["reserved"]
            committed = checkpoint(db_path, key)
            assert committed[:2] == (first["checkpoint"]["streamId"], 1)
            assert home.daemon("restart") != original_pid
            assert checkpoint(db_path, key) == committed
            second = home.action(query)
            assert second["checkpoint"]["sequence"] == 2 and second["observations"] == ["reserved", "result_available"]
            receipt = home.action(profile["command"]("settle", adoptionKey=key, result=result))
            receipt_file = root / "receipt.json"
            profile["write_private"](receipt_file, json.dumps(receipt))
            initial_verification = home.operator("verify", "--receipt", str(receipt_file))
            assert initial_verification["status"] == "verified"
            third = home.action(query)
            assert third["observations"] == ["reserved", "result_available", "receipt_verified"]
            assert third["checkpoint"]["sequence"] == 3 and third["hasMore"] is False
            foreign = "psyche-execution:" + ("0" * 26 if not execution.endswith("0" * 26) else "1" * 26)
            committed = checkpoint(db_path, key)
            assert home.action(dict(query, executionId=foreign), 409) == "ADOPTION_REPLAY_MISMATCH"
            assert checkpoint(db_path, key) == committed
            assert home.action(dict(query, limit=9), 400) == "VALIDATION_FAILED"
            assert home.action(query) == third
            # Age only the disposable subscriber's retained cursor with its canonical checksum.
            old = dict(third["checkpoint"], epoch=third["checkpoint"]["epoch"] - 1)
            canonical = json.dumps([key, old], sort_keys=True, separators=(",", ":")).encode()
            checksum = "sha256:" + hashlib.sha256(canonical).hexdigest()
            with closing(sqlite3.connect(db_path)) as db:
                with db:
                    changed = db.execute("UPDATE coven_psyche_event_cursors_v1 SET epoch=?,checksum=? WHERE adoption_key=?", (old["epoch"], checksum, key))
                    assert changed.rowcount == 1
            expired = checkpoint(db_path, key)
            assert home.action(query, 410) == "CURSOR_EXPIRED"
            assert checkpoint(db_path, key) == expired
            assert home.action(dict(query, reset=True)) == third
            assert checkpoint(db_path, key) == committed
            assert home.action(home.lookup)["receipt"] == receipt
            counts.append(home.count())
            assert counts == [0, 1, 1]
        assert not home.sock.exists()
        verified = home.operator("verify", "--receipt", str(receipt_file))
        assert verified["status"] == "verified"
        assert verified["receiptId"] == initial_verification["receiptId"] == receipt["baseReceipt"]["receiptId"]
        assert verified["result"] == receipt["result"]
        previous_refusal, legacy_host = qualify_predecessors(
            home, args.previous_coven, args.previous_psyche, coven, profile, query, home.dispatch, result)
        assert checkpoint(db_path, key) == committed
        assert home.operator("verify", "--receipt", str(receipt_file)) == verified
        report = dict(execution=execution, stream=third["checkpoint"]["streamId"],
                      sequences=[page["checkpoint"]["sequence"] for page in (first, second, third)],
                      receipt=verified["receiptId"], hostCounts=counts,
                      offlineVerified=True, refusedCheckpointPreserved=True,
                      expired="CURSOR_EXPIRED", foreign="ADOPTION_REPLAY_MISMATCH",
                      reset="same_prefix", previousIssuerRefusal=previous_refusal, legacyHost=legacy_host,
                      covenSha256=profile["digest"](coven), psycheSha256=profile["digest"](psyche))
        print(json.dumps(report, sort_keys=True))


if __name__ == "__main__":
    main()

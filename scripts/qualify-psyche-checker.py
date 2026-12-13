"""Correlate the installed v2 checker producer with both retained Psyche ledgers.

Run with a trusted checkout of Psyche's authenticated-automation profile. No
production home, project or credentials are used. The emitted digest pins are
historical evidence only. They cannot supply a missing agreement or live scope.
"""
import argparse
from contextlib import closing
import hashlib
import json
from pathlib import Path
import sqlite3
import sys
import tempfile


def require(condition, reason):
    if not condition:
        raise RuntimeError(reason)


def sha(data):
    return "sha256:" + hashlib.sha256(data).hexdigest()


def one(path, sql, *args):
    with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as db:
        rows = db.execute(sql, args).fetchall()
    require(len(rows) == 1, "missing or ambiguous durable correlation")
    return rows[0]


def activation(home, key):
    """Observe the accepted owner revision before a dispatch can issue a packet."""
    definition, digest, principal, grant = one(
        home.home / "coven.sqlite3",
        """SELECT d.definition_json,d.definition_digest,g.principal_id,g.request_digest
           FROM automation_definitions d JOIN automation_owner_grants g
           ON d.id=g.automation_id AND d.revision=g.revision
           WHERE d.id='outcome' AND d.revision=1 AND d.lifecycle_state='active'
           AND g.authority='owner_local' AND NOT EXISTS(
             SELECT 1 FROM automation_psyche_invocations_v1 WHERE adoption_key=?)""", key)
    definition = json.loads(definition)
    request = definition["authority"]["psycheRequest"]
    artifact = (home.project / "psyche-input.txt").read_bytes()
    require(request["text"].encode() == artifact, "input differs before dispatch")
    return (digest, principal, "owner-grant:" + grant, definition["familiarId"],
            definition["authority"]["capabilities"], request)


def correlate(home, profile, evidence, workers):
    packet, result, receipt, _, verified, *_ = evidence
    invocation = packet["invocation"]
    binding = packet["executionBinding"]
    base = binding["base"]
    require((base["automationId"], base["automationRevision"]) == ("outcome", 1),
            "wrong definition revision")
    require((base["definitionDigest"]["value"], binding["principal"]["principalId"],
             binding["principal"]["authorizationProofRef"], receipt["baseReceipt"]["identity"]["familiarId"],
             binding["capabilities"]["granted"], packet["request"]) == home.accepted,
            "packet differs from owner activation")
    require(invocation["audience"] == "psyche.automation.v1", "unexpected audience")
    for role, binary in workers.items():
        require(invocation["workerEnrollment"][role]["executableDigest"] == sha(binary.read_bytes()),
                "checker implementation differs")
    retained, attempt, terminal, receipt_id = one(
        home.home / "coven.sqlite3",
        """SELECT i.packet,i.attempt_id,r.result,r.receipt_id
           FROM automation_psyche_invocations_v1 i
           JOIN automation_psyche_results_v1 r USING(adoption_key)
           WHERE i.adoption_key=?""", profile.KEY)
    require(json.loads(retained) == packet and json.loads(terminal) == result
            and attempt == invocation["attemptId"] and receipt_id == verified["receiptId"],
            "producer correlation changed")
    execution, signed, complete = one(
        home.data / "automation.sqlite3",
        """SELECT execution,packet,receipt FROM reservations JOIN terminals USING(execution)
           WHERE producer=? AND invocation=? AND attempt=?""",
        invocation["producerInstance"], profile.KEY, attempt)
    # Psyche stores the canonical bytes. Its helper covers the fixture's ASCII
    # object keys and integer fields independently of the store serialization.
    digest = profile.pair.digest_json
    require(execution == result["executionId"] and sha(signed) == digest(packet)
            and sha(complete) == digest(receipt), "consumer reservation differs")
    profile.verify_outcome(home, packet, result, packet["request"]["expectedDigest"])
    require(verified["status"] == "verified" and verified["result"] == result,
            "independent host verification failed")
    return dict(packet=sha(signed), terminal=sha(complete), execution=execution, receipt=receipt_id,
                principal=digest([invocation["audience"], binding["principal"]]),
                familiar=digest(binding["familiar"]), workers=digest(invocation["workerEnrollment"]),
                artifact=sha(packet["request"]["text"].encode()),
                expected=packet["request"]["expectedDigest"], verdict=result["outcome"])


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    for name in ("profile", "coven", "psyche", "digest", "verifier"):
        cli.add_argument("--" + name, type=lambda arg: Path(arg).resolve(strict=True), required=True)
    cli.add_argument("--expectation", choices=("match", "mismatch"), required=True)
    cli.add_argument("--lose-dispatch-ack", action="store_true")
    args = cli.parse_args()
    sys.path.insert(0, str(args.profile))
    import qualify_outcome as profile

    class ObservedHome(profile.fixture.Home):
        def action(self, payload, expected=200):
            response = super().action(payload, expected)
            if (expected == 200 and payload["action"] == "coven.automations.definition.create.v1"
                    and payload["definition"]["id"] == "outcome"):
                self.accepted = activation(self, profile.KEY)
            return response

    workers = {"digest": args.digest, "verifier": args.verifier}
    match = args.expectation == "match"
    expected = profile.sha(profile.fixture.TEXT if match else "controlled mismatch")
    with tempfile.TemporaryDirectory(prefix="cq-", dir="/tmp") as scratch:
        home = ObservedHome(Path(scratch).resolve(), args.coven, args.psyche)
        home.setup()
        with home.running():
            baseline, _, _ = profile.seed_predecessors(home, workers)
        with home.running():
            evidence = profile.qualify(home, workers, baseline, expected, args.lose_dispatch_ack)
            pins = correlate(home, profile, evidence, workers)
            require(pins["verdict"] == ("succeeded" if match else "failed"), "wrong terminal verdict")
            profile.recover(home, workers, expected, evidence)
        profile.write_config(home, home.cfg, home.data, workers, True, outcome=True)
        with home.running():
            home.action(dict(action="coven.automations.definition.pause.v1", id="outcome",
                             expectedRevision=1, adoptionKey="pause:checker:one"))
            for revision, code in ((1, "REVISION_CONFLICT"), (2, "AUTHORITY_REQUIRED")):
                command = profile.command("dispatch", automationId="outcome", expectedRevision=revision,
                                          adoptionKey=f"dispatch:withdrawn:{revision}")
                profile.pair.expect_refusal(home, command, code)
            reopened = home.action(profile.command("lookup", adoptionKey=profile.KEY))
            require(reopened["receipt"] == evidence[2] and profile.counts(home) == [2, 2]
                    and profile.producer(home, profile.KEY) == evidence[5],
                    "withdrawal changed history or admitted another worker")
        profile.report("checker-history", **pins)


if __name__ == "__main__":
    main()

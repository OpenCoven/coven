"""Qualify the retention report operation and its owner mission against installed Coven and Psyche binaries.

Two journeys on disposable state, each printing one JSON line:

  operation  the retention-report.1 operation through the ordinary dispatch route: refused until the
             installed Psyche opts in, then one host entry, a signed receipt verified offline, and the
             same result and receipt after restart and after the opt-in is withdrawn.
  mission    an owner-submitted retention mission bound to its original Psyche attempt: refused until
             the daemon advertises the envelope, then one occurrence, one attempt and one host entry,
             read back through coven.automations.psyche.inspectMissionAttempt.v1 by its owner only.

Host entry counts are read from the Psyche executable, not from Coven.
"""
import argparse
from datetime import datetime, timedelta, timezone
import hashlib
import json
from pathlib import Path
import runpy
import tempfile
import time

TEXT = "Project: Control\nRequired retention: 17 days\nConfigured retention: 12 days\n"
REPORT = "Required retention: 17 days\nConfigured retention: 12 days\nRetention shortfall: 5 days\n"
OPERATION = "retention-report.1"
SCOPE = dict(kind="filesystem", root="project", path="retention.txt", access="read", recursive=False)
ENVELOPES_FLAG = "COVEN_EXPERIMENTAL_RETENTION_MISSIONS"
OPT_IN = "allowRetentionReport = true\n"


def find(value, key):
    """Every value stored under `key`, at any depth."""
    if isinstance(value, dict):
        for name, item in value.items():
            if name == key:
                yield item
            yield from find(item, key)
    elif isinstance(value, list):
        for item in value:
            yield from find(item, key)


def refusal(home, payload, status, code):
    """The message of the one expected refusal."""
    observed, reply = home.action_response(payload)
    error = reply.get("error") or {}
    assert (observed, error.get("code")) == (status, code), (payload["action"], observed, error)
    return error["message"]


class Journey:
    def __init__(self, profile, coven, psyche, root):
        self.fx = profile
        self.home = profile["Home"](root, coven, psyche)
        self.home.setup()
        profile["write_private"](self.home.project / "retention.txt", TEXT)

    def provision(self):
        """Register the disposable familiar and hand Psyche the producer pin. Returns the familiar's identity."""
        home, fx = self.home, self.fx
        registered = home.action(dict(action="coven.familiars.ledger.register.v1",
                                      adoptionKey="register:sage:canary", familiarId="sage"))
        fx["write_config"](home.cfg, home.data, home.sock, home.action(fx["command"]("pin")), allow_fresh=True)
        return dict(rootId=registered["rootId"], revisionId=registered["revision"]["revisionId"])

    def enroll(self):
        """Enroll the project folder as a checkout: a routine or mission is granted for an enrollment."""
        home = self.home
        self.fx["invoke"]([home.coven, "project", "create", "--name", "Retention", "--root", home.project],
                          env=home.env, cwd=home.root)

    def opt_in(self, enabled):
        """Set the installed Psyche's retention opt-in, which only its owner's config can grant."""
        text = self.home.cfg.read_text().replace(OPT_IN, "")
        assert text.count("allowFresh = true\n") == 1, "unexpected consumer config"
        if enabled:
            text = text.replace("allowFresh = true\n", "allowFresh = true\n" + OPT_IN)
        self.fx["write_private"](self.home.cfg, text)
        assert (OPERATION in self.home.operator("host-count")["operationDescriptors"]) is enabled

    def verify(self, receipt):
        path = self.home.root / "receipt.json"
        self.fx["write_private"](path, json.dumps(receipt))
        verified = self.home.operator("verify", "--receipt", str(path))
        assert verified["status"] == "verified" and verified["result"] == receipt["result"]
        assert verified["receiptId"] == receipt["baseReceipt"]["receiptId"]
        return verified["receiptId"]


def operation(journey):
    home, fx = journey.home, journey.fx
    key = fx["KEY"]
    with home.running():
        journey.provision()
        journey.enroll()
        weekday = ("MO", "TU", "WE", "TH", "FR", "SA", "SU")[(datetime.now(timezone.utc).weekday() + 1) % 7]
        home.action(dict(action="coven.automations.definition.create.v1", adoptionKey="create:retention:canary", definition=dict(
            schemaVersion=1, id="digest", name="Retention canary", status="ACTIVE",
            rrule=f"FREQ=WEEKLY;BYDAY={weekday};BYHOUR=4", timezone="utc", misfire="latest", overlap="forbid",
            timeoutMinutes=5, runtime="psyche", familiarId="sage", cwd=str(home.project),
            prompt="Report the retention shortfall.",
            authority=dict(actionType="analysis.read", riskClass="R0", capabilities=["analysis.read"], scopes=[SCOPE],
                           proposalSafe=False, psycheRequest=dict(operation="retention-report", text=TEXT)))))
        counts = [home.count()]
        # A host that has not opted in is refused before anything is reserved.
        journey.opt_in(False)
        refused = refusal(home, home.dispatch, 422, "CAPABILITY_UNSUPPORTED")
        refusal(home, home.lookup, 404, "NOT_FOUND")
        counts.append(home.count())
        journey.opt_in(True)
        dispatched = home.action(home.dispatch)
        result = dispatched["result"]
        assert result["report"] == REPORT
        assert dispatched["packet"]["executionBinding"]["runtime"]["descriptorVersion"] == OPERATION
        counts.append(home.count())
        receipt = home.action(fx["command"]("settle", adoptionKey=key, result=result))
        receipt_id = journey.verify(receipt)
        home.daemon("restart")
        assert home.action(home.dispatch)["result"] == result
        assert home.action(home.lookup)["receipt"] == receipt
        counts.append(home.count())
        # Withdrawing the opt-in stops new reports and leaves the retained one readable.
        journey.opt_in(False)
        assert home.action(home.dispatch)["result"] == result
        assert home.action(home.lookup)["receipt"] == receipt
        counts.append(home.count())
        assert counts == [0, 0, 1, 1, 1], counts
    assert journey.verify(receipt) == receipt_id, "the receipt must verify with the issuer stopped"
    return dict(journey="operation", descriptorVersion=OPERATION, execution=result["executionId"], receipt=receipt_id,
                hostCounts=counts, refusedWithoutOptIn=refused, offlineVerified=True, reopenedAfterOptOut=True)


def mission(journey):
    home, fx = journey.home, journey.fx

    def envelopes():
        catalog = json.loads(fx["invoke"](
            ["curl", "--disable", "--silent", "--show-error", "--max-time", "45", "--noproxy", "*",
             "--unix-socket", home.sock, "http://localhost/api/v1/capabilities"], env=home.env, cwd=home.root))
        (advertised,) = list(find(catalog, "missionEnvelopes"))
        return {entry["id"]: entry for entry in advertised}

    def submit(envelope, key):
        return dict(action="coven.automations.mission.submit.v1", adoptionKey=key,
                    familiar=familiar, envelope=envelope, project=dict(cwd=str(home.project)),
                    task=dict(statement="Report the retention shortfall.", prompt="Report the retention shortfall."),
                    limits=dict(timeoutMinutes=5), scopes=[SCOPE], validUntil=valid_until)

    valid_until = (datetime.now(timezone.utc) + timedelta(minutes=10)).strftime("%Y-%m-%dT%H:%M:%S.000Z")
    # The daemon reads its experimental flag at start. Without it the envelope is neither advertised nor accepted.
    home.env.pop(ENVELOPES_FLAG, None)
    with home.running():
        familiar = journey.provision()
        journey.enroll()
        journey.opt_in(True)
        assert OPERATION not in envelopes()
        home.env[ENVELOPES_FLAG] = "1"
        home.daemon("restart")
        envelope = envelopes()[OPERATION]
        home.env.pop(ENVELOPES_FLAG)
        home.daemon("restart")
        counts = [home.count()]
        unadvertised = refusal(home, submit(envelope, "mission:retention:unadvertised"), 422, "CAPABILITY_UNSUPPORTED")
        counts.append(home.count())
        home.env[ENVELOPES_FLAG] = "1"
        home.daemon("restart")

        body = submit(envelope, "mission:retention:canary")
        submitted = home.action(body)
        mission_id, occurrence = submitted["missionId"], submitted["occurrenceId"]
        get = dict(action="coven.automations.mission.get.v1", missionId=mission_id)
        deadline = time.monotonic() + 60
        while not (view := home.action(get))["terminal"]:
            assert time.monotonic() < deadline, f"mission stayed {view['state']}"
            time.sleep(0.5)
        assert view["state"] == "completed" and view["occurrenceId"] == occurrence, view
        (attempt,) = view["attempts"]
        assert attempt["state"] == "succeeded" and attempt["attemptNumber"] == 1
        principal = view["principal"]["principalId"]
        counts.append(home.count())

        report = home.action(dict(action="coven.automations.mission.report.v1", missionId=mission_id,
                                  expectedPrincipalId=principal))
        assert report["content"] == REPORT and report["principalId"] == principal
        retained = home.action(dict(fx["command"]("lookup"), adoptionKey="psyche:" + mission_id))
        receipt, packet = retained["receipt"], retained["packet"]
        assert packet["invocation"]["attemptId"] == attempt["attemptId"]
        assert receipt["result"]["report"] == REPORT
        assert report["artifact"]["ref"] == "psyche:receipt:" + receipt["baseReceipt"]["receiptId"]

        inspect = fx["command"]("inspectMissionAttempt", expectedPrincipalId=principal, missionId=mission_id,
                                attemptId=attempt["attemptId"])
        # Until the installed Psyche holds the receipt, the read must not claim verification.
        status, early = home.action_response(inspect)
        assert status != 200 or early["result"]["verdict"] != "verified", early
        before = (early.get("error") or {}).get("code") if status != 200 else early["result"]["verdict"]
        receipt_id = journey.verify(receipt)
        expected = dict(principalId=principal, missionId=mission_id, attemptId=attempt["attemptId"], verdict="verified",
                        receiptId=receipt_id, report=REPORT,
                        receiptDigest="sha256:" + receipt["baseReceipt"]["integrity"]["value"])
        assert home.action(inspect) == expected
        stranger = "principal:coven-local-owner:" + hashlib.sha256(principal.encode()).hexdigest()[:32]
        refusal(home, dict(inspect, expectedPrincipalId=stranger), 404, "NOT_FOUND")
        refusal(home, dict(inspect, attemptId=attempt["attemptId"] + "0"), 404, "NOT_FOUND")
        # The same submission is the same mission: no second occurrence, attempt or host entry.
        assert home.action(body)["missionId"] == mission_id
        home.daemon("restart")
        again = home.action(get)
        assert again["attempts"] == view["attempts"] and again["occurrenceId"] == occurrence
        assert home.action(inspect) == expected
        counts.append(home.count())
        assert counts == [0, 0, 1, 1], counts
    return dict(journey="mission", envelope=OPERATION, mission=mission_id, occurrence=occurrence,
                attempt=attempt["attemptId"], receipt=receipt_id, hostCounts=counts, refusedWhenUnadvertised=unadvertised,
                inspectBeforeHostVerification=before, wrongOwner="NOT_FOUND", wrongAttempt="NOT_FOUND",
                replayedSubmission="same_mission")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--profile", type=Path, required=True, help="Psyche's qualify_installed.py")
    parser.add_argument("--coven", type=Path, required=True)
    parser.add_argument("--psyche", type=Path, required=True)
    parser.add_argument("--only", choices=("operation", "mission"))
    args = parser.parse_args()
    if not __debug__:
        parser.error("qualification requires enabled Python assertions")
    profile = runpy.run_path(str(args.profile.resolve(strict=True)))
    coven, psyche = args.coven.resolve(strict=True), args.psyche.resolve(strict=True)
    identities = dict(covenSha256=profile["digest"](coven), psycheSha256=profile["digest"](psyche))
    for run in (operation, mission):
        if args.only in (None, run.__name__):
            with tempfile.TemporaryDirectory(prefix="p1886-", dir="/tmp") as root:
                report = run(Journey(profile, coven, psyche, Path(root).resolve()))
            print(json.dumps(dict(report, **identities), sort_keys=True), flush=True)


if __name__ == "__main__":
    main()

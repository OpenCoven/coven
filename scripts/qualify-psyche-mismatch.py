"""Qualify what the owner sees when the installed Psyche is not the one Coven has pinned.

Three cases on disposable state, each printing one JSON line:

  digest      the pinned digest differs from the executable
  unpinned    psyche-bridge/integration.json is missing
  newer-host  the pinned executable advertises only a later profile major (a stand-in; no Psyche does yet)

Each case runs twice. Before anything is dispatched, the dispatch must be refused with 422
CAPABILITY_UNSUPPORTED, reserve nothing and make no host entry, and the same adoption key must dispatch
once the pin is repaired. After a dispatch, events, a dispatch replay and settle must each be refused
with a coded error, the retained attempt must stay readable through lookup, and events and settle must
work again once the pin is repaired, still with one host entry.

The code and message of every refusal are printed. Host entry counts are read from the Psyche
executable, not from Coven.
"""
import argparse
import json
from pathlib import Path
import runpy
import stat
import sys
import tempfile

CASES = ("digest", "unpinned", "newer-host")
NEWER_HOST = """#!/bin/sh
# Stand-in for a Psyche that advertises only a later profile major.
echo '{"status":"observed","audience":"psyche.automation.v1","profile":"coven.psyche.invocation.v2",\
"freshAdmission":"coven.psyche.host-admission.v2","count":0,\
"eventProfile":"psyche.automation.events.page.v2","operationDescriptors":[]}'
"""


def refused(home, payload):
    """The status, code and message of a request that must not succeed."""
    status, reply = home.action_response(payload)
    error = reply.get("error")
    assert status != 200, (payload["action"], "was accepted by a mismatched installation")
    assert isinstance(error, dict) and isinstance(error.get("code"), str), (payload["action"], status, reply)
    return dict(status=status, code=error["code"], message=error.get("message"))


class Case:
    def __init__(self, fixture, coven, psyche, name):
        self.fx, self.coven, self.psyche, self.name = fixture, coven, psyche, name

    def pin(self, home, executable, sha256=None):
        record = dict(executable=str(executable), executableSha256=sha256 or self.fx["digest"](executable))
        self.fx["write_private"](home.bridge / "integration.json", json.dumps(record))

    def mismatch(self, home):
        if self.name == "digest":
            self.pin(home, self.psyche, "0" * 64)
        elif self.name == "unpinned":
            (home.bridge / "integration.json").unlink()
        else:
            stand_in = home.root / "psyche-next"
            stand_in.write_text(NEWER_HOST)
            stand_in.chmod(stand_in.stat().st_mode | stat.S_IXUSR)
            self.pin(home, stand_in)

    def home(self, root):
        home = self.fx["Home"](root, self.coven, self.psyche)
        home.setup()
        return home

    def provision(self, home):
        # A refusal must come from the mismatched installation, so first give
        # the fixture's routine a valid checkout enrollment at activation.
        self.fx["invoke"]([self.coven, "project", "create", "--name", "Mismatch", "--root", home.project],
                          env=home.env, cwd=home.root)
        home.provision()

    def before_dispatch(self, root):
        home = self.home(root)
        with home.running():
            self.provision(home)
            counts = [home.count()]
            self.mismatch(home)
            first = refused(home, home.dispatch)
            assert (first["status"], first["code"]) == (422, "CAPABILITY_UNSUPPORTED"), first
            nothing = refused(home, home.lookup)
            assert (nothing["status"], nothing["code"]) == (404, "NOT_FOUND"), nothing
            counts.append(home.count())
            self.pin(home, self.psyche)
            home.action(home.dispatch)
            counts.append(home.count())
            assert counts == [0, 0, 1], counts
        return dict(dispatch=first, hostCounts=counts)

    def after_dispatch(self, root):
        home, command, key = self.home(root), self.fx["command"], self.fx["KEY"]
        with home.running():
            self.provision(home)
            result = home.action(home.dispatch)["result"]
            events = command("events", adoptionKey=key, executionId=result["executionId"], limit=1, reset=False)
            settle = command("settle", adoptionKey=key, result=result)
            page = home.action(events)
            retained = home.action(home.lookup)
            counts = [home.count()]
            self.mismatch(home)
            refusals = dict(events=refused(home, events), dispatch=refused(home, home.dispatch),
                            settle=refused(home, settle))
            assert home.action(home.lookup) == retained, "the retained attempt changed while mismatched"
            counts.append(home.count())
            self.pin(home, self.psyche)
            resumed = home.action(events)
            assert resumed["checkpoint"]["streamId"] == page["checkpoint"]["streamId"], "the event stream was replaced"
            assert resumed["observations"][:len(page["observations"])] == page["observations"], resumed
            assert home.action(home.dispatch)["result"] == result
            receipt = home.action(settle)
            assert home.action(home.lookup)["receipt"] == receipt
            counts.append(home.count())
            assert counts == [1, 1, 1], counts
        return dict(refusals, hostCounts=counts)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--profile", type=Path, required=True, help="Psyche's qualify_installed.py")
    parser.add_argument("--coven", type=Path, required=True)
    parser.add_argument("--psyche", type=Path, required=True)
    parser.add_argument("--only", choices=CASES, action="append")
    args = parser.parse_args(argv)
    fixture = runpy.run_path(str(args.profile.resolve(strict=True)))
    coven, psyche = args.coven.resolve(strict=True), args.psyche.resolve(strict=True)
    for name in args.only or CASES:
        case = Case(fixture, coven, psyche, name)
        with tempfile.TemporaryDirectory(prefix="cq-", dir="/tmp") as first, \
                tempfile.TemporaryDirectory(prefix="cq-", dir="/tmp") as second:
            before = case.before_dispatch(Path(first).resolve())
            after = case.after_dispatch(Path(second).resolve())
        print(json.dumps(dict(case=name, beforeDispatch=before, afterDispatch=after), sort_keys=True), flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())

"""Exercise producer denials and the legacy reservation with installed binaries."""

import copy
import json
import sys
import tempfile
from pathlib import Path

import qualify_installed as fixture
import qualify_pair as pair
import qualify_review as review
import placement_fixture


def qualify(home, workers, legacy):
    lane = review.ReviewLane(fixture.TEXT)
    if not legacy:
        lane.profile = "coven.psyche.role-catalog.v3"
        lane.extension = "psyche.automation.role-catalog.v3"
        lane.result_profile = "psyche.automation.role-catalog-result.v3"
        lane.selection = "a"
    review.prepare(home, workers, lane)
    if legacy:
        placement_fixture.provision(home, lane, workers, "a")
    policy = home.home / "psyche-placement-v3.json"
    original = json.loads(policy.read_bytes())
    tests = ["legacy", "missing", "missing-restart", "broken", "gap", "no-journal"] if legacy else [
        "empty-choices", "duplicate-choice", "extra-choice", "restricted", "wrong-vocabulary",
        "missing", "unauthorized", "disabled", "stale", "instance", "foreign-key", "inactive", "duplicate", "unknown",
        "other-order", "self", "changed-enrollment", "architect", "orchestrator",
    ]
    for case in tests:
        config = copy.deepcopy(original)
        builder = config["identities"][0]
        member = builder["roles"][0]
        if case == "unauthorized":
            config["requestDigest"] = pair.digest_json("different request")
        elif case == "disabled":
            config["enabled"] = False
        elif case == "stale":
            builder["identityDigest"] = pair.digest_json("changed")
        elif case == "foreign-key":
            builder["authorityKeyId"] = "foreign"
        elif case == "instance":
            builder["producerInstance"] = "other"
        elif case == "inactive":
            member["active"] = False
        elif case == "duplicate":
            builder["roles"].append(member)
        elif case == "unknown":
            config["choices"][0]["roleId"] = "not_present"
        elif case == "other-order":
            member["orderRole"] = "critic"
        elif case == "self":
            builder["familiarId"] = config["identities"][1]["familiarId"]
        elif case == "changed-enrollment":
            config["enrollment"]["workers"][0]["id"] = "mismatched"
        elif case in ("architect", "orchestrator"):
            builder.update(order="supreme", familiarId="supreme")
            for item in builder["roles"]:
                item["orderRole"] = case
        if case != "stale":
            config["choices"][0]["snapshotDigest"] = pair.digest_json(builder)
        if case == "empty-choices":
            config["choices"] = []
        elif case == "duplicate-choice":
            config["choices"][1] = config["choices"][0]
        elif case == "extra-choice":
            config["choices"].append(config["choices"][0])
        elif case in ("restricted", "wrong-vocabulary"):
            if case == "restricted":
                member["restriction"] = "restricted"
            else:
                builder["order"] = "unknown"
            config["choices"][0]["snapshotDigest"] = pair.digest_json(builder)
        journal = home.home / "psyche-placement-v3.owner"
        if case == "missing":
            policy.unlink()
        elif case == "missing-restart":
            home.daemon("restart")
        elif case == "broken":
            fixture.write_private(policy, "{")
        elif case == "gap":
            (journal / "reservation").rename(home.root / "held")
        elif case == "no-journal":
            (home.root / "held").rename(journal / "reservation")
            policy.unlink()
            journal.rename(home.root / "journal")
        else:
            placement_fixture.authorize(home, config)
        request = lane.command("dispatch", automationId="pair", expectedRevision=1,
                               adoptionKey="refusal:" + case)
        status, response = home.action_response(request)
        error = response.get("error") or response.get("reason") or {}
        pair.report("placement-refusal", case=case, http=status, code=error.get("code"),
                    attempts=pair.count_attempts(home), entries=lane.advertised(home)["counts"])
        fixture.require(status == 403 and error.get("code") == "AUTHORITY_REQUIRED"
                        and pair.count_attempts(home) == 0
                        and lane.advertised(home)["counts"] == [0, 0], "unexpected admission")
    if not legacy:
        placement_fixture.authorize(home, original)
        review.run(home, workers, lane, lane.advertised(home))


if __name__ == "__main__":
    binaries = Path(sys.argv[1]).resolve()
    for generic in (False, True):
        with tempfile.TemporaryDirectory(prefix="placement-", dir="/tmp") as scratch:
            root = Path(scratch).resolve() / "test"
            root.mkdir(mode=0o700)
            host = fixture.Home(root, binaries / "coven", binaries / "psyche")
            host.setup()
            with host.running():
                qualify(host, {k: binaries / f"psyche-{k}-worker" for k in review.ROLES}, generic)

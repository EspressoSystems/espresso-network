import json
from pathlib import Path

import netbench
import pytest
from fakes import (
    FAKE_EPOCH,
    FakeClock,
    FakeRunner,
    FakeSystem,
    awsb,
    completed,
    no_children,
)


def instance_types(supported: dict[str, bool]):
    body = {
        "InstanceTypes": [
            {"InstanceType": t, "NetworkInfo": {"EnaSrdSupported": s}}
            for t, s in supported.items()
        ]
    }
    return lambda _: completed(stdout=json.dumps(body))


def test_ena_express_is_refused_for_a_type_without_it():
    runner = FakeRunner()
    runner.respond(
        "describe-instance-types",
        instance_types({"c8gn.4xlarge": True, "c8g.large": False}),
    )
    with pytest.raises(awsb.Refused, match="not supported by c8g.large"):
        awsb.refuse_without_ena_express(
            runner, awsb.REGION, {"c8gn.4xlarge", "c8g.large"}
        )


def test_ena_express_is_allowed_when_every_type_has_it():
    runner = FakeRunner()
    runner.respond(
        "describe-instance-types",
        instance_types({"c8gn.4xlarge": True, "c8gn.xlarge": True}),
    )
    awsb.refuse_without_ena_express(
        runner, awsb.REGION, {"c8gn.4xlarge", "c8gn.xlarge"}
    )


def ena_fleet(tmp_path: Path, runner: FakeRunner) -> awsb.FleetState:
    clock = FakeClock(start=FAKE_EPOCH)
    fleet_dir = tmp_path.relative_to(Path.cwd())
    hosts = {
        "ctl": {"role": "ctl", "instance_id": "i-ctl"},
        "node0": {"role": "a2-consensus", "instance_id": "i-node0"},
        "node0-store0": {"role": "a2-store", "instance_id": "i-store0"},
        "node0-db": {"role": "a2-db", "instance_id": "i-db"},
    }
    netbench.write_json(fleet_dir / "fleet.json", {"hosts_info": hosts})
    return awsb.FleetState(
        FakeSystem(run=runner, clock=clock),
        awsb.RunConfig(tag="x", ena_express=True),
        fleet_dir,
        None,
        awsb.Interrupts(clock, no_children),
    )


def interfaces_runner(turns_on: bool) -> FakeRunner:
    """Hosts whose primary interfaces report ENA Express once it was turned on, if `turns_on`."""
    runner = FakeRunner()
    enabled: set[str] = set()

    def describe(_: list[str]):
        return completed(
            stdout=json.dumps(
                [
                    {
                        "NetworkInterfaceId": eni,
                        "Attachment": {
                            "DeviceIndex": 0,
                            "EnaSrdSpecification": {"EnaSrdEnabled": eni in enabled},
                        },
                    }
                    for eni in ("eni-node0", "eni-store0")
                ]
            )
        )

    def modify(argv: list[str]):
        assert json.loads(argv[argv.index("--ena-srd-specification") + 1]) == {
            "EnaSrdEnabled": True
        }
        if turns_on:
            enabled.add(argv[argv.index("--network-interface-id") + 1])
        return completed()

    runner.respond("describe-instances", describe)
    runner.respond("modify-network-interface-attribute", modify)
    return runner


def test_ena_express_turns_on_for_every_host(isolated: Path):
    runner = interfaces_runner(turns_on=True)
    awsb.enable_ena_express(ena_fleet(isolated, runner))
    describes = [c for c in runner.calls if "describe-instances" in c]
    assert describes and all(
        "i-node0" in c and "i-store0" in c and "i-ctl" not in c and "i-db" not in c
        for c in describes
    )
    for eni in ("eni-node0", "eni-store0"):
        assert runner.ran("modify-network-interface-attribute", eni)


def test_ena_express_that_stays_off_is_refused(isolated: Path):
    runner = interfaces_runner(turns_on=False)
    with pytest.raises(awsb.Refused, match="did not turn on for eni-node0, eni-store0"):
        awsb.enable_ena_express(ena_fleet(isolated, runner))


def test_ena_express_changes_the_config_hash():
    cfg = awsb.RunConfig(tag="x")
    plain = awsb.run_config_hash(cfg, [], {}, b"")
    express = awsb.run_config_hash(
        awsb.RunConfig(tag="x", ena_express=True), [], {}, b""
    )
    assert plain != express


def check(profile: str, mtu: int) -> None:
    awsb.check_latency_flags(
        profile, True, "bbr", mtu, "delay", awsb.JITTER_RATIO, True
    )


def test_ena_express_is_refused_without_latency_shaping():
    with pytest.raises(awsb.Refused, match="--ena-express needs --latency"):
        check("off", awsb.INTERNET_MTU)


def test_ena_express_is_refused_above_its_mtu():
    with pytest.raises(awsb.Refused, match="at most 8900 bytes: --mtu 9001"):
        check("decaf-2025", 9001)


def test_ena_express_is_allowed_with_shaping_at_its_mtu():
    check("decaf-2025", awsb.INTERNET_MTU)
    check("decaf-2025", awsb.ENA_EXPRESS_MAX_MTU)

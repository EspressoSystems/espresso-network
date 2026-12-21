"""`aws-bench --a2`: the a2 nodes' files, phases and AWS resources, and netbench's a2 API."""

import json
import threading
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit

import netbench
import pytest
from fakes import FakeClock, awsb, completed, fake_images, host_info

DOTENV = {
    "ESPRESSO_L1_PORT": "8545",
    "ESPRESSO_ETH_MNEMONIC": "eth mnemonic",
    "ESP_TOKEN_INITIAL_GRANT_RECIPIENT_ACCOUNT_INDEX": "0",
    "ESP_TOKEN_PROXY_ADDRESS": "0xtoken",
    "ESPRESSO_STAKE_TABLE_PROXY_ADDRESS": "0xstake",
    **{
        f"ESPRESSO_DEMO_NODE_{kind}_PRIVATE_KEY_{i}": f"{kind.lower()}-{i}"
        for kind in ("STAKING", "STATE", "X25519")
        for i in range(5)
    },
}
BUCKET = {"name": "espresso-bench-abc", "region": "eu-west-1", "vpc_endpoint": "vpce-1"}


def a2_cfg(nodes: int = 3, mode: str = "distributed", **kw: Any) -> Any:
    load = kw.pop("load", netbench.BenchConfig())
    load = netbench.BenchConfig(
        **{**vars(load), "submit_nodes": min(nodes, load.submit_nodes)}
    )
    return awsb.RunConfig(
        tag="x", nodes=nodes, query_nodes=nodes, a2=mode, load=load, **kw
    )


def parse_env(text: str) -> dict[str, str]:
    return dict(line.split("=", 1) for line in text.splitlines())


def a2_images() -> dict[str, Any]:
    return fake_images() | {
        name: {
            "ref": f"ghcr.io/x/{name}:t",
            "digest": f"sha256:{name}",
            "revision": None,
            "platforms": ["linux/amd64"],
        }
        for names in awsb.A2_MODE_BINARIES.values()
        for name in names
    }


def planned_hosts(cfg: Any) -> dict[str, Any]:
    """The hosts `plan_hosts` gives `cfg`, at addresses in plan order from 10.0.0.1."""
    return {
        h["name"]: host_info(h["name"], h["role"], i + 1)
        for i, h in enumerate(awsb.plan_hosts(cfg))
    }


@pytest.mark.parametrize(
    ("change", "flag"),
    [
        ({"nodes": 6, "query_nodes": 6}, "at most 5 nodes"),
        ({"prover": True}, "--prover"),
        ({"query_engine": "sqlite"}, "--query-engine sqlite"),
        ({"query_db": "rds", "db_modes": ("rds",)}, "--query-db"),
        ({"load": netbench.BenchConfig(clients=1)}, "--clients"),
    ],
)
def test_a2_refuses_what_it_does_not_run(change: dict[str, Any], flag: str):
    cfg = awsb.RunConfig(**{**vars(a2_cfg()), **change})
    with pytest.raises(awsb.Refused, match=flag):
        awsb.check_a2(cfg)


def test_an_a2_run_resolves_the_service_images_of_its_tag():
    refs = awsb.image_refs(a2_cfg())
    for name in awsb.A2_BINARIES:
        assert refs[name] == f"{awsb.GHCR_ORG}/{name}:x"
    assert "consensus-node" not in awsb.image_refs(awsb.RunConfig(tag="x"))
    validator = awsb.image_refs(a2_cfg(mode="validator"))
    assert validator["validator-node"] == f"{awsb.GHCR_ORG}/validator-node:x"
    assert "consensus-node" not in validator


def test_a_validator_fleet_runs_one_validator_node_host_per_node():
    hosts = awsb.plan_hosts(a2_cfg(nodes=2, mode="validator"))
    assert [(h["name"], h["role"]) for h in hosts[1:]] == [
        ("node0", "a2-validator"),
        ("node1", "a2-validator"),
    ]
    assert hosts[1]["root_mbps"] == awsb.A2_ROOT_MBPS
    assert hosts[1]["root_iops"] >= 4 * awsb.A2_ROOT_MBPS
    assert hosts[0]["instance_type"] == awsb.CTL_TYPE, "the config sets the ctl type"


def test_a_distributed_fleet_gives_each_node_its_own_hosts():
    cfg = a2_cfg(nodes=2, mode="distributed")
    hosts = awsb.plan_hosts(cfg)
    names = [h["name"] for h in hosts]
    assert names == [
        "ctl",
        "node0",
        "node0-store0",
        "node0-store1",
        "node0-store2",
        "node0-api",
        "node0-db",
        "node1",
        "node1-store0",
        "node1-store1",
        "node1-store2",
        "node1-api",
        "node1-db",
    ]
    by_name = {h["name"]: h for h in hosts}
    assert by_name["node1"]["role"] == "a2-consensus"
    assert by_name["node1-store2"]["instance_type"] == awsb.A2_STORE_TYPE
    assert by_name["node1-store2"]["root_mbps"] == awsb.A2_ROOT_MBPS
    assert by_name["node1-db"]["instance_type"] == awsb.A2_DB_TYPE
    assert awsb.has_postgres("a2-db")
    assert not any(awsb.has_postgres(h["role"]) for h in hosts if h["role"] != "a2-db")
    assert awsb.plan_peers(hosts).keys() == {"node0", "node1"}
    info = planned_hosts(cfg)
    assert awsb._node_names(info) == ["node0", "node1"]
    assert awsb._server_names(info)[:6] == [
        "node0",
        "node0-api",
        "node0-db",
        "node0-store0",
        "node0-store1",
        "node0-store2",
    ]
    assert awsb._postgres_names(info) == ["node0-db", "node1-db"]


def test_an_a2_host_keeps_only_the_payloads_of_its_retention():
    load = netbench.BenchConfig(steps=(100.0, 300.0), step_s=60)
    small = awsb.a2_root_gb(a2_cfg(mode="validator", load=load))
    assert small == awsb.NODE_ROOT_GB_MIN, "the ramp is less than the retention keeps"
    long = netbench.BenchConfig(steps=(100.0, 300.0), step_s=3600)
    kept_gb = 300 * awsb.A2_RETENTION_S / 1000
    assert awsb.a2_root_gb(a2_cfg(mode="validator", load=long)) == (
        awsb.RESERVED_GB + awsb.VALIDATOR_DISK_FACTOR * kept_gb
    )
    assert awsb.a2_root_gb(a2_cfg(mode="validator", root_gb="70")) == 70


def test_a_validator_node_keeps_its_store_on_its_root_volume():
    hosts = planned_hosts(a2_cfg(nodes=2, mode="validator"))
    node1 = awsb.render_a2_role_env(hosts["node1"], hosts, BUCKET, DOTENV)
    assert node1["ESPRESSO_NODE_PRIVATE_STAKING_KEY"] == "staking-1"
    assert node1["ESPRESSO_VALIDATOR_NODE_DATABASE"] == "sqlite:///data/a2/store.db"
    assert node1["ESPRESSO_VALIDATOR_NODE_PAYLOAD_STORE"] == "file:///data/a2/payloads"
    assert node1["ESPRESSO_VALIDATOR_NODE_UPLOAD_BEFORE_ACK"] == "true"
    assert node1["ESPRESSO_VALIDATOR_NODE_RETENTION"] == "10m"
    assert node1["ESPRESSO_VALIDATOR_NODE_BIND_ADDRESS"] == "10.0.0.3:9000"
    assert node1["ESPRESSO_VALIDATOR_NODE_PUBLIC_API_URL"] == "http://10.0.0.3:8080"
    assert node1["ESPRESSO_VALIDATOR_NODE_BOOTSTRAP"] == "http://10.0.0.2:8080"
    assert not any("PAYLOAD_URL" in key for key in node1)
    node0 = awsb.render_a2_role_env(hosts["node0"], hosts, BUCKET, DOTENV)
    assert "ESPRESSO_VALIDATOR_NODE_BOOTSTRAP" not in node0
    script = awsb.render_a2_start_sh("a2-validator", a2_images(), 32768)
    assert "--name validator-node" in script
    assert "postgres" not in script
    assert "mkdir -p /data/a2/payloads" in script


def test_a_distributed_node_wires_its_hosts_to_each_other():
    hosts = planned_hosts(a2_cfg(nodes=2, mode="distributed"))
    ip = {name: info["private_ip"] for name, info in hosts.items()}

    def env(name: str) -> dict[str, str]:
        return awsb.render_a2_role_env(hosts[name], hosts, BUCKET, DOTENV)

    consensus = env("node1")
    assert consensus["ESPRESSO_NODE_PRIVATE_X25519_KEY"] == "x25519-1"
    assert consensus["ESPRESSO_CONSENSUS_API_ADDRESS"] == f"{ip['node1']}:9978"
    assert consensus["ESPRESSO_CONSENSUS_PAYLOAD_ADDRESS"] == f"{ip['node1']}:9979"
    assert consensus["ESPRESSO_CONSENSUS_L1_PROVIDER"] == f"http://{ip['ctl']}:8545"
    assert (
        consensus["ESPRESSO_CONSENSUS_PUBLIC_API_URL"]
        == f"http://{ip['node1-api']}:8080"
    )
    store = env("node1-store2")
    assert store["ESPRESSO_STORE_SERVICE_DATABASE"].startswith(
        f"postgres://root:password@{ip['node1-db']}:"
    )
    assert store["ESPRESSO_STORE_SERVICE_CONSENSUS_API"] == f"{ip['node1']}:9978"
    assert store["ESPRESSO_STORE_SERVICE_CONSENSUS_PAYLOADS"] == f"{ip['node1']}:9979"
    assert (
        store["ESPRESSO_STORE_SERVICE_PAYLOAD_STORE"] == "s3://espresso-bench-abc/node1"
    )
    assert store["ESPRESSO_STORE_SERVICE_ADDRESS"] == "0.0.0.0:8070"
    assert store["ESPRESSO_STORE_SERVICE_RETENTION"] == "10m"
    assert (
        store["ESPRESSO_STORE_SERVICE_PAYLOAD_URL"]
        == "https://espresso-bench-abc.s3.eu-west-1.amazonaws.com"
    )
    assert store["aws_region"] == "eu-west-1"
    assert not any(key.startswith("ESPRESSO_NODE_PRIVATE") for key in store)
    api = env("node1-api")
    assert api["ESPRESSO_API_SERVICE_STORE"] == ",".join(
        f"http://{ip[f'node1-store{j}']}:8070" for j in range(3)
    )
    assert api["ESPRESSO_API_SERVICE_CONSENSUS_API"] == f"http://{ip['node1']}:9978"
    assert api["ESPRESSO_API_SERVICE_BOOTSTRAP"] == f"http://{ip['node0-api']}:8080"
    assert "ESPRESSO_API_SERVICE_BOOTSTRAP" not in env("node0-api")
    with pytest.raises(ValueError, match="a2-db"):
        env("node1-db")


def test_each_distributed_host_creates_only_its_own_containers():
    def created(role: str) -> list[str]:
        script = awsb.render_a2_start_sh(role, a2_images(), 32768)
        return [
            line.split("--name ")[1].split()[0]
            for line in script.splitlines()
            if "--name " in line
        ]

    assert created("a2-consensus") == ["consensus-node"]
    assert created("a2-store") == ["store-service"]
    assert created("a2-api") == ["api-service"]
    assert created("a2-db") == ["postgres"]
    store = awsb.render_a2_start_sh("a2-store", a2_images(), 32768)
    assert "ghcr.io/x/store-service:t@sha256:store-service" in store
    assert "--env-file /opt/bench/a2.env" in store
    assert "-v /data/a2:/data/a2" in store
    assert "--entrypoint" not in store


def test_a_distributed_node_starts_its_stores_then_consensus_then_its_api():
    store = awsb.start_command("a2-store")
    assert store.startswith("sudo docker start store-service && ")
    assert "/dev/tcp/127.0.0.1/8070" in store
    assert awsb.start_command("a2-consensus") == "sudo docker start consensus-node"
    assert awsb.start_command("a2-api") == "sudo docker start api-service"
    assert awsb.start_command("a2-validator") == "sudo docker start validator-node"
    assert awsb.consensus_container("a2-validator") == "validator-node"
    assert awsb.consensus_container("a2-consensus") == "consensus-node"
    assert awsb.FREEZE_CONTAINERS["a2-db"] == (), "Postgres stays up for the collection"


def test_a_distributed_fleet_reads_from_the_api_hosts_and_scrapes_every_store():
    hosts = planned_hosts(a2_cfg(nodes=2, mode="distributed"))
    ip = {name: info["private_ip"] for name, info in hosts.items()}
    topo = awsb.a2_topology(hosts)
    assert topo["nodes"] == {
        "node0": f"http://{ip['node0-api']}:8080",
        "node1": f"http://{ip['node1-api']}:8080",
    }
    assert netbench.metrics_urls(topo)["node1"] == f"http://{ip['node1']}:9090/metrics"
    stores = topo.get("store_metrics", {})
    assert len(stores) == 6
    assert stores["node1-store2"] == f"http://{ip['node1-store2']}:9091/metrics"


def test_a_validator_node_serves_the_store_metrics_with_the_others():
    topo = awsb.a2_topology(planned_hosts(a2_cfg(nodes=2, mode="validator")))
    assert topo.get("store_metrics") == netbench.metrics_urls(topo)


def test_a_distributed_fleet_renders_each_hosts_files(tmp_path: Path):
    cfg = a2_cfg(nodes=2, mode="distributed")
    hosts = planned_hosts(cfg)
    specs = awsb.plan_hosts(cfg)
    (tmp_path / "genesis.toml").write_bytes(
        (awsb.SCRIPT_DIR / "genesis.toml").read_bytes()
    )
    manifest = {
        "hosts": specs,
        "images": a2_images(),
        "memory_mib": {h["instance_type"]: 16384 for h in specs},
        "payload_bucket": BUCKET,
    }
    awsb.render_host_files(tmp_path, cfg, manifest, hosts)
    rendered = {
        name: sorted(p.name for p in (tmp_path / "hosts" / name).iterdir())
        for name in hosts
    }
    assert rendered["node1-db"] == ["pg.json", "start.sh"]
    assert rendered["node1-store0"] == ["a2.env", "start.sh"]
    assert rendered["node1"] == ["a2.env", "start.sh"]
    genesis = (tmp_path / "genesis.toml").read_text()
    assert genesis.count("[[stake_table.genesis]]") == 2
    assert f'p2p_addr = "{hosts["node1"]["private_ip"]}:9000"' in genesis


def test_a2_genesis_lists_one_demo_node_per_node_at_its_address():
    hosts = planned_hosts(a2_cfg(nodes=3, mode="validator"))
    template = (awsb.SCRIPT_DIR / "genesis.toml").read_bytes()
    genesis = awsb.render_a2_genesis(template, hosts).decode()
    assert genesis.count("[[stake_table.genesis]]") == 3
    addresses = [
        line.split('p2p_addr = "')[1].split('"')[0]
        for line in genesis.splitlines()
        if "p2p_addr" in line
    ]
    assert addresses == ["10.0.0.2:9000", "10.0.0.3:9000", "10.0.0.4:9000"]
    again = awsb.render_a2_genesis(genesis.encode(), hosts).decode()
    assert again == genesis, "rendering again replaces the nodes"


def test_a2_staking_uses_the_demo_keys_not_the_mnemonic():
    env = parse_env(
        awsb.render_a2_stake_env(
            planned_hosts(a2_cfg(nodes=2, mode="validator")), DOTENV
        )
    )
    assert "ESPRESSO_NODE_KEY_MNEMONIC" not in env
    assert env["ESPRESSO_DEMO_NODE_STAKING_PRIVATE_KEY_1"] == "staking-1"
    assert "ESPRESSO_DEMO_NODE_STAKING_PRIVATE_KEY_2" not in env
    assert env["ESPRESSO_DEMO_NODE_CLIQUENET_ADVERTISE_ADDRESS_1"] == "10.0.0.3:9000"


def test_a2_needs_no_orchestrator_or_relay():
    plan = awsb.support_plan("colocated", [], query_hosts=("node0", "node1"), a2=True)
    whats = [step["what"] for step in plan]
    assert "orchestrator healthcheck" not in whats
    assert "relay healthcheck" not in whats
    assert [s["host"] for s in plan if s["what"] == "pg_isready"] == ["node0", "node1"]


def test_an_a2_node_is_dead_when_any_of_its_containers_is():
    running = completed(stdout="running 0\nrunning 0\nrunning 0\n")
    exited = completed(stdout="running 0\nexited 101\nrunning 0\n")
    assert awsb.node_status(running) == ("running", 0)
    assert awsb.node_status(exited) == ("exited", 101)
    assert awsb.node_status(completed(stdout="running 0\n")) == ("running", 0)
    command = awsb.status_command(("store-service", "consensus-node", "api-service"))
    assert command.endswith("store-service consensus-node api-service")
    assert awsb.status_command(awsb.node_containers("a2-store")).endswith(
        " store-service"
    )
    assert (
        awsb.status_command(awsb.node_containers("query")) == awsb.NODE_STATUS_COMMAND
    )
    assert awsb.checked_containers("a2-db") == ("postgres",)
    assert awsb.checked_containers("a2-store") == ("store-service",)


def test_resetting_an_a2_host_wipes_its_data_and_postgres():
    assert "find /data/pg -mindepth 1 -delete" in awsb.reset_script("a2-db")
    store = awsb.reset_script("a2-store")
    assert "find /data/a2 -mindepth 1 -delete" in store
    assert "/data/pg" not in store


def test_the_sweep_empties_and_deletes_the_bucket_and_the_endpoint():
    plan = awsb.sweep_plan(
        [
            "arn:aws:s3:::espresso-bench-abc",
            "arn:aws:ec2:eu-west-1:1:vpc-endpoint/vpce-1",
            "arn:aws:ec2:eu-west-1:1:security-group/sg-1",
        ]
    )
    assert plan[0]["args"][:2] == ["ec2", "delete-vpc-endpoints"]
    assert plan[1] == {"action": "delete_bucket", "resource": "espresso-bench-abc"}
    assert plan[2]["action"] == "delete_security_group"


def test_the_tfvars_carry_the_a2_role(tmp_path: Path):
    cfg = a2_cfg()
    hosts = awsb.plan_hosts(cfg)
    tfvars = awsb.render_tfvars(
        cfg, tmp_path, "f", "me", hosts, "ssh", "1.2.3.4/32", "", "rev", "az", "ami"
    )
    assert {h["role"] for h in tfvars["hosts"].values()} == {
        "ctl",
        "a2-consensus",
        "a2-store",
        "a2-api",
        "a2-db",
    }


class Pool:
    """Answers each path from `replies`, recording requests."""

    def __init__(self, replies: dict[str, tuple[int, bytes]]) -> None:
        self.clock: netbench.Clock = FakeClock()
        self.closed = threading.Event()
        self.replies = replies
        self.requests: list[tuple[str, str, bytes | None]] = []

    def request(
        self,
        method: str,
        url: str,
        body: bytes | None = None,
        timeout: float = 10.0,
        hops: list[netbench.Hop] | None = None,
    ) -> tuple[int, bytes]:
        self.requests.append((method, url, body))
        status, data = self.replies[url]
        if hops is not None:
            hops.append(
                {
                    "host": "n",
                    "path": urlsplit(url).path,
                    "status": status,
                    "bytes": len(data),
                    "reused": True,
                    "t_start": 0.0,
                    "t_connected": 0.0,
                    "t_head": 0.0,
                    "t_end": 0.0,
                }
            )
        return status, data

    def close(self) -> None:
        pass


def test_netbench_reads_a2_heights_and_payloads_as_protobuf_json():
    raw = b"marker" + (7).to_bytes(8, "big")
    payload = json.dumps({"height": "3", "hash": "HASH~x", "size": str(len(raw))})
    pool = Pool(
        {
            "http://n/v2/status/block-height": (200, b'{"height":"12"}'),
            "http://n/v2/availability/payload?height=3": (200, payload.encode()),
            "http://n/v2/availability/payload-data/HASH~x": (200, raw),
        }
    )
    api = netbench.A2
    assert netbench.block_count(pool, "http://n", "validator", api) == 12
    assert netbench.block_count(pool, "http://n", "query", api) == 12
    assert netbench.block_height(pool, "http://n", api) == 12
    assert netbench.scan_block(pool, ["http://n"], b"marker", 3, api) == [7]


def test_netbench_times_both_requests_of_an_a2_payload():
    raw = b"marker" + (7).to_bytes(8, "big")
    payload = json.dumps({"height": "3", "hash": "HASH~x", "size": str(len(raw))})
    pool = Pool(
        {
            "http://n/v2/availability/payload?height=3": (200, payload.encode()),
            "http://n/v2/availability/payload-data/HASH~x": (200, raw),
        }
    )
    ids, fetch = netbench.scan_block_timed(
        pool, ["http://n"], b"marker", 3, netbench.A2
    )
    assert ids == [7]
    assert fetch["height"] == 3
    assert [(h["path"], h["bytes"]) for h in fetch["hops"]] == [
        ("/v2/availability/payload", len(payload)),
        ("/v2/availability/payload-data/HASH~x", len(raw)),
    ]


def test_netbench_refuses_a2_payload_bytes_of_the_wrong_size():
    payload = b'{"height":"3","hash":"HASH~x","size":"5"}'
    pool = Pool(
        {
            "http://n/v2/availability/payload?height=3": (200, payload),
            "http://n/v2/availability/payload-data/HASH~x": (200, b"four"),
        }
    )
    with pytest.raises(netbench.NetworkError, match="4 bytes, not 5"):
        netbench.scan_block(pool, ["http://n"], b"marker", 3, netbench.A2)


def test_netbench_submits_to_the_a2_route():
    pool = Pool({"http://n/v2/submit/transaction": (200, b'{"hash":"TX~x"}')})
    status, index, _ = netbench.post_failover(
        pool, ["http://n"], 0, b"{}", netbench.A2.submit
    )
    assert (status, index) == (200, 0)
    assert pool.requests[0][:2] == ("POST", "http://n/v2/submit/transaction")


def test_netbench_refuses_light_client_readers_on_the_a2_api(tmp_path: Path):
    topo = awsb.a2_topology(planned_hosts(a2_cfg(nodes=2, mode="validator")))
    with pytest.raises(ValueError, match="light-client"):
        netbench.drive_load(
            netbench.BenchConfig(clients=1), topo, tmp_path, lambda: True, FakeClock()
        )


def test_netbench_reads_what_protobuf_json_leaves_out_as_zero_and_empty():
    pool = Pool(
        {
            "http://n/v2/status/block-height": (200, b"{}"),
            "http://n/v2/availability/payload?height=0": (200, b"{}"),
            "http://n/v2/availability/payload?height=1": (200, b'{"height":"1"}'),
        }
    )
    api = netbench.A2
    assert netbench.block_height(pool, "http://n", api) == 0
    assert netbench.scan_block(pool, ["http://n"], b"marker", 0, api) == []
    assert netbench.scan_block(pool, ["http://n"], b"marker", 1, api) == []


def test_a_run_without_a_stake_table_reports_none(tmp_path: Path):
    assert netbench.stake_amounts(tmp_path / "stake-table.json") == []


@pytest.mark.parametrize(
    "table",
    [
        {"stake_table": [{"stake_table_entry": {"stake_amount": "0x1"}}] * 2},
        {"epoch": "1", "stakeTable": [{"stakeTableEntry": {"stakeAmount": "0x1"}}] * 2},
    ],
)
def test_the_stake_table_of_either_api_reads_as_its_amounts(tmp_path: Path, table):
    netbench.write_json(tmp_path / "stake-table.json", table)
    assert netbench.stake_amounts(tmp_path / "stake-table.json") == ["0x1", "0x1"]


def endpoints_reply(endpoints: list) -> Any:
    """A runner whose default VPC has `endpoints`."""
    replies = [json.dumps(["vpc-1"]), json.dumps(endpoints)]

    def run(argv: list[str], env: dict | None = None) -> Any:
        return completed(stdout=replies.pop(0))

    return run


def test_preflight_accepts_a_vpc_without_an_s3_endpoint():
    awsb.refuse_an_s3_endpoint(endpoints_reply([]), "eu-west-1")


@pytest.mark.parametrize("tags", [None, ["Name"]])
def test_preflight_refuses_a_vpc_with_an_s3_endpoint(tags: list | None):
    run = endpoints_reply([{"id": "vpce-1", "tags": tags}])
    with pytest.raises(awsb.Refused, match="has an S3 gateway endpoint, vpce-1"):
        awsb.refuse_an_s3_endpoint(run, "eu-west-1")


def test_preflight_refuses_the_s3_endpoint_of_another_fleet():
    run = endpoints_reply([{"id": "vpce-1", "tags": [awsb.TAG_RUN]}])
    with pytest.raises(
        awsb.Refused, match="belongs to another fleet: destroy or sweep"
    ):
        awsb.refuse_an_s3_endpoint(run, "eu-west-1")


@pytest.mark.parametrize(
    ("role", "fleet"),
    [
        ("espresso-bench-fleet1", "fleet1"),
        ("espresso-bench-fleet1.host", "fleet1"),
        ("espresso-bench-fleet1-host", "fleet1-host"),
    ],
)
def test_the_hosts_role_is_its_fleets(role: str, fleet: str):
    arn = f"arn:aws:iam::1:role/espresso-bench/eu-west-1/{role}"
    assert awsb.role_fleet(arn) == fleet


@pytest.mark.parametrize(
    ("mode", "engine", "host", "tuned"),
    [
        ("validator", "sqlite", "node0", False),
        ("distributed", "postgres", "node0-db", True),
    ],
)
def test_the_report_finds_the_database_of_each_layout(mode, engine, host, tuned):
    hosts = awsb.plan_hosts(a2_cfg(nodes=2, mode=mode))
    manifest: Any = {
        "hosts": hosts,
        "query_db": "colocated",
        "query_engine": "postgres",
        "images": {"postgres": {"ref": "postgres:18"}},
        "memory_mib": {h["instance_type"]: 16384 for h in hosts},
    }
    meta = awsb.query_db_meta(manifest, {})
    assert meta["engine"].split()[0] == engine
    spec = next(h for h in hosts if h["name"] == host)
    assert meta["store"]["gb"] == spec["root_gb"]
    assert meta["store"]["iops"] == spec["root_iops"]
    assert bool(meta["tuning"]) == tuned


def test_only_an_a2_fleet_scans_with_more_processes_on_a_larger_ctl(monkeypatch):
    monkeypatch.setattr(awsb.os, "cpu_count", lambda: 32)
    a2 = awsb.a2_topology(planned_hosts(a2_cfg(nodes=2, mode="validator")))
    assert awsb.scan_processes(a2) == 16
    assert awsb.scan_processes({**a2, "api": "v1"}) == netbench.SCAN_PROCESSES
    monkeypatch.setattr(awsb.os, "cpu_count", lambda: 8)
    assert awsb.scan_processes(a2) == netbench.SCAN_PROCESSES

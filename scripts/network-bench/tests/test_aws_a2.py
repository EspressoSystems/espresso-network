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


def a2_cfg(nodes: int = 3, **kw: Any) -> Any:
    return awsb.RunConfig(tag="x", nodes=nodes, query_nodes=nodes, a2=True, **kw)


def a2_hosts(nodes: int = 3) -> dict[str, Any]:
    hosts = {"ctl": host_info("ctl", "ctl", 1)}
    for i in range(nodes):
        hosts[f"node{i}"] = host_info(f"node{i}", "a2", i + 2)
    return hosts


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
        for name in awsb.A2_BINARIES
    }


def test_every_a2_node_runs_postgres_and_serves_the_api():
    hosts = awsb.plan_hosts(a2_cfg(nodes=4))
    assert [h["role"] for h in hosts] == ["ctl", "a2", "a2", "a2", "a2"]
    assert all(awsb.has_postgres(h["role"]) for h in hosts[1:])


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


def test_the_a2_start_script_creates_postgres_then_the_services_from_their_images():
    script = awsb.render_a2_start_sh(a2_images(), 32768)
    names = [
        line.split("--name ")[1].split()[0]
        for line in script.splitlines()
        if "--name " in line
    ]
    assert names == ["postgres", "store-service", "consensus-node", "api-service"]
    for name in awsb.A2_BINARIES:
        assert f"ghcr.io/x/{name}:t@sha256:{name}" in script
    assert "--entrypoint" not in script
    assert script.count("--env-file /opt/bench/a2.env") == 3
    assert "-v /data/a2:/data/a2" in script


def test_an_a2_run_resolves_the_service_images_of_its_tag():
    refs = awsb.image_refs(a2_cfg())
    for name in awsb.A2_BINARIES:
        assert refs[name] == f"{awsb.GHCR_ORG}/{name}:x"
    assert "consensus-node" not in awsb.image_refs(awsb.RunConfig(tag="x"))


def test_a2_env_gives_each_node_its_demo_keys_bucket_prefix_and_bootstrap():
    hosts = a2_hosts()
    node0 = parse_env(
        awsb.render_a2_env(hosts["node0"], hosts, awsb.pg_endpoint(), BUCKET, DOTENV)
    )
    node2 = parse_env(
        awsb.render_a2_env(hosts["node2"], hosts, awsb.pg_endpoint(), BUCKET, DOTENV)
    )
    assert node2["ESPRESSO_NODE_PRIVATE_STAKING_KEY"] == "staking-2"
    assert node2["ESPRESSO_NODE_PRIVATE_X25519_KEY"] == "x25519-2"
    assert node2["ESPRESSO_CONSENSUS_BIND_ADDRESS"] == "10.0.0.4:9000"
    assert node2["ESPRESSO_CONSENSUS_L1_PROVIDER"] == "http://10.0.0.1:8545"
    assert (
        node2["ESPRESSO_STORE_SERVICE_PAYLOAD_STORE"] == "s3://espresso-bench-abc/node2"
    )
    assert (
        node2["ESPRESSO_STORE_SERVICE_PAYLOAD_URL"]
        == "https://espresso-bench-abc.s3.eu-west-1.amazonaws.com"
    )
    assert node2["ESPRESSO_STORE_SERVICE_DATABASE"].startswith(
        "postgres://root:password@"
    )
    assert node2["ESPRESSO_API_SERVICE_BOOTSTRAP"] == "http://10.0.0.2:8080"
    # The store service takes the consensus node's address, the API service its URL.
    assert node2["ESPRESSO_CONSENSUS_API_ADDRESS"] == "127.0.0.1:9978"
    assert node2["ESPRESSO_STORE_SERVICE_CONSENSUS_API"] == "127.0.0.1:9978"
    assert node2["ESPRESSO_STORE_SERVICE_OPS_ADDRESS"] == "0.0.0.0:9091"
    assert node2["ESPRESSO_API_SERVICE_CONSENSUS_API"] == "http://127.0.0.1:9978"
    assert node2["aws_region"] == "eu-west-1"
    assert "ESPRESSO_API_SERVICE_BOOTSTRAP" not in node0


def test_a2_genesis_lists_one_demo_node_per_node_at_its_address():
    hosts = a2_hosts(nodes=3)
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


def test_a2_topology_scrapes_the_consensus_and_store_metrics():
    topo = awsb.a2_topology(a2_hosts(nodes=2))
    assert topo["api"] == "a2"
    assert netbench.query_nodes(topo) == ["node0", "node1"]
    assert netbench.metrics_urls(topo) == {
        "node0": "http://10.0.0.2:9090/metrics",
        "node1": "http://10.0.0.3:9090/metrics",
    }
    assert topo.get("store_metrics") == {
        "node0": "http://10.0.0.2:9091/metrics",
        "node1": "http://10.0.0.3:9091/metrics",
    }


def test_a2_staking_uses_the_demo_keys_not_the_mnemonic():
    env = parse_env(awsb.render_a2_stake_env(a2_hosts(nodes=2), DOTENV))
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
    command = awsb.node_status_command("a2")
    assert command.endswith("store-service consensus-node api-service")
    assert awsb.node_status_command("query") == awsb.NODE_STATUS_COMMAND


def test_resetting_an_a2_node_wipes_its_data_and_postgres():
    script = awsb.reset_script("a2")
    assert "find /data/pg -mindepth 1 -delete" in script
    assert "find /data/a2 -mindepth 1 -delete" in script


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
    assert {h["role"] for h in tfvars["hosts"].values()} == {"ctl", "a2"}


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
    topo = awsb.a2_topology(a2_hosts(nodes=1))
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


def test_the_api_instance_starts_once_the_storage_instance_listens():
    command = awsb.start_command("a2")
    store, wait, api = command.split(" && ")
    assert store == "sudo docker start store-service consensus-node"
    assert "/dev/tcp/127.0.0.1/8070" in wait
    assert api == "sudo docker start api-service"
    assert awsb.start_command("query") == "sudo docker start espresso-node"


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

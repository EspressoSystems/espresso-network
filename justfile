mod py "scripts/py.just"
mod claude ".github/claude/claude.just"
mod binary-upgrade-tests "binary-upgrade-tests/justfile"
mod soak "crates/process-metrics/justfile"
mod bench "scripts/network-bench/justfile"

default:
    just --list

doc *args:
    cargo doc --no-deps --document-private-items {{args}}
    echo "file://${CARGO_TARGET_DIR:-$PWD/target}/doc/espresso_node/index.html"

# Render doc/*.puml figures to svg
[script("scripts/with-tools", "docs", "plantuml", "dot")]
doc-figures:
    make doc

[script("scripts/with-tools", "docs", "forge", "mdbook")]
doc-contracts:
    rm -rf docs
    forge doc
    # Flatten structure: remove nested contracts/ directory
    sed -i 's|contracts/src/|src/|g' docs/src/SUMMARY.md
    mv docs/src/contracts/* docs/src/
    rmdir docs/src/contracts
    # Copy README and transform links from .sol files to generated docs
    sed -e 's|\](src/interfaces/\([^)]*\)\.sol)|\](src/interfaces/\1.sol/interface.\1.md)|g' \
        -e 's|\](src/libraries/\([^)]*\)\.sol)|\](src/libraries/\1.sol/library.\1.md)|g' \
        -e 's|\](src/\([^/)]*\)\.sol)|\](src/\1.sol/contract.\1.md)|g' \
        contracts/README.md > docs/src/README.md
    mdbook build docs
    echo "file://$(pwd)/docs/book/index.html"

# Preview all docs locally with the same structure as the published GitHub Pages site
[script("scripts/with-tools", "python", "python3")]
doc-all-serve: doc doc-contracts
    rm -rf ./public
    mkdir -p ./public/contracts
    cp -r "${CARGO_TARGET_DIR:-target}"/doc/* ./public/
    cp -r docs/book/* ./public/contracts/
    echo '<meta http-equiv="refresh" content="0; url=espresso_node">' > ./public/index.html
    echo "Serving at http://localhost:8000"
    echo "  Rust docs: http://localhost:8000/espresso_node"
    echo "  Contract docs: http://localhost:8000/contracts"
    python3 -m http.server 8000 --directory ./public

demo *args:
    #!/usr/bin/env bash
    # The TUI wouldn't work on the CI
    CI=${CI:-false}
    if [ "$CI" = "true" ]; then
        docker compose up {{args}}
    else
        trap "exit" INT TERM
        trap cleanup EXIT
        cleanup(){
            docker compose down -v
        }
        >/dev/null 2>&1 docker compose up {{args}} &
        lazydocker
    fi


demo-native *args: (build "test")
    scripts/demo-native {{args}}

# cargo fmt misses files whose `mod` declarations are produced by macro expansion
fmt *args:
    #!/usr/bin/env bash
    set -euo pipefail
    files=$(git ls-files '*.rs')
    if [ -n "$files" ]; then
        if [ -n "${IN_NIX_SHELL:-}" ]; then
            rustfmt_cmd="rustfmt"
        else
            rustfmt_cmd="rustfmt +nightly"
        fi
        echo "$files" | xargs -P $(getconf _NPROCESSORS_ONLN) -n 10 $rustfmt_cmd {{args}}
    fi

fix *args:
    just clippy --fix {{args}}

# Every workflow's compile-metrics report, as CI renders it: --pr N, --rev REV, --run ID
[script("scripts/with-tools", "python", "python3")]
compile-metrics *args:
    scripts/compile-metrics local {{args}}

lint *args:
    just clippy {{args}} -- -D warnings

# Check the protos' formatting and, if they changed since `base`, that they stay wire and JSON compatible
proto-check $base="origin/main":
    #!/usr/bin/env bash
    set -euo pipefail
    merge_base=$(git merge-base "$base" HEAD)
    # buf's own `.git#ref=` input cannot read a git worktree, so compare against an export.
    dir=$(mktemp -d)
    trap 'rm -rf "$dir"' EXIT
    for root in crates/espresso/api/proto crates/a2/consensus-api/proto \
        crates/a2/chain-api/proto crates/a2/store-api/proto crates/a2/membership/proto; do
        buf format --diff --exit-code "$root"
        # `buf.yaml` too, so a PR that only loosens the rules is still checked under them.
        if git diff --quiet "$merge_base" -- "$root/*.proto" "$root/buf.yaml"; then
            echo "No proto changes in $root since $base"
            continue
        fi
        # New only without protos: a `buf.yaml` added next to existing protos still checks them.
        # `grep -c` reads all input: `-q` could stop early and fail the pipeline with SIGPIPE.
        old_protos=$(git ls-tree -r --name-only "$merge_base" -- "$root" | grep -c '\.proto$' || true)
        if [ "$old_protos" -eq 0 ]; then
            echo "$root is new since $base"
            continue
        fi
        git archive "$merge_base" "$root" | tar -x -C "$dir"
        buf breaking "$root" --against "$dir/$root"
    done

# Needs `gh extension install github/gh-actions-lock --pin v0.4.0`. `--no-narrow` keeps
# `@v4` as written instead of rewriting it to `@v4.2.1`. `--relock` advances refs such as
# `@v4` and `@main` to their latest commit; `--verify` checks without writing.
# `--verify-local` is the offline coverage check the pre-commit hook runs.
# Update .github/workflows/actions.lock after changing a `uses:` line or on a conflict in it
lock-actions *args:
    gh actions-lock --ignore-local-actions --no-narrow {{args}}

# slow-tests picks its storage backend at compile time, so check its sqlite variant too
clippy *args:
    cargo clippy --workspace --features testing --all-targets {{args}}
    cargo clippy -p slow-tests --features sqlite --all-targets {{args}}

check *args:
    cargo check --workspace {{args}}

build profile="dev" features="":
    cargo build --profile {{profile}} {{features}}
    # espresso-dev-node enables the espresso-node testing feature, which release builds reject
    cargo build --profile {{profile}} -p espresso-dev-node {{features}}

demo-native-da-committees *args: (build "test" "--no-default-features")
    ESPRESSO_NODE_GENESIS_FILE=data/genesis/demo-da-committees.toml scripts/demo-native -f process-compose.yaml {{args}}

demo-native-large-block-upgrade *args: (build "test" "--no-default-features")
    ESPRESSO_NODE_GENESIS_FILE=data/genesis/demo-large-block-upgrade.toml scripts/demo-native -f process-compose.yaml {{args}}

demo-native-ff *args: (build "test" "--no-default-features")
    ESPRESSO_NODE_GENESIS_FILE=data/genesis/demo-ff.toml scripts/demo-native -f process-compose.yaml {{args}}

# A/B the leader's block build and VID work between two git refs (see scripts/bench-block-build)
[positional-arguments]
[script("scripts/with-tools", "python", "uv")]
bench-block-build *args:
    scripts/bench-block-build "$@"

# The binaries of the a2 demo
build-a2:
    cargo build --profile test -p consensus-node -p store-service -p api-service -p validator-node -p espresso-deploy -p staking-cli --bins --features store-service/postgres

# A local a2 network of five deployments, see process-compose-a2.yaml
demo-a2 *args: build-a2
    scripts/demo-native -f process-compose-a2.yaml {{args}}

# Runs the a2 demo until node 4's late deployment serves what node 0's does
test-demo-a2: build-a2
    scripts/test-demo-a2

# The binaries of the mixed demo: the a2 demo's and main's node
build-a2-mixed: build-a2
    cargo build --profile test -p espresso-node --bin espresso-node

# A local network of main's nodes and a2 deployments, see process-compose-a2-mixed.yaml
demo-a2-mixed *args: build-a2-mixed
    scripts/demo-native -f process-compose-a2-mixed.yaml {{args}}

# Runs the mixed demo until node 4's late deployment serves what main's node 0 does
test-demo-a2-mixed: build-a2-mixed
    scripts/test-demo-a2 process-compose-a2-mixed.yaml

demo-native-benchmark:
    cargo build --release --features benchmarking
    scripts/demo-native

down *args:
    docker compose down {{args}}

pull:
    docker compose pull

docker-stop-rm:
    docker stop $(docker ps -aq); docker rm $(docker ps -aq)

anvil *args:
    docker run -p 127.0.0.1:8545:8545 ghcr.io/foundry-rs/foundry:v1.8.7 "anvil {{args}}"

# hotshot-new-protocol: tested in hotshot.yml
# slow-tests: slow and serial tests
# espresso-dev-node: tested by test-dev-node
# espresso-crypto-helper: vendored openssl leaks to workspace via feature unification
# espresso-fuzz: `--bins` builds the fuzz targets, whose `main` is libFuzzer's, not the test harness
nextest_excludes := "--exclude hotshot-new-protocol --exclude slow-tests --exclude espresso-dev-node --exclude espresso-crypto-helper --exclude espresso-fuzz"

nextest *args:
    cargo nextest run --locked --workspace {{nextest_excludes}} --lib --bins --tests --verbose {{args}}

nextest-archive archive-file *args:
    cargo nextest archive --locked --workspace {{nextest_excludes}} --lib --bins --tests --archive-file {{archive-file}} {{args}}

test *args:
    @echo 'Omitting slow tests. Use `test-slow` for those. Or `test-all` for all tests.'
    just nextest {{args}}

test-slow *args:
    @echo 'Only slow tests are included. Use `test` for those deemed not slow. Or `test-all` for all tests.'
    cargo nextest run --profile slow --locked -p slow-tests --verbose {{args}}

build-dev-node *args:
    cargo build -p espresso-dev-node {{args}}

test-dev-node *args:
    @echo 'Running espresso-dev-node integration tests'
    cargo nextest run --profile slow --locked -p espresso-dev-node --verbose {{args}}

test-all:
    just nextest --profile all

# A pass means the recorded node obeyed `ProtocolHistory` and acted on what it
# owed in the step it owed it in (`StepPrompt`). See `lean/new-protocol-diff/CheckMain.lean`
# and `crates/hotshot/new-protocol/src/trace.rs`.
#
# The suite is recorded at 0.7 (`NP_TEST_VERSION`), whose timeouts sign their
# lock: the specification covers only lock-signing timeouts. A test of behaviour
# before 0.7 pins its version, and its traces are out of scope. A test that fails
# fails the recipe, after the check has run on the traces recorded.
#
# Record runs of the new-protocol tests and check each against `lean/new-protocol-spec`.
test-lean-check dir="":
    #!/usr/bin/env bash
    set -uo pipefail
    (cd lean/new-protocol-diff && lake build check) || exit 1
    # Given a directory, record nothing and check what is already there.
    if [ -n "{{dir}}" ]; then
      lean/new-protocol-diff/.lake/build/bin/check "{{dir}}"
      exit $?
    fi
    # A fixed path, cleared first, so runs overwrite rather than accumulate.
    # Under `target` because it is build output: gitignored, and cleaned with it.
    traces="$(pwd)/target/np-traces"
    rm -rf "$traces"
    echo "recording at 0.7 to $traces"
    suite=0
    NP_TEST_VERSION=0.7 NP_TRACE_DIR="$traces" \
      cargo test -p hotshot-new-protocol --release --lib tests:: || suite=$?
    checked=0
    lean/new-protocol-diff/.lake/build/bin/check "$traces" || checked=$?
    if [ "$suite" -ne 0 ]; then
      echo "the test suite failed at 0.7" >&2
    fi
    [ "$suite" -eq 0 ] && [ "$checked" -eq 0 ]

# Replay random settings `first` to `first + count - 1` of the Lean simulator to the
# Rust node and check each trace. Each draws faults, committees, timing and delays.
test-lean-scenarios first="1" count="48":
    #!/usr/bin/env bash
    set -uo pipefail
    (cd lean/new-protocol-diff && lake build sim check) || exit 1
    scenarios="$(pwd)/target/np-scenarios"
    traces="$(pwd)/target/np-scenario-traces"
    rm -rf "$scenarios" "$traces"
    lean/new-protocol-diff/.lake/build/bin/sim --scenarios "$scenarios" {{first}} {{count}} || exit 1
    replayed=0
    NP_TEST_VERSION=0.7 NP_TRACE_DIR="$traces" NP_SCENARIOS="$scenarios" \
      cargo test -p hotshot-new-protocol --release --lib tests::scenario:: || replayed=$?
    checked=0
    lean/new-protocol-diff/.lake/build/bin/check "$traces" || checked=$?
    if [ "$replayed" -ne 0 ]; then
      echo "replaying the scenarios failed" >&2
    fi
    [ "$replayed" -eq 0 ] && [ "$checked" -eq 0 ]

test-integration: (build "test")
	INTEGRATION_TEST_NODE_VERSION=2 cargo nextest run -p tests --nocapture --profile integration test_native_demo_basic

# Run process-compose integration tests with minimal features
# Examples: just test-demo base, just test-demo da-committees
test-demo test_name:
	#!/usr/bin/env bash
	set -euo pipefail
	case "{{test_name}}" in
		base)
			features="--no-default-features"
			test="test_native_demo_base"
			;;
		da-committees)
			features="--no-default-features"
			test="test_native_demo_da_committee"
			;;
		large-block-upgrade)
			features="--no-default-features"
			test="test_native_demo_large_block_upgrade"
			;;
		ff-base)
			features="--no-default-features"
			test="test_native_demo_ff_base"
			;;
		*)
			echo "Unknown test: {{test_name}}"
			echo "Available tests: base, ff-base, da-committees, large-block-upgrade"
			exit 1
			;;
	esac
	just build test "$features"
	cargo nextest run -p tests $features --nocapture --profile integration --retries 0 -E "test(/$test\$/)"

check-features *args:
    cargo hack check --each-feature {{args}}

check-features-ci *args:
    # check each pair of features plus `default` and `--no-default-features`
    cargo hack check --feature-powerset \
        --depth 2 \
        --exclude-all-features \
        --exclude hotshot-contract-adapter \
        --exclude hotshot-example-types \
        --exclude hotshot-orchestrator \
        --exclude hotshot-query-service \
        --exclude hotshot-state-prover \
        --exclude hotshot-types \
        --exclude hotshot-utils \
        --exclude vid \
        {{args}}

# check that no test-only crate or test feature reaches the default-member build
check-production-deps:
    scripts/check-production-deps

# requires the succinct toolchain (`sp1up`, https://docs.succinct.xyz/docs/sp1/getting-started/install)
# check that the zkVM client crates compile for the SP1 target
check-sp1-target:
    # getrandom 0.3/0.4 have no zkVM backend; opt out explicitly (0.2 is
    # handled by the `custom` feature in sp1/target-check)
    # --ignore-rust-version: the succinct toolchain reports rustc 1.94.0-dev,
    # one patch below alloy's declared 1.94.1 MSRV
    CARGO_TARGET_RISCV64IM_SUCCINCT_ZKVM_ELF_RUSTFLAGS='--cfg getrandom_backend="unsupported"' \
        cargo +succinct check --ignore-rust-version --target riscv64im-succinct-zkvm-elf -p sp1-target-check

# Helpful shortcuts for local development
dev-orchestrator:
    target/release/orchestrator -p 8080 -n 1

dev-state-relay-server:
    target/release/state-relay-server -p 8083

dev-espresso-node:
    target/release/espresso-node \
    --orchestrator-url http://localhost:8080 \
    --state-relay-server-url http://localhost:8083 \
    -- http --port 8083  -- query --storage-path storage

build-docker-images:
    scripts/build-docker-images-native

# Repository rules block the workflow token from creating release-* branches, so the
# branch is pushed from here and the workflow then tags it and opens the tracker.
# The empty lease (`<ref>:`) makes the push fail unless the branch does not exist yet;
# a plain push would fast-forward an existing release branch onto the source ref.
# Cut the next release branch (PHASE bump); pass a version for a protocol bump. See doc/software-releases.md.
[script("scripts/with-tools", "python", "python3")]
release-cut version="" source_ref="main":
    requested="{{version}}"
    version=$(scripts/release next-version ${requested:+--version "$requested"})
    git fetch origin "{{source_ref}}"
    git push --force-with-lease=refs/heads/release-$version: origin FETCH_HEAD:refs/heads/release-$version
    gh workflow run release-branch.yml -f version=$version -f source_ref=$(git rev-parse FETCH_HEAD)

# Cut the next X.Y.Z.N tag on a release-X.Y.Z branch, like commenting `/tag` on its tracker.
release-tag branch tag="":
    gh workflow run tag-release.yml --ref {{branch}} -f tag={{tag}}

# Preview the release edits and tracker comment of `/publish <tag> <network>` without writing to GitHub.
[script("scripts/with-tools", "python", "python3")]
release-publish-preview tag network:
    scripts/release publish --dry-run --comment "/publish {{tag}} {{network}}"

# Render the release tracker body for a version without writing to GitHub.
[script("scripts/with-tools", "python", "python3")]
release-body version:
    scripts/release refresh --dry-run --version {{version}}

# generate rust bindings for contracts
VERSIONED := "LightClient(V\\d+)?(Mock)?|PlonkVerifier(V\\d+)?|StakeTable(V\\d+)?|EspToken(V\\d+)?|RewardClaim(V\\d+)?"
EXACT := "FeeContract|ERC1967Proxy|OpsTimelock|SafeExitTimelock|OwnableUpgradeable|AccessControlUpgradeable"
REGEXP := "^(" + VERSIONED + "|" + EXACT + ")$"
[script("scripts/with-tools", "contracts", "forge", "solc", "abigen", "jq")]
gen-bindings:
    # Update the git submodules
    git submodule update --init --recursive

    # `forge bind` builds with a reduced output selection that omits bytecode, so
    # build separately and let bind reuse those artifacts.
    # TODO: `forge bind --alloy ...` fails if there's an unliked library so we pass pass it an address for the PlonkVerifier contract.
    forge build --skip test --skip script --use "0.8.28" --contracts ./contracts/src/ --force \
      --libraries contracts/src/libraries/PlonkVerifier.sol:PlonkVerifier:0xffffffffffffffffffffffffffffffffffffffff \
      --libraries contracts/src/libraries/PlonkVerifierV2.sol:PlonkVerifierV2:0xffffffffffffffffffffffffffffffffffffffff \
      --libraries contracts/src/libraries/PlonkVerifierV3.sol:PlonkVerifierV3:0xffffffffffffffffffffffffffffffffffffffff

    # Generate the alloy bindings from the artifacts built above.
    forge bind --skip-build --module --bindings-path contracts/rust/adapter/src/bindings \
      --select "{{REGEXP}}" --overwrite

    just export-contract-abis
    just gen-go-bindings

# export select ABIs, to let downstream projects can use them without solc compilation
export-contract-abis:
    rm -rv contracts/artifacts/abi
    mkdir -p contracts/artifacts/abi
    for contract in LightClient{,Mock,V2{,Mock}} StakeTable{,V2,V3,V4} EspToken{,V2} IRewardClaim; do \
        cat "contracts/out/${contract}.sol/${contract}.json" | jq .abi > "contracts/artifacts/abi/${contract}.json"; \
    done

# Lint solidity files
sol-lint:
    forge fmt
    solhint --fix 'contracts/{script,src,test}/**/*.sol'

# Build diff-test binary and forge test
# Note: we use an invalid etherscan api key in order to avoid annoying warnings. See https://github.com/EspressoSystems/espresso-network/issues/979
[script("scripts/with-tools", "contracts", "forge", "solc", "python3")]
sol-test *args:
    export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-target} &&\
    cargo build --release --bin diff-test &&\
    env PATH="${CARGO_TARGET_DIR}/release:$PATH" forge test {{ args }}

# Deploys the light client contract on Sepolia and call it for profiling purposes.
NUM_INIT_VALIDATORS := "5"
MAX_HISTORY_SECONDS := "864000" # 10 days
lc-contract-profiling-sepolia:
    @sh -c 'source ./.env.contracts'
    #!/usr/bin/env bash
    set -euxo pipefail
    forge script contracts/test/script/LightClientTestScript.s.sol --sig "runBench(uint64 numInitValidators, uint32 stateHistoryRetentionPeriod)" {{NUM_INIT_VALIDATORS}} {{MAX_HISTORY_SECONDS}} --fork-url ${SEPOLIA_RPC_URL} --broadcast --verify --etherscan-api-key ${ETHERSCAN_API_KEY} --chain-id sepolia
    LC_CONTRACT_ADDRESS=`cat contracts/broadcast/LightClientTestScript.s.sol/11155111/runBench-latest.json | jq -r .receipts[-1].contractAddress`

    echo $LC_CONTRACT_ADDRESS
    forge script contracts/script/LightClientCallNewFinalizedState.s.sol --sig "run(uint32 numInitValidators, address lcContractAddress)" {{NUM_INIT_VALIDATORS}} $LC_CONTRACT_ADDRESS --fork-url ${SEPOLIA_RPC_URL}  --broadcast  --chain-id sepolia

[script("scripts/with-tools", "contracts", "forge", "solc", "python3")]
gas-benchmarks:
    cargo build --profile test --bin diff-test
    forge snapshot --mt "test_verify_succeeds|testCorrectUpdateBench"
    [ -n "$(git diff --name-only .gas-snapshot)" ] && echo "⚠️ Uncommitted gas benchmarks, please stage them before committing." && exit 1 || exit 0

# This is meant for local development and produces HTML output. In CI
# the lcov output is pushed to coveralls.
code-coverage:
  @echo "Running code coverage"
  nix develop .#coverage -c cargo test --all-features --no-fail-fast --release --workspace -- --skip service::test::test_
  grcov . -s . --binary-path $CARGO_TARGET_DIR/debug/ -t html --branch --ignore-not-existing -o $CARGO_TARGET_DIR/coverage/ \
      --ignore 'contract-bindings/*' --ignore 'contracts/*'
  @echo "HTML report available at: $CARGO_TARGET_DIR/coverage/index.html"

# Download Aztec's SRS for production
download-srs:
    @echo "Check existence or download SRS for production"
    @./scripts/download_srs_aztec.sh

# Download Aztec's SRS for test (smaller degree usually)
dev-download-srs:
    @echo "Check existence or download SRS for dev/test"
    @AZTEC_SRS_PATH="$PWD/data/aztec20/kzg10-aztec20-srs-65544.bin" ./scripts/download_srs_aztec.sh
    2>&1 | tee log.txt

[script("scripts/with-tools", "contracts", "abigen")]
gen-go-bindings:
	abigen --abi contracts/artifacts/abi/LightClient.json --pkg lightclient --out sdks/go/light-client/lightclient.go
	abigen --abi contracts/artifacts/abi/LightClientMock.json --pkg lightclientmock --out sdks/go/light-client-mock/lightclient.go

[script("scripts/with-tools", "go", "cargo", "jq", "go")]
build-go-crypto-helper *args:
    ./scripts/build-go-crypto-helper {{args}}

[script("scripts/with-tools", "go", "gofmt")]
fmt-go:
    gofmt -w sdks/go/

[script("scripts/with-tools", "go", "go")]
lint-go:
    cd sdks/go && go vet ./...

[script("scripts/with-tools", "go", "go")]
test-go *args:
    export LD_LIBRARY_PATH=$PWD/sdks/go/verification/target/lib:${LD_LIBRARY_PATH:-}
    cd sdks/go && go test -v ./... {{args}}

contracts-test-echidna *args:
    nix develop .#echidna -c echidna contracts/test/StakeTableV2.echidna.sol --contract StakeTableV2EchidnaTest --config contracts/echidna.yaml {{args}}

[script("scripts/with-tools", "contracts", "forge", "solc", "python3")]
contracts-test-forge *args='-vv':
    forge test --no-match-test "testFuzz_|invariant_|test_Network_" {{args}}

[script("scripts/with-tools", "contracts", "forge", "solc", "python3")]
contracts-test-fuzz *args='-vv':
    forge test --match-test testFuzz {{args}}

[script("scripts/with-tools", "contracts", "forge", "solc", "python3")]
contracts-test-invariant *args='-vv':
    forge test --match-test invariant_ {{args}}

[script("scripts/with-tools", "mutation", "dregs")]
contracts-mutation-test *args:
    dregs run --project . {{args}}

[script("scripts/with-tools", "contracts", "forge", "solc", "python3")]
contracts-test-network *args='-vv':
    if [ -z "${ETHERSCAN_API_KEY:-}" ]; then
        echo "Error: ETHERSCAN_API_KEY must be set to run network tests" >&2
        echo "Set it in your environment or in .env file" >&2
        exit 1
    fi
    forge test --match-test test_Network_ --jobs 1 {{args}}

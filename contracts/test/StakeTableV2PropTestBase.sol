// SPDX-License-Identifier: UNLICENSED
/* solhint-disable no-console */
pragma solidity ^0.8.0;

import { MockStakeTableV2 } from "./MockStakeTableV2.sol";
import { MockStakeTableV3 } from "./MockStakeTableV3.sol";
import { StakeTable } from "../src/StakeTable.sol";
import { StakeTableV3 } from "../src/StakeTableV3.sol";
import { StakeTableV4 } from "../src/StakeTableV4.sol";
import { ERC20 } from "solmate/tokens/ERC20.sol";
import { BN254 } from "bn254/BN254.sol";
import { EdOnBN254 } from "../src/libraries/EdOnBn254.sol";
import { ILightClient } from "../src/interfaces/ILightClient.sol";
import { ERC1967Proxy } from "@openzeppelin/contracts/proxy/ERC1967/ERC1967Proxy.sol";
import { EnumerableSet } from "@openzeppelin/contracts/utils/structs/EnumerableSet.sol";
import { EnumerableMap } from "@openzeppelin/contracts/utils/structs/EnumerableMap.sol";
import { console } from "forge-std/console.sol";

// Minimal VM interface that works with foundry and echidna
interface IVM {
    function prank(address) external;
    function startPrank(address) external;
    function stopPrank() external;
    function warp(uint256) external;
}

contract MockERC20 is ERC20 {
    constructor() ERC20("MockToken", "MTK", 18) { }

    function mint(address to, uint256 amount) external {
        _mint(to, amount);
    }
}

contract MockLightClient is ILightClient {
    function blocksPerEpoch() external pure returns (uint64) {
        return 100;
    }
}

contract FunctionCallTracking {
    // Structured function call tracking
    struct FuncStats {
        uint256 ok;
        uint256 reverts;
    }

    // Split into smaller structs to avoid stack too deep
    struct CallStatsOk {
        FuncStats delegate;
        FuncStats undelegate;
        FuncStats deregisterValidator;
        FuncStats claimWithdrawal;
        FuncStats claimValidatorExit;
        FuncStats createActor;
        FuncStats createValidator;
        FuncStats advanceTime;
        FuncStats updateX25519Key;
        FuncStats updateSlhDsaKey;
        FuncStats updateConsensusKeysV4;
    }

    struct CallStatsAny {
        FuncStats delegate;
        FuncStats undelegate;
        FuncStats deregisterValidator;
        FuncStats claimValidatorExit;
        FuncStats updateX25519Key;
        FuncStats registerValidatorV4;
        FuncStats updateSlhDsaKey;
        FuncStats updateConsensusKeysV4;
    }

    struct CallStats {
        CallStatsOk ok;
        CallStatsAny any;
    }

    CallStats public stats;

    function getCallStats() external view returns (CallStats memory) {
        return stats;
    }
}

contract StakeTableV2PropTestBase is FunctionCallTracking {
    using EnumerableSet for EnumerableSet.AddressSet;

    struct TestState {
        uint256 trackedTotalSupply;
        uint256 totalDelegated;
        uint256 totalPendingWithdrawal;
        uint256 numPendingWithdrawals;
        uint256 numActiveDelegations;
        uint256 activeStake;
    }

    // Actors can be validators and/or delegators
    struct Actors {
        EnumerableSet.AddressSet all;
        mapping(address actor => uint256 balance) initialBalances;
        mapping(address actor => ActorFunds funds) trackedFunds;
    }

    struct ActorFunds {
        uint256 delegated;
        uint256 pendingWithdrawal;
    }

    // All validators are in `all`, other sets are used to track validators in
    // specific states.
    struct Validators {
        EnumerableSet.AddressSet all;
        EnumerableSet.AddressSet active;
        EnumerableSet.AddressSet exited;
        EnumerableSet.AddressSet staked;
        EnumerableSet.AddressSet withPendingWithdrawals;
    }

    struct Delegators {
        mapping(address validator => EnumerableSet.AddressSet delegators) delegators;
        mapping(address validator => EnumerableSet.AddressSet actors) pendingWithdrawals;
    }

    StakeTableV4 public stakeTable;
    MockERC20 public token;
    MockLightClient public lightClient;
    IVM public ivm = IVM(0x7109709ECfa91a80626fF3989D68f67F5b1DD12D);

    uint256 public constant INITIAL_BALANCE = 1000000000e18;
    uint256 public constant EXIT_ESCROW_PERIOD = 7 days;
    // Validators with a BLS key, registered before the V4 upgrade, as on mainnet.
    uint256 public constant LEGACY_VALIDATORS = 3;

    // Organized state tracking
    Validators internal validators;
    Delegators internal delegators;
    TestState public testState;
    Actors internal actors;

    // Ghost state for x25519 keys
    mapping(bytes32 key => bool used) internal usedX25519Keys;
    uint256 internal x25519KeyCounter;

    // Ghost state for V4 keys. "Any" actions take SLH-DSA and Schnorr keys from small pools, so
    // they sometimes reuse a key. "Ok" actions take new keys from the counters.
    uint256 public constant SLH_DSA_KEY_POOL_SIZE = 32;
    uint256 public constant SCHNORR_KEY_POOL_SIZE = 64;
    uint256 internal constant SLH_DSA_SIG_LENGTH = 17088;
    mapping(bytes32 slhDsaKey => bool accepted) internal acceptedSlhDsaKeys;
    bytes32[] internal acceptedSlhDsaKeyList;
    // Successful calls with an SLH-DSA key the contract had accepted before. Must stay zero.
    uint256 internal slhDsaKeyReusesAccepted;
    uint256 internal slhDsaKeyCounter;
    uint256 internal schnorrKeyCounter;

    // Ghost state for Ed448 keys, from a pool of their own, so that a call can reuse only the Ed448
    // key.
    uint256 public constant ED448_KEY_POOL_SIZE = 32;
    uint256 internal constant ED448_KEY_LENGTH = 57;
    uint256 internal constant ED448_SIG_LENGTH = 114;
    mapping(bytes ed448Key => bool accepted) internal acceptedEd448Keys;
    bytes[] internal acceptedEd448KeyList;
    // Successful calls with an Ed448 key the contract had accepted before. Must stay zero.
    uint256 internal ed448KeyReusesAccepted;
    uint256 internal ed448KeyCounter;

    // For current validator and actor modifiers
    address internal validator;
    address internal actor;

    // Like foundry's `bound`, but usable from echidna and forge
    function boundRange(uint256 x, uint256 min, uint256 max) public pure returns (uint256 result) {
        require(min <= max, "boundRange: min > max");
        if (max == min) return min;

        // If x is already in bounds, return it
        if (x >= min && x <= max) return x;

        // Otherwise, bound it within the range
        uint256 range = max - min + 1;
        return min + (x % range);
    }

    modifier withValidator(uint256 valIndex) virtual {
        if (validators.all.length() == 0) {
            createValidator(valIndex);
        }
        validator = validators.all.at(valIndex % validators.all.length());
        _;
    }

    modifier withActiveValidator(uint256 valIndex) virtual {
        if (validators.active.length() == 0) {
            createValidator(valIndex);
        }
        validator = validators.active.at(valIndex % validators.active.length());
        _;
    }

    modifier useActor(uint256 actorIndex) virtual {
        if (actors.all.length() == 0) {
            createActor(actorIndex);
        }
        actor = actors.all.at(actorIndex % actors.all.length());
        ivm.startPrank(actor);
        _;
        ivm.stopPrank();
    }

    constructor() {
        deployStakeTable();
        testState.trackedTotalSupply = token.totalSupply();
    }

    function deployStakeTable() internal {
        address admin = address(this);

        token = new MockERC20();
        lightClient = new MockLightClient();

        // Deploy V1 implementation contract
        StakeTable stakeTableV1Impl = new StakeTable();

        // Encode initialization data for V1
        bytes memory initData = abi.encodeWithSignature(
            "initialize(address,address,uint256,address)",
            address(token),
            address(lightClient),
            EXIT_ESCROW_PERIOD,
            admin
        );

        // Deploy proxy with V1 implementation
        ERC1967Proxy proxy = new ERC1967Proxy(address(stakeTableV1Impl), initData);

        // Deploy V2 implementation contract
        MockStakeTableV2 stakeTableV2Impl = new MockStakeTableV2();

        // Upgrade to V2
        MockStakeTableV2.InitialCommission[] memory emptyCommissions;
        StakeTable(payable(address(proxy)))
            .upgradeToAndCall(
                address(stakeTableV2Impl),
                abi.encodeWithSignature(
                    "initializeV2(address,address,uint256,(address,uint16)[])",
                    admin,
                    admin,
                    0,
                    emptyCommissions
                )
            );

        // Deploy V3 implementation contract
        MockStakeTableV3 stakeTableV3Impl = new MockStakeTableV3();

        // Upgrade to V3
        MockStakeTableV2(payable(address(proxy)))
            .upgradeToAndCall(
                address(stakeTableV3Impl),
                abi.encodeWithSelector(StakeTableV3.initializeV3.selector)
            );

        stakeTable = StakeTableV4(payable(address(proxy)));
        for (uint256 i = 0; i < LEGACY_VALIDATORS; i++) {
            createLegacyValidator(i);
        }

        // Upgrade to V4, which deprecates `registerValidatorV3`
        MockStakeTableV3(payable(address(proxy)))
            .upgradeToAndCall(
                address(new StakeTableV4()),
                abi.encodeWithSelector(StakeTableV4.initializeV4.selector)
            );
    }

    function genDummyValidatorKeys(address _validator)
        internal
        pure
        returns (
            BN254.G2Point memory blsVK,
            EdOnBN254.EdOnBN254Point memory schnorrVK,
            BN254.G1Point memory blsSig,
            bytes memory schnorrSig
        )
    {
        blsVK = BN254.G2Point({
            x0: BN254.BaseField.wrap(uint256(keccak256(abi.encode(_validator, "x0")))),
            x1: BN254.BaseField.wrap(uint256(keccak256(abi.encode(_validator, "x1")))),
            y0: BN254.BaseField.wrap(uint256(keccak256(abi.encode(_validator, "y0")))),
            y1: BN254.BaseField.wrap(uint256(keccak256(abi.encode(_validator, "y1"))))
        });

        schnorrVK = EdOnBN254.EdOnBN254Point({
            // Keep Schnorr coordinates canonical for StakeTable validation:
            // x in [1, P_MOD-1], y in [0, P_MOD-1].
            x: (uint256(keccak256(abi.encode(_validator, "schnorr_x"))) % (EdOnBN254.P_MOD - 1))
                + 1,
            y: uint256(keccak256(abi.encode(_validator, "schnorr_y"))) % EdOnBN254.P_MOD
        });

        blsSig = BN254.G1Point({
            x: BN254.BaseField.wrap(uint256(keccak256(abi.encode(_validator, "sig_x")))),
            y: BN254.BaseField.wrap(uint256(keccak256(abi.encode(_validator, "sig_y"))))
        });

        schnorrSig = abi.encode(keccak256(abi.encode(_validator, "schnorr_sig")));
    }

    function totalOwnedAmount(address account) public view returns (uint256) {
        uint256 walletBalance = token.balanceOf(account);
        ActorFunds memory funds = actors.trackedFunds[account];
        return walletBalance + funds.delegated + funds.pendingWithdrawal;
    }

    // NOTE: The create validator function is used to generate a new validators
    // successfully. Therefore there is no `registerValidatorOk` function. That
    // function is not only a fuzzing target but is also used to create
    // validators if needed for other functions to execute. Hence it doesn't
    // follow the `Ok`/`Any` pattern.

    function newAddress(uint256 seed) internal view returns (address) {
        address candidate = address(uint160(uint256(keccak256(abi.encode(seed)))));

        // If address is already an actor, increment until we find an available one
        while (actors.all.contains(candidate)) {
            candidate = address(uint160(candidate) + 1);
        }

        return candidate;
    }

    function deregisterValidatorOk(uint256 valIndex) public {
        if (validators.active.length() == 0) {
            return;
        }
        address val = validators.active.at(valIndex % validators.active.length());

        ivm.prank(val);
        stakeTable.deregisterValidator();
        trackDeregisterValidator(val);
        stats.ok.deregisterValidator.ok++;
    }

    function deregisterValidatorAny(uint256 valIndex) public {
        if (validators.all.length() == 0) {
            return;
        }
        address val = validators.all.at(valIndex % validators.all.length());

        ivm.prank(val);
        try stakeTable.deregisterValidator() {
            trackDeregisterValidator(val);
            stats.any.deregisterValidator.ok++;
        } catch {
            stats.any.deregisterValidator.reverts++;
        }
    }

    function createActor(uint256 seed) public returns (address) {
        address newActor = newAddress(seed);

        // Fund the actor with tokens
        token.mint(newActor, INITIAL_BALANCE);
        actors.initialBalances[newActor] = INITIAL_BALANCE;
        testState.trackedTotalSupply += INITIAL_BALANCE;

        // Approve stake table to spend tokens
        ivm.prank(newActor);
        token.approve(address(stakeTable), type(uint256).max);

        // Add to actors array and map
        actors.all.add(newActor);
        stats.ok.createActor.ok++;

        return newActor;
    }

    /// @dev Register a validator with a BLS key through the V3 mock, which skips the signature
    /// checks. Only possible before the V4 upgrade.
    function createLegacyValidator(uint256 seed) internal {
        address val = createActor(seed);

        (
            BN254.G2Point memory blsVK,
            EdOnBN254.EdOnBN254Point memory schnorrVK,
            BN254.G1Point memory blsSig,
            bytes memory schnorrSig
        ) = genDummyValidatorKeys(val);

        bytes32 x25519Key = keccak256(abi.encode("validator-x25519", val));

        ivm.prank(val);
        MockStakeTableV3(payable(address(stakeTable)))
            .registerValidatorV3(
                blsVK, schnorrVK, blsSig, schnorrSig, 1000, "", x25519Key, "10.0.0.1:8080"
            );
        usedX25519Keys[x25519Key] = true;
        trackRegisterValidator(val);
    }

    function delegateOk(uint256 actorIndex, uint256 valIndex, uint256 amount)
        public
        withActiveValidator(valIndex)
        useActor(actorIndex)
    {
        uint256 balance = token.balanceOf(actor);
        if (balance == 0) return;

        uint256 minAmount = stakeTable.minDelegateAmount();

        if (balance < minAmount) return;

        amount = boundRange(amount, minAmount, balance);

        stakeTable.delegate(validator, amount);
        trackDelegate(actor, validator, amount);
        stats.ok.delegate.ok++;
    }

    function delegateAny(uint256 actorIndex, uint256 valIndex, uint256 amount)
        public
        withActiveValidator(valIndex)
        useActor(actorIndex)
    {
        try stakeTable.delegate(validator, amount) {
            trackDelegate(actor, validator, amount);
            stats.any.delegate.ok++;
        } catch {
            stats.any.delegate.reverts++;
        }
    }

    // Check if an undelegation exists and verify consistency between the undelegations
    // mapping and getUndelegation function. Returns undelegation details if it exists.
    function checkUndelegation(address val, address del)
        internal
        view
        returns (bool exists, uint64 id, uint256 amount, uint256 unlocksAt)
    {
        (uint256 mappingAmount, uint256 mappingUnlocksAt) = stakeTable.undelegations(val, del);

        if (mappingAmount > 0) {
            try stakeTable.getUndelegation(val, del) returns (
                uint64 _id, uint256 _amount, uint256 _unlocksAt
            ) {
                require(_amount == mappingAmount, "getUndelegation amount != mapping amount");
                require(
                    _unlocksAt == mappingUnlocksAt, "getUndelegation unlocksAt != mapping unlocksAt"
                );
                require(_amount > 0, "undelegation exists with zero amount");
                return (true, _id, _amount, _unlocksAt);
            } catch {
                revert("getUndelegation reverted but mapping shows undelegation exists");
            }
        } else {
            try stakeTable.getUndelegation(val, del) returns (uint64, uint256, uint256) {
                revert("getUndelegation succeeded but mapping shows no undelegation");
            } catch {
                return (false, 0, 0, 0);
            }
        }
    }

    function undelegateOk(uint256 actorIndex, uint256 valIndex, uint256 amount) public {
        // Use validators with delegations for higher success rate
        if (validators.staked.length() == 0) return;

        validator = validators.staked.at(valIndex % validators.staked.length());

        EnumerableSet.AddressSet storage validatorDelegators = delegators.delegators[validator];

        actor = validatorDelegators.at(actorIndex % validatorDelegators.length());

        // only one pending withdrawal is allowed at a time
        (bool exists,,,) = checkUndelegation(validator, actor);
        if (exists) return;

        uint256 delegatedAmount = stakeTable.delegations(validator, actor);

        if (delegatedAmount == 0) {
            revert("Tracking inconsistency: delegatedAmount=0 but actor still has delegations");
        }

        amount = boundRange(amount, 1, delegatedAmount);

        ivm.prank(actor);
        stakeTable.undelegate(validator, amount);
        trackUndelegate(actor, validator, amount);
        stats.ok.undelegate.ok++;
    }

    function undelegateAny(uint256 actorIndex, uint256 valIndex, uint256 amount)
        public
        withActiveValidator(valIndex)
        useActor(actorIndex)
    {
        try stakeTable.undelegate(validator, amount) {
            trackUndelegate(actor, validator, amount);
            stats.any.undelegate.ok++;
        } catch {
            stats.any.undelegate.reverts++;
        }
    }

    function trackDelegate(address actorAddr, address val, uint256 amount) internal {
        testState.totalDelegated += amount;
        testState.activeStake += amount;
        actors.trackedFunds[actorAddr].delegated += amount;
        validators.staked.add(val);

        // Only increment counter if this is a new delegation (actor wasn't already delegating to
        // this validator)
        if (!delegators.delegators[val].contains(actorAddr)) {
            testState.numActiveDelegations++;
        }
        delegators.delegators[val].add(actorAddr);
    }

    function trackUndelegate(address actorAddr, address val, uint256 amount) internal {
        testState.totalDelegated -= amount;
        testState.totalPendingWithdrawal += amount;
        testState.activeStake -= amount;
        actors.trackedFunds[actorAddr].delegated -= amount;
        actors.trackedFunds[actorAddr].pendingWithdrawal += amount;
        addPendingWithdrawal(actorAddr, val);

        // Remove delegator from tracking if delegation amount reaches 0
        if (stakeTable.delegations(val, actorAddr) == 0) {
            trackRemoveDelegation(val, actorAddr);
        }
    }

    function trackRemoveDelegation(address val, address del) internal {
        if (delegators.delegators[val].contains(del)) {
            delegators.delegators[val].remove(del);
            testState.numActiveDelegations--;
            // Remove from staked validators if delegation amount reaches 0
            if (delegators.delegators[val].length() == 0) {
                validators.staked.remove(val);
            }
        }
    }

    function trackRegisterValidator(address val) internal {
        validators.all.add(val);
        validators.active.add(val);
    }

    function trackDeregisterValidator(address val) internal {
        validators.active.remove(val);
        validators.exited.add(val);
        validators.staked.remove(val);

        (uint256 validatorDelegatedAmount,) = stakeTable.validators(val);
        testState.activeStake -= validatorDelegatedAmount;
    }

    function trackClaimWithdrawal(address actorAddr, address val, uint256 undelegationAmount)
        internal
    {
        testState.totalPendingWithdrawal -= undelegationAmount;
        actors.trackedFunds[actorAddr].pendingWithdrawal -= undelegationAmount;
        delegators.pendingWithdrawals[val].remove(actorAddr);
        if (delegators.pendingWithdrawals[val].length() == 0) {
            validators.withPendingWithdrawals.remove(val);
        }
        testState.numPendingWithdrawals--;
    }

    function trackClaimValidatorExit(address actorAddr, address val, uint256 delegatedAmount)
        internal
    {
        testState.totalDelegated -= delegatedAmount;
        actors.trackedFunds[actorAddr].delegated -= delegatedAmount;
        trackRemoveDelegation(val, actorAddr);
    }

    function addPendingWithdrawal(address actorAddr, address val) internal {
        if (delegators.pendingWithdrawals[val].contains(actorAddr)) return; // Already exists

        delegators.pendingWithdrawals[val].add(actorAddr);
        validators.withPendingWithdrawals.add(val);
        testState.numPendingWithdrawals++;
    }

    function claimWithdrawalOk(uint256 withdrawalIndex) public {
        if (validators.withPendingWithdrawals.length() == 0) return;

        // Pick a validator with pending withdrawals
        address val = validators.withPendingWithdrawals
            .at(withdrawalIndex % validators.withPendingWithdrawals.length());

        // Pick an actor with pending withdrawal for this validator
        EnumerableSet.AddressSet storage pendingActors = delegators.pendingWithdrawals[val];
        if (pendingActors.length() == 0) return;

        address pendingActor = pendingActors.at(withdrawalIndex % pendingActors.length());

        (bool exists,, uint256 undelegationAmount, uint256 unlocksAt) =
            checkUndelegation(val, pendingActor);
        if (!exists) return;

        if (block.timestamp < unlocksAt) {
            // Advance time by escrow period to enable withdrawal
            ivm.warp(block.timestamp + EXIT_ESCROW_PERIOD);
        }

        ivm.prank(pendingActor);
        stakeTable.claimWithdrawal(val);
        trackClaimWithdrawal(pendingActor, val, undelegationAmount);
        stats.ok.claimWithdrawal.ok++;
    }

    // Getter functions for external contract usage (invariant tests, stats logging)
    function getNumActors() external view returns (uint256) {
        return actors.all.length();
    }

    function getNumAllValidators() external view returns (uint256) {
        return validators.all.length();
    }

    function getNumActiveValidators() external view returns (uint256) {
        return validators.active.length();
    }

    function getNumPendingWithdrawals() external view returns (uint256) {
        return testState.numPendingWithdrawals;
    }

    function getNumValidatorsWithDelegations() external view returns (uint256) {
        return validators.staked.length();
    }

    function getNumExitedValidators() external view returns (uint256) {
        return validators.exited.length();
    }

    function getActorAtIndex(uint256 index) external view returns (address) {
        return actors.all.at(index);
    }

    function getInitialBalance(address actorAddr) external view returns (uint256) {
        return actors.initialBalances[actorAddr];
    }

    function getTestState() external view returns (TestState memory) {
        return testState;
    }

    function getActiveStake() external view returns (uint256) {
        return testState.activeStake;
    }

    function getNumAcceptedSlhDsaKeys() external view returns (uint256) {
        return acceptedSlhDsaKeyList.length;
    }

    function getNumSlhDsaKeyReusesAccepted() external view returns (uint256) {
        return slhDsaKeyReusesAccepted;
    }

    function getNumAcceptedEd448Keys() external view returns (uint256) {
        return acceptedEd448KeyList.length;
    }

    function getNumEd448KeyReusesAccepted() external view returns (uint256) {
        return ed448KeyReusesAccepted;
    }

    function getTotalSuccesses() external view returns (uint256) {
        uint256 total = 0;
        // Ok functions
        total += stats.ok.delegate.ok;
        total += stats.ok.undelegate.ok;
        total += stats.ok.deregisterValidator.ok;
        total += stats.ok.claimWithdrawal.ok;
        total += stats.ok.claimValidatorExit.ok;
        total += stats.ok.createActor.ok;
        total += stats.ok.createValidator.ok;
        total += stats.ok.advanceTime.ok;
        total += stats.ok.updateX25519Key.ok;
        total += stats.ok.updateSlhDsaKey.ok;
        total += stats.ok.updateConsensusKeysV4.ok;
        // Any functions
        total += stats.any.delegate.ok;
        total += stats.any.undelegate.ok;
        total += stats.any.deregisterValidator.ok;
        total += stats.any.claimValidatorExit.ok;
        total += stats.any.updateX25519Key.ok;
        total += stats.any.registerValidatorV4.ok;
        total += stats.any.updateSlhDsaKey.ok;
        total += stats.any.updateConsensusKeysV4.ok;
        return total;
    }

    function getTotalReverts() external view returns (uint256) {
        uint256 total = 0;
        total += stats.any.delegate.reverts;
        total += stats.any.undelegate.reverts;
        total += stats.any.deregisterValidator.reverts;
        total += stats.any.claimValidatorExit.reverts;
        total += stats.any.updateX25519Key.reverts;
        total += stats.any.registerValidatorV4.reverts;
        total += stats.any.updateSlhDsaKey.reverts;
        total += stats.any.updateConsensusKeysV4.reverts;
        return total;
    }

    function getTotalCalls() external view returns (uint256) {
        return this.getTotalSuccesses() + this.getTotalReverts();
    }

    function advanceTime(uint256 seed) public {
        // Advance time by a random amount up to the escrow period
        uint256 timeAdvance = boundRange(seed, 1, EXIT_ESCROW_PERIOD);
        ivm.warp(block.timestamp + timeAdvance);
        stats.ok.advanceTime.ok++;
    }

    function claimValidatorExitOk(uint256 valIndex, uint256 delegatorIndex) public {
        if (validators.exited.length() == 0) return;

        validator = validators.exited.at(valIndex % validators.exited.length());

        // Check if validator has actually exited
        uint256 unlocksAt = stakeTable.validatorExits(validator);
        if (unlocksAt == 0) return;

        // Use the delegators set for this validator to find an actual delegator
        EnumerableSet.AddressSet storage validatorDelegators = delegators.delegators[validator];
        if (validatorDelegators.length() == 0) return;

        actor = validatorDelegators.at(delegatorIndex % validatorDelegators.length());

        // Get the delegation amount - should always be > 0 since actor is in delegators set
        uint256 delegatedAmount = stakeTable.delegations(validator, actor);
        require(delegatedAmount > 0, "delegator in set but has zero delegation");

        // Advance time if needed
        if (block.timestamp < unlocksAt) {
            ivm.warp(block.timestamp + EXIT_ESCROW_PERIOD);
        }

        ivm.prank(actor);
        stakeTable.claimValidatorExit(validator);
        trackClaimValidatorExit(actor, validator, delegatedAmount);
        stats.ok.claimValidatorExit.ok++;
    }

    function claimValidatorExitAny(uint256 valIndex, uint256 delegatorIndex) public {
        if (validators.exited.length() == 0) return;

        validator = validators.exited.at(valIndex % validators.exited.length());

        // Use actors set to pick a delegator
        if (actors.all.length() == 0) return;

        actor = actors.all.at(delegatorIndex % actors.all.length());

        // Read delegation amount BEFORE claiming (claimValidatorExit clears it)
        uint256 delegatedAmount = stakeTable.delegations(validator, actor);

        ivm.prank(actor);
        try stakeTable.claimValidatorExit(validator) {
            trackClaimValidatorExit(actor, validator, delegatedAmount);
            stats.any.claimValidatorExit.ok++;
        } catch {
            stats.any.claimValidatorExit.reverts++;
        }
    }

    /// @dev Map a seed to a canonical x25519 key: little-endian value in [1, CURVE25519_P - 1].
    /// StakeTableV3.updateX25519Key rejects non-canonical encodings, so keccak output cannot be
    /// used directly for the `Ok` path.
    function canonicalX25519Key(bytes32 seed) internal pure returns (bytes32) {
        uint256 v = uint256(seed) % (((uint256(1) << 255) - 19) - 1) + 1;
        uint256 be = 0;
        for (uint256 i = 0; i < 32; i++) {
            be |= uint256(uint8(v >> (8 * i))) << (8 * (31 - i));
        }
        return bytes32(be);
    }

    function updateX25519KeyOk(uint256 actorIndex) public withActiveValidator(actorIndex) {
        x25519KeyCounter++;
        bytes32 x25519Key =
            canonicalX25519Key(keccak256(abi.encode("x25519-setkey", x25519KeyCounter)));

        ivm.prank(validator);
        stakeTable.updateX25519Key(x25519Key);
        usedX25519Keys[x25519Key] = true;
        stats.ok.updateX25519Key.ok++;
    }

    function updateX25519KeyAny(uint256 actorIndex, bytes32 x25519Key) public useActor(actorIndex) {
        try stakeTable.updateX25519Key(x25519Key) {
            usedX25519Keys[x25519Key] = true;
            stats.any.updateX25519Key.ok++;
        } catch {
            stats.any.updateX25519Key.reverts++;
        }
    }

    /// @dev Create a new actor and register it through V4, without a BLS key. All its keys are
    /// new, so the registration must succeed.
    function createValidator(uint256 seed) public returns (address) {
        address val = createActor(seed);
        EdOnBN254.EdOnBN254Point memory schnorrVK = newSchnorrKey();
        bytes32 slhDsaVK = newSlhDsaKey();
        bytes memory ed448VK = newEd448Key();
        bytes32 x25519Key = newCanonicalX25519Key();

        ivm.prank(val);
        stakeTable.registerValidatorV4(
            schnorrVK,
            schnorrSig64(),
            1000,
            "",
            x25519Key,
            "10.0.0.1:8080",
            slhDsaVK,
            slhDsaSig(),
            ed448VK,
            ed448Sig()
        );
        trackRegisterValidator(val);
        usedX25519Keys[x25519Key] = true;
        trackAcceptedSlhDsaKey(slhDsaVK, false);
        trackAcceptedEd448Key(ed448VK, false);
        stats.ok.createValidator.ok++;

        return val;
    }

    function registerValidatorV4Any(uint256 actorIndex, uint256 slhDsaSeed, uint256 ed448Seed)
        public
        useActor(actorIndex)
    {
        EdOnBN254.EdOnBN254Point memory schnorrVK = newSchnorrKey();
        bytes32 slhDsaVK = pooledSlhDsaKey(slhDsaSeed);
        bytes memory ed448VK = pooledEd448Key(ed448Seed);
        bytes32 x25519Key = newCanonicalX25519Key();
        bool usedBefore = acceptedSlhDsaKeys[slhDsaVK];
        bool ed448UsedBefore = acceptedEd448Keys[ed448VK];

        try stakeTable.registerValidatorV4(
            schnorrVK,
            schnorrSig64(),
            1000,
            "",
            x25519Key,
            "10.0.0.1:8080",
            slhDsaVK,
            slhDsaSig(),
            ed448VK,
            ed448Sig()
        ) {
            trackRegisterValidator(actor);
            usedX25519Keys[x25519Key] = true;
            trackAcceptedSlhDsaKey(slhDsaVK, usedBefore);
            trackAcceptedEd448Key(ed448VK, ed448UsedBefore);
            stats.any.registerValidatorV4.ok++;
        } catch {
            stats.any.registerValidatorV4.reverts++;
        }
    }

    function updateSlhDsaKeyOk(uint256 valIndex) public withActiveValidator(valIndex) {
        bytes32 slhDsaVK = newSlhDsaKey();
        bytes memory ed448VK = newEd448Key();

        ivm.prank(validator);
        stakeTable.updateSlhDsaKey(slhDsaVK, slhDsaSig(), ed448VK, ed448Sig());
        trackAcceptedSlhDsaKey(slhDsaVK, false);
        trackAcceptedEd448Key(ed448VK, false);
        stats.ok.updateSlhDsaKey.ok++;
    }

    /// @dev Any validator, active or exited, with a key from the pool.
    function updateSlhDsaKeyAny(uint256 valIndex, uint256 slhDsaSeed, uint256 ed448Seed)
        public
        withValidator(valIndex)
    {
        bytes32 slhDsaVK = pooledSlhDsaKey(slhDsaSeed);
        bytes memory ed448VK = pooledEd448Key(ed448Seed);
        bool usedBefore = acceptedSlhDsaKeys[slhDsaVK];
        bool ed448UsedBefore = acceptedEd448Keys[ed448VK];

        ivm.prank(validator);
        try stakeTable.updateSlhDsaKey(slhDsaVK, slhDsaSig(), ed448VK, ed448Sig()) {
            trackAcceptedSlhDsaKey(slhDsaVK, usedBefore);
            trackAcceptedEd448Key(ed448VK, ed448UsedBefore);
            stats.any.updateSlhDsaKey.ok++;
        } catch {
            stats.any.updateSlhDsaKey.reverts++;
        }
    }

    function updateConsensusKeysV4Ok(uint256 valIndex) public withActiveValidator(valIndex) {
        EdOnBN254.EdOnBN254Point memory schnorrVK = newSchnorrKey();
        bytes32 slhDsaVK = newSlhDsaKey();
        bytes memory ed448VK = newEd448Key();

        ivm.prank(validator);
        stakeTable.updateConsensusKeysV4(
            schnorrVK, schnorrSig64(), slhDsaVK, slhDsaSig(), ed448VK, ed448Sig()
        );
        trackAcceptedSlhDsaKey(slhDsaVK, false);
        trackAcceptedEd448Key(ed448VK, false);
        stats.ok.updateConsensusKeysV4.ok++;
    }

    /// @dev Any validator, active or exited, with both keys from the pools.
    function updateConsensusKeysV4Any(
        uint256 valIndex,
        uint256 schnorrSeed,
        uint256 slhDsaSeed,
        uint256 ed448Seed
    ) public withValidator(valIndex) {
        EdOnBN254.EdOnBN254Point memory schnorrVK = pooledSchnorrKey(schnorrSeed);
        bytes32 slhDsaVK = pooledSlhDsaKey(slhDsaSeed);
        bytes memory ed448VK = pooledEd448Key(ed448Seed);
        bool usedBefore = acceptedSlhDsaKeys[slhDsaVK];
        bool ed448UsedBefore = acceptedEd448Keys[ed448VK];

        ivm.prank(validator);
        try stakeTable.updateConsensusKeysV4(
            schnorrVK, schnorrSig64(), slhDsaVK, slhDsaSig(), ed448VK, ed448Sig()
        ) {
            trackAcceptedSlhDsaKey(slhDsaVK, usedBefore);
            trackAcceptedEd448Key(ed448VK, ed448UsedBefore);
            stats.any.updateConsensusKeysV4.ok++;
        } catch {
            stats.any.updateConsensusKeysV4.reverts++;
        }
    }

    /// @dev Record an SLH-DSA key the contract accepted. `usedBefore` means the contract had
    /// already accepted the key, which must never happen.
    function trackAcceptedSlhDsaKey(bytes32 slhDsaKey, bool usedBefore) internal {
        if (usedBefore) {
            slhDsaKeyReusesAccepted++;
            return;
        }
        acceptedSlhDsaKeys[slhDsaKey] = true;
        acceptedSlhDsaKeyList.push(slhDsaKey);
    }

    function newSlhDsaKey() internal returns (bytes32) {
        slhDsaKeyCounter++;
        return keccak256(abi.encode("slh-dsa-new", slhDsaKeyCounter));
    }

    function pooledSlhDsaKey(uint256 seed) internal pure returns (bytes32) {
        return keccak256(abi.encode("slh-dsa-pool", seed % SLH_DSA_KEY_POOL_SIZE));
    }

    /// @dev Right length, not a valid signature: the contract checks only the length.
    function slhDsaSig() internal pure returns (bytes memory) {
        return new bytes(SLH_DSA_SIG_LENGTH);
    }

    /// @dev Record an Ed448 key the contract accepted. `usedBefore` means the contract had
    /// already accepted the key, which must never happen.
    function trackAcceptedEd448Key(bytes memory ed448Key, bool usedBefore) internal {
        if (usedBefore) {
            ed448KeyReusesAccepted++;
            return;
        }
        acceptedEd448Keys[ed448Key] = true;
        acceptedEd448KeyList.push(ed448Key);
    }

    function newEd448Key() internal returns (bytes memory) {
        ed448KeyCounter++;
        return canonicalEd448Key(keccak256(abi.encode("ed448-new", ed448KeyCounter)));
    }

    function pooledEd448Key(uint256 seed) internal pure returns (bytes memory) {
        return canonicalEd448Key(keccak256(abi.encode("ed448-pool", seed % ED448_KEY_POOL_SIZE)));
    }

    /// @dev A canonical encoding of an Ed448 key: y below p, because its top byte (55) is below
    /// 0xff, and a clear sign byte (56). Not a point check: the contract does not check that.
    function canonicalEd448Key(bytes32 seed) internal pure returns (bytes memory key) {
        bytes memory raw = abi.encodePacked(seed, keccak256(abi.encode(seed)));
        key = new bytes(ED448_KEY_LENGTH);
        for (uint256 i = 0; i < ED448_KEY_LENGTH - 1; i++) {
            key[i] = raw[i];
        }
        if (key[55] == 0xff) {
            key[55] = 0xfe;
        }
    }

    /// @dev Right length, not a valid signature: the contract checks only the length.
    function ed448Sig() internal pure returns (bytes memory) {
        return new bytes(ED448_SIG_LENGTH);
    }

    function newSchnorrKey() internal returns (EdOnBN254.EdOnBN254Point memory) {
        schnorrKeyCounter++;
        return schnorrKeyFromSeed(abi.encode("schnorr-new", schnorrKeyCounter));
    }

    function pooledSchnorrKey(uint256 seed)
        internal
        pure
        returns (EdOnBN254.EdOnBN254Point memory)
    {
        return schnorrKeyFromSeed(abi.encode("schnorr-pool", seed % SCHNORR_KEY_POOL_SIZE));
    }

    /// @dev Canonical coordinates, as in `genDummyValidatorKeys`.
    function schnorrKeyFromSeed(bytes memory seed)
        internal
        pure
        returns (EdOnBN254.EdOnBN254Point memory)
    {
        return EdOnBN254.EdOnBN254Point({
            x: (uint256(keccak256(abi.encode(seed, "x"))) % (EdOnBN254.P_MOD - 1)) + 1,
            y: uint256(keccak256(abi.encode(seed, "y"))) % EdOnBN254.P_MOD
        });
    }

    /// @dev V4 functions check the Schnorr signature length; `genDummyValidatorKeys` gives 32
    /// bytes, which only `MockStakeTableV3.registerValidatorV3` accepts.
    function schnorrSig64() internal pure returns (bytes memory) {
        return new bytes(64);
    }

    /// @dev `registerValidatorV4` needs a canonical x25519 key.
    function newCanonicalX25519Key() internal returns (bytes32) {
        x25519KeyCounter++;
        return canonicalX25519Key(keccak256(abi.encode("x25519-v4", x25519KeyCounter)));
    }

    // NOTE: intended to be run at the end of the test
    //
    // We used to have a bug where the contract lost track of pending
    // withdrawals by overwriting them. Draining all tracked funds from the
    // contract will surface such inconsistencies.
    //
    // TODO: this function is missing tracking. Refactor out helper functions to
    // perform actions and update tracking. Use them here and in the Ok()
    // functions.
    //
    // solhint-disable code-complexity
    function withdrawAllFunds() public {
        // unlock
        ivm.warp(block.timestamp + EXIT_ESCROW_PERIOD);

        for (uint256 i = 0; i < actors.all.length(); i++) {
            address del = actors.all.at(i);
            for (uint256 j = 0; j < validators.all.length(); j++) {
                address val = validators.all.at(j);

                // claim undelegation
                (bool exists,, uint256 undelegationAmount,) = checkUndelegation(val, del);
                if (exists) {
                    ivm.prank(del);
                    stakeTable.claimWithdrawal(val);
                    trackClaimWithdrawal(del, val, undelegationAmount);
                }

                uint256 delegatedAmount = stakeTable.delegations(val, del);

                if (delegatedAmount > 0) {
                    //  if validator exited, claim exit
                    uint256 validatorExitTime = stakeTable.validatorExits(val);
                    if (validatorExitTime > 0) {
                        ivm.prank(del);
                        stakeTable.claimValidatorExit(val);
                        trackClaimValidatorExit(del, val, delegatedAmount);
                    } else {
                        // undelegate remaining delegated amount
                        ivm.prank(del);
                        stakeTable.undelegate(val, delegatedAmount);
                        trackUndelegate(del, val, delegatedAmount);
                    }
                }
            }
        }

        // unlock
        ivm.warp(block.timestamp + EXIT_ESCROW_PERIOD);

        // Finally, claim the new withdrawals
        for (uint256 i = 0; i < actors.all.length(); i++) {
            address del = actors.all.at(i);
            for (uint256 j = 0; j < validators.all.length(); j++) {
                address val = validators.all.at(j);
                (bool exists,, uint256 undelegationAmount,) = checkUndelegation(val, del);
                if (exists) {
                    ivm.prank(del);
                    stakeTable.claimWithdrawal(val);
                    trackClaimWithdrawal(del, val, undelegationAmount);
                }
            }
        }
    }

    function verifyFinalState() external view {
        // Verify StakeTable has zero balance
        uint256 contractBalance = token.balanceOf(address(stakeTable));
        require(contractBalance == 0, "StakeTable should have zero balance after full withdrawal");

        // Verify each actor has their original balance back
        for (uint256 i = 0; i < actors.all.length(); i++) {
            address actor_ = actors.all.at(i);
            uint256 currentBalance = token.balanceOf(actor_);
            uint256 originalBalance = actors.initialBalances[actor_];
            require(currentBalance == originalBalance, "Actor should have original balance back");
        }

        // Verify no pending withdrawals remain
        require(testState.totalPendingWithdrawal == 0, "No pending withdrawals should remain");
        require(testState.totalDelegated == 0, "No delegations should remain");

        require(
            testState.activeStake == 0, "Total validator stake should be zero after full withdrawal"
        );
    }

    /// @dev Assert sum of delegated amounts to a validator equals validator.delegatedAmount
    ///
    /// Iterates over all validators and their delegators, and is therefore very slow.
    function assertValidatorDelegatedAmountSum() public view {
        for (uint256 i = 0; i < validators.all.length(); i++) {
            address val = validators.all.at(i);

            // Get the validator's delegatedAmount from the contract
            (uint256 validatorDelegatedAmount,) = stakeTable.validators(val);

            // Calculate sum of all individual delegations to this validator
            uint256 sumOfDelegations = 0;
            EnumerableSet.AddressSet storage validatorDelegators = delegators.delegators[val];
            for (uint256 j = 0; j < validatorDelegators.length(); j++) {
                address delegator = validatorDelegators.at(j);
                sumOfDelegations += stakeTable.delegations(val, delegator);
            }

            require(
                validatorDelegatedAmount == sumOfDelegations, "Validator delegatedAmount mismatch"
            );
        }
    }

    /// @dev Assert that the contract marks every Ed448 key it accepted as used
    function assertAcceptedEd448KeysMarkedUsed() public view {
        for (uint256 i = 0; i < acceptedEd448KeyList.length; i++) {
            require(
                stakeTable.ed448Keys(acceptedEd448KeyList[i]), "Accepted Ed448 key not marked used"
            );
        }
    }

    /// @dev Assert that the contract marks every SLH-DSA key it accepted as used
    function assertAcceptedSlhDsaKeysMarkedUsed() public view {
        for (uint256 i = 0; i < acceptedSlhDsaKeyList.length; i++) {
            require(
                stakeTable.slhDsaKeys(acceptedSlhDsaKeyList[i]),
                "Accepted SLH-DSA key not marked used"
            );
        }
    }

    /// @dev Assert that contract's activeStake matches our tracking
    function assertStakeInvariants() public view {
        require(
            stakeTable.activeStake() == testState.activeStake,
            "Contract activeStake does not match tracked activeStake"
        );
    }
}

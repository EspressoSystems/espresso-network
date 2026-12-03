// SPDX-License-Identifier: UNLICENSED

/* solhint-disable contract-name-camelcase, func-name-mixedcase */

pragma solidity ^0.8.0;

import { Test, Vm } from "forge-std/Test.sol";
import { StakeTableV4 } from "../src/StakeTableV4.sol";
import { StakeTableV3 } from "../src/StakeTableV3.sol";
import { StakeTableV2 } from "../src/StakeTableV2.sol";
import { StakeTable as S } from "../src/StakeTable.sol";
import { EspToken } from "../src/EspToken.sol";
import { StakeTableUpgradeV2Test } from "./StakeTable.t.sol";
import { BN254 } from "bn254/BN254.sol";
import { EdOnBN254 } from "../src/libraries/EdOnBn254.sol";
import {
    PausableUpgradeable
} from "openzeppelin-contracts-upgradeable/contracts/utils/PausableUpgradeable.sol";
import { Initializable } from "@openzeppelin/contracts-upgradeable/proxy/utils/Initializable.sol";
import {
    OwnableUpgradeable
} from "@openzeppelin/contracts-upgradeable/access/OwnableUpgradeable.sol";

/// @dev The setUp upgrades V1 -> V2 -> V3, registers `legacyValidator` with V3 and delegates to
/// it, then upgrades to V4. So every test runs on V4 with one validator from before the upgrade.
///
/// `genClientWallet` takes a seed in 0..255 and its keys depend only on the seed, so each
/// registration or key rotation in a test uses its own seed. `legacyValidator` uses seed "100".
///
/// All keys are built before `vm.expectRevert` / `vm.expectEmit`: `genClientWallet` is an
/// external call and would take the expectation.
contract StakeTableV4Test is Test {
    StakeTableUpgradeV2Test public stakeTableUpgradeTest;
    StakeTableV3 public proxyV3;
    StakeTableV4 public proxyV4;
    address public pauser;
    address public adminAddr;
    EspToken public token;
    address public tokenGrantRecipient;

    address public legacyValidator;
    address public delegator;
    RegV3 internal legacyReg;

    uint256 public constant DELEGATE_AMOUNT = 2 ether;
    uint256 internal constant SLH_DSA_KEY_LENGTH = 32;
    uint256 internal constant SLH_DSA_SIG_LENGTH = 7856;
    uint256 internal constant MAX_FUZZ_LENGTH = 20_000;

    struct RegV3 {
        BN254.G2Point blsVK;
        EdOnBN254.EdOnBN254Point schnorrVK;
        BN254.G1Point blsSig;
        bytes schnorrSig;
        uint16 commission;
        string metadataUri;
        bytes32 x25519Key;
        string p2pAddr;
    }

    struct RegV4 {
        EdOnBN254.EdOnBN254Point schnorrVK;
        bytes schnorrSig;
        uint16 commission;
        string metadataUri;
        bytes32 x25519Key;
        string p2pAddr;
        bytes slhDsaVK;
        bytes slhDsaSig;
    }

    /// @dev The arguments of `updateConsensusKeysV4`.
    struct KeysV4 {
        EdOnBN254.EdOnBN254Point schnorrVK;
        bytes schnorrSig;
        bytes slhDsaVK;
        bytes slhDsaSig;
    }

    function setUp() public {
        stakeTableUpgradeTest = new StakeTableUpgradeV2Test();
        stakeTableUpgradeTest.setUp();
        pauser = makeAddr("pauser");
        token = stakeTableUpgradeTest.token();
        tokenGrantRecipient = stakeTableUpgradeTest.tokenGrantRecipient();
        legacyValidator = makeAddr("legacy");
        delegator = makeAddr("delegator");

        // Upgrade to V2
        vm.startPrank(stakeTableUpgradeTest.admin());
        S baseProxy = stakeTableUpgradeTest.getStakeTable();
        adminAddr = baseProxy.owner();
        StakeTableV2.InitialCommission[] memory emptyCommissions;
        bytes memory initData = abi.encodeWithSelector(
            StakeTableV2.initializeV2.selector, pauser, adminAddr, 0, emptyCommissions
        );
        baseProxy.upgradeToAndCall(address(new StakeTableV2()), initData);
        StakeTableV2 proxyV2 = StakeTableV2(address(baseProxy));

        // Upgrade to V3
        bytes memory v3InitData = abi.encodeWithSelector(StakeTableV3.initializeV3.selector);
        proxyV2.upgradeToAndCall(address(new StakeTableV3()), v3InitData);
        proxyV3 = StakeTableV3(address(proxyV2));
        vm.stopPrank();

        // State from before the V4 upgrade
        legacyReg = defaultRegV3(legacyValidator, "100");
        vm.prank(legacyValidator);
        proxyV3.registerValidatorV3(
            legacyReg.blsVK,
            legacyReg.schnorrVK,
            legacyReg.blsSig,
            legacyReg.schnorrSig,
            legacyReg.commission,
            legacyReg.metadataUri,
            legacyReg.x25519Key,
            legacyReg.p2pAddr
        );
        fundAndDelegate(delegator, legacyValidator, DELEGATE_AMOUNT);

        // Upgrade to V4
        vm.startPrank(adminAddr);
        bytes memory v4InitData = abi.encodeWithSelector(StakeTableV4.initializeV4.selector);
        proxyV3.upgradeToAndCall(address(new StakeTableV4()), v4InitData);
        proxyV4 = StakeTableV4(address(proxyV3));
        vm.stopPrank();
    }

    // ========== upgrade ==========

    function test_UpgradeV3ToV4_PreservesState() public {
        (uint256 delegatedAmount, S.ValidatorStatus status) = proxyV4.validators(legacyValidator);
        assertEq(uint8(status), uint8(S.ValidatorStatus.Active));
        assertEq(delegatedAmount, DELEGATE_AMOUNT);
        assertEq(proxyV4.delegations(legacyValidator, delegator), DELEGATE_AMOUNT);
        assertTrue(proxyV4.x25519Keys(legacyReg.x25519Key));

        (uint8 major, uint8 minor, uint8 patch) = proxyV4.getVersion();
        assertEq(major, 4);
        assertEq(minor, 0);
        assertEq(patch, 0);

        // V4 registration sees the V3 registration and the V3 x25519 key.
        RegV4 memory again = defaultRegV4(legacyValidator, "101");
        vm.expectRevert(S.ValidatorAlreadyRegistered.selector);
        registerV4(legacyValidator, again);

        address newValidator = makeAddr("new");
        RegV4 memory reuse = defaultRegV4(newValidator, "102");
        reuse.x25519Key = legacyReg.x25519Key;
        vm.expectRevert(StakeTableV3.X25519KeyAlreadyUsed.selector);
        registerV4(newValidator, reuse);
    }

    function test_GetVersion() public view {
        (uint8 major, uint8 minor, uint8 patch) = proxyV4.getVersion();
        assertEq(major, 4);
        assertEq(minor, 0);
        assertEq(patch, 0);
    }

    /// The implementation contract cannot be initialized, even by its zero owner.
    function test_Implementation_InitializersDisabled() public {
        StakeTableV4 impl = new StakeTableV4();
        vm.prank(address(0));
        vm.expectRevert(Initializable.InvalidInitialization.selector);
        impl.initializeV4();
    }

    // ========== registerValidatorV4 ==========

    function test_RegisterValidatorV4_Success() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");

        expectValidatorRegisteredV4(validator, r);
        registerV4(validator, r);

        (uint256 delegatedAmount, S.ValidatorStatus status) = proxyV4.validators(validator);
        assertEq(uint8(status), uint8(S.ValidatorStatus.Active));
        assertEq(delegatedAmount, 0);
        (uint16 commission,) = proxyV4.commissionTracking(validator);
        assertEq(commission, r.commission);
        assertTrue(proxyV4.x25519Keys(r.x25519Key));
    }

    function test_RegisterValidatorV4_EmitsOnlyValidatorRegisteredV4() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");

        vm.recordLogs();
        registerV4(validator, r);
        Vm.Log[] memory logs = vm.getRecordedLogs();

        assertEq(logs.length, 1);
        assertEq(logs[0].emitter, address(proxyV4));
        assertEq(logs[0].topics[0], StakeTableV4.ValidatorRegisteredV4.selector);
        assertEq(logs[0].topics[1], addressTopic(validator));
    }

    /// The contract does not check the SLH-DSA key or signature, only their lengths.
    function test_RegisterValidatorV4_AnySlhDsaBytes_Success() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        r.slhDsaVK = new bytes(SLH_DSA_KEY_LENGTH);
        r.slhDsaSig = slhDsaSig(0xab);

        expectValidatorRegisteredV4(validator, r);
        registerV4(validator, r);
    }

    function test_RegisterValidatorV4_MaxCommission_Success() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        r.commission = 10_000;

        expectValidatorRegisteredV4(validator, r);
        registerV4(validator, r);
    }

    function test_RegisterValidatorV4_SlhDsaKeyOfOtherValidator_Reverts() public {
        address val1 = makeAddr("val1");
        RegV4 memory r1 = defaultRegV4(val1, "1");
        registerV4(val1, r1);

        address val2 = makeAddr("val2");
        RegV4 memory r2 = defaultRegV4(val2, "2");
        r2.slhDsaVK = r1.slhDsaVK;
        vm.expectRevert(StakeTableV4.SlhDsaKeyAlreadyUsed.selector);
        registerV4(val2, r2);
    }

    function test_RegisterValidatorV4_SlhDsaKeyFromUpdateSlhDsaKey_Reverts() public {
        bytes memory key = slhDsaKey("legacy-next");
        updateSlhDsaKeyAs(legacyValidator, key, slhDsaSig(0x01));

        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        r.slhDsaVK = key;
        vm.expectRevert(StakeTableV4.SlhDsaKeyAlreadyUsed.selector);
        registerV4(validator, r);
    }

    function test_RegisterValidatorV4_SlhDsaKeyFromUpdateConsensusKeysV4_Reverts() public {
        KeysV4 memory k = newKeysV4("70");
        updateConsensusKeysV4As(legacyValidator, k);

        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        r.slhDsaVK = k.slhDsaVK;
        vm.expectRevert(StakeTableV4.SlhDsaKeyAlreadyUsed.selector);
        registerV4(validator, r);
    }

    /// An exit does not free the SLH-DSA key.
    function test_RegisterValidatorV4_SlhDsaKeyOfExitedValidator_Reverts() public {
        address val1 = makeAddr("val1");
        RegV4 memory r1 = defaultRegV4(val1, "1");
        registerV4(val1, r1);
        vm.prank(val1);
        proxyV4.deregisterValidator();

        address val2 = makeAddr("val2");
        RegV4 memory r2 = defaultRegV4(val2, "2");
        r2.slhDsaVK = r1.slhDsaVK;
        vm.expectRevert(StakeTableV4.SlhDsaKeyAlreadyUsed.selector);
        registerV4(val2, r2);
    }

    function test_RegisterValidatorV4_CanReceiveDelegation() public {
        address validator = makeAddr("validator");
        registerV4(validator, defaultRegV4(validator, "1"));

        address del = makeAddr("delegator2");
        fundAndDelegate(del, validator, DELEGATE_AMOUNT);

        (uint256 delegatedAmount, S.ValidatorStatus status) = proxyV4.validators(validator);
        assertEq(uint8(status), uint8(S.ValidatorStatus.Active));
        assertEq(delegatedAmount, DELEGATE_AMOUNT);
        assertEq(proxyV4.delegations(validator, del), DELEGATE_AMOUNT);
    }

    function test_RegisterValidatorV4_Paused_Reverts() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        pause();

        vm.expectRevert(PausableUpgradeable.EnforcedPause.selector);
        registerV4(validator, r);

        // The pause is the only reason for the revert: the same call works after unpause.
        unpause();
        expectValidatorRegisteredV4(validator, r);
        registerV4(validator, r);
    }

    function test_RegisterValidatorV4_AlreadyRegisteredV4_Reverts() public {
        address validator = makeAddr("validator");
        registerV4(validator, defaultRegV4(validator, "1"));

        RegV4 memory r = defaultRegV4(validator, "2");
        vm.expectRevert(S.ValidatorAlreadyRegistered.selector);
        registerV4(validator, r);
    }

    function test_RegisterValidatorV4_AlreadyRegisteredV3_Reverts() public {
        RegV4 memory r = defaultRegV4(legacyValidator, "1");
        vm.expectRevert(S.ValidatorAlreadyRegistered.selector);
        registerV4(legacyValidator, r);
    }

    function test_RegisterValidatorV4_Exited_Reverts() public {
        vm.prank(legacyValidator);
        proxyV4.deregisterValidator();

        RegV4 memory r = defaultRegV4(legacyValidator, "1");
        vm.expectRevert(S.ValidatorAlreadyRegistered.selector);
        registerV4(legacyValidator, r);
    }

    function test_RegisterValidatorV4_ZeroSchnorrVK_Reverts() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");

        EdOnBN254.EdOnBN254Point[] memory keys = zeroSchnorrKeys();
        for (uint256 i = 0; i < keys.length; i++) {
            r.schnorrVK = keys[i];
            vm.expectRevert(S.InvalidSchnorrVK.selector);
            registerV4(validator, r);
        }
    }

    function test_RegisterValidatorV4_OutOfRangeSchnorrVK_Reverts() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");

        EdOnBN254.EdOnBN254Point[] memory keys = outOfRangeSchnorrKeys();
        for (uint256 i = 0; i < keys.length; i++) {
            r.schnorrVK = keys[i];
            vm.expectRevert(S.InvalidSchnorrVK.selector);
            registerV4(validator, r);
        }
    }

    function test_RegisterValidatorV4_SchnorrKeyFromRegisterV3_Reverts() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        r.schnorrVK = legacyReg.schnorrVK;

        vm.expectRevert(StakeTableV2.SchnorrKeyAlreadyUsed.selector);
        registerV4(validator, r);
    }

    function test_RegisterValidatorV4_SchnorrKeyFromRegisterV4_Reverts() public {
        address val1 = makeAddr("val1");
        RegV4 memory r1 = defaultRegV4(val1, "1");
        registerV4(val1, r1);

        address val2 = makeAddr("val2");
        RegV4 memory r2 = defaultRegV4(val2, "2");
        r2.schnorrVK = r1.schnorrVK;
        vm.expectRevert(StakeTableV2.SchnorrKeyAlreadyUsed.selector);
        registerV4(val2, r2);
    }

    function test_RegisterValidatorV4_SchnorrKeyFromUpdateConsensusKeysV2_Reverts() public {
        EdOnBN254.EdOnBN254Point memory used = newSchnorrKey("60");
        updateConsensusKeysV2As(legacyValidator, "60", used);

        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        r.schnorrVK = used;
        vm.expectRevert(StakeTableV2.SchnorrKeyAlreadyUsed.selector);
        registerV4(validator, r);
    }

    function test_RegisterValidatorV4_InvalidSchnorrSigLength_Reverts() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");

        uint256[4] memory lengths = [uint256(0), 32, 63, 65];
        for (uint256 i = 0; i < lengths.length; i++) {
            r.schnorrSig = new bytes(lengths[i]);
            vm.expectRevert(StakeTableV2.InvalidSchnorrSig.selector);
            registerV4(validator, r);
        }
    }

    function test_RegisterValidatorV4_CommissionTooHigh_Reverts() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");

        uint16[2] memory commissions = [uint16(10_001), type(uint16).max];
        for (uint256 i = 0; i < commissions.length; i++) {
            r.commission = commissions[i];
            vm.expectRevert(S.InvalidCommission.selector);
            registerV4(validator, r);
        }
    }

    function test_RegisterValidatorV4_MetadataUriTooLong_Reverts() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        r.metadataUri = string(filledBytes(2049, "a"));

        vm.expectRevert(StakeTableV2.InvalidMetadataUriLength.selector);
        registerV4(validator, r);
    }

    /// Zero, the field prime itself (the smallest non-canonical value), and a key with bit 255 set.
    function test_RegisterValidatorV4_InvalidX25519Key_Reverts() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");

        bytes32[3] memory keys = [bytes32(0), leBoundaryKey(0xed, 0x7f), bytes32(uint256(0x80))];
        for (uint256 i = 0; i < keys.length; i++) {
            r.x25519Key = keys[i];
            vm.expectRevert(StakeTableV3.InvalidX25519Key.selector);
            registerV4(validator, r);
        }
    }

    function test_RegisterValidatorV4_X25519KeyFromRegisterV3_Reverts() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        r.x25519Key = legacyReg.x25519Key;

        vm.expectRevert(StakeTableV3.X25519KeyAlreadyUsed.selector);
        registerV4(validator, r);
    }

    function test_RegisterValidatorV4_X25519KeyFromRegisterV4_Reverts() public {
        address val1 = makeAddr("val1");
        RegV4 memory r1 = defaultRegV4(val1, "1");
        registerV4(val1, r1);

        address val2 = makeAddr("val2");
        RegV4 memory r2 = defaultRegV4(val2, "2");
        r2.x25519Key = r1.x25519Key;
        vm.expectRevert(StakeTableV3.X25519KeyAlreadyUsed.selector);
        registerV4(val2, r2);
    }

    function test_RegisterValidatorV4_X25519KeyFromUpdateX25519Key_Reverts() public {
        bytes32 key = canonicalX25519Key(keccak256("legacy-x25519-next"));
        vm.prank(legacyValidator);
        proxyV4.updateX25519Key(key);

        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        r.x25519Key = key;
        vm.expectRevert(StakeTableV3.X25519KeyAlreadyUsed.selector);
        registerV4(validator, r);
    }

    function test_RegisterValidatorV4_InvalidP2pAddr_Reverts() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");

        string[4] memory addrs = [string(""), "localhost", ":8080", "host:0"];
        for (uint256 i = 0; i < addrs.length; i++) {
            r.p2pAddr = addrs[i];
            vm.expectRevert(StakeTableV3.InvalidP2pAddr.selector);
            registerV4(validator, r);
        }
    }

    /// Includes the signature length, so a swapped length check fails.
    function test_RegisterValidatorV4_SlhDsaKeyWrongLength_Reverts() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");

        uint256[5] memory lengths = [uint256(0), 31, 33, 64, SLH_DSA_SIG_LENGTH];
        for (uint256 i = 0; i < lengths.length; i++) {
            r.slhDsaVK = new bytes(lengths[i]);
            vm.expectRevert(StakeTableV4.InvalidSlhDsaKey.selector);
            registerV4(validator, r);
        }
    }

    /// Includes the key length, so a swapped length check fails.
    function test_RegisterValidatorV4_SlhDsaSigWrongLength_Reverts() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");

        uint256[5] memory lengths =
            [uint256(0), 64, SLH_DSA_KEY_LENGTH, SLH_DSA_SIG_LENGTH - 1, SLH_DSA_SIG_LENGTH + 1];
        for (uint256 i = 0; i < lengths.length; i++) {
            r.slhDsaSig = new bytes(lengths[i]);
            vm.expectRevert(StakeTableV4.InvalidSlhDsaSig.selector);
            registerV4(validator, r);
        }
    }

    function testFuzz_RegisterValidatorV4_SlhDsaKeyWrongLength_Reverts(uint256 seed) public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        r.slhDsaVK = new bytes(wrongLength(seed, SLH_DSA_KEY_LENGTH));

        vm.expectRevert(StakeTableV4.InvalidSlhDsaKey.selector);
        registerV4(validator, r);
    }

    function testFuzz_RegisterValidatorV4_SlhDsaSigWrongLength_Reverts(uint256 seed) public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        r.slhDsaSig = new bytes(wrongLength(seed, SLH_DSA_SIG_LENGTH));

        vm.expectRevert(StakeTableV4.InvalidSlhDsaSig.selector);
        registerV4(validator, r);
    }

    // ========== registerValidatorV3 on V4 ==========

    function test_RegisterValidatorV3_OnV4_Success() public {
        address validator = makeAddr("validator");
        RegV3 memory r = defaultRegV3(validator, "3");

        vm.expectEmit();
        emit StakeTableV3.ValidatorRegisteredV3(
            validator,
            r.blsVK,
            r.schnorrVK,
            r.commission,
            r.blsSig,
            r.schnorrSig,
            r.metadataUri,
            r.x25519Key,
            r.p2pAddr
        );
        registerV3(validator, r);

        (uint256 delegatedAmount, S.ValidatorStatus status) = proxyV4.validators(validator);
        assertEq(uint8(status), uint8(S.ValidatorStatus.Active));
        assertEq(delegatedAmount, 0);
    }

    function test_RegisterValidatorV3_SchnorrKeyFromRegisterV4_Reverts() public {
        address val1 = makeAddr("val1");
        RegV4 memory r1 = defaultRegV4(val1, "1");
        registerV4(val1, r1);

        address val2 = makeAddr("val2");
        RegV3 memory r2 = defaultRegV3(val2, "3");
        r2.schnorrVK = r1.schnorrVK;
        vm.expectRevert(StakeTableV2.SchnorrKeyAlreadyUsed.selector);
        registerV3(val2, r2);
    }

    function test_RegisterValidatorV3_X25519KeyFromRegisterV4_Reverts() public {
        address val1 = makeAddr("val1");
        RegV4 memory r1 = defaultRegV4(val1, "1");
        registerV4(val1, r1);

        address val2 = makeAddr("val2");
        RegV3 memory r2 = defaultRegV3(val2, "3");
        r2.x25519Key = r1.x25519Key;
        vm.expectRevert(StakeTableV3.X25519KeyAlreadyUsed.selector);
        registerV3(val2, r2);
    }

    // ========== updateSlhDsaKey ==========

    function test_UpdateSlhDsaKey_LegacyValidator_Success() public {
        bytes memory key = slhDsaKey("legacy-next");
        bytes memory sig = slhDsaSig(0xff);

        vm.expectEmit();
        emit StakeTableV4.SlhDsaKeyUpdated(legacyValidator, key, sig);
        updateSlhDsaKeyAs(legacyValidator, key, sig);
    }

    function test_UpdateSlhDsaKey_V4Validator_Success() public {
        address validator = makeAddr("validator");
        registerV4(validator, defaultRegV4(validator, "1"));

        bytes memory key = slhDsaKey("rotated");
        bytes memory sig = slhDsaSig(0x02);
        vm.expectEmit();
        emit StakeTableV4.SlhDsaKeyUpdated(validator, key, sig);
        updateSlhDsaKeyAs(validator, key, sig);
    }

    function test_UpdateSlhDsaKey_EmitsOnlySlhDsaKeyUpdated() public {
        bytes memory key = slhDsaKey("legacy-next");
        bytes memory sig = slhDsaSig(0x03);

        vm.recordLogs();
        updateSlhDsaKeyAs(legacyValidator, key, sig);
        Vm.Log[] memory logs = vm.getRecordedLogs();

        assertEq(logs.length, 1);
        assertEq(logs[0].emitter, address(proxyV4));
        assertEq(logs[0].topics[0], StakeTableV4.SlhDsaKeyUpdated.selector);
        assertEq(logs[0].topics[1], addressTopic(legacyValidator));
        (bytes memory loggedKey, bytes memory loggedSig) = abi.decode(logs[0].data, (bytes, bytes));
        assertEq(loggedKey, key);
        assertEq(loggedSig, sig);
    }

    function test_UpdateSlhDsaKey_KeepsValidatorState() public {
        updateSlhDsaKeyAs(legacyValidator, slhDsaKey("legacy-next"), slhDsaSig(0x01));

        (uint256 delegatedAmount, S.ValidatorStatus status) = proxyV4.validators(legacyValidator);
        assertEq(uint8(status), uint8(S.ValidatorStatus.Active));
        assertEq(delegatedAmount, DELEGATE_AMOUNT);
        assertEq(proxyV4.delegations(legacyValidator, delegator), DELEGATE_AMOUNT);
        (uint16 commission,) = proxyV4.commissionTracking(legacyValidator);
        assertEq(commission, legacyReg.commission);
    }

    function test_UpdateSlhDsaKey_SameKeyAgain_Reverts() public {
        bytes memory key = slhDsaKey("legacy-next");
        updateSlhDsaKeyAs(legacyValidator, key, slhDsaSig(0x01));

        vm.expectRevert(StakeTableV4.SlhDsaKeyAlreadyUsed.selector);
        updateSlhDsaKeyAs(legacyValidator, key, slhDsaSig(0x02));
    }

    function test_UpdateSlhDsaKey_KeyOfOtherValidator_Reverts() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        registerV4(validator, r);

        vm.expectRevert(StakeTableV4.SlhDsaKeyAlreadyUsed.selector);
        updateSlhDsaKeyAs(legacyValidator, r.slhDsaVK, slhDsaSig(0x01));
    }

    function test_UpdateSlhDsaKey_EarlierKeyAfterRotation_Reverts() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        registerV4(validator, r);
        updateSlhDsaKeyAs(validator, slhDsaKey("rotated"), slhDsaSig(0x01));

        vm.expectRevert(StakeTableV4.SlhDsaKeyAlreadyUsed.selector);
        updateSlhDsaKeyAs(validator, r.slhDsaVK, slhDsaSig(0x02));
    }

    function test_UpdateSlhDsaKey_KeyFromUpdateConsensusKeysV4_Reverts() public {
        KeysV4 memory k = newKeysV4("70");
        updateConsensusKeysV4As(legacyValidator, k);
        address validator = makeAddr("validator");
        registerV4(validator, defaultRegV4(validator, "1"));

        vm.expectRevert(StakeTableV4.SlhDsaKeyAlreadyUsed.selector);
        updateSlhDsaKeyAs(validator, k.slhDsaVK, slhDsaSig(0x01));
    }

    function test_UpdateSlhDsaKey_KeyWrongLength_Reverts() public {
        bytes memory sig = slhDsaSig(0x01);

        uint256[5] memory lengths = [uint256(0), 31, 33, 64, SLH_DSA_SIG_LENGTH];
        for (uint256 i = 0; i < lengths.length; i++) {
            vm.expectRevert(StakeTableV4.InvalidSlhDsaKey.selector);
            updateSlhDsaKeyAs(legacyValidator, new bytes(lengths[i]), sig);
        }
    }

    function test_UpdateSlhDsaKey_SigWrongLength_Reverts() public {
        bytes memory key = slhDsaKey("legacy-next");

        uint256[5] memory lengths =
            [uint256(0), 64, SLH_DSA_KEY_LENGTH, SLH_DSA_SIG_LENGTH - 1, SLH_DSA_SIG_LENGTH + 1];
        for (uint256 i = 0; i < lengths.length; i++) {
            vm.expectRevert(StakeTableV4.InvalidSlhDsaSig.selector);
            updateSlhDsaKeyAs(legacyValidator, key, new bytes(lengths[i]));
        }
    }

    function testFuzz_UpdateSlhDsaKey_KeyWrongLength_Reverts(uint256 seed) public {
        bytes memory key = new bytes(wrongLength(seed, SLH_DSA_KEY_LENGTH));
        bytes memory sig = slhDsaSig(0x01);

        vm.expectRevert(StakeTableV4.InvalidSlhDsaKey.selector);
        updateSlhDsaKeyAs(legacyValidator, key, sig);
    }

    function testFuzz_UpdateSlhDsaKey_SigWrongLength_Reverts(uint256 seed) public {
        bytes memory key = slhDsaKey("legacy-next");
        bytes memory sig = new bytes(wrongLength(seed, SLH_DSA_SIG_LENGTH));

        vm.expectRevert(StakeTableV4.InvalidSlhDsaSig.selector);
        updateSlhDsaKeyAs(legacyValidator, key, sig);
    }

    function test_UpdateSlhDsaKey_Unregistered_Reverts() public {
        address nobody = makeAddr("nobody");
        bytes memory key = slhDsaKey("nobody");
        bytes memory sig = slhDsaSig(0x01);

        vm.expectRevert(S.ValidatorInactive.selector);
        updateSlhDsaKeyAs(nobody, key, sig);
    }

    function test_UpdateSlhDsaKey_Exited_Reverts() public {
        vm.prank(legacyValidator);
        proxyV4.deregisterValidator();
        bytes memory key = slhDsaKey("legacy-next");
        bytes memory sig = slhDsaSig(0x01);

        vm.expectRevert(S.ValidatorAlreadyExited.selector);
        updateSlhDsaKeyAs(legacyValidator, key, sig);
    }

    function test_UpdateSlhDsaKey_Paused_Reverts() public {
        bytes memory key = slhDsaKey("legacy-next");
        bytes memory sig = slhDsaSig(0x01);
        pause();

        vm.expectRevert(PausableUpgradeable.EnforcedPause.selector);
        updateSlhDsaKeyAs(legacyValidator, key, sig);

        // The pause is the only reason for the revert: the same call works after unpause.
        unpause();
        vm.expectEmit();
        emit StakeTableV4.SlhDsaKeyUpdated(legacyValidator, key, sig);
        updateSlhDsaKeyAs(legacyValidator, key, sig);
    }

    // ========== updateStateKey ==========

    function test_UpdateStateKey_LegacyValidator_Success() public {
        EdOnBN254.EdOnBN254Point memory key = newSchnorrKey("50");
        bytes memory sig = schnorrSig();

        vm.expectEmit();
        emit StakeTableV4.StateKeyUpdated(legacyValidator, key, sig);
        updateStateKeyAs(legacyValidator, key, sig);
    }

    function test_UpdateStateKey_V4Validator_Success() public {
        address validator = makeAddr("validator");
        registerV4(validator, defaultRegV4(validator, "1"));
        EdOnBN254.EdOnBN254Point memory key = newSchnorrKey("50");
        bytes memory sig = schnorrSig();

        vm.expectEmit();
        emit StakeTableV4.StateKeyUpdated(validator, key, sig);
        updateStateKeyAs(validator, key, sig);
    }

    function test_UpdateStateKey_EmitsOnlyStateKeyUpdated() public {
        EdOnBN254.EdOnBN254Point memory key = newSchnorrKey("50");
        bytes memory sig = schnorrSig();

        vm.recordLogs();
        updateStateKeyAs(legacyValidator, key, sig);
        Vm.Log[] memory logs = vm.getRecordedLogs();

        assertEq(logs.length, 1);
        assertEq(logs[0].emitter, address(proxyV4));
        assertEq(logs[0].topics[0], StakeTableV4.StateKeyUpdated.selector);
        assertEq(logs[0].topics[1], addressTopic(legacyValidator));
        (EdOnBN254.EdOnBN254Point memory loggedKey, bytes memory loggedSig) =
            abi.decode(logs[0].data, (EdOnBN254.EdOnBN254Point, bytes));
        assertEq(loggedKey.x, key.x);
        assertEq(loggedKey.y, key.y);
        assertEq(loggedSig, sig);
    }

    function test_UpdateStateKey_ZeroSchnorrVK_Reverts() public {
        bytes memory sig = schnorrSig();

        EdOnBN254.EdOnBN254Point[] memory keys = zeroSchnorrKeys();
        for (uint256 i = 0; i < keys.length; i++) {
            vm.expectRevert(S.InvalidSchnorrVK.selector);
            updateStateKeyAs(legacyValidator, keys[i], sig);
        }
    }

    function test_UpdateStateKey_OutOfRangeSchnorrVK_Reverts() public {
        bytes memory sig = schnorrSig();

        EdOnBN254.EdOnBN254Point[] memory keys = outOfRangeSchnorrKeys();
        for (uint256 i = 0; i < keys.length; i++) {
            vm.expectRevert(S.InvalidSchnorrVK.selector);
            updateStateKeyAs(legacyValidator, keys[i], sig);
        }
    }

    function test_UpdateStateKey_OwnCurrentKey_Reverts() public {
        bytes memory sig = schnorrSig();

        vm.expectRevert(StakeTableV2.SchnorrKeyAlreadyUsed.selector);
        updateStateKeyAs(legacyValidator, legacyReg.schnorrVK, sig);
    }

    function test_UpdateStateKey_KeyFromRegisterV3_Reverts() public {
        address validator = makeAddr("validator");
        registerV4(validator, defaultRegV4(validator, "1"));
        bytes memory sig = schnorrSig();

        vm.expectRevert(StakeTableV2.SchnorrKeyAlreadyUsed.selector);
        updateStateKeyAs(validator, legacyReg.schnorrVK, sig);
    }

    function test_UpdateStateKey_KeyFromRegisterV4_Reverts() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        registerV4(validator, r);
        bytes memory sig = schnorrSig();

        vm.expectRevert(StakeTableV2.SchnorrKeyAlreadyUsed.selector);
        updateStateKeyAs(legacyValidator, r.schnorrVK, sig);
    }

    function test_UpdateStateKey_KeyFromUpdateConsensusKeysV2_Reverts() public {
        EdOnBN254.EdOnBN254Point memory used = newSchnorrKey("60");
        updateConsensusKeysV2As(legacyValidator, "60", used);
        address validator = makeAddr("validator");
        registerV4(validator, defaultRegV4(validator, "1"));
        bytes memory sig = schnorrSig();

        vm.expectRevert(StakeTableV2.SchnorrKeyAlreadyUsed.selector);
        updateStateKeyAs(validator, used, sig);
    }

    /// After a rotation the old key stays used: neither the same validator nor a new one can use
    /// it again.
    function test_UpdateStateKey_OldKeyStaysUsed_Reverts() public {
        updateStateKeyAs(legacyValidator, newSchnorrKey("50"), schnorrSig());
        bytes memory sig = schnorrSig();
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        r.schnorrVK = legacyReg.schnorrVK;

        vm.expectRevert(StakeTableV2.SchnorrKeyAlreadyUsed.selector);
        updateStateKeyAs(legacyValidator, legacyReg.schnorrVK, sig);

        vm.expectRevert(StakeTableV2.SchnorrKeyAlreadyUsed.selector);
        registerV4(validator, r);
    }

    function test_UpdateStateKey_NewKeyBlocksUpdateStateKey_Reverts() public {
        EdOnBN254.EdOnBN254Point memory key = newSchnorrKey("50");
        updateStateKeyAs(legacyValidator, key, schnorrSig());
        address validator = makeAddr("validator");
        registerV4(validator, defaultRegV4(validator, "1"));
        bytes memory sig = schnorrSig();

        vm.expectRevert(StakeTableV2.SchnorrKeyAlreadyUsed.selector);
        updateStateKeyAs(validator, key, sig);
    }

    function test_UpdateStateKey_NewKeyBlocksUpdateConsensusKeysV2_Reverts() public {
        EdOnBN254.EdOnBN254Point memory key = newSchnorrKey("50");
        updateStateKeyAs(legacyValidator, key, schnorrSig());
        (BN254.G2Point memory blsVK,, BN254.G1Point memory blsSig) =
            stakeTableUpgradeTest.genClientWallet(legacyValidator, "60");
        bytes memory sig = schnorrSig();

        vm.prank(legacyValidator);
        vm.expectRevert(StakeTableV2.SchnorrKeyAlreadyUsed.selector);
        proxyV4.updateConsensusKeysV2(blsVK, key, blsSig, sig);
    }

    function test_UpdateStateKey_NewKeyBlocksRegisterValidatorV3_Reverts() public {
        EdOnBN254.EdOnBN254Point memory key = newSchnorrKey("50");
        updateStateKeyAs(legacyValidator, key, schnorrSig());
        address validator = makeAddr("validator");
        RegV3 memory r = defaultRegV3(validator, "3");
        r.schnorrVK = key;

        vm.expectRevert(StakeTableV2.SchnorrKeyAlreadyUsed.selector);
        registerV3(validator, r);
    }

    function test_UpdateStateKey_NewKeyBlocksRegisterValidatorV4_Reverts() public {
        EdOnBN254.EdOnBN254Point memory key = newSchnorrKey("50");
        updateStateKeyAs(legacyValidator, key, schnorrSig());
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        r.schnorrVK = key;

        vm.expectRevert(StakeTableV2.SchnorrKeyAlreadyUsed.selector);
        registerV4(validator, r);
    }

    function test_UpdateStateKey_InvalidSchnorrSigLength_Reverts() public {
        EdOnBN254.EdOnBN254Point memory key = newSchnorrKey("50");

        uint256[4] memory lengths = [uint256(0), 32, 63, 65];
        for (uint256 i = 0; i < lengths.length; i++) {
            vm.expectRevert(StakeTableV2.InvalidSchnorrSig.selector);
            updateStateKeyAs(legacyValidator, key, new bytes(lengths[i]));
        }
    }

    function test_UpdateStateKey_Unregistered_Reverts() public {
        address nobody = makeAddr("nobody");
        EdOnBN254.EdOnBN254Point memory key = newSchnorrKey("50");
        bytes memory sig = schnorrSig();

        vm.expectRevert(S.ValidatorInactive.selector);
        updateStateKeyAs(nobody, key, sig);
    }

    function test_UpdateStateKey_Exited_Reverts() public {
        vm.prank(legacyValidator);
        proxyV4.deregisterValidator();
        EdOnBN254.EdOnBN254Point memory key = newSchnorrKey("50");
        bytes memory sig = schnorrSig();

        vm.expectRevert(S.ValidatorAlreadyExited.selector);
        updateStateKeyAs(legacyValidator, key, sig);
    }

    function test_UpdateStateKey_Paused_Reverts() public {
        EdOnBN254.EdOnBN254Point memory key = newSchnorrKey("50");
        bytes memory sig = schnorrSig();
        pause();

        vm.expectRevert(PausableUpgradeable.EnforcedPause.selector);
        updateStateKeyAs(legacyValidator, key, sig);

        // The pause is the only reason for the revert: the same call works after unpause.
        unpause();
        vm.expectEmit();
        emit StakeTableV4.StateKeyUpdated(legacyValidator, key, sig);
        updateStateKeyAs(legacyValidator, key, sig);
    }

    // ========== updateConsensusKeysV4 ==========

    function test_UpdateConsensusKeysV4_LegacyValidator_Success() public {
        KeysV4 memory k = newKeysV4("70");

        expectConsensusKeysV4Updated(legacyValidator, k);
        updateConsensusKeysV4As(legacyValidator, k);
    }

    function test_UpdateConsensusKeysV4_V4Validator_Success() public {
        address validator = makeAddr("validator");
        registerV4(validator, defaultRegV4(validator, "1"));
        KeysV4 memory k = newKeysV4("70");

        expectConsensusKeysV4Updated(validator, k);
        updateConsensusKeysV4As(validator, k);
    }

    function test_UpdateConsensusKeysV4_EmitsStateKeyUpdatedThenSlhDsaKeyUpdated() public {
        KeysV4 memory k = newKeysV4("70");

        vm.recordLogs();
        updateConsensusKeysV4As(legacyValidator, k);
        Vm.Log[] memory logs = vm.getRecordedLogs();

        assertEq(logs.length, 2);
        assertEq(logs[0].emitter, address(proxyV4));
        assertEq(logs[0].topics[0], StakeTableV4.StateKeyUpdated.selector);
        assertEq(logs[0].topics[1], addressTopic(legacyValidator));
        (EdOnBN254.EdOnBN254Point memory loggedSchnorrVK, bytes memory loggedSchnorrSig) =
            abi.decode(logs[0].data, (EdOnBN254.EdOnBN254Point, bytes));
        assertEq(loggedSchnorrVK.x, k.schnorrVK.x);
        assertEq(loggedSchnorrVK.y, k.schnorrVK.y);
        assertEq(loggedSchnorrSig, k.schnorrSig);

        assertEq(logs[1].emitter, address(proxyV4));
        assertEq(logs[1].topics[0], StakeTableV4.SlhDsaKeyUpdated.selector);
        assertEq(logs[1].topics[1], addressTopic(legacyValidator));
        (bytes memory loggedSlhDsaVK, bytes memory loggedSlhDsaSig) =
            abi.decode(logs[1].data, (bytes, bytes));
        assertEq(loggedSlhDsaVK, k.slhDsaVK);
        assertEq(loggedSlhDsaSig, k.slhDsaSig);
    }

    function test_UpdateConsensusKeysV4_KeepsValidatorState() public {
        updateConsensusKeysV4As(legacyValidator, newKeysV4("70"));

        (uint256 delegatedAmount, S.ValidatorStatus status) = proxyV4.validators(legacyValidator);
        assertEq(uint8(status), uint8(S.ValidatorStatus.Active));
        assertEq(delegatedAmount, DELEGATE_AMOUNT);
        assertEq(proxyV4.delegations(legacyValidator, delegator), DELEGATE_AMOUNT);
        (uint16 commission,) = proxyV4.commissionTracking(legacyValidator);
        assertEq(commission, legacyReg.commission);
    }

    function test_UpdateConsensusKeysV4_Paused_Reverts() public {
        KeysV4 memory k = newKeysV4("70");
        pause();

        vm.expectRevert(PausableUpgradeable.EnforcedPause.selector);
        updateConsensusKeysV4As(legacyValidator, k);

        // The pause is the only reason for the revert: the same call works after unpause.
        unpause();
        expectConsensusKeysV4Updated(legacyValidator, k);
        updateConsensusKeysV4As(legacyValidator, k);
    }

    function test_UpdateConsensusKeysV4_Unregistered_Reverts() public {
        address nobody = makeAddr("nobody");
        KeysV4 memory k = newKeysV4("70");

        vm.expectRevert(S.ValidatorInactive.selector);
        updateConsensusKeysV4As(nobody, k);
    }

    function test_UpdateConsensusKeysV4_Exited_Reverts() public {
        vm.prank(legacyValidator);
        proxyV4.deregisterValidator();
        KeysV4 memory k = newKeysV4("70");

        vm.expectRevert(S.ValidatorAlreadyExited.selector);
        updateConsensusKeysV4As(legacyValidator, k);
    }

    function test_UpdateConsensusKeysV4_ZeroSchnorrVK_Reverts() public {
        KeysV4 memory k = newKeysV4("70");

        EdOnBN254.EdOnBN254Point[] memory keys = zeroSchnorrKeys();
        for (uint256 i = 0; i < keys.length; i++) {
            k.schnorrVK = keys[i];
            vm.expectRevert(S.InvalidSchnorrVK.selector);
            updateConsensusKeysV4As(legacyValidator, k);
        }
    }

    function test_UpdateConsensusKeysV4_OutOfRangeSchnorrVK_Reverts() public {
        KeysV4 memory k = newKeysV4("70");

        EdOnBN254.EdOnBN254Point[] memory keys = outOfRangeSchnorrKeys();
        for (uint256 i = 0; i < keys.length; i++) {
            k.schnorrVK = keys[i];
            vm.expectRevert(S.InvalidSchnorrVK.selector);
            updateConsensusKeysV4As(legacyValidator, k);
        }
    }

    function test_UpdateConsensusKeysV4_OwnCurrentSchnorrKey_Reverts() public {
        KeysV4 memory k = newKeysV4("70");
        k.schnorrVK = legacyReg.schnorrVK;

        vm.expectRevert(StakeTableV2.SchnorrKeyAlreadyUsed.selector);
        updateConsensusKeysV4As(legacyValidator, k);
    }

    function test_UpdateConsensusKeysV4_SchnorrKeyOfOtherValidator_Reverts() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        registerV4(validator, r);
        KeysV4 memory k = newKeysV4("70");
        k.schnorrVK = r.schnorrVK;

        vm.expectRevert(StakeTableV2.SchnorrKeyAlreadyUsed.selector);
        updateConsensusKeysV4As(legacyValidator, k);
    }

    function test_UpdateConsensusKeysV4_SchnorrKeyFromUpdateStateKey_Reverts() public {
        EdOnBN254.EdOnBN254Point memory used = newSchnorrKey("50");
        updateStateKeyAs(legacyValidator, used, schnorrSig());
        address validator = makeAddr("validator");
        registerV4(validator, defaultRegV4(validator, "1"));
        KeysV4 memory k = newKeysV4("70");
        k.schnorrVK = used;

        vm.expectRevert(StakeTableV2.SchnorrKeyAlreadyUsed.selector);
        updateConsensusKeysV4As(validator, k);
    }

    function test_UpdateConsensusKeysV4_InvalidSchnorrSigLength_Reverts() public {
        KeysV4 memory k = newKeysV4("70");

        uint256[4] memory lengths = [uint256(0), 32, 63, 65];
        for (uint256 i = 0; i < lengths.length; i++) {
            k.schnorrSig = new bytes(lengths[i]);
            vm.expectRevert(StakeTableV2.InvalidSchnorrSig.selector);
            updateConsensusKeysV4As(legacyValidator, k);
        }
    }

    /// Includes the signature length, so a swapped length check fails.
    function test_UpdateConsensusKeysV4_SlhDsaKeyWrongLength_Reverts() public {
        KeysV4 memory k = newKeysV4("70");

        uint256[5] memory lengths = [uint256(0), 31, 33, 64, SLH_DSA_SIG_LENGTH];
        for (uint256 i = 0; i < lengths.length; i++) {
            k.slhDsaVK = new bytes(lengths[i]);
            vm.expectRevert(StakeTableV4.InvalidSlhDsaKey.selector);
            updateConsensusKeysV4As(legacyValidator, k);
        }
    }

    /// Includes the key length, so a swapped length check fails.
    function test_UpdateConsensusKeysV4_SlhDsaSigWrongLength_Reverts() public {
        KeysV4 memory k = newKeysV4("70");

        uint256[5] memory lengths =
            [uint256(0), 64, SLH_DSA_KEY_LENGTH, SLH_DSA_SIG_LENGTH - 1, SLH_DSA_SIG_LENGTH + 1];
        for (uint256 i = 0; i < lengths.length; i++) {
            k.slhDsaSig = new bytes(lengths[i]);
            vm.expectRevert(StakeTableV4.InvalidSlhDsaSig.selector);
            updateConsensusKeysV4As(legacyValidator, k);
        }
    }

    function test_UpdateConsensusKeysV4_OwnCurrentSlhDsaKey_Reverts() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        registerV4(validator, r);
        KeysV4 memory k = newKeysV4("70");
        k.slhDsaVK = r.slhDsaVK;

        vm.expectRevert(StakeTableV4.SlhDsaKeyAlreadyUsed.selector);
        updateConsensusKeysV4As(validator, k);
    }

    function test_UpdateConsensusKeysV4_SlhDsaKeyFromRegisterV4_Reverts() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        registerV4(validator, r);
        KeysV4 memory k = newKeysV4("70");
        k.slhDsaVK = r.slhDsaVK;

        vm.expectRevert(StakeTableV4.SlhDsaKeyAlreadyUsed.selector);
        updateConsensusKeysV4As(legacyValidator, k);
    }

    function test_UpdateConsensusKeysV4_SlhDsaKeyFromUpdateSlhDsaKey_Reverts() public {
        bytes memory used = slhDsaKey("legacy-next");
        updateSlhDsaKeyAs(legacyValidator, used, slhDsaSig(0x01));
        address validator = makeAddr("validator");
        registerV4(validator, defaultRegV4(validator, "1"));
        KeysV4 memory k = newKeysV4("70");
        k.slhDsaVK = used;

        vm.expectRevert(StakeTableV4.SlhDsaKeyAlreadyUsed.selector);
        updateConsensusKeysV4As(validator, k);
    }

    function test_UpdateConsensusKeysV4_SlhDsaKeyFromUpdateConsensusKeysV4_Reverts() public {
        KeysV4 memory used = newKeysV4("70");
        updateConsensusKeysV4As(legacyValidator, used);
        address validator = makeAddr("validator");
        registerV4(validator, defaultRegV4(validator, "1"));
        KeysV4 memory k = newKeysV4("71");
        k.slhDsaVK = used.slhDsaVK;

        vm.expectRevert(StakeTableV4.SlhDsaKeyAlreadyUsed.selector);
        updateConsensusKeysV4As(validator, k);
    }

    function test_UpdateConsensusKeysV4_EarlierSlhDsaKeyAfterRotation_Reverts() public {
        KeysV4 memory first = newKeysV4("70");
        updateConsensusKeysV4As(legacyValidator, first);
        updateConsensusKeysV4As(legacyValidator, newKeysV4("71"));
        KeysV4 memory k = newKeysV4("72");
        k.slhDsaVK = first.slhDsaVK;

        vm.expectRevert(StakeTableV4.SlhDsaKeyAlreadyUsed.selector);
        updateConsensusKeysV4As(legacyValidator, k);
    }

    function test_UpdateConsensusKeysV4_NewSchnorrKeyBlocksUpdateStateKey_Reverts() public {
        KeysV4 memory k = newKeysV4("70");
        updateConsensusKeysV4As(legacyValidator, k);
        address validator = makeAddr("validator");
        registerV4(validator, defaultRegV4(validator, "1"));
        bytes memory sig = schnorrSig();

        vm.expectRevert(StakeTableV2.SchnorrKeyAlreadyUsed.selector);
        updateStateKeyAs(validator, k.schnorrVK, sig);
    }

    function test_UpdateConsensusKeysV4_NewSchnorrKeyBlocksRegisterValidatorV4_Reverts() public {
        KeysV4 memory k = newKeysV4("70");
        updateConsensusKeysV4As(legacyValidator, k);
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        r.schnorrVK = k.schnorrVK;

        vm.expectRevert(StakeTableV2.SchnorrKeyAlreadyUsed.selector);
        registerV4(validator, r);
    }

    /// All or nothing: a call that fails on the SLH-DSA key does not use up the Schnorr key.
    function test_UpdateConsensusKeysV4_SlhDsaKeyFails_SchnorrKeyStaysFree() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        registerV4(validator, r);
        KeysV4 memory k = newKeysV4("70");
        k.slhDsaVK = r.slhDsaVK;

        vm.expectRevert(StakeTableV4.SlhDsaKeyAlreadyUsed.selector);
        updateConsensusKeysV4As(legacyValidator, k);

        vm.expectEmit();
        emit StakeTableV4.StateKeyUpdated(legacyValidator, k.schnorrVK, k.schnorrSig);
        updateStateKeyAs(legacyValidator, k.schnorrVK, k.schnorrSig);
    }

    /// All or nothing: a call that fails on the Schnorr key does not use up the SLH-DSA key.
    function test_UpdateConsensusKeysV4_SchnorrKeyFails_SlhDsaKeyStaysFree() public {
        KeysV4 memory k = newKeysV4("70");
        k.schnorrVK = legacyReg.schnorrVK;

        vm.expectRevert(StakeTableV2.SchnorrKeyAlreadyUsed.selector);
        updateConsensusKeysV4As(legacyValidator, k);
        assertFalse(proxyV4.slhDsaKeys(keccak256(k.slhDsaVK)));

        vm.expectEmit();
        emit StakeTableV4.SlhDsaKeyUpdated(legacyValidator, k.slhDsaVK, k.slhDsaSig);
        updateSlhDsaKeyAs(legacyValidator, k.slhDsaVK, k.slhDsaSig);
    }

    // ========== slhDsaKeys ==========

    function test_SlhDsaKeys_NeverUsedKey_False() public {
        address validator = makeAddr("validator");
        registerV4(validator, defaultRegV4(validator, "1"));
        updateSlhDsaKeyAs(legacyValidator, slhDsaKey("legacy-next"), slhDsaSig(0x01));

        assertFalse(proxyV4.slhDsaKeys(keccak256(slhDsaKey("never-used"))));
        assertFalse(proxyV4.slhDsaKeys(keccak256(new bytes(SLH_DSA_KEY_LENGTH))));
    }

    function test_SlhDsaKeys_RegisterValidatorV4_MarksKeyUsed() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        assertFalse(proxyV4.slhDsaKeys(keccak256(r.slhDsaVK)));

        registerV4(validator, r);

        assertTrue(proxyV4.slhDsaKeys(keccak256(r.slhDsaVK)));
    }

    function test_SlhDsaKeys_UpdateSlhDsaKey_MarksKeyUsed() public {
        bytes memory key = slhDsaKey("legacy-next");
        assertFalse(proxyV4.slhDsaKeys(keccak256(key)));

        updateSlhDsaKeyAs(legacyValidator, key, slhDsaSig(0x01));

        assertTrue(proxyV4.slhDsaKeys(keccak256(key)));
    }

    function test_SlhDsaKeys_UpdateConsensusKeysV4_MarksKeyUsed() public {
        KeysV4 memory k = newKeysV4("70");
        assertFalse(proxyV4.slhDsaKeys(keccak256(k.slhDsaVK)));

        updateConsensusKeysV4As(legacyValidator, k);

        assertTrue(proxyV4.slhDsaKeys(keccak256(k.slhDsaVK)));
    }

    /// Old keys are never freed: not by a rotation and not by an exit.
    function test_SlhDsaKeys_KeysStayUsedAfterRotationAndExit() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        registerV4(validator, r);
        bytes memory rotated = slhDsaKey("rotated");
        updateSlhDsaKeyAs(validator, rotated, slhDsaSig(0x01));
        KeysV4 memory k = newKeysV4("70");
        updateConsensusKeysV4As(validator, k);
        vm.prank(validator);
        proxyV4.deregisterValidator();

        assertTrue(proxyV4.slhDsaKeys(keccak256(r.slhDsaVK)));
        assertTrue(proxyV4.slhDsaKeys(keccak256(rotated)));
        assertTrue(proxyV4.slhDsaKeys(keccak256(k.slhDsaVK)));
    }

    // ========== initializeV4 ==========

    function test_InitializeV4_NonOwner_Reverts() public {
        address nobody = makeAddr("nobody");

        vm.prank(nobody);
        vm.expectRevert(
            abi.encodeWithSelector(OwnableUpgradeable.OwnableUnauthorizedAccount.selector, nobody)
        );
        proxyV4.initializeV4();
    }

    /// The setUp upgrade already called `initializeV4`.
    function test_InitializeV4_SecondCall_Reverts() public {
        assertEq(proxyV4.owner(), adminAddr);

        vm.prank(adminAddr);
        vm.expectRevert(Initializable.InvalidInitialization.selector);
        proxyV4.initializeV4();
    }

    // ========== inherited functions on a validator registered through V4 ==========

    /// A validator without a BLS key can add one. The BLS key is then used.
    function test_V4Validator_UpdateConsensusKeysV2_Success() public {
        address validator = makeAddr("validator");
        registerV4(validator, defaultRegV4(validator, "1"));
        (BN254.G2Point memory blsVK,, BN254.G1Point memory blsSig) =
            stakeTableUpgradeTest.genClientWallet(validator, "70");
        EdOnBN254.EdOnBN254Point memory schnorrVK = newSchnorrKey("71");
        bytes memory sig = schnorrSig();

        vm.expectEmit();
        emit StakeTableV2.ConsensusKeysUpdatedV2(validator, blsVK, schnorrVK, blsSig, sig);
        vm.prank(validator);
        proxyV4.updateConsensusKeysV2(blsVK, schnorrVK, blsSig, sig);

        // Seed "70" gives the same BLS key for every address.
        address other = makeAddr("other");
        RegV3 memory r = defaultRegV3(other, "70");
        vm.expectRevert(S.BlsKeyAlreadyUsed.selector);
        registerV3(other, r);
    }

    function test_V4Validator_DeregisterAndClaimValidatorExit_Success() public {
        address validator = makeAddr("validator");
        registerV4(validator, defaultRegV4(validator, "1"));
        address del = makeAddr("delegator2");
        fundAndDelegate(del, validator, DELEGATE_AMOUNT);
        uint256 unlocksAt = block.timestamp + proxyV4.exitEscrowPeriod();

        vm.expectEmit();
        emit StakeTableV2.ValidatorExitV2(validator, unlocksAt);
        vm.prank(validator);
        proxyV4.deregisterValidator();

        vm.warp(unlocksAt);
        vm.expectEmit();
        emit StakeTableV2.ValidatorExitClaimed(del, validator, DELEGATE_AMOUNT);
        vm.prank(del);
        proxyV4.claimValidatorExit(validator);

        assertEq(token.balanceOf(del), DELEGATE_AMOUNT);
        assertEq(proxyV4.delegations(validator, del), 0);
    }

    function test_V4Validator_UpdateCommission_Success() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        registerV4(validator, r);
        uint16 newCommission = r.commission + 100;

        vm.expectEmit();
        emit StakeTableV2.CommissionUpdated(validator, block.timestamp, r.commission, newCommission);
        vm.prank(validator);
        proxyV4.updateCommission(newCommission);

        (uint16 commission,) = proxyV4.commissionTracking(validator);
        assertEq(commission, newCommission);
    }

    function test_V4Validator_UpdateMetadataUri_Success() public {
        address validator = makeAddr("validator");
        registerV4(validator, defaultRegV4(validator, "1"));

        vm.expectEmit();
        emit StakeTableV2.MetadataUriUpdated(validator, "meta-v4-next");
        vm.prank(validator);
        proxyV4.updateMetadataUri("meta-v4-next");
    }

    function test_V4Validator_UpdateX25519Key_Success() public {
        address validator = makeAddr("validator");
        registerV4(validator, defaultRegV4(validator, "1"));
        bytes32 key = canonicalX25519Key(keccak256("v4-x25519-next"));

        vm.expectEmit();
        emit StakeTableV3.X25519KeyUpdated(validator, key);
        vm.prank(validator);
        proxyV4.updateX25519Key(key);

        assertTrue(proxyV4.x25519Keys(key));
    }

    function test_V4Validator_UpdateP2pAddr_Success() public {
        address validator = makeAddr("validator");
        registerV4(validator, defaultRegV4(validator, "1"));

        vm.expectEmit();
        emit StakeTableV3.P2pAddrUpdated(validator, "newhost:7070");
        vm.prank(validator);
        proxyV4.updateP2pAddr("newhost:7070");
    }

    function test_V4Validator_UpdateNetworkConfig_Success() public {
        address validator = makeAddr("validator");
        registerV4(validator, defaultRegV4(validator, "1"));
        bytes32 key = canonicalX25519Key(keccak256("v4-x25519-next"));

        vm.expectEmit();
        emit StakeTableV3.X25519KeyUpdated(validator, key);
        vm.expectEmit();
        emit StakeTableV3.P2pAddrUpdated(validator, "newhost:7070");
        vm.prank(validator);
        proxyV4.updateNetworkConfig(key, "newhost:7070");

        assertTrue(proxyV4.x25519Keys(key));
    }

    // ========== helpers ==========

    function defaultRegV3(address validator, string memory seed) internal returns (RegV3 memory r) {
        (r.blsVK, r.schnorrVK, r.blsSig) = stakeTableUpgradeTest.genClientWallet(validator, seed);
        r.schnorrSig = schnorrSig();
        r.commission = 500;
        r.metadataUri = "meta";
        r.x25519Key = canonicalX25519Key(keccak256(bytes(seed)));
        r.p2pAddr = "host:8080";
    }

    function defaultRegV4(address validator, string memory seed) internal returns (RegV4 memory r) {
        (, r.schnorrVK,) = stakeTableUpgradeTest.genClientWallet(validator, seed);
        r.schnorrSig = schnorrSig();
        r.commission = 750;
        r.metadataUri = "meta-v4";
        r.x25519Key = canonicalX25519Key(keccak256(bytes(seed)));
        r.p2pAddr = "host:9090";
        r.slhDsaVK = slhDsaKey(seed);
        r.slhDsaSig = slhDsaSig(0x5a);
    }

    function registerV3(address validator, RegV3 memory r) internal {
        vm.prank(validator);
        proxyV4.registerValidatorV3(
            r.blsVK,
            r.schnorrVK,
            r.blsSig,
            r.schnorrSig,
            r.commission,
            r.metadataUri,
            r.x25519Key,
            r.p2pAddr
        );
    }

    function registerV4(address validator, RegV4 memory r) internal {
        vm.prank(validator);
        proxyV4.registerValidatorV4(
            r.schnorrVK,
            r.schnorrSig,
            r.commission,
            r.metadataUri,
            r.x25519Key,
            r.p2pAddr,
            r.slhDsaVK,
            r.slhDsaSig
        );
    }

    function expectValidatorRegisteredV4(address validator, RegV4 memory r) internal {
        vm.expectEmit();
        emit StakeTableV4.ValidatorRegisteredV4(
            validator,
            r.schnorrVK,
            r.commission,
            r.schnorrSig,
            r.metadataUri,
            r.x25519Key,
            r.p2pAddr,
            r.slhDsaVK,
            r.slhDsaSig
        );
    }

    function updateSlhDsaKeyAs(address validator, bytes memory vk, bytes memory sig) internal {
        vm.prank(validator);
        proxyV4.updateSlhDsaKey(vk, sig);
    }

    function updateStateKeyAs(
        address validator,
        EdOnBN254.EdOnBN254Point memory vk,
        bytes memory sig
    ) internal {
        vm.prank(validator);
        proxyV4.updateStateKey(vk, sig);
    }

    /// @dev New keys for `updateConsensusKeysV4`: the Schnorr key from `seed`, and an SLH-DSA key
    /// that no `defaultRegV4` uses.
    function newKeysV4(string memory seed) internal returns (KeysV4 memory k) {
        k.schnorrVK = newSchnorrKey(seed);
        k.schnorrSig = schnorrSig();
        k.slhDsaVK = slhDsaKey(string.concat("keys-v4-", seed));
        k.slhDsaSig = slhDsaSig(0x4b);
    }

    function updateConsensusKeysV4As(address validator, KeysV4 memory k) internal {
        vm.prank(validator);
        proxyV4.updateConsensusKeysV4(k.schnorrVK, k.schnorrSig, k.slhDsaVK, k.slhDsaSig);
    }

    function expectConsensusKeysV4Updated(address validator, KeysV4 memory k) internal {
        vm.expectEmit();
        emit StakeTableV4.StateKeyUpdated(validator, k.schnorrVK, k.schnorrSig);
        vm.expectEmit();
        emit StakeTableV4.SlhDsaKeyUpdated(validator, k.slhDsaVK, k.slhDsaSig);
    }

    /// @dev Rotate both consensus keys of `validator` through V2: a new BLS key from `blsSeed`
    /// and `schnorrVK`.
    function updateConsensusKeysV2As(
        address validator,
        string memory blsSeed,
        EdOnBN254.EdOnBN254Point memory schnorrVK
    ) internal {
        (BN254.G2Point memory blsVK,, BN254.G1Point memory blsSig) =
            stakeTableUpgradeTest.genClientWallet(validator, blsSeed);
        vm.prank(validator);
        proxyV4.updateConsensusKeysV2(blsVK, schnorrVK, blsSig, schnorrSig());
    }

    function fundAndDelegate(address del, address val, uint256 amount) internal {
        vm.prank(tokenGrantRecipient);
        token.transfer(del, amount);
        vm.startPrank(del);
        token.approve(address(proxyV3), amount);
        proxyV3.delegate(val, amount);
        vm.stopPrank();
    }

    function pause() internal {
        vm.prank(pauser);
        proxyV4.pause();
    }

    function unpause() internal {
        vm.prank(pauser);
        proxyV4.unpause();
    }

    function newSchnorrKey(string memory seed) internal returns (EdOnBN254.EdOnBN254Point memory) {
        (, EdOnBN254.EdOnBN254Point memory vk,) =
            stakeTableUpgradeTest.genClientWallet(address(this), seed);
        return vk;
    }

    /// @dev Schnorr keys with x == 0: the zero point, the identity and the order-2 point.
    function zeroSchnorrKeys() internal pure returns (EdOnBN254.EdOnBN254Point[] memory keys) {
        keys = new EdOnBN254.EdOnBN254Point[](3);
        keys[0] = EdOnBN254.EdOnBN254Point(0, 0);
        keys[1] = EdOnBN254.EdOnBN254Point(0, 1);
        keys[2] = EdOnBN254.EdOnBN254Point(0, EdOnBN254.P_MOD - 1);
    }

    /// @dev Schnorr keys with a coordinate outside [0, P_MOD).
    function outOfRangeSchnorrKeys()
        internal
        pure
        returns (EdOnBN254.EdOnBN254Point[] memory keys)
    {
        keys = new EdOnBN254.EdOnBN254Point[](2);
        keys[0] = EdOnBN254.EdOnBN254Point(EdOnBN254.P_MOD, 1);
        keys[1] = EdOnBN254.EdOnBN254Point(1, EdOnBN254.P_MOD);
    }

    /// @dev 64 bytes. The contract checks only the length; nodes check the signature.
    function schnorrSig() internal pure returns (bytes memory) {
        return filledBytes(64, 0x5c);
    }

    /// @dev A 32-byte SLH-DSA key derived from `seed`. The contract checks only the length.
    function slhDsaKey(string memory seed) internal pure returns (bytes memory) {
        return abi.encodePacked(keccak256(abi.encodePacked("slh-dsa", seed)));
    }

    /// @dev Signature bytes of the right length, every byte `fill`. Not a valid SLH-DSA
    /// signature: the contract does not check it.
    function slhDsaSig(bytes1 fill) internal pure returns (bytes memory) {
        return filledBytes(SLH_DSA_SIG_LENGTH, fill);
    }

    /// @dev Map `seed` to a length in [0, MAX_FUZZ_LENGTH] other than `valid`.
    function wrongLength(uint256 seed, uint256 valid) internal pure returns (uint256 length) {
        length = bound(seed, 0, MAX_FUZZ_LENGTH - 1);
        if (length >= valid) length++;
    }

    function filledBytes(uint256 length, bytes1 fill) internal pure returns (bytes memory b) {
        b = new bytes(length);
        for (uint256 i = 0; i < length; i++) {
            b[i] = fill;
        }
    }

    function addressTopic(address account) internal pure returns (bytes32) {
        return bytes32(uint256(uint160(account)));
    }

    /// @dev Map a seed to a canonical x25519 key: little-endian value in [1, CURVE25519_P - 1].
    function canonicalX25519Key(bytes32 seed) internal pure returns (bytes32) {
        uint256 v = uint256(seed) % (((uint256(1) << 255) - 19) - 1) + 1;
        uint256 be = 0;
        for (uint256 i = 0; i < 32; i++) {
            be |= uint256(uint8(v >> (8 * i))) << (8 * (31 - i));
        }
        return bytes32(be);
    }

    /// @dev Build a bytes32 x25519 key from its little-endian layout: LE byte 0 (least
    /// significant) is `lsb`, LE bytes 1..30 are 0xff, LE byte 31 (holds the top bit) is `msb`.
    function leBoundaryKey(uint8 lsb, uint8 msb) internal pure returns (bytes32) {
        uint256 be = (uint256(lsb) << 248) | (((uint256(1) << 240) - 1) << 8) | uint256(msb);
        return bytes32(be);
    }
}

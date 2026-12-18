// SPDX-License-Identifier: UNLICENSED

/* solhint-disable contract-name-camelcase, func-name-mixedcase */

pragma solidity ^0.8.0;

import { StakeTableV4 } from "../src/StakeTableV4.sol";
import { StakeTableV4TestBase } from "./StakeTableV4.t.sol";

/// @dev The Ed448 key and signature that `registerValidatorV4`, `updateSlhDsaKey` and
/// `updateConsensusKeysV4` take together with the SLH-DSA key.
///
/// An Ed448 key is 57 bytes (RFC 8032): y in bytes 0 to 55, little-endian, and the sign of x in
/// bit 7 of byte 56. The contract accepts a key of 57 bytes whose byte 56 is 0x00 or 0x80, whose
/// y is below p = 2^448 - 2^224 - 1, and whose y is not 0, 1 or p - 1 (the points of small
/// order). It does not check that y is on the curve. It checks only the length of the signature.
///
/// The helpers write y as two 224-bit halves: y = high * 2^224 + low.
contract StakeTableV4Ed448Test is StakeTableV4TestBase {
    /// 2^224 - 1: a half of y with every bit set. So p = (HALF - 1) * 2^224 + HALF.
    uint256 internal constant HALF = (uint256(1) << 224) - 1;

    /// @dev The arguments of `updateSlhDsaKey`.
    struct SlhDsaUpdate {
        bytes32 slhDsaVK;
        bytes slhDsaSig;
        bytes ed448VK;
        bytes ed448Sig;
    }

    // ========== constants ==========

    /// The length constants are the lengths the contract checks, and V4 keeps its version.
    function test_Ed448Lengths_ConstantsMatchChecks() public {
        uint256 keyLength = proxyV4.ED448_KEY_LENGTH();
        uint256 sigLength = proxyV4.ED448_SIG_LENGTH();
        assertEq(keyLength, 57);
        assertEq(sigLength, 114);
        (uint8 major, uint8 minor, uint8 patch) = proxyV4.getVersion();
        assertEq(major, 4);
        assertEq(minor, 0);
        assertEq(patch, 0);

        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        bytes memory goodKey = r.ed448VK;
        r.ed448VK = resized(goodKey, keyLength + 1);
        vm.expectRevert(StakeTableV4.InvalidEd448Key.selector);
        registerV4(validator, r);

        r.ed448VK = goodKey;
        r.ed448Sig = new bytes(sigLength + 1);
        vm.expectRevert(StakeTableV4.InvalidEd448Sig.selector);
        registerV4(validator, r);
    }

    // ========== registerValidatorV4 ==========

    function test_RegisterValidatorV4_Ed448Key_EmittedAndMarkedUsed() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        r.ed448Sig = countingEd448Sig(0x10);
        assertFalse(proxyV4.ed448Keys(r.ed448VK));

        expectValidatorRegisteredV4(validator, r);
        registerV4(validator, r);

        assertTrue(proxyV4.ed448Keys(r.ed448VK));
    }

    function test_RegisterValidatorV4_Ed448KeyWrongLength_Reverts() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");

        bytes[] memory keys = wrongLengthKeys(r.ed448VK);
        for (uint256 i = 0; i < keys.length; i++) {
            r.ed448VK = keys[i];
            vm.expectRevert(StakeTableV4.InvalidEd448Key.selector);
            registerV4(validator, r);
        }
    }

    function testFuzz_RegisterValidatorV4_Ed448KeyWrongLength_Reverts(uint256 seed) public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        r.ed448VK = resized(r.ed448VK, wrongLength(seed, ED448_KEY_LENGTH));

        vm.expectRevert(StakeTableV4.InvalidEd448Key.selector);
        registerV4(validator, r);
    }

    function test_RegisterValidatorV4_Ed448KeyLowBitsOfLastByteSet_Reverts() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");

        bytes[] memory keys = lowBitsSetKeys(r.ed448VK);
        for (uint256 i = 0; i < keys.length; i++) {
            r.ed448VK = keys[i];
            vm.expectRevert(StakeTableV4.InvalidEd448Key.selector);
            registerV4(validator, r);
        }
    }

    function test_RegisterValidatorV4_Ed448KeySignBitSet_Success() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        r.ed448VK = withLastByte(r.ed448VK, 0x80);

        expectValidatorRegisteredV4(validator, r);
        registerV4(validator, r);

        assertTrue(proxyV4.ed448Keys(r.ed448VK));
    }

    function test_RegisterValidatorV4_Ed448KeyYNotBelowP_Reverts() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");

        bytes[] memory keys = yNotBelowPKeys();
        for (uint256 i = 0; i < keys.length; i++) {
            r.ed448VK = keys[i];
            vm.expectRevert(StakeTableV4.InvalidEd448Key.selector);
            registerV4(validator, r);
        }
    }

    function test_RegisterValidatorV4_Ed448KeyYIsPMinusTwo_Success() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        r.ed448VK = keyWithYPMinusTwo();

        expectValidatorRegisteredV4(validator, r);
        registerV4(validator, r);

        assertTrue(proxyV4.ed448Keys(r.ed448VK));
    }

    function test_RegisterValidatorV4_Ed448KeySmallOrder_Reverts() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");

        bytes[] memory keys = smallOrderKeys();
        for (uint256 i = 0; i < keys.length; i++) {
            r.ed448VK = keys[i];
            vm.expectRevert(StakeTableV4.InvalidEd448Key.selector);
            registerV4(validator, r);
        }
    }

    /// y = 2 is not on the curve, and the contract does not check that.
    function test_RegisterValidatorV4_Ed448KeyYIsTwo_Success() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        r.ed448VK = ed448KeyWithY(0, 2, 0x00);

        expectValidatorRegisteredV4(validator, r);
        registerV4(validator, r);

        assertTrue(proxyV4.ed448Keys(r.ed448VK));
    }

    function test_RegisterValidatorV4_Ed448SigWrongLength_Reverts() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");

        uint256[] memory lengths = wrongSigLengths();
        for (uint256 i = 0; i < lengths.length; i++) {
            r.ed448Sig = new bytes(lengths[i]);
            vm.expectRevert(StakeTableV4.InvalidEd448Sig.selector);
            registerV4(validator, r);
        }
    }

    function testFuzz_RegisterValidatorV4_Ed448SigWrongLength_Reverts(uint256 seed) public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        r.ed448Sig = new bytes(wrongLength(seed, ED448_SIG_LENGTH));

        vm.expectRevert(StakeTableV4.InvalidEd448Sig.selector);
        registerV4(validator, r);
    }

    function test_RegisterValidatorV4_Ed448KeyOfOtherValidator_Reverts() public {
        address val1 = makeAddr("val1");
        RegV4 memory r1 = defaultRegV4(val1, "1");
        registerV4(val1, r1);

        address val2 = makeAddr("val2");
        RegV4 memory r2 = defaultRegV4(val2, "2");
        r2.ed448VK = r1.ed448VK;
        vm.expectRevert(StakeTableV4.Ed448KeyAlreadyUsed.selector);
        registerV4(val2, r2);
    }

    function test_RegisterValidatorV4_Ed448KeyFromUpdateSlhDsaKey_Reverts() public {
        SlhDsaUpdate memory u = newSlhDsaUpdate("legacy");
        updateSlhDsaKeyWith(legacyValidator, u);

        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        r.ed448VK = u.ed448VK;
        vm.expectRevert(StakeTableV4.Ed448KeyAlreadyUsed.selector);
        registerV4(validator, r);
    }

    function test_RegisterValidatorV4_Ed448KeyFromUpdateConsensusKeysV4_Reverts() public {
        KeysV4 memory k = newKeysV4("70");
        updateConsensusKeysV4As(legacyValidator, k);

        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        r.ed448VK = k.ed448VK;
        vm.expectRevert(StakeTableV4.Ed448KeyAlreadyUsed.selector);
        registerV4(validator, r);
    }

    /// A rotation does not free the Ed448 key.
    function test_RegisterValidatorV4_Ed448KeyRotatedAway_Reverts() public {
        address val1 = makeAddr("val1");
        RegV4 memory r1 = defaultRegV4(val1, "1");
        registerV4(val1, r1);
        updateSlhDsaKeyWith(val1, newSlhDsaUpdate("val1"));

        address val2 = makeAddr("val2");
        RegV4 memory r2 = defaultRegV4(val2, "2");
        r2.ed448VK = r1.ed448VK;
        vm.expectRevert(StakeTableV4.Ed448KeyAlreadyUsed.selector);
        registerV4(val2, r2);
    }

    /// An exit does not free the Ed448 key.
    function test_RegisterValidatorV4_Ed448KeyOfExitedValidator_Reverts() public {
        address val1 = makeAddr("val1");
        RegV4 memory r1 = defaultRegV4(val1, "1");
        registerV4(val1, r1);
        vm.prank(val1);
        proxyV4.deregisterValidator();

        address val2 = makeAddr("val2");
        RegV4 memory r2 = defaultRegV4(val2, "2");
        r2.ed448VK = r1.ed448VK;
        vm.expectRevert(StakeTableV4.Ed448KeyAlreadyUsed.selector);
        registerV4(val2, r2);
    }

    /// All or nothing: a call that fails on the Ed448 key does not use up the SLH-DSA key, or any
    /// other key of the call.
    function test_RegisterValidatorV4_Ed448KeyFails_SlhDsaKeyStaysFree() public {
        address val1 = makeAddr("val1");
        RegV4 memory r1 = defaultRegV4(val1, "1");
        registerV4(val1, r1);
        address val2 = makeAddr("val2");
        RegV4 memory r2 = defaultRegV4(val2, "2");
        r2.ed448VK = r1.ed448VK;

        vm.expectRevert(StakeTableV4.Ed448KeyAlreadyUsed.selector);
        registerV4(val2, r2);
        assertFalse(proxyV4.slhDsaKeys(r2.slhDsaVK));

        r2.ed448VK = freshEd448Key("val2");
        expectValidatorRegisteredV4(val2, r2);
        registerV4(val2, r2);
    }

    /// All or nothing: a call that fails on the SLH-DSA key does not use up the Ed448 key.
    function test_RegisterValidatorV4_SlhDsaKeyFails_Ed448KeyStaysFree() public {
        address val1 = makeAddr("val1");
        RegV4 memory r1 = defaultRegV4(val1, "1");
        registerV4(val1, r1);
        address val2 = makeAddr("val2");
        RegV4 memory r2 = defaultRegV4(val2, "2");
        r2.slhDsaVK = r1.slhDsaVK;

        vm.expectRevert(StakeTableV4.SlhDsaKeyAlreadyUsed.selector);
        registerV4(val2, r2);
        assertFalse(proxyV4.ed448Keys(r2.ed448VK));

        r2.slhDsaVK = slhDsaKey("fresh");
        expectValidatorRegisteredV4(val2, r2);
        registerV4(val2, r2);
        assertTrue(proxyV4.ed448Keys(r2.ed448VK));
    }

    /// The SLH-DSA reuse check comes before the Ed448 key checks.
    function test_RegisterValidatorV4_UsedSlhDsaKeyAndBadEd448Key_RevertsSlhDsaKeyAlreadyUsed()
        public
    {
        address val1 = makeAddr("val1");
        RegV4 memory r1 = defaultRegV4(val1, "1");
        registerV4(val1, r1);
        address val2 = makeAddr("val2");
        RegV4 memory r2 = defaultRegV4(val2, "2");
        r2.slhDsaVK = r1.slhDsaVK;

        bytes[] memory keys = badEd448Keys(r2.ed448VK);
        for (uint256 i = 0; i < keys.length; i++) {
            r2.ed448VK = keys[i];
            vm.expectRevert(StakeTableV4.SlhDsaKeyAlreadyUsed.selector);
            registerV4(val2, r2);
        }

        // The keys are bad: with a new SLH-DSA key, the calls fail on them.
        r2.slhDsaVK = slhDsaKey("fresh");
        for (uint256 i = 0; i < keys.length; i++) {
            r2.ed448VK = keys[i];
            vm.expectRevert(StakeTableV4.InvalidEd448Key.selector);
            registerV4(val2, r2);
        }
    }

    /// The Ed448 key check comes before the Ed448 signature check.
    function test_RegisterValidatorV4_BadEd448KeyAndBadSig_RevertsInvalidEd448Key() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        r.ed448Sig = new bytes(ED448_SIG_LENGTH - 1);

        bytes[] memory keys = badEd448Keys(r.ed448VK);
        for (uint256 i = 0; i < keys.length; i++) {
            r.ed448VK = keys[i];
            vm.expectRevert(StakeTableV4.InvalidEd448Key.selector);
            registerV4(validator, r);
        }
    }

    /// The Ed448 signature check comes before the Ed448 reuse check.
    function test_RegisterValidatorV4_BadSigAndUsedEd448Key_RevertsInvalidEd448Sig() public {
        address val1 = makeAddr("val1");
        RegV4 memory r1 = defaultRegV4(val1, "1");
        registerV4(val1, r1);
        address val2 = makeAddr("val2");
        RegV4 memory r2 = defaultRegV4(val2, "2");
        r2.ed448VK = r1.ed448VK;
        r2.ed448Sig = new bytes(ED448_SIG_LENGTH - 1);

        vm.expectRevert(StakeTableV4.InvalidEd448Sig.selector);
        registerV4(val2, r2);

        // The key is used: with a good signature, the call fails on it.
        r2.ed448Sig = ed448Sig();
        vm.expectRevert(StakeTableV4.Ed448KeyAlreadyUsed.selector);
        registerV4(val2, r2);
    }

    function test_RegisterValidatorV4_Ed448SigFails_Ed448KeyStaysFree() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        bytes memory goodSig = r.ed448Sig;
        r.ed448Sig = new bytes(ED448_SIG_LENGTH + 1);

        vm.expectRevert(StakeTableV4.InvalidEd448Sig.selector);
        registerV4(validator, r);
        assertFalse(proxyV4.ed448Keys(r.ed448VK));

        r.ed448Sig = goodSig;
        expectValidatorRegisteredV4(validator, r);
        registerV4(validator, r);
        assertTrue(proxyV4.ed448Keys(r.ed448VK));
    }

    // ========== updateSlhDsaKey ==========

    function test_UpdateSlhDsaKey_Ed448Key_EmittedAndMarkedUsed() public {
        SlhDsaUpdate memory u = newSlhDsaUpdate("legacy");
        u.ed448Sig = countingEd448Sig(0x20);
        assertFalse(proxyV4.ed448Keys(u.ed448VK));

        expectSlhDsaKeyUpdated(legacyValidator, u);
        updateSlhDsaKeyWith(legacyValidator, u);

        assertTrue(proxyV4.ed448Keys(u.ed448VK));
    }

    function test_UpdateSlhDsaKey_Ed448KeyWrongLength_Reverts() public {
        SlhDsaUpdate memory u = newSlhDsaUpdate("legacy");

        bytes[] memory keys = wrongLengthKeys(u.ed448VK);
        for (uint256 i = 0; i < keys.length; i++) {
            u.ed448VK = keys[i];
            vm.expectRevert(StakeTableV4.InvalidEd448Key.selector);
            updateSlhDsaKeyWith(legacyValidator, u);
        }
    }

    function testFuzz_UpdateSlhDsaKey_Ed448KeyWrongLength_Reverts(uint256 seed) public {
        SlhDsaUpdate memory u = newSlhDsaUpdate("legacy");
        u.ed448VK = resized(u.ed448VK, wrongLength(seed, ED448_KEY_LENGTH));

        vm.expectRevert(StakeTableV4.InvalidEd448Key.selector);
        updateSlhDsaKeyWith(legacyValidator, u);
    }

    function test_UpdateSlhDsaKey_Ed448KeyLowBitsOfLastByteSet_Reverts() public {
        SlhDsaUpdate memory u = newSlhDsaUpdate("legacy");

        bytes[] memory keys = lowBitsSetKeys(u.ed448VK);
        for (uint256 i = 0; i < keys.length; i++) {
            u.ed448VK = keys[i];
            vm.expectRevert(StakeTableV4.InvalidEd448Key.selector);
            updateSlhDsaKeyWith(legacyValidator, u);
        }
    }

    function test_UpdateSlhDsaKey_Ed448KeySignBitSet_Success() public {
        SlhDsaUpdate memory u = newSlhDsaUpdate("legacy");
        u.ed448VK = withLastByte(u.ed448VK, 0x80);

        expectSlhDsaKeyUpdated(legacyValidator, u);
        updateSlhDsaKeyWith(legacyValidator, u);

        assertTrue(proxyV4.ed448Keys(u.ed448VK));
    }

    function test_UpdateSlhDsaKey_Ed448KeyYNotBelowP_Reverts() public {
        SlhDsaUpdate memory u = newSlhDsaUpdate("legacy");

        bytes[] memory keys = yNotBelowPKeys();
        for (uint256 i = 0; i < keys.length; i++) {
            u.ed448VK = keys[i];
            vm.expectRevert(StakeTableV4.InvalidEd448Key.selector);
            updateSlhDsaKeyWith(legacyValidator, u);
        }
    }

    function test_UpdateSlhDsaKey_Ed448KeyYIsPMinusTwo_Success() public {
        SlhDsaUpdate memory u = newSlhDsaUpdate("legacy");
        u.ed448VK = keyWithYPMinusTwo();

        expectSlhDsaKeyUpdated(legacyValidator, u);
        updateSlhDsaKeyWith(legacyValidator, u);

        assertTrue(proxyV4.ed448Keys(u.ed448VK));
    }

    function test_UpdateSlhDsaKey_Ed448KeySmallOrder_Reverts() public {
        SlhDsaUpdate memory u = newSlhDsaUpdate("legacy");

        bytes[] memory keys = smallOrderKeys();
        for (uint256 i = 0; i < keys.length; i++) {
            u.ed448VK = keys[i];
            vm.expectRevert(StakeTableV4.InvalidEd448Key.selector);
            updateSlhDsaKeyWith(legacyValidator, u);
        }
    }

    /// y = 2 is not on the curve, and the contract does not check that.
    function test_UpdateSlhDsaKey_Ed448KeyYIsTwo_Success() public {
        SlhDsaUpdate memory u = newSlhDsaUpdate("legacy");
        u.ed448VK = ed448KeyWithY(0, 2, 0x00);

        expectSlhDsaKeyUpdated(legacyValidator, u);
        updateSlhDsaKeyWith(legacyValidator, u);

        assertTrue(proxyV4.ed448Keys(u.ed448VK));
    }

    function test_UpdateSlhDsaKey_Ed448SigWrongLength_Reverts() public {
        SlhDsaUpdate memory u = newSlhDsaUpdate("legacy");

        uint256[] memory lengths = wrongSigLengths();
        for (uint256 i = 0; i < lengths.length; i++) {
            u.ed448Sig = new bytes(lengths[i]);
            vm.expectRevert(StakeTableV4.InvalidEd448Sig.selector);
            updateSlhDsaKeyWith(legacyValidator, u);
        }
    }

    function testFuzz_UpdateSlhDsaKey_Ed448SigWrongLength_Reverts(uint256 seed) public {
        SlhDsaUpdate memory u = newSlhDsaUpdate("legacy");
        u.ed448Sig = new bytes(wrongLength(seed, ED448_SIG_LENGTH));

        vm.expectRevert(StakeTableV4.InvalidEd448Sig.selector);
        updateSlhDsaKeyWith(legacyValidator, u);
    }

    function test_UpdateSlhDsaKey_OwnCurrentEd448Key_Reverts() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        registerV4(validator, r);
        SlhDsaUpdate memory u = newSlhDsaUpdate("validator");
        u.ed448VK = r.ed448VK;

        vm.expectRevert(StakeTableV4.Ed448KeyAlreadyUsed.selector);
        updateSlhDsaKeyWith(validator, u);
    }

    function test_UpdateSlhDsaKey_Ed448KeyOfOtherValidator_Reverts() public {
        address validator = makeAddr("validator");
        registerV4(validator, defaultRegV4(validator, "1"));
        SlhDsaUpdate memory used = newSlhDsaUpdate("validator");
        updateSlhDsaKeyWith(validator, used);
        SlhDsaUpdate memory u = newSlhDsaUpdate("legacy");
        u.ed448VK = used.ed448VK;

        vm.expectRevert(StakeTableV4.Ed448KeyAlreadyUsed.selector);
        updateSlhDsaKeyWith(legacyValidator, u);
    }

    function test_UpdateSlhDsaKey_Ed448KeyFromRegisterValidatorV4_Reverts() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        registerV4(validator, r);
        SlhDsaUpdate memory u = newSlhDsaUpdate("legacy");
        u.ed448VK = r.ed448VK;

        vm.expectRevert(StakeTableV4.Ed448KeyAlreadyUsed.selector);
        updateSlhDsaKeyWith(legacyValidator, u);
    }

    function test_UpdateSlhDsaKey_Ed448KeyFromUpdateConsensusKeysV4_Reverts() public {
        address validator = makeAddr("validator");
        registerV4(validator, defaultRegV4(validator, "1"));
        KeysV4 memory k = newKeysV4("70");
        updateConsensusKeysV4As(validator, k);
        SlhDsaUpdate memory u = newSlhDsaUpdate("legacy");
        u.ed448VK = k.ed448VK;

        vm.expectRevert(StakeTableV4.Ed448KeyAlreadyUsed.selector);
        updateSlhDsaKeyWith(legacyValidator, u);
    }

    function test_UpdateSlhDsaKey_EarlierEd448KeyAfterRotation_Reverts() public {
        SlhDsaUpdate memory first = newSlhDsaUpdate("first");
        updateSlhDsaKeyWith(legacyValidator, first);
        updateSlhDsaKeyWith(legacyValidator, newSlhDsaUpdate("second"));
        SlhDsaUpdate memory u = newSlhDsaUpdate("third");
        u.ed448VK = first.ed448VK;

        vm.expectRevert(StakeTableV4.Ed448KeyAlreadyUsed.selector);
        updateSlhDsaKeyWith(legacyValidator, u);
    }

    function test_UpdateSlhDsaKey_Ed448KeyOfExitedValidator_Reverts() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        registerV4(validator, r);
        vm.prank(validator);
        proxyV4.deregisterValidator();
        SlhDsaUpdate memory u = newSlhDsaUpdate("legacy");
        u.ed448VK = r.ed448VK;

        vm.expectRevert(StakeTableV4.Ed448KeyAlreadyUsed.selector);
        updateSlhDsaKeyWith(legacyValidator, u);
    }

    /// One call sets both keys: a call that fails on the Ed448 key does not set the SLH-DSA key.
    function test_UpdateSlhDsaKey_Ed448KeyFails_SlhDsaKeyStaysFree() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        registerV4(validator, r);
        SlhDsaUpdate memory u = newSlhDsaUpdate("legacy");
        u.ed448VK = r.ed448VK;

        vm.expectRevert(StakeTableV4.Ed448KeyAlreadyUsed.selector);
        updateSlhDsaKeyWith(legacyValidator, u);
        assertFalse(proxyV4.slhDsaKeys(u.slhDsaVK));

        u.ed448VK = freshEd448Key("legacy");
        expectSlhDsaKeyUpdated(legacyValidator, u);
        updateSlhDsaKeyWith(legacyValidator, u);
    }

    /// One call sets both keys: a call that fails on the SLH-DSA key does not set the Ed448 key.
    function test_UpdateSlhDsaKey_SlhDsaKeyFails_Ed448KeyStaysFree() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        registerV4(validator, r);
        SlhDsaUpdate memory u = newSlhDsaUpdate("legacy");
        u.slhDsaVK = r.slhDsaVK;

        vm.expectRevert(StakeTableV4.SlhDsaKeyAlreadyUsed.selector);
        updateSlhDsaKeyWith(legacyValidator, u);
        assertFalse(proxyV4.ed448Keys(u.ed448VK));

        u.slhDsaVK = slhDsaKey("fresh");
        expectSlhDsaKeyUpdated(legacyValidator, u);
        updateSlhDsaKeyWith(legacyValidator, u);
        assertTrue(proxyV4.ed448Keys(u.ed448VK));
    }

    /// The SLH-DSA reuse check comes before the Ed448 key checks.
    function test_UpdateSlhDsaKey_UsedSlhDsaKeyAndBadEd448Key_RevertsSlhDsaKeyAlreadyUsed() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        registerV4(validator, r);
        SlhDsaUpdate memory u = newSlhDsaUpdate("legacy");
        u.slhDsaVK = r.slhDsaVK;

        bytes[] memory keys = badEd448Keys(u.ed448VK);
        for (uint256 i = 0; i < keys.length; i++) {
            u.ed448VK = keys[i];
            vm.expectRevert(StakeTableV4.SlhDsaKeyAlreadyUsed.selector);
            updateSlhDsaKeyWith(legacyValidator, u);
        }

        // The keys are bad: with a new SLH-DSA key, the calls fail on them.
        u.slhDsaVK = slhDsaKey("fresh");
        for (uint256 i = 0; i < keys.length; i++) {
            u.ed448VK = keys[i];
            vm.expectRevert(StakeTableV4.InvalidEd448Key.selector);
            updateSlhDsaKeyWith(legacyValidator, u);
        }
    }

    /// The Ed448 key check comes before the Ed448 signature check.
    function test_UpdateSlhDsaKey_BadEd448KeyAndBadSig_RevertsInvalidEd448Key() public {
        SlhDsaUpdate memory u = newSlhDsaUpdate("legacy");
        u.ed448Sig = new bytes(ED448_SIG_LENGTH - 1);

        bytes[] memory keys = badEd448Keys(u.ed448VK);
        for (uint256 i = 0; i < keys.length; i++) {
            u.ed448VK = keys[i];
            vm.expectRevert(StakeTableV4.InvalidEd448Key.selector);
            updateSlhDsaKeyWith(legacyValidator, u);
        }
    }

    /// The Ed448 signature check comes before the Ed448 reuse check.
    function test_UpdateSlhDsaKey_BadSigAndUsedEd448Key_RevertsInvalidEd448Sig() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        registerV4(validator, r);
        SlhDsaUpdate memory u = newSlhDsaUpdate("legacy");
        u.ed448VK = r.ed448VK;
        u.ed448Sig = new bytes(ED448_SIG_LENGTH - 1);

        vm.expectRevert(StakeTableV4.InvalidEd448Sig.selector);
        updateSlhDsaKeyWith(legacyValidator, u);

        // The key is used: with a good signature, the call fails on it.
        u.ed448Sig = ed448Sig();
        vm.expectRevert(StakeTableV4.Ed448KeyAlreadyUsed.selector);
        updateSlhDsaKeyWith(legacyValidator, u);
    }

    function test_UpdateSlhDsaKey_Ed448SigFails_Ed448KeyStaysFree() public {
        SlhDsaUpdate memory u = newSlhDsaUpdate("legacy");
        bytes memory goodSig = u.ed448Sig;
        u.ed448Sig = new bytes(ED448_SIG_LENGTH + 1);

        vm.expectRevert(StakeTableV4.InvalidEd448Sig.selector);
        updateSlhDsaKeyWith(legacyValidator, u);
        assertFalse(proxyV4.ed448Keys(u.ed448VK));

        u.ed448Sig = goodSig;
        expectSlhDsaKeyUpdated(legacyValidator, u);
        updateSlhDsaKeyWith(legacyValidator, u);
        assertTrue(proxyV4.ed448Keys(u.ed448VK));
    }

    // ========== updateConsensusKeysV4 ==========

    function test_UpdateConsensusKeysV4_Ed448Key_EmittedAndMarkedUsed() public {
        KeysV4 memory k = newKeysV4("70");
        k.ed448Sig = countingEd448Sig(0x30);
        assertFalse(proxyV4.ed448Keys(k.ed448VK));

        expectConsensusKeysV4Updated(legacyValidator, k);
        updateConsensusKeysV4As(legacyValidator, k);

        assertTrue(proxyV4.ed448Keys(k.ed448VK));
    }

    function test_UpdateConsensusKeysV4_Ed448KeyWrongLength_Reverts() public {
        KeysV4 memory k = newKeysV4("70");

        bytes[] memory keys = wrongLengthKeys(k.ed448VK);
        for (uint256 i = 0; i < keys.length; i++) {
            k.ed448VK = keys[i];
            vm.expectRevert(StakeTableV4.InvalidEd448Key.selector);
            updateConsensusKeysV4As(legacyValidator, k);
        }
    }

    function testFuzz_UpdateConsensusKeysV4_Ed448KeyWrongLength_Reverts(uint256 seed) public {
        KeysV4 memory k = newKeysV4("70");
        k.ed448VK = resized(k.ed448VK, wrongLength(seed, ED448_KEY_LENGTH));

        vm.expectRevert(StakeTableV4.InvalidEd448Key.selector);
        updateConsensusKeysV4As(legacyValidator, k);
    }

    function test_UpdateConsensusKeysV4_Ed448KeyLowBitsOfLastByteSet_Reverts() public {
        KeysV4 memory k = newKeysV4("70");

        bytes[] memory keys = lowBitsSetKeys(k.ed448VK);
        for (uint256 i = 0; i < keys.length; i++) {
            k.ed448VK = keys[i];
            vm.expectRevert(StakeTableV4.InvalidEd448Key.selector);
            updateConsensusKeysV4As(legacyValidator, k);
        }
    }

    function test_UpdateConsensusKeysV4_Ed448KeySignBitSet_Success() public {
        KeysV4 memory k = newKeysV4("70");
        k.ed448VK = withLastByte(k.ed448VK, 0x80);

        expectConsensusKeysV4Updated(legacyValidator, k);
        updateConsensusKeysV4As(legacyValidator, k);

        assertTrue(proxyV4.ed448Keys(k.ed448VK));
    }

    function test_UpdateConsensusKeysV4_Ed448KeyYNotBelowP_Reverts() public {
        KeysV4 memory k = newKeysV4("70");

        bytes[] memory keys = yNotBelowPKeys();
        for (uint256 i = 0; i < keys.length; i++) {
            k.ed448VK = keys[i];
            vm.expectRevert(StakeTableV4.InvalidEd448Key.selector);
            updateConsensusKeysV4As(legacyValidator, k);
        }
    }

    function test_UpdateConsensusKeysV4_Ed448KeyYIsPMinusTwo_Success() public {
        KeysV4 memory k = newKeysV4("70");
        k.ed448VK = keyWithYPMinusTwo();

        expectConsensusKeysV4Updated(legacyValidator, k);
        updateConsensusKeysV4As(legacyValidator, k);

        assertTrue(proxyV4.ed448Keys(k.ed448VK));
    }

    function test_UpdateConsensusKeysV4_Ed448KeySmallOrder_Reverts() public {
        KeysV4 memory k = newKeysV4("70");

        bytes[] memory keys = smallOrderKeys();
        for (uint256 i = 0; i < keys.length; i++) {
            k.ed448VK = keys[i];
            vm.expectRevert(StakeTableV4.InvalidEd448Key.selector);
            updateConsensusKeysV4As(legacyValidator, k);
        }
    }

    /// y = 2 is not on the curve, and the contract does not check that.
    function test_UpdateConsensusKeysV4_Ed448KeyYIsTwo_Success() public {
        KeysV4 memory k = newKeysV4("70");
        k.ed448VK = ed448KeyWithY(0, 2, 0x00);

        expectConsensusKeysV4Updated(legacyValidator, k);
        updateConsensusKeysV4As(legacyValidator, k);

        assertTrue(proxyV4.ed448Keys(k.ed448VK));
    }

    function test_UpdateConsensusKeysV4_Ed448SigWrongLength_Reverts() public {
        KeysV4 memory k = newKeysV4("70");

        uint256[] memory lengths = wrongSigLengths();
        for (uint256 i = 0; i < lengths.length; i++) {
            k.ed448Sig = new bytes(lengths[i]);
            vm.expectRevert(StakeTableV4.InvalidEd448Sig.selector);
            updateConsensusKeysV4As(legacyValidator, k);
        }
    }

    function testFuzz_UpdateConsensusKeysV4_Ed448SigWrongLength_Reverts(uint256 seed) public {
        KeysV4 memory k = newKeysV4("70");
        k.ed448Sig = new bytes(wrongLength(seed, ED448_SIG_LENGTH));

        vm.expectRevert(StakeTableV4.InvalidEd448Sig.selector);
        updateConsensusKeysV4As(legacyValidator, k);
    }

    function test_UpdateConsensusKeysV4_OwnCurrentEd448Key_Reverts() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        registerV4(validator, r);
        KeysV4 memory k = newKeysV4("70");
        k.ed448VK = r.ed448VK;

        vm.expectRevert(StakeTableV4.Ed448KeyAlreadyUsed.selector);
        updateConsensusKeysV4As(validator, k);
    }

    function test_UpdateConsensusKeysV4_Ed448KeyOfOtherValidator_Reverts() public {
        address validator = makeAddr("validator");
        registerV4(validator, defaultRegV4(validator, "1"));
        KeysV4 memory used = newKeysV4("70");
        updateConsensusKeysV4As(validator, used);
        KeysV4 memory k = newKeysV4("71");
        k.ed448VK = used.ed448VK;

        vm.expectRevert(StakeTableV4.Ed448KeyAlreadyUsed.selector);
        updateConsensusKeysV4As(legacyValidator, k);
    }

    function test_UpdateConsensusKeysV4_Ed448KeyFromRegisterValidatorV4_Reverts() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        registerV4(validator, r);
        KeysV4 memory k = newKeysV4("70");
        k.ed448VK = r.ed448VK;

        vm.expectRevert(StakeTableV4.Ed448KeyAlreadyUsed.selector);
        updateConsensusKeysV4As(legacyValidator, k);
    }

    function test_UpdateConsensusKeysV4_Ed448KeyFromUpdateSlhDsaKey_Reverts() public {
        SlhDsaUpdate memory u = newSlhDsaUpdate("legacy");
        updateSlhDsaKeyWith(legacyValidator, u);
        address validator = makeAddr("validator");
        registerV4(validator, defaultRegV4(validator, "1"));
        KeysV4 memory k = newKeysV4("70");
        k.ed448VK = u.ed448VK;

        vm.expectRevert(StakeTableV4.Ed448KeyAlreadyUsed.selector);
        updateConsensusKeysV4As(validator, k);
    }

    function test_UpdateConsensusKeysV4_EarlierEd448KeyAfterRotation_Reverts() public {
        KeysV4 memory first = newKeysV4("70");
        updateConsensusKeysV4As(legacyValidator, first);
        updateConsensusKeysV4As(legacyValidator, newKeysV4("71"));
        KeysV4 memory k = newKeysV4("72");
        k.ed448VK = first.ed448VK;

        vm.expectRevert(StakeTableV4.Ed448KeyAlreadyUsed.selector);
        updateConsensusKeysV4As(legacyValidator, k);
    }

    function test_UpdateConsensusKeysV4_Ed448KeyOfExitedValidator_Reverts() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        registerV4(validator, r);
        vm.prank(validator);
        proxyV4.deregisterValidator();
        KeysV4 memory k = newKeysV4("70");
        k.ed448VK = r.ed448VK;

        vm.expectRevert(StakeTableV4.Ed448KeyAlreadyUsed.selector);
        updateConsensusKeysV4As(legacyValidator, k);
    }

    /// All or nothing: a call that fails on the Ed448 key does not use up the SLH-DSA key or the
    /// Schnorr key.
    function test_UpdateConsensusKeysV4_Ed448KeyFails_SlhDsaKeyStaysFree() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        registerV4(validator, r);
        KeysV4 memory k = newKeysV4("70");
        k.ed448VK = r.ed448VK;

        vm.expectRevert(StakeTableV4.Ed448KeyAlreadyUsed.selector);
        updateConsensusKeysV4As(legacyValidator, k);
        assertFalse(proxyV4.slhDsaKeys(k.slhDsaVK));

        k.ed448VK = freshEd448Key("legacy");
        expectConsensusKeysV4Updated(legacyValidator, k);
        updateConsensusKeysV4As(legacyValidator, k);
    }

    /// All or nothing: a call that fails on the SLH-DSA key does not use up the Ed448 key.
    function test_UpdateConsensusKeysV4_SlhDsaKeyFails_Ed448KeyStaysFree() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        registerV4(validator, r);
        KeysV4 memory k = newKeysV4("70");
        k.slhDsaVK = r.slhDsaVK;

        vm.expectRevert(StakeTableV4.SlhDsaKeyAlreadyUsed.selector);
        updateConsensusKeysV4As(legacyValidator, k);
        assertFalse(proxyV4.ed448Keys(k.ed448VK));

        k.slhDsaVK = slhDsaKey("fresh");
        expectConsensusKeysV4Updated(legacyValidator, k);
        updateConsensusKeysV4As(legacyValidator, k);
        assertTrue(proxyV4.ed448Keys(k.ed448VK));
    }

    /// The SLH-DSA reuse check comes before the Ed448 key checks.
    function test_UpdateConsensusKeysV4_UsedSlhDsaKeyAndBadEd448Key_RevertsSlhDsaKeyAlreadyUsed()
        public
    {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        registerV4(validator, r);
        KeysV4 memory k = newKeysV4("70");
        k.slhDsaVK = r.slhDsaVK;

        bytes[] memory keys = badEd448Keys(k.ed448VK);
        for (uint256 i = 0; i < keys.length; i++) {
            k.ed448VK = keys[i];
            vm.expectRevert(StakeTableV4.SlhDsaKeyAlreadyUsed.selector);
            updateConsensusKeysV4As(legacyValidator, k);
        }

        // The keys are bad: with a new SLH-DSA key, the calls fail on them.
        k.slhDsaVK = slhDsaKey("fresh");
        for (uint256 i = 0; i < keys.length; i++) {
            k.ed448VK = keys[i];
            vm.expectRevert(StakeTableV4.InvalidEd448Key.selector);
            updateConsensusKeysV4As(legacyValidator, k);
        }
    }

    /// The Ed448 key check comes before the Ed448 signature check.
    function test_UpdateConsensusKeysV4_BadEd448KeyAndBadSig_RevertsInvalidEd448Key() public {
        KeysV4 memory k = newKeysV4("70");
        k.ed448Sig = new bytes(ED448_SIG_LENGTH - 1);

        bytes[] memory keys = badEd448Keys(k.ed448VK);
        for (uint256 i = 0; i < keys.length; i++) {
            k.ed448VK = keys[i];
            vm.expectRevert(StakeTableV4.InvalidEd448Key.selector);
            updateConsensusKeysV4As(legacyValidator, k);
        }
    }

    /// The Ed448 signature check comes before the Ed448 reuse check.
    function test_UpdateConsensusKeysV4_BadSigAndUsedEd448Key_RevertsInvalidEd448Sig() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        registerV4(validator, r);
        KeysV4 memory k = newKeysV4("70");
        k.ed448VK = r.ed448VK;
        k.ed448Sig = new bytes(ED448_SIG_LENGTH - 1);

        vm.expectRevert(StakeTableV4.InvalidEd448Sig.selector);
        updateConsensusKeysV4As(legacyValidator, k);

        // The key is used: with a good signature, the call fails on it.
        k.ed448Sig = ed448Sig();
        vm.expectRevert(StakeTableV4.Ed448KeyAlreadyUsed.selector);
        updateConsensusKeysV4As(legacyValidator, k);
    }

    function test_UpdateConsensusKeysV4_Ed448SigFails_Ed448KeyStaysFree() public {
        KeysV4 memory k = newKeysV4("70");
        bytes memory goodSig = k.ed448Sig;
        k.ed448Sig = new bytes(ED448_SIG_LENGTH + 1);

        vm.expectRevert(StakeTableV4.InvalidEd448Sig.selector);
        updateConsensusKeysV4As(legacyValidator, k);
        assertFalse(proxyV4.ed448Keys(k.ed448VK));

        k.ed448Sig = goodSig;
        expectConsensusKeysV4Updated(legacyValidator, k);
        updateConsensusKeysV4As(legacyValidator, k);
        assertTrue(proxyV4.ed448Keys(k.ed448VK));
    }

    // ========== ed448Keys ==========

    /// Old keys are never freed: not by a rotation and not by an exit.
    function test_Ed448Keys_KeysStayUsedAfterRotationAndExit() public {
        address validator = makeAddr("validator");
        RegV4 memory r = defaultRegV4(validator, "1");
        registerV4(validator, r);
        SlhDsaUpdate memory u = newSlhDsaUpdate("validator");
        updateSlhDsaKeyWith(validator, u);
        KeysV4 memory k = newKeysV4("70");
        updateConsensusKeysV4As(validator, k);
        vm.prank(validator);
        proxyV4.deregisterValidator();

        assertTrue(proxyV4.ed448Keys(r.ed448VK));
        assertTrue(proxyV4.ed448Keys(u.ed448VK));
        assertTrue(proxyV4.ed448Keys(k.ed448VK));
    }

    // ========== helpers ==========

    /// @dev New arguments for `updateSlhDsaKey`: an SLH-DSA key and an Ed448 key that no
    /// `defaultRegV4` or `newKeysV4` uses.
    function newSlhDsaUpdate(string memory seed) internal pure returns (SlhDsaUpdate memory u) {
        u.slhDsaVK = slhDsaKey(string.concat("slh-dsa-update-", seed));
        u.slhDsaSig = slhDsaSig(0x3c);
        u.ed448VK = ed448KeyFor(u.slhDsaVK);
        u.ed448Sig = ed448Sig();
    }

    function updateSlhDsaKeyWith(address validator, SlhDsaUpdate memory u) internal {
        vm.prank(validator);
        proxyV4.updateSlhDsaKey(u.slhDsaVK, u.slhDsaSig, u.ed448VK, u.ed448Sig);
    }

    function expectSlhDsaKeyUpdated(address validator, SlhDsaUpdate memory u) internal {
        vm.expectEmit();
        emit StakeTableV4.SlhDsaKeyUpdated(
            validator, u.slhDsaVK, u.slhDsaSig, u.ed448VK, u.ed448Sig
        );
    }

    /// @dev A canonical Ed448 key that no SLH-DSA key of these tests maps to.
    function freshEd448Key(string memory seed) internal pure returns (bytes memory) {
        return ed448KeyFor(keccak256(abi.encodePacked("fresh-ed448", seed)));
    }

    /// @dev 114 signature bytes `start`, `start + 1`, ... (mod 256), so that a byte out of place
    /// changes the emitted signature.
    function countingEd448Sig(uint8 start) internal pure returns (bytes memory sig) {
        sig = new bytes(ED448_SIG_LENGTH);
        for (uint256 i = 0; i < ED448_SIG_LENGTH; i++) {
            sig[i] = bytes1(uint8((uint256(start) + i) % 256));
        }
    }

    /// @dev The key whose y, bytes 0 to 55 little-endian, is `high * 2^224 + low`, and whose byte
    /// 56 is `lastByte`.
    function ed448KeyWithY(uint256 high, uint256 low, bytes1 lastByte)
        internal
        pure
        returns (bytes memory key)
    {
        require(high <= HALF && low <= HALF, "a half of y has more than 224 bits");
        key = new bytes(ED448_KEY_LENGTH);
        for (uint256 i = 0; i < 28; i++) {
            key[i] = bytes1(uint8(low >> (8 * i)));
            key[28 + i] = bytes1(uint8(high >> (8 * i)));
        }
        key[ED448_KEY_LENGTH - 1] = lastByte;
    }

    /// @dev y = p - 2, the largest y the contract accepts (p - 1 has small order).
    function keyWithYPMinusTwo() internal pure returns (bytes memory) {
        return ed448KeyWithY(HALF - 1, HALF - 2, 0x00);
    }

    /// @dev y = p, p + 1 = 2^448 - 2^224, and 2^448 - 1 (bytes 0 to 55 all 0xff), each with the
    /// sign bit clear and set.
    function yNotBelowPKeys() internal pure returns (bytes[] memory keys) {
        keys = new bytes[](6);
        for (uint256 s = 0; s < 2; s++) {
            bytes1 lastByte = s == 0 ? bytes1(0x00) : bytes1(0x80);
            keys[3 * s] = ed448KeyWithY(HALF - 1, HALF, lastByte);
            keys[3 * s + 1] = ed448KeyWithY(HALF, 0, lastByte);
            keys[3 * s + 2] = ed448KeyWithY(HALF, HALF, lastByte);
        }
    }

    /// @dev y = 0, 1 and p - 1, each with the sign bit clear and set: the four points of small
    /// order, and the non-canonical encodings of y = 1 and y = p - 1 (where x = 0).
    function smallOrderKeys() internal pure returns (bytes[] memory keys) {
        keys = new bytes[](6);
        for (uint256 s = 0; s < 2; s++) {
            bytes1 lastByte = s == 0 ? bytes1(0x00) : bytes1(0x80);
            keys[3 * s] = ed448KeyWithY(0, 0, lastByte);
            keys[3 * s + 1] = ed448KeyWithY(0, 1, lastByte);
            keys[3 * s + 2] = ed448KeyWithY(HALF - 1, HALF - 1, lastByte);
        }
    }

    /// @dev `good` with a byte 56 that has some of bits 0 to 6 set: each bit alone, all of them,
    /// and with the sign bit.
    function lowBitsSetKeys(bytes memory good) internal pure returns (bytes[] memory keys) {
        uint8[11] memory lastBytes =
            [uint8(0x01), 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x7f, 0x81, 0xc0, 0xff];
        keys = new bytes[](lastBytes.length);
        for (uint256 i = 0; i < lastBytes.length; i++) {
            keys[i] = withLastByte(good, bytes1(lastBytes[i]));
        }
    }

    /// @dev Keys of 0, 56, 58 and 114 bytes that start with the bytes of `good`, a valid key.
    function wrongLengthKeys(bytes memory good) internal pure returns (bytes[] memory keys) {
        uint256[4] memory lengths =
            [uint256(0), ED448_KEY_LENGTH - 1, ED448_KEY_LENGTH + 1, 2 * ED448_KEY_LENGTH];
        keys = new bytes[](lengths.length);
        for (uint256 i = 0; i < lengths.length; i++) {
            keys[i] = resized(good, lengths[i]);
        }
    }

    /// @dev One key for each kind of bad encoding: too short, a low bit of byte 56 set, y = p, and
    /// y = 1 (the identity).
    function badEd448Keys(bytes memory good) internal pure returns (bytes[] memory keys) {
        keys = new bytes[](4);
        keys[0] = resized(good, ED448_KEY_LENGTH - 1);
        keys[1] = withLastByte(good, 0x01);
        keys[2] = ed448KeyWithY(HALF - 1, HALF, 0x00);
        keys[3] = ed448KeyWithY(0, 1, 0x00);
    }

    function wrongSigLengths() internal pure returns (uint256[] memory lengths) {
        lengths = new uint256[](3);
        lengths[0] = 0;
        lengths[1] = ED448_SIG_LENGTH - 1;
        lengths[2] = ED448_SIG_LENGTH + 1;
    }

    function withLastByte(bytes memory key, bytes1 lastByte)
        internal
        pure
        returns (bytes memory out)
    {
        out = bytes.concat(key);
        out[ED448_KEY_LENGTH - 1] = lastByte;
    }

    /// @dev `length` bytes: the bytes of `key` as far as they reach, then zeros.
    function resized(bytes memory key, uint256 length) internal pure returns (bytes memory out) {
        out = new bytes(length);
        for (uint256 i = 0; i < length && i < key.length; i++) {
            out[i] = key[i];
        }
    }
}

// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

import { StakeTableV3 } from "./StakeTableV3.sol";
import { BN254 } from "bn254/BN254.sol";
import { EdOnBN254 } from "./libraries/EdOnBn254.sol";

// V4 makes no external calls. The linter counts the `whenNotPaused` modifier as one.
// forge-lint: disable-start(reentrancy-events)

/// @title StakeTableV4 - Adds the post-quantum consensus keys: SLH-DSA and Ed448.
///
/// @notice V4 adds:
/// 1. `registerValidatorV4`, which registers a validator without a BLS key. It takes an SLH-DSA
///    key, an Ed448 key and their proofs of possession instead, and emits `ValidatorRegisteredV4`.
/// 2. `updateSlhDsaKey`, which sets or replaces the SLH-DSA key and the Ed448 key of an active
///    validator.
/// 3. `updateConsensusKeysV4`, which rotates the Schnorr key, the SLH-DSA key and the Ed448 key in
///    one call.
///
/// Every call sets the SLH-DSA key and the Ed448 key together: post-quantum epochs sign with both.
///
/// V4 deprecates `registerValidatorV3` and `updateConsensusKeysV2`, so BLS keys can no longer be
/// added or rotated. Until the switch to SLH-DSA, a validator registered through V4 is not in
/// consensus.
///
/// @dev The SLH-DSA key is a `bytes32`: every 128-bit SLH-DSA parameter set has a 32-byte public
/// key. The Ed448 key is 57 bytes, which the contract checks for a canonical encoding. The contract
/// checks only the length of the proofs. Nodes verify the proofs, because SLH-DSA verification
/// costs too much gas on L1 and Ed448 has no precompile. Both keys are unique, like the other keys,
/// and an old key is never freed. Without the proof, the contract cannot tell a
/// key's owner from someone who copied it, so a copier can block a key; its owner then uses a new
/// one.
contract StakeTableV4 is StakeTableV3 {
    // === Storage ===

    /// @notice SLH-DSA keys that have been used
    mapping(bytes32 slhDsaKey => bool used) public slhDsaKeys;

    /// @notice Ed448 keys that have been used, by their 57-byte encoding
    mapping(bytes ed448Key => bool used) public ed448Keys;

    // === Constants ===

    /// @notice Length of an SLH-DSA-SHA2-128f signature in bytes
    uint256 public constant SLH_DSA_SIG_LENGTH = 17_088;

    /// @notice Length of an Ed448 public key in bytes
    uint256 public constant ED448_KEY_LENGTH = 57;

    /// @notice Length of an Ed448 signature in bytes
    uint256 public constant ED448_SIG_LENGTH = 114;

    /// @dev 2^224 - 1. The Ed448 field prime p = 2^448 - 2^224 - 1 splits into the 224-bit halves
    /// MAX_224 - 1 (high) and MAX_224 (low).
    uint256 private constant MAX_224 = (1 << 224) - 1;

    // === Events ===

    /// @notice A validator is registered with an SLH-DSA key and an Ed448 key, and without a BLS
    /// key
    event ValidatorRegisteredV4(
        address indexed account,
        EdOnBN254.EdOnBN254Point schnorrVK,
        uint16 commission,
        bytes schnorrSig,
        string metadataUri,
        bytes32 x25519Key,
        string p2pAddr,
        bytes32 slhDsaVK,
        bytes slhDsaSig,
        bytes ed448VK,
        bytes ed448Sig
    );

    /// @notice A validator set or replaced its SLH-DSA key and its Ed448 key
    /// @param validator The address of the validator
    /// @param slhDsaVK The SLH-DSA public key
    /// @param slhDsaSig The SLH-DSA signature over the validator address (proof of possession)
    /// @param ed448VK The Ed448 public key
    /// @param ed448Sig The Ed448 signature over the validator address (proof of possession)
    event SlhDsaKeyUpdated(
        address indexed validator, bytes32 slhDsaVK, bytes slhDsaSig, bytes ed448VK, bytes ed448Sig
    );

    /// @notice A validator rotated its Schnorr key, its SLH-DSA key and its Ed448 key in one call
    /// @param account The address of the validator
    /// @param schnorrVK The new Schnorr verification key
    /// @param schnorrSig The Schnorr signature that authenticates the new key, checked by nodes
    /// @param slhDsaVK The new SLH-DSA public key
    /// @param slhDsaSig The SLH-DSA signature over the validator address, checked by nodes
    /// @param ed448VK The new Ed448 public key
    /// @param ed448Sig The Ed448 signature over the validator address, checked by nodes
    event ConsensusKeysUpdatedV4(
        address indexed account,
        EdOnBN254.EdOnBN254Point schnorrVK,
        bytes schnorrSig,
        bytes32 slhDsaVK,
        bytes slhDsaSig,
        bytes ed448VK,
        bytes ed448Sig
    );

    // === Errors ===

    /// The SLH-DSA signature does not have the expected length
    error InvalidSlhDsaSig();

    /// The SLH-DSA key has been used before
    error SlhDsaKeyAlreadyUsed();

    /// The Ed448 key is not a canonical encoding, or encodes a point of small order
    error InvalidEd448Key();

    /// The Ed448 signature does not have the expected length
    error InvalidEd448Sig();

    /// The Ed448 key has been used before
    error Ed448KeyAlreadyUsed();

    // === Constructor ===

    /// @notice Constructor
    /// @dev Disables initializers to prevent implementation contract from being initialized
    constructor() {
        _disableInitializers();
    }

    // === Initializer ===

    /// @notice Reinitialize the contract for V4
    function initializeV4() public virtual onlyOwner reinitializer(4) { }

    // === Version ===

    /// @notice Get the version of the contract
    function getVersion()
        public
        pure
        virtual
        override
        returns (uint8 majorVersion, uint8 minorVersion, uint8 patchVersion)
    {
        return (4, 0, 0);
    }

    // === Registration ===

    /// @notice Register a validator without a BLS key
    ///
    /// @param schnorrVK The Schnorr verification key
    /// @param schnorrSig The Schnorr signature that authenticates the Schnorr VK
    /// @param commission in % with 2 decimals, from 0.00% (value 0) to 100% (value 10_000)
    /// @param metadataUri The metadata URI for the validator
    /// @param x25519Key The x25519 encryption key (raw little-endian bytes, canonical encoding)
    /// @param p2pAddr The p2p address (host:port) for the validator
    /// @param slhDsaVK The SLH-DSA public key
    /// @param slhDsaSig The SLH-DSA signature over the validator address, checked by nodes
    /// @param ed448VK The Ed448 public key, 57 bytes
    /// @param ed448Sig The Ed448 signature over the validator address, checked by nodes
    function registerValidatorV4(
        EdOnBN254.EdOnBN254Point memory schnorrVK,
        bytes memory schnorrSig,
        uint16 commission,
        string memory metadataUri,
        bytes32 x25519Key,
        string memory p2pAddr,
        bytes32 slhDsaVK,
        bytes memory slhDsaSig,
        bytes memory ed448VK,
        bytes memory ed448Sig
    ) external virtual whenNotPaused {
        address validator = msg.sender;

        ensureValidatorNotRegistered(validator);
        ensureNonZeroSchnorrKey(schnorrVK);
        ensureNewSchnorrKey(schnorrVK);
        require(schnorrSig.length == 64, InvalidSchnorrSig());
        require(commission <= MAX_COMMISSION_BPS, InvalidCommission());
        validateMetadataUri(metadataUri);

        ensureCanonicalX25519Key(x25519Key);
        require(!x25519Keys[x25519Key], X25519KeyAlreadyUsed());
        validateP2pAddr(p2pAddr);
        usePqKeys(slhDsaVK, slhDsaSig, ed448VK, ed448Sig);

        schnorrKeys[_hashSchnorrKey(schnorrVK)] = true;
        validators[validator] = Validator({ status: ValidatorStatus.Active, delegatedAmount: 0 });
        commissionTracking[validator] =
            CommissionTracking({ commission: commission, lastIncreaseTime: 0 });
        x25519Keys[x25519Key] = true;

        emit ValidatorRegisteredV4(
            validator,
            schnorrVK,
            commission,
            schnorrSig,
            metadataUri,
            x25519Key,
            p2pAddr,
            slhDsaVK,
            slhDsaSig,
            ed448VK,
            ed448Sig
        );
    }

    // === Key updates ===

    /// @notice Set or replace the SLH-DSA key and the Ed448 key of an active validator
    /// @param slhDsaVK The SLH-DSA public key
    /// @param slhDsaSig The SLH-DSA signature over the validator address, checked by nodes
    /// @param ed448VK The Ed448 public key, 57 bytes
    /// @param ed448Sig The Ed448 signature over the validator address, checked by nodes
    function updateSlhDsaKey(
        bytes32 slhDsaVK,
        bytes memory slhDsaSig,
        bytes memory ed448VK,
        bytes memory ed448Sig
    ) external virtual whenNotPaused {
        ensureValidatorActive(msg.sender);
        usePqKeys(slhDsaVK, slhDsaSig, ed448VK, ed448Sig);

        emit SlhDsaKeyUpdated(msg.sender, slhDsaVK, slhDsaSig, ed448VK, ed448Sig);
    }

    /// @notice Rotate the Schnorr key, the SLH-DSA key and the Ed448 key of an active validator in
    /// one call
    /// @param schnorrVK The new Schnorr verification key
    /// @param schnorrSig The Schnorr signature that authenticates the new key, checked by nodes
    /// @param slhDsaVK The new SLH-DSA public key
    /// @param slhDsaSig The SLH-DSA signature over the validator address, checked by nodes
    /// @param ed448VK The new Ed448 public key, 57 bytes
    /// @param ed448Sig The Ed448 signature over the validator address, checked by nodes
    function updateConsensusKeysV4(
        EdOnBN254.EdOnBN254Point memory schnorrVK,
        bytes memory schnorrSig,
        bytes32 slhDsaVK,
        bytes memory slhDsaSig,
        bytes memory ed448VK,
        bytes memory ed448Sig
    ) external virtual whenNotPaused {
        ensureValidatorActive(msg.sender);
        ensureNonZeroSchnorrKey(schnorrVK);
        ensureNewSchnorrKey(schnorrVK);
        require(schnorrSig.length == 64, InvalidSchnorrSig());
        usePqKeys(slhDsaVK, slhDsaSig, ed448VK, ed448Sig);

        schnorrKeys[_hashSchnorrKey(schnorrVK)] = true;

        emit ConsensusKeysUpdatedV4(
            msg.sender, schnorrVK, schnorrSig, slhDsaVK, slhDsaSig, ed448VK, ed448Sig
        );
    }

    // === Deprecated ===

    /// @notice Deprecate registerValidatorV3
    /// @dev Users must call registerValidatorV4 instead
    function registerValidatorV3(
        BN254.G2Point memory,
        EdOnBN254.EdOnBN254Point memory,
        BN254.G1Point memory,
        bytes memory,
        uint16,
        string memory,
        bytes32,
        string memory
    ) external pure override {
        revert DeprecatedFunction();
    }

    /// @notice Deprecate updateConsensusKeysV2
    /// @dev Users must call updateConsensusKeysV4 instead
    function updateConsensusKeysV2(
        BN254.G2Point memory,
        EdOnBN254.EdOnBN254Point memory,
        BN254.G1Point memory,
        bytes memory
    ) public pure override {
        revert DeprecatedFunction();
    }

    // === Internal ===

    /// @dev `ensureNewKeys` checks the BLS key too, which V4 registration does not take.
    function ensureNewSchnorrKey(EdOnBN254.EdOnBN254Point memory schnorrVK) internal view {
        if (schnorrKeys[_hashSchnorrKey(schnorrVK)]) {
            revert SchnorrKeyAlreadyUsed();
        }
    }

    /// @dev Check the two post-quantum keys of a call and mark them used. Every V4 call that sets
    /// one sets both, so no call can rotate one without the other. Marking before the caller's
    /// later checks is safe: V4 makes no external calls, and a revert undoes the marks.
    function usePqKeys(
        bytes32 slhDsaVK,
        bytes memory slhDsaSig,
        bytes memory ed448VK,
        bytes memory ed448Sig
    ) internal {
        require(slhDsaSig.length == SLH_DSA_SIG_LENGTH, InvalidSlhDsaSig());
        require(!slhDsaKeys[slhDsaVK], SlhDsaKeyAlreadyUsed());
        ensureCanonicalEd448Key(ed448VK);
        require(ed448Sig.length == ED448_SIG_LENGTH, InvalidEd448Sig());
        require(!ed448Keys[ed448VK], Ed448KeyAlreadyUsed());

        slhDsaKeys[slhDsaVK] = true;
        ed448Keys[ed448VK] = true;
    }

    /// @notice Ensure the Ed448 key is a canonical RFC 8032 encoding, and not one of the four
    /// points of small order, which nodes refuse.
    /// @param ed448VK The Ed448 public key: y in bytes 0 to 55, little-endian, and the sign of x in
    /// the top bit of byte 56, whose other bits are zero
    /// @dev Canonical bytes make byte uniqueness equal key uniqueness, as for the x25519 key. The
    /// small-order points have y = 0, 1 or p - 1; the sign bit with y = 1 or p - 1, where x = 0, is
    /// not canonical either. Whether y is on the curve needs a square root modulo p: nodes check
    /// that with the proof.
    function ensureCanonicalEd448Key(bytes memory ed448VK) internal pure {
        require(ed448VK.length == ED448_KEY_LENGTH, InvalidEd448Key());
        require(uint8(ed448VK[56]) & 0x7f == 0, InvalidEd448Key());

        uint256 low = littleEndianUint(ed448VK, 0, 28);
        uint256 high = littleEndianUint(ed448VK, 28, 28);
        // y < p, with p = (MAX_224 - 1) * 2^224 + MAX_224
        bool belowP = high < MAX_224 - 1 || (high == MAX_224 - 1 && low < MAX_224);
        // y = 0 or 1, or y = p - 1 = (MAX_224 - 1) * 2^224 + MAX_224 - 1
        bool smallOrder = (high == 0 && low <= 1) || (high == MAX_224 - 1 && low == MAX_224 - 1);
        require(belowP && !smallOrder, InvalidEd448Key());
    }

    /// @dev The little-endian integer of `length` bytes of `b` from `start`, at most 32 bytes.
    function littleEndianUint(bytes memory b, uint256 start, uint256 length)
        private
        pure
        returns (uint256 v)
    {
        for (uint256 i = start + length; i > start; i--) {
            v = (v << 8) | uint8(b[i - 1]);
        }
    }
}

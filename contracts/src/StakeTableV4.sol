// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

import { StakeTableV3 } from "./StakeTableV3.sol";
import { BN254 } from "bn254/BN254.sol";
import { EdOnBN254 } from "./libraries/EdOnBn254.sol";

// V4 makes no external calls. The linter counts the `whenNotPaused` modifier as one.
// forge-lint: disable-start(reentrancy-events)

/// @title StakeTableV4 - Adds the SLH-DSA (post-quantum) consensus key.
///
/// @notice V4 adds:
/// 1. `registerValidatorV4`, which registers a validator without a BLS key. It takes an SLH-DSA
///    key and its proof of possession instead, and emits `ValidatorRegisteredV4`.
/// 2. `updateSlhDsaKey`, which sets or replaces the SLH-DSA key of an active validator.
/// 3. `updateConsensusKeysV4`, which rotates the Schnorr key and the SLH-DSA key in one call.
///
/// V4 deprecates `registerValidatorV3` and `updateConsensusKeysV2`, so BLS keys can no longer be
/// added or rotated. Until the switch to SLH-DSA, a validator registered through V4 is not in
/// consensus.
///
/// @dev The key is a `bytes32`: every 128-bit SLH-DSA parameter set has a 32-byte public key.
/// The contract checks only the length of the proof. Nodes verify the proof, because SLH-DSA
/// verification costs too much gas on L1. SLH-DSA keys are unique, like
/// the other keys, and an old key is never freed. Without the proof, the contract cannot tell a
/// key's owner from someone who copied it, so a copier can block a key; its owner then uses a new
/// one.
contract StakeTableV4 is StakeTableV3 {
    // === Storage ===

    /// @notice SLH-DSA keys that have been used
    mapping(bytes32 slhDsaKey => bool used) public slhDsaKeys;

    // === Constants ===

    /// @notice Length of an SLH-DSA-SHA2-128f signature in bytes
    uint256 public constant SLH_DSA_SIG_LENGTH = 17_088;

    // === Events ===

    /// @notice A validator is registered with an SLH-DSA key and without a BLS key
    event ValidatorRegisteredV4(
        address indexed account,
        EdOnBN254.EdOnBN254Point schnorrVK,
        uint16 commission,
        bytes schnorrSig,
        string metadataUri,
        bytes32 x25519Key,
        string p2pAddr,
        bytes32 slhDsaVK,
        bytes slhDsaSig
    );

    /// @notice A validator set or replaced its SLH-DSA key
    /// @param validator The address of the validator
    /// @param slhDsaVK The SLH-DSA public key
    /// @param slhDsaSig The SLH-DSA signature over the validator address (proof of possession)
    event SlhDsaKeyUpdated(address indexed validator, bytes32 slhDsaVK, bytes slhDsaSig);

    /// @notice A validator rotated its Schnorr key and its SLH-DSA key in one call
    /// @param account The address of the validator
    /// @param schnorrVK The new Schnorr verification key
    /// @param schnorrSig The Schnorr signature that authenticates the new key, checked by nodes
    /// @param slhDsaVK The new SLH-DSA public key
    /// @param slhDsaSig The SLH-DSA signature over the validator address, checked by nodes
    event ConsensusKeysUpdatedV4(
        address indexed account,
        EdOnBN254.EdOnBN254Point schnorrVK,
        bytes schnorrSig,
        bytes32 slhDsaVK,
        bytes slhDsaSig
    );

    // === Errors ===

    /// The SLH-DSA signature does not have the expected length
    error InvalidSlhDsaSig();

    /// The SLH-DSA key has been used before
    error SlhDsaKeyAlreadyUsed();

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
    function registerValidatorV4(
        EdOnBN254.EdOnBN254Point memory schnorrVK,
        bytes memory schnorrSig,
        uint16 commission,
        string memory metadataUri,
        bytes32 x25519Key,
        string memory p2pAddr,
        bytes32 slhDsaVK,
        bytes memory slhDsaSig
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
        require(slhDsaSig.length == SLH_DSA_SIG_LENGTH, InvalidSlhDsaSig());
        require(!slhDsaKeys[slhDsaVK], SlhDsaKeyAlreadyUsed());

        schnorrKeys[_hashSchnorrKey(schnorrVK)] = true;
        validators[validator] = Validator({ status: ValidatorStatus.Active, delegatedAmount: 0 });
        commissionTracking[validator] =
            CommissionTracking({ commission: commission, lastIncreaseTime: 0 });
        x25519Keys[x25519Key] = true;
        slhDsaKeys[slhDsaVK] = true;

        emit ValidatorRegisteredV4(
            validator,
            schnorrVK,
            commission,
            schnorrSig,
            metadataUri,
            x25519Key,
            p2pAddr,
            slhDsaVK,
            slhDsaSig
        );
    }

    // === Key updates ===

    /// @notice Set or replace the SLH-DSA key of an active validator
    /// @param slhDsaVK The SLH-DSA public key
    /// @param slhDsaSig The SLH-DSA signature over the validator address, checked by nodes
    function updateSlhDsaKey(bytes32 slhDsaVK, bytes memory slhDsaSig)
        external
        virtual
        whenNotPaused
    {
        ensureValidatorActive(msg.sender);
        require(slhDsaSig.length == SLH_DSA_SIG_LENGTH, InvalidSlhDsaSig());
        require(!slhDsaKeys[slhDsaVK], SlhDsaKeyAlreadyUsed());

        slhDsaKeys[slhDsaVK] = true;

        emit SlhDsaKeyUpdated(msg.sender, slhDsaVK, slhDsaSig);
    }

    /// @notice Rotate the Schnorr key and the SLH-DSA key of an active validator in one call
    /// @param schnorrVK The new Schnorr verification key
    /// @param schnorrSig The Schnorr signature that authenticates the new key, checked by nodes
    /// @param slhDsaVK The new SLH-DSA public key
    /// @param slhDsaSig The SLH-DSA signature over the validator address, checked by nodes
    function updateConsensusKeysV4(
        EdOnBN254.EdOnBN254Point memory schnorrVK,
        bytes memory schnorrSig,
        bytes32 slhDsaVK,
        bytes memory slhDsaSig
    ) external virtual whenNotPaused {
        ensureValidatorActive(msg.sender);
        ensureNonZeroSchnorrKey(schnorrVK);
        ensureNewSchnorrKey(schnorrVK);
        require(schnorrSig.length == 64, InvalidSchnorrSig());
        require(slhDsaSig.length == SLH_DSA_SIG_LENGTH, InvalidSlhDsaSig());
        require(!slhDsaKeys[slhDsaVK], SlhDsaKeyAlreadyUsed());

        schnorrKeys[_hashSchnorrKey(schnorrVK)] = true;
        slhDsaKeys[slhDsaVK] = true;

        emit ConsensusKeysUpdatedV4(msg.sender, schnorrVK, schnorrSig, slhDsaVK, slhDsaSig);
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
}

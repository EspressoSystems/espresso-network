// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

import { StakeTableV3 } from "./StakeTableV3.sol";
import { EdOnBN254 } from "./libraries/EdOnBn254.sol";

// V4 makes no external calls. The linter counts the `whenNotPaused` modifier as one.
// forge-lint: disable-start(reentrancy-events)

/// @title StakeTableV4 - Adds the SLH-DSA (post-quantum) consensus key.
///
/// @notice V4 adds:
/// 1. `registerValidatorV4`, which registers a validator without a BLS key. It takes an SLH-DSA
///    key and its proof of possession instead, and emits `ValidatorRegisteredV4`.
/// 2. `updateSlhDsaKey`, which sets or replaces the SLH-DSA key of an active validator.
/// 3. `updateStateKey`, which rotates the Schnorr key alone.
/// 4. `updateConsensusKeysV4`, which rotates the Schnorr key and the SLH-DSA key in one call.
///
/// @dev The contract checks only the lengths of the SLH-DSA key and its proof. Nodes verify the
/// proof, because SLH-DSA verification costs too much gas on L1. SLH-DSA keys are unique, like
/// the other keys, and an old key is never freed. Without the proof, the contract cannot tell a
/// key's owner from someone who copied it, so a copier can block a key; its owner then uses a new
/// one. `registerValidatorV3` stays open, so validators can still join while the network signs
/// with BLS.
contract StakeTableV4 is StakeTableV3 {
    // === Storage ===

    /// @notice SLH-DSA keys that have been used, by keccak256 hash of the key bytes
    mapping(bytes32 slhDsaKeyHash => bool used) public slhDsaKeys;

    // === Constants ===

    /// @notice Length of an SLH-DSA-SHA2-128s public key in bytes
    uint256 public constant SLH_DSA_KEY_LENGTH = 32;

    /// @notice Length of an SLH-DSA-SHA2-128s signature in bytes
    uint256 public constant SLH_DSA_SIG_LENGTH = 7856;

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
        bytes slhDsaVK,
        bytes slhDsaSig
    );

    /// @notice A validator set or replaced its SLH-DSA key
    /// @param validator The address of the validator
    /// @param slhDsaVK The SLH-DSA public key
    /// @param slhDsaSig The SLH-DSA signature over the validator address (proof of possession)
    event SlhDsaKeyUpdated(address indexed validator, bytes slhDsaVK, bytes slhDsaSig);

    /// @notice A validator rotated its Schnorr key alone
    /// @param validator The address of the validator
    /// @param schnorrVK The new Schnorr verification key
    /// @param schnorrSig The Schnorr signature that authenticates the new key, checked by nodes
    event StateKeyUpdated(
        address indexed validator, EdOnBN254.EdOnBN254Point schnorrVK, bytes schnorrSig
    );

    // === Errors ===

    /// The SLH-DSA key does not have the expected length
    error InvalidSlhDsaKey();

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
        bytes memory slhDsaVK,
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
        ensureSlhDsaLengths(slhDsaVK, slhDsaSig);
        ensureNewSlhDsaKey(slhDsaVK);

        schnorrKeys[_hashSchnorrKey(schnorrVK)] = true;
        validators[validator] = Validator({ status: ValidatorStatus.Active, delegatedAmount: 0 });
        commissionTracking[validator] =
            CommissionTracking({ commission: commission, lastIncreaseTime: 0 });
        x25519Keys[x25519Key] = true;
        slhDsaKeys[keccak256(slhDsaVK)] = true;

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
    function updateSlhDsaKey(bytes memory slhDsaVK, bytes memory slhDsaSig)
        external
        virtual
        whenNotPaused
    {
        ensureValidatorActive(msg.sender);
        ensureSlhDsaLengths(slhDsaVK, slhDsaSig);
        ensureNewSlhDsaKey(slhDsaVK);

        slhDsaKeys[keccak256(slhDsaVK)] = true;

        emit SlhDsaKeyUpdated(msg.sender, slhDsaVK, slhDsaSig);
    }

    /// @notice Rotate the Schnorr key of an active validator alone. The key must be new.
    /// @param schnorrVK The new Schnorr verification key
    /// @param schnorrSig The Schnorr signature that authenticates the new key, checked by nodes
    function updateStateKey(EdOnBN254.EdOnBN254Point memory schnorrVK, bytes memory schnorrSig)
        external
        virtual
        whenNotPaused
    {
        ensureValidatorActive(msg.sender);
        ensureNonZeroSchnorrKey(schnorrVK);
        ensureNewSchnorrKey(schnorrVK);
        require(schnorrSig.length == 64, InvalidSchnorrSig());

        schnorrKeys[_hashSchnorrKey(schnorrVK)] = true;

        emit StateKeyUpdated(msg.sender, schnorrVK, schnorrSig);
    }

    /// @notice Rotate the Schnorr key and the SLH-DSA key of an active validator in one call
    /// @param schnorrVK The new Schnorr verification key
    /// @param schnorrSig The Schnorr signature that authenticates the new key, checked by nodes
    /// @param slhDsaVK The new SLH-DSA public key
    /// @param slhDsaSig The SLH-DSA signature over the validator address, checked by nodes
    function updateConsensusKeysV4(
        EdOnBN254.EdOnBN254Point memory schnorrVK,
        bytes memory schnorrSig,
        bytes memory slhDsaVK,
        bytes memory slhDsaSig
    ) external virtual whenNotPaused {
        ensureValidatorActive(msg.sender);
        ensureNonZeroSchnorrKey(schnorrVK);
        ensureNewSchnorrKey(schnorrVK);
        require(schnorrSig.length == 64, InvalidSchnorrSig());
        ensureSlhDsaLengths(slhDsaVK, slhDsaSig);
        ensureNewSlhDsaKey(slhDsaVK);

        schnorrKeys[_hashSchnorrKey(schnorrVK)] = true;
        slhDsaKeys[keccak256(slhDsaVK)] = true;

        emit StateKeyUpdated(msg.sender, schnorrVK, schnorrSig);
        emit SlhDsaKeyUpdated(msg.sender, slhDsaVK, slhDsaSig);
    }

    // === Internal ===

    /// @dev `ensureNewKeys` checks the BLS key too, which V4 registration does not take.
    function ensureNewSchnorrKey(EdOnBN254.EdOnBN254Point memory schnorrVK) internal view {
        if (schnorrKeys[_hashSchnorrKey(schnorrVK)]) {
            revert SchnorrKeyAlreadyUsed();
        }
    }

    function ensureNewSlhDsaKey(bytes memory slhDsaVK) internal view {
        if (slhDsaKeys[keccak256(slhDsaVK)]) {
            revert SlhDsaKeyAlreadyUsed();
        }
    }

    function ensureSlhDsaLengths(bytes memory slhDsaVK, bytes memory slhDsaSig) internal pure {
        if (slhDsaVK.length != SLH_DSA_KEY_LENGTH) {
            revert InvalidSlhDsaKey();
        }
        if (slhDsaSig.length != SLH_DSA_SIG_LENGTH) {
            revert InvalidSlhDsaSig();
        }
    }
}

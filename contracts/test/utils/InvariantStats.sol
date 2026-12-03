// SPDX-License-Identifier: UNLICENSED
/* solhint-disable func-name-mixedcase, no-console */
pragma solidity ^0.8.0;

import { console } from "forge-std/console.sol";
import { StakeTableV2PropTestBase } from "../StakeTableV2PropTestBase.sol";

// Contract containing helper functions for displaying stats
contract InvariantStats {
    StakeTableV2PropTestBase internal handler;

    constructor(StakeTableV2PropTestBase _handler) {
        handler = _handler;
    }

    function _formatNumber(uint256 num, uint256 width) internal pure returns (string memory) {
        string memory numStr = _uintToString(num);
        bytes memory numBytes = bytes(numStr);

        if (numBytes.length >= width) {
            return numStr;
        }

        bytes memory result = new bytes(width);
        uint256 padding = width - numBytes.length;

        // Add leading spaces for right alignment
        for (uint256 i = 0; i < padding; i++) {
            result[i] = " ";
        }

        // Copy number string
        for (uint256 i = 0; i < numBytes.length; i++) {
            result[padding + i] = numBytes[i];
        }

        return string(result);
    }

    function _uintToString(uint256 value) internal pure returns (string memory) {
        if (value == 0) {
            return "0";
        }

        uint256 temp = value;
        uint256 digits;
        while (temp != 0) {
            digits++;
            temp /= 10;
        }

        bytes memory buffer = new bytes(digits);
        while (value != 0) {
            digits -= 1;
            buffer[digits] = bytes1(uint8(48 + uint256(value % 10)));
            value /= 10;
        }

        return string(buffer);
    }

    function _logStat(string memory name, StakeTableV2PropTestBase.FuncStats memory stat)
        internal
        pure
    {
        console.log(
            string.concat(
                _formatString(name, 29),
                _formatNumber(stat.ok, 9),
                " ",
                _formatNumber(stat.reverts, 7)
            )
        );
    }

    function _formatString(string memory str, uint256 width) internal pure returns (string memory) {
        bytes memory strBytes = bytes(str);

        if (strBytes.length >= width) {
            return str;
        }

        bytes memory result = new bytes(width);

        // Copy string
        for (uint256 i = 0; i < strBytes.length; i++) {
            result[i] = strBytes[i];
        }

        // Pad with spaces
        for (uint256 i = strBytes.length; i < width; i++) {
            result[i] = " ";
        }

        return string(result);
    }

    function logFunctionStats() public view {
        console.log("function                     successes  reverts");
        console.log("-----------------------------------------------");

        // Get call stats via getter function
        StakeTableV2PropTestBase.CallStats memory callStats = handler.getCallStats();

        _logStat("advanceTime", callStats.ok.advanceTime);
        _logStat("claimValidatorExitOk", callStats.ok.claimValidatorExit);
        _logStat("claimWithdrawalOk", callStats.ok.claimWithdrawal);
        _logStat("createActor", callStats.ok.createActor);
        _logStat("createValidator", callStats.ok.createValidator);
        _logStat("delegateOk", callStats.ok.delegate);
        _logStat("deregisterValidatorOk", callStats.ok.deregisterValidator);
        _logStat("registerValidatorV4Ok", callStats.ok.registerValidatorV4);
        _logStat("undelegateOk", callStats.ok.undelegate);
        _logStat("updateConsensusKeysV4Ok", callStats.ok.updateConsensusKeysV4);
        _logStat("updateSlhDsaKeyOk", callStats.ok.updateSlhDsaKey);
        _logStat("updateStateKeyOk", callStats.ok.updateStateKey);
        _logStat("updateX25519KeyOk", callStats.ok.updateX25519Key);

        console.log("-----------------------------------------------");

        _logStat("claimValidatorExitAny", callStats.any.claimValidatorExit);
        _logStat("delegateAny", callStats.any.delegate);
        _logStat("deregisterValidatorAny", callStats.any.deregisterValidator);
        _logStat("registerValidatorAny", callStats.any.registerValidator);
        _logStat("registerValidatorV4Any", callStats.any.registerValidatorV4);
        _logStat("undelegateAny", callStats.any.undelegate);
        _logStat("updateConsensusKeysV4Any", callStats.any.updateConsensusKeysV4);
        _logStat("updateSlhDsaKeyAny", callStats.any.updateSlhDsaKey);
        _logStat("updateStateKeyAny", callStats.any.updateStateKey);
        _logStat("updateX25519KeyAny", callStats.any.updateX25519Key);

        console.log("-----------------------------------------------");
        console.log(
            string.concat(
                "total                        ",
                _formatNumber(handler.getTotalSuccesses(), 9),
                " ",
                _formatNumber(handler.getTotalReverts(), 7)
            )
        );
    }

    function logCurrentState() public view {
        StakeTableV2PropTestBase.TestState memory state = handler.getTestState();
        console.log("Num actors:", handler.getNumActors());
        console.log("Num all validators:", handler.getNumAllValidators());
        console.log("Num active validators:", handler.getNumActiveValidators());
        console.log("Num pending withdrawals:", handler.getNumPendingWithdrawals());
        console.log("Num validators with delegations:", handler.getNumValidatorsWithDelegations());
        console.log("Total validator-delegator pairs:", state.numActiveDelegations);
        console.log("Num exited validators:", handler.getNumExitedValidators());
        console.log("Total active delegation:", state.totalDelegated);
        console.log("Total pending withdrawal:", state.totalPendingWithdrawal);
        console.log("Tracked total supply:", state.trackedTotalSupply);
        console.log("Num accepted SLH-DSA keys:", handler.getNumAcceptedSlhDsaKeys());
    }
}

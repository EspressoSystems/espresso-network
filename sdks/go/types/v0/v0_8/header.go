package v0_8

import (
	common_types "github.com/EspressoSystems/espresso-network/sdks/go/types/common"
	v07 "github.com/EspressoSystems/espresso-network/sdks/go/types/v0/v0_7"
)

// Protocol 0.8 keeps the 0.7 header fields and commits to its own version.
type Header struct {
	v07.Header
}

func (h *Header) Version() common_types.Version {
	return common_types.Version{Major: 0, Minor: 8}
}

func (h *Header) Commit() common_types.Commitment {
	return common_types.NewRawCommitmentBuilder("BLOCK").
		Uint64Field("version_major", 0).
		Uint64Field("version_minor", 8).
		Field("fields", h.CommitFields()).
		Finalize()
}

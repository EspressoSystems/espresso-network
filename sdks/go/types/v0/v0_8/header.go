package v0_8

import (
	"encoding/json"
	"fmt"

	common_types "github.com/EspressoSystems/espresso-network/sdks/go/types/common"
	v07 "github.com/EspressoSystems/espresso-network/sdks/go/types/v0/v0_7"
)

// The 0.7 header plus `parent_leaf_commitment`.
type Header struct {
	v07.Header
	// Commitment of the leaf at the previous height, all-zero at genesis.
	ParentLeafCommitment *common_types.TaggedBase64 `json:"parent_leaf_commitment"`
}

func (h *Header) Version() common_types.Version {
	return common_types.Version{Major: 0, Minor: 8}
}

func (h *Header) GetParentLeafCommitment() *common_types.TaggedBase64 {
	return h.ParentLeafCommitment
}

func (h *Header) UnmarshalJSON(b []byte) error {
	type Dec struct {
		ParentLeafCommitment *common_types.TaggedBase64 `json:"parent_leaf_commitment"`
	}
	var dec Dec
	if err := json.Unmarshal(b, &dec); err != nil {
		return err
	}
	if dec.ParentLeafCommitment == nil {
		return fmt.Errorf("Field parent_leaf_commitment of type Header is required")
	}
	h.ParentLeafCommitment = dec.ParentLeafCommitment

	// The 0.7 header rejects fields it does not have, so it gets the others only.
	var fields map[string]json.RawMessage
	if err := json.Unmarshal(b, &fields); err != nil {
		return err
	}
	delete(fields, "parent_leaf_commitment")
	rest, err := json.Marshal(fields)
	if err != nil {
		return err
	}
	return h.Header.UnmarshalJSON(rest)
}

// The commitment to the header fields, which the versioned commitment wraps.
func (h *Header) CommitFields() common_types.Commitment {
	return h.FieldsCommitmentBuilder().
		FixedSizeField("parent_leaf_commitment", h.ParentLeafCommitment.Value()).
		Finalize()
}

func (h *Header) Commit() common_types.Commitment {
	return common_types.NewRawCommitmentBuilder("BLOCK").
		Uint64Field("version_major", 0).
		Uint64Field("version_minor", 8).
		Field("fields", h.CommitFields()).
		Finalize()
}

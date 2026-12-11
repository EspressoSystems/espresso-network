-- The scheme of the keys that name the validators of a stored stake table:
-- 'bls' or 'slh-dsa'. Tables stored before the column existed have NULL, and
-- they are BLS: no table selected below the signing version names a member by
-- an SLH-DSA key.
ALTER TABLE epoch_drb_and_root ADD COLUMN stake_scheme TEXT;

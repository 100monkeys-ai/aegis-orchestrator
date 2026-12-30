-- Who had the enrollment token issued that an edge daemon was enrolled with
-- (zaru ITEM-907): the caller the relay verified, and the door the request
-- came by. Not the name typed for the machine, which is display_name.
--
-- NULL is not known: a machine enrolled before this column, whose record of
-- issue cannot be tied to it with certainty. It is filled when the machine is
-- enrolled again.
--
-- Forward-only and lossless: two nullable columns.

ALTER TABLE edge_daemons ADD COLUMN IF NOT EXISTS enrolled_by   TEXT;
ALTER TABLE edge_daemons ADD COLUMN IF NOT EXISTS enrolled_door TEXT;

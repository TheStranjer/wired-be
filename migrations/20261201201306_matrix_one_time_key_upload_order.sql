-- Claim one-time keys oldest-uploaded first (WBE-1102, MSC4225).
--
-- `upload_seq` numbers the rows in the order they were inserted; a claim takes
-- the lowest one of the device and algorithm instead of the lowest key id.
-- Rows that exist already are numbered in no particular order.
ALTER TABLE matrix_one_time_keys
    ADD COLUMN upload_seq bigint GENERATED ALWAYS AS IDENTITY;

CREATE INDEX matrix_one_time_keys_claim_order
    ON matrix_one_time_keys (user_id, device_id, algorithm, upload_seq);

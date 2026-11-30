-- Matrix forgotten rooms (WBE-995).
--
-- `POST /rooms/{roomId}/forget` hides a room the user has left from their
-- sync and leave lists. The flag lives on the membership row; the state
-- delta clears it again whenever the row is rewritten by a new member event.

ALTER TABLE matrix_memberships
    ADD COLUMN forgotten boolean NOT NULL DEFAULT FALSE;

-- What a UIA session is about (WBE-1102).
--
-- Registration names the localpart it wants in the request that opens the
-- session. Remembering it lets a later request for the same localpart that
-- sends `auth` without the `session` be refused: once a session was issued,
-- the client has to use it. `NULL` for sessions that are not about a subject.
ALTER TABLE matrix_uia_sessions ADD COLUMN subject text;

CREATE INDEX matrix_uia_sessions_subject_idx
    ON matrix_uia_sessions (subject, expires_at) WHERE subject IS NOT NULL;

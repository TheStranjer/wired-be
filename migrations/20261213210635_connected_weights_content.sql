-- How much the Connected feed weighs a post's likeness to the reader's interests.
ALTER TABLE connected_weights ADD COLUMN content double precision NOT NULL DEFAULT 1.0;

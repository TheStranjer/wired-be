-- How much the Connected feed weighs a post's images' likeness to the reader's interests.
ALTER TABLE connected_weights ADD COLUMN visual double precision NOT NULL DEFAULT 1.0;

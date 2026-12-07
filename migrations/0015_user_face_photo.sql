-- Display picture captured after face enrollment.
-- This is not the face template used for matching.
ALTER TABLE users ADD COLUMN face_photo BYTEA;

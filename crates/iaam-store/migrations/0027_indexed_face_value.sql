-- Bitemporal storage of current indexed face value and face value type on issue_terms
-- for inflation-linked bonds (e.g. OFZ-IN).
ALTER TABLE issue_terms ADD COLUMN current_face_value TEXT;
ALTER TABLE issue_terms ADD COLUMN face_value_type TEXT;

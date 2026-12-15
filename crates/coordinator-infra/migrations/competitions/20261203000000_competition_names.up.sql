-- A competition's display name, shown in place of its city list. Older competitions have none.
ALTER TABLE competitions ADD COLUMN name TEXT;

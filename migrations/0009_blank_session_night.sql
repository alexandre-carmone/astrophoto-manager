-- A session whose date field was left empty in the UI came back as `night_of =
-- ''` rather than NULL: the edit form always sends the field, and an empty
-- string is not a missing value. The import then read that empty string as the
-- session's stated night, disagreed with every frame's real night, and held the
-- whole upload — starting with the very first file.
--
-- The write paths now store NULL for a blank date; this clears what they already
-- wrote. Only blanks are touched, so a date anyone actually typed survives.
UPDATE sessions SET night_of = NULL WHERE night_of IS NOT NULL AND trim(night_of) = '';

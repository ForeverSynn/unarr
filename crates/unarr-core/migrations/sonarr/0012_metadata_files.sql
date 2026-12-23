-- `MetadataFiles` of the original: what a metadata consumer wrote, a third
-- kind of extra ('metadata') with the consumer that wrote it, its
-- `MetadataType` and the hash of its text, by which one that would come out
-- the same is not written again.
ALTER TABLE extra_files ADD COLUMN consumer TEXT;
ALTER TABLE extra_files ADD COLUMN metadata_type INTEGER;
ALTER TABLE extra_files ADD COLUMN hash TEXT;

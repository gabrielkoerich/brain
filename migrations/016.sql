-- The byte offset of a chunk in its file, so a session hit reads the turns around it and not the
-- whole archive. NULL until the doc is chunked again
ALTER TABLE chunks ADD COLUMN byte_start INTEGER;

-- The notes distilled from a session are a range on source, which this index serves as a seek
CREATE INDEX docs_source ON docs (source);

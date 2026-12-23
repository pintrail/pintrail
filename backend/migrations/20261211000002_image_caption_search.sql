-- A caption can change while the current passages are waiting to be rebuilt.
-- Retrieval can compare this fingerprint with the caption on the live row.
ALTER TABLE search_documents ADD COLUMN caption_hash TEXT;

CREATE FUNCTION search_caption_hash(caption TEXT) RETURNS TEXT
LANGUAGE SQL IMMUTABLE STRICT
AS $$
    SELECT encode(sha256(convert_to(caption, 'UTF8')), 'hex')
$$;

CREATE FUNCTION enqueue_image_caption_search() RETURNS TRIGGER AS $$
DECLARE
    has_caption BOOLEAN := NEW.status = 'processed' AND COALESCE(btrim(NEW.caption), '') <> '';
    had_caption BOOLEAN := FALSE;
BEGIN
    IF TG_OP = 'UPDATE' THEN
        IF OLD.caption IS NOT DISTINCT FROM NEW.caption AND OLD.status = NEW.status THEN
            RETURN NULL;
        END IF;
        had_caption := OLD.status = 'processed' AND COALESCE(btrim(OLD.caption), '') <> '';
    END IF;
    IF has_caption OR had_caption THEN
        INSERT INTO search_index_jobs (artifact_id) VALUES (NEW.artifact_id);
    END IF;
    RETURN NULL;
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER attachments_enqueue_image_caption_search
    AFTER INSERT OR UPDATE OF caption, status ON attachments
    FOR EACH ROW WHEN (NEW.kind = 'image')
    EXECUTE FUNCTION enqueue_image_caption_search();

-- Existing captions enter the same queue used by future edits.
INSERT INTO search_index_jobs (artifact_id)
SELECT DISTINCT f.artifact_id
FROM attachments f JOIN artifacts a ON a.id = f.artifact_id
WHERE f.kind = 'image' AND f.status = 'processed' AND btrim(f.caption) <> ''
  AND a.deleted_at IS NULL;

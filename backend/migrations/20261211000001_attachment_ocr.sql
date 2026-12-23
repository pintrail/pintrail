ALTER TABLE search_documents
    ADD COLUMN is_ocr BOOLEAN NOT NULL DEFAULT FALSE,
    DROP CONSTRAINT search_documents_source_kind,
    ADD CONSTRAINT search_documents_source_kind
        CHECK (source_kind IN ('artifact', 'pdf', 'image_caption', 'text', 'image_ocr')),
    ADD CONSTRAINT search_documents_ocr_shape CHECK (
        (NOT is_ocr AND source_kind <> 'image_ocr')
        OR (is_ocr AND (
            (source_kind = 'pdf' AND page_number IS NOT NULL)
            OR (source_kind = 'image_ocr' AND page_number IS NULL)
        ))
    );

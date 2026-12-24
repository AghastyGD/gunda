ALTER TABLE downloads
    ADD COLUMN expected_resource_kind TEXT
        CHECK (
            expected_resource_kind IS NULL
            OR expected_resource_kind IN (
                'unknown',
                'file',
                'hls',
                'dash'
            )
        );

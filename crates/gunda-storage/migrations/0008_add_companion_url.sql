ALTER TABLE downloads
    ADD COLUMN companion_url TEXT
        CHECK (
            companion_url IS NULL
            OR (
                typeof(companion_url) = 'text'
                AND length(companion_url) BETWEEN 1 AND 16384
            )
        );

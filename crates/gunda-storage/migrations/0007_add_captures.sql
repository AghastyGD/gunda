CREATE TABLE captures (
    id INTEGER PRIMARY KEY NOT NULL
        CHECK (id >= 0),

    record TEXT NOT NULL
        CHECK (typeof(record) = 'text' AND length(record) BETWEEN 1 AND 262144),

    nonce BLOB
        CHECK (nonce IS NULL OR (typeof(nonce) = 'blob' AND length(nonce) = 12)),

    sealed BLOB
        CHECK (sealed IS NULL OR (typeof(sealed) = 'blob' AND length(sealed) BETWEEN 16 AND 65552)),

    CHECK ((nonce IS NULL) = (sealed IS NULL))
);

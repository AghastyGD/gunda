CREATE TABLE download_credentials (
    download_id INTEGER PRIMARY KEY NOT NULL
        CHECK (download_id > 0),

    nonce BLOB NOT NULL
        CHECK (typeof(nonce) = 'blob' AND length(nonce) = 12),

    sealed BLOB NOT NULL
        CHECK (typeof(sealed) = 'blob' AND length(sealed) BETWEEN 16 AND 65552),

    FOREIGN KEY (download_id)
        REFERENCES downloads (id)
        ON DELETE CASCADE
);

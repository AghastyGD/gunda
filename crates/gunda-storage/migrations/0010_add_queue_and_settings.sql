ALTER TABLE downloads
    ADD COLUMN queue_position INTEGER NOT NULL DEFAULT 0
        CHECK (typeof(queue_position) = 'integer');

UPDATE downloads SET queue_position = id;

CREATE INDEX downloads_queue_position ON downloads (queue_position, id);

CREATE TABLE settings (
    id INTEGER PRIMARY KEY NOT NULL
        CHECK (id = 1),

    max_concurrent_downloads INTEGER NOT NULL
        CHECK (typeof(max_concurrent_downloads) = 'integer'
            AND max_concurrent_downloads BETWEEN 1 AND 10)
);

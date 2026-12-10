ALTER TABLE stream_resume_tracks
    ADD COLUMN position_ms INTEGER NOT NULL DEFAULT 0
        CHECK (position_ms >= 0);

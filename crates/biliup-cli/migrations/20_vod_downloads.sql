CREATE TABLE IF NOT EXISTS vod_downloads (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    url TEXT NOT NULL,
    platform TEXT NOT NULL,
    title TEXT NOT NULL,
    uploader TEXT,
    cover_url TEXT,
    duration_secs REAL,
    page_index INTEGER,
    format_id TEXT NOT NULL,
    format_label TEXT NOT NULL,
    ext TEXT NOT NULL DEFAULT 'mp4',
    status TEXT NOT NULL,
    downloaded_bytes INTEGER NOT NULL DEFAULT 0,
    total_bytes INTEGER,
    output_path TEXT,
    error TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    completed_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_vod_downloads_created_at ON vod_downloads(created_at DESC, id DESC);

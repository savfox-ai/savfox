-- A failed initial insert has no session yet. A replay always starts at byte zero.
CREATE TABLE projection_replays (
    generation INTEGER PRIMARY KEY AUTOINCREMENT,
    rollout_path TEXT NOT NULL UNIQUE
);

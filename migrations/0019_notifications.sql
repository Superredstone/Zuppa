-- Notification targets. `kind` is validated in Rust (notify::KINDS) so a new kind needs no migration;
-- `config` is a JSON object of that kind's fields (url, token, ...).
CREATE TABLE notifications (
    id BIGSERIAL PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    kind TEXT NOT NULL,
    config TEXT NOT NULL DEFAULT '{}',
    events TEXT[] NOT NULL DEFAULT '{grabbed,imported,upgrade,attention}',
    enabled BOOLEAN NOT NULL DEFAULT true
);

-- AI / bot game support

-- Mark bot accounts (cannot log in; used as the opponent in AI games)
ALTER TABLE users ADD COLUMN IF NOT EXISTS is_bot BOOLEAN NOT NULL DEFAULT FALSE;

-- Game mode: 'pvp' (human vs human, default) or 'ai' (human vs bot)
ALTER TABLE games ADD COLUMN IF NOT EXISTS game_mode VARCHAR(10) NOT NULL DEFAULT 'pvp';
-- AI difficulty level for game_mode = 'ai' ('easy' | 'medium' | 'hard')
ALTER TABLE games ADD COLUMN IF NOT EXISTS ai_level VARCHAR(16);

-- Built-in AI opponent account. password_hash is not a valid argon2 hash, so
-- nobody can log in as this account.
INSERT INTO users (id, username, password_hash, display_name, rating, is_bot)
VALUES ('00000000-0000-0000-0000-0000000000a1', 'ai_bot', '!disabled', 'Pikafish AI', 1200, TRUE)
ON CONFLICT DO NOTHING;

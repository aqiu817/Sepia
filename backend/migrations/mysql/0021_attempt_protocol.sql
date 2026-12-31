-- The upstream protocol leg this attempt actually used (`openai`,
-- `openai-responses`, `anthropic`, `gemini`), so a successful request shows
-- which protocol served it after failover. NULL on rows recorded before this
-- column existed or when no protocol leg applies.
ALTER TABLE attempts ADD COLUMN protocol TEXT NULL;
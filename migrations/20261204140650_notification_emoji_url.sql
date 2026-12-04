-- WBE-1148: the image of a custom emoji reaction, answered as the
-- notification's `emoji_url` (Pleroma's `NotificationView.put_emoji/2`).
-- NULL for a unicode reaction and for every other type.
ALTER TABLE notifications ADD COLUMN emoji_url text;

-- Reaction notifications written before this column existed take the image
-- from the reaction behind them. A reactor holding both a local and a remote
-- `:x:` on one status may get either image.
UPDATE notifications n
   SET emoji_url = er.url
  FROM emoji_reactions er
 WHERE n.type = 'pleroma:emoji_reaction'
   AND er.user_id = n.from_account_id
   AND er.status_id = n.status_id
   AND er.emoji = n.emoji
   AND er.url IS NOT NULL
   AND n.emoji_url IS NULL;

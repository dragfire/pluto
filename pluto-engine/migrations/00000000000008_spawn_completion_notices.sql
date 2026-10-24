UPDATE subagents
   SET notice_id = 'notice_' || id
 WHERE mode = 'spawn' AND notice_id IS NULL;

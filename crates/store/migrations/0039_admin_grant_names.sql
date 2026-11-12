-- crates/store/migrations/0039_admin_grant_names.sql
--
-- forgejo #23: canonical admin resource names use underscores. The channel-token
-- mint grant was spelled `admin:channel-tokens`; rewrite stored grants to
-- `admin:channel_tokens` so existing roles keep authorising the mint route.
-- If a role already holds both spellings for a verb, drop the old row.
DELETE FROM role_permission o
 WHERE o.resource = 'admin:channel-tokens'
   AND EXISTS (SELECT 1 FROM role_permission n
                WHERE n.role_id = o.role_id AND n.verb = o.verb
                  AND n.resource = 'admin:channel_tokens');
UPDATE role_permission SET resource = 'admin:channel_tokens'
 WHERE resource = 'admin:channel-tokens';

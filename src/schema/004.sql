-- A linked PR replaces the reminder receipt. Preserve v3 issue dispatches
-- on their run before that can happen. A merged follow-up has no run of its
-- own, so use the last dispatched attempt in that session in that case.
-- The original admission time is unknown. Rank it before all new mentions.
UPDATE runs AS r
SET payload = json_set(r.payload, '$.issue_mention', json_object(
    'at', 0,
    'direct', json(CASE WHEN i.receipt GLOB 'delivery:*' THEN 'true' ELSE 'false' END)
))
FROM idle_receipts AS i
WHERE i.object = i.conversation AND i.object LIKE '%:issue:%'
  AND i.session_key = 'user:' || i.user_id || ':' || i.conversation
  AND (i.receipt GLOB 'delivery:*' OR i.receipt GLOB 'handoff:*')
  AND r.id = coalesce(
      (SELECT id FROM runs WHERE session_key = i.session_key AND job_id = i.cycle
       AND payload ->> 'prompt' IS NOT NULL ORDER BY id DESC LIMIT 1),
      (SELECT id FROM runs WHERE session_key = i.session_key
       AND payload ->> 'prompt' IS NOT NULL ORDER BY id DESC LIMIT 1)
  );

-- Keep status reads independent of the size of historical prompts.
CREATE INDEX runs_issue_mentions ON runs(
    payload ->> '$.issue_mention.at', session_key, payload ->> '$.issue_mention.direct'
) WHERE payload ->> 'prompt' IS NOT NULL AND payload ->> '$.issue_mention.at' IS NOT NULL;

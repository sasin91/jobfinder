-- Keep earlier matches in history when their title was a missing-post notice.
UPDATE matches
SET closed_at = unixepoch(), closed_why = 'says_closed'
WHERE closed_at IS NULL
  AND closed_why <> 'by_hand_open'
  AND replace(replace(lower(trim(job_title, ' .!')), 'Å', 'å'), 'Æ', 'æ') IN (
    'kunne ikke finde det pågældende job',
    'kunne ikke finde det pågældne job'
  );

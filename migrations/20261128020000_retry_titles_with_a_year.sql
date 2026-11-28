-- The resolver now retries a search without a year such as ` (2026)`, looking only for shows that
-- first aired in that year. Age the automatic lookups of such titles that found nothing, so they are
-- retried the next time a release for the title arrives (see `unresolved_titles`).
UPDATE title_match
SET checked_at = now() - INTERVAL '8 days'
WHERE tmdb_id IS NULL
  AND source = 'auto'
  AND title ~ ' \([0-9]{4}\)( S[0-9]+)?$';

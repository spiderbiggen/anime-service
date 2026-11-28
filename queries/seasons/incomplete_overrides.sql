SELECT DISTINCT tm.tmdb_id                                              AS "tmdb_id!",
                tm.season_number                                        AS "season_number!",
                s.seasons                                               AS "seasons?: sqlx::types::Json<Vec<crate::seasons::SeasonCount>>",
                COALESCE(s.fetched_at < now() - INTERVAL '1 day', TRUE) AS "show_is_old!",
                (se.tmdb_id IS NOT NULL)                                AS "season_is_cached!"
FROM title_match tm
         LEFT JOIN show s ON s.tmdb_id = tm.tmdb_id
         LEFT JOIN season se ON se.tmdb_id = tm.tmdb_id AND se.season_number = tm.season_number
WHERE tm.tmdb_id IS NOT NULL
  AND tm.season_number >= 0
  AND (s.seasons IS NULL OR se.tmdb_id IS NULL)

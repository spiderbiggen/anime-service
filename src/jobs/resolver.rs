//! Resolves releases to TMDB shows and seasons, so that downloads can carry a banner, a synopsis
//! and TMDB's season and episode numbers.
//!
//! Resolution is best-effort: it must never stop a release from being delivered, so every failure
//! is logged and the download is simply sent without a show.

use std::collections::BTreeSet;
use std::iter;
use std::time::Duration;

use futures::StreamExt;
use futures::stream;
use tmdb::TmdbClient;
use tmdb::search::{TvSearchParams, TvSearchResult};
use tokio::time::timeout;
use tracing::{debug, warn};

use crate::datasource::repository::seasons::{self, IncompleteOverride, SeasonData};
use crate::datasource::repository::shows;
use crate::models::{DownloadGroup, ShowSummary};
use crate::seasons::{
    CachedEpisode, CachedSeason, SeasonCount, release_range, split_season_suffix,
};
use crate::state::DBPool;

/// How long looking shows and seasons up may take. A notification waits that long at most, and so
/// does completing manual corrections after a poll.
const RESOLVE_BUDGET: Duration = Duration::from_secs(15);
/// How many TMDB lookups run at once.
const CONCURRENCY: usize = 4;
/// How many of a search's results are checked for the searched name.
const NAMESAKE_CANDIDATES: usize = 3;

#[derive(Debug, Clone)]
pub struct ShowResolver {
    tmdb: TmdbClient,
    pool: DBPool,
}

impl ShowResolver {
    #[must_use]
    pub fn new(tmdb: TmdbClient, pool: DBPool) -> Self {
        Self { tmdb, pool }
    }

    /// Looks up whatever is not cached yet about the shows and seasons of the groups (within
    /// [`RESOLVE_BUDGET`]), then attaches what is known to each group. Never fails: problems are
    /// logged.
    pub async fn attach(&self, groups: &mut [DownloadGroup]) {
        let titles: Vec<String> = groups
            .iter()
            .map(|group| group.title.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if titles.is_empty() {
            return;
        }

        if timeout(RESOLVE_BUDGET, self.resolve(&titles, groups))
            .await
            .is_err()
        {
            warn!("resolving shows took longer than {RESOLVE_BUDGET:?}, continuing without them");
        }

        match shows::summaries_for_titles(&self.pool, &titles).await {
            Ok(summaries) => {
                for group in groups.iter_mut() {
                    group.show = summaries.get(&group.title).cloned();
                }
            }
            Err(error) => warn!(%error, "failed to load shows for downloads"),
        }

        match seasons::data_for_titles(&self.pool, &titles).await {
            Ok(data) => {
                for group in groups {
                    group.tmdb = data.find(group);
                }
            }
            Err(error) => warn!(%error, "failed to load seasons for downloads"),
        }
    }

    /// Fetches the shows and seasons that manual corrections need and that are not cached (within
    /// [`RESOLVE_BUDGET`]). This does not wait for a new release, which may never come for a show
    /// that has finished. Never fails: problems are logged.
    pub async fn complete_overrides(&self) {
        match timeout(RESOLVE_BUDGET, self.try_complete_overrides()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => warn!(%error, "failed to complete manual corrections"),
            Err(_) => warn!("completing manual corrections took longer than {RESOLVE_BUDGET:?}"),
        }
    }

    async fn try_complete_overrides(&self) -> anyhow::Result<()> {
        let mut incomplete = seasons::incomplete_overrides(&self.pool).await?;

        let shows = override_shows_to_fetch(&incomplete);
        if !shows.is_empty() {
            self.refresh_shows(shows).await;
            incomplete = seasons::incomplete_overrides(&self.pool).await?;
        }

        self.refresh_seasons(override_seasons_to_fetch(&incomplete))
            .await;
        Ok(())
    }

    async fn resolve(&self, titles: &[String], groups: &[DownloadGroup]) {
        let refreshed = self
            .try_resolve_shows(titles)
            .await
            .inspect_err(|error| warn!(%error, "failed to resolve shows"))
            .unwrap_or_default();
        if let Err(error) = self.try_resolve_seasons(titles, groups, &refreshed).await {
            warn!(%error, "failed to resolve seasons");
        }
    }

    /// Matches new titles and refreshes missing or stale shows. Returns the shows it tried to
    /// refresh, whether or not that worked.
    async fn try_resolve_shows(&self, titles: &[String]) -> anyhow::Result<BTreeSet<u32>> {
        let unresolved = shows::unresolved_titles(&self.pool, titles).await?;
        stream::iter(unresolved)
            .for_each_concurrent(CONCURRENCY, |title| async move {
                if let Err(error) = self.match_title(&title).await {
                    warn!(%error, title, "failed to match a title to a show");
                }
            })
            .await;

        let stale: BTreeSet<u32> = shows::show_ids_to_refresh(&self.pool, titles)
            .await?
            .into_iter()
            .collect();
        self.refresh_shows(stale.iter().copied()).await;
        Ok(stale)
    }

    /// Fetches the seasons that the releases need and that are not cached well enough. The shows
    /// in `refreshed` are not fetched again.
    async fn try_resolve_seasons(
        &self,
        titles: &[String],
        groups: &[DownloadGroup],
        refreshed: &BTreeSet<u32>,
    ) -> anyhow::Result<()> {
        let mut data = seasons::data_for_titles(&self.pool, titles).await?;

        // A release that does not fit the known seasons may belong to one TMDB added since.
        let mut outdated = shows_with_unknown_seasons(&data, groups);
        outdated.retain(|id| !refreshed.contains(id));
        if !outdated.is_empty() {
            self.refresh_shows(outdated).await;
            data = seasons::data_for_titles(&self.pool, titles).await?;
        }

        self.refresh_seasons(seasons_to_fetch(&data, groups)).await;
        Ok(())
    }

    /// Refreshes shows, [`CONCURRENCY`] at a time. Failures are logged.
    async fn refresh_shows(&self, ids: impl IntoIterator<Item = u32>) {
        stream::iter(ids)
            .for_each_concurrent(CONCURRENCY, |id| async move {
                if let Err(error) = self.refresh_show(id).await {
                    warn!(%error, id, "failed to refresh a show");
                }
            })
            .await;
    }

    /// Fetches seasons, given as show id and season number, [`CONCURRENCY`] at a time. Failures
    /// are logged.
    async fn refresh_seasons(&self, seasons: BTreeSet<(u32, u32)>) {
        stream::iter(seasons)
            .for_each_concurrent(CONCURRENCY, |(id, number)| async move {
                if let Err(error) = self.refresh_season(id, number).await {
                    warn!(%error, id, number, "failed to fetch a season");
                }
            })
            .await;
    }

    /// Fetches a season of a show and caches it.
    async fn refresh_season(&self, id: u32, number: u32) -> anyhow::Result<()> {
        let season = tmdb::tv::season(&self.tmdb, id, number).await?;
        seasons::upsert_season(&self.pool, id, &CachedSeason::from(season)).await?;
        Ok(())
    }

    /// Searches TMDB for a title and records the best match, or that there is none. The result is
    /// always recorded under the full title, which is what downloads are joined on.
    async fn match_title(&self, title: &str) -> anyhow::Result<()> {
        let found = self.find_show(title).await?;
        debug!(title, ?found, "matched a title");
        shows::upsert_title_match(&self.pool, title, found).await?;
        Ok(())
    }

    /// Returns the id of the show a title belongs to, if the searches find any animation.
    ///
    /// The title is searched first, then its [`fallback_search`] if it has one. TMDB's first
    /// result is not always the right one, so the first show found that goes by exactly the
    /// searched name wins. Without such a show, it is the first result of the first search that
    /// has any.
    async fn find_show(&self, title: &str) -> anyhow::Result<Option<u32>> {
        let searches: Vec<_> = iter::once(TvSearchParams::new(title))
            .chain(fallback_search(title))
            .collect();
        let mut first_result = None;
        for search in &searches {
            let results = self.search_animation(search).await?;
            // With one search and one result, there is nothing to choose between.
            if searches.len() == 1
                && let [only] = results.as_slice()
            {
                return Ok(Some(only.id));
            }
            if let Some(id) = self.find_namesake(&results, &search.query).await? {
                return Ok(Some(id));
            }
            first_result = first_result.or_else(|| results.first().map(|result| result.id));
        }
        Ok(first_result)
    }

    /// Returns the animation results of a search, in TMDB's order.
    async fn search_animation(
        &self,
        search: &TvSearchParams,
    ) -> anyhow::Result<Vec<TvSearchResult>> {
        let mut results = tmdb::search::tv(&self.tmdb, search).await?.results;
        results.retain(TvSearchResult::is_animation);
        Ok(results)
    }

    /// Returns the first of the leading results that goes by `name`, as its name or one of its
    /// alternative titles.
    ///
    /// A failed request is an error, so that nothing is recorded: a recorded match is not looked
    /// up again, even if it was only picked because the right show could not be checked.
    async fn find_namesake(
        &self,
        results: &[TvSearchResult],
        name: &str,
    ) -> anyhow::Result<Option<u32>> {
        for result in results.iter().take(NAMESAKE_CANDIDATES) {
            if goes_by(name, [&result.name, &result.original_name]) {
                return Ok(Some(result.id));
            }
            let alternatives = tmdb::tv::alternative_titles(&self.tmdb, result.id).await?;
            if goes_by(name, alternatives.iter().map(|title| &title.title)) {
                return Ok(Some(result.id));
            }
        }
        Ok(None)
    }

    /// Fetches the details of a show and stores its summary.
    async fn refresh_show(&self, id: u32) -> anyhow::Result<()> {
        let (details, external_ids, alternative_titles) = tokio::join!(
            tmdb::tv::details(&self.tmdb, id, None),
            tmdb::tv::external_ids(&self.tmdb, id),
            tmdb::tv::alternative_titles(&self.tmdb, id)
        );
        let details = details?;
        // The TVDB id and the romaji name are nice-to-haves, so a failure here must not discard
        // the show.
        let external_ids = external_ids
            .inspect_err(|error| warn!(%error, id, "failed to fetch external ids"))
            .ok();
        let alternative_titles = alternative_titles
            .inspect_err(|error| warn!(%error, id, "failed to fetch alternative titles"))
            .unwrap_or_default();
        let counts: Vec<SeasonCount> = details.seasons.iter().map(Into::into).collect();
        let summary = ShowSummary::new(details, external_ids, &alternative_titles);
        shows::upsert_show(&self.pool, id, &summary, &counts).await?;
        Ok(())
    }
}

/// Returns whether a show's season list includes a season.
fn lists(counts: &[SeasonCount], season: u32) -> bool {
    counts.iter().any(|count| count.number == season)
}

/// Returns whether a season may be requested: asking for one the show does not list would only
/// fail. An empty list rules nothing out.
fn may_request(counts: &[SeasonCount], season: u32) -> bool {
    counts.is_empty() || lists(counts, season)
}

/// Returns the shows, not fetched in the last day, whose season list has no place for one of the
/// releases.
fn shows_with_unknown_seasons(data: &SeasonData, groups: &[DownloadGroup]) -> BTreeSet<u32> {
    groups
        .iter()
        .filter(|group| release_range(&group.variant).is_some())
        .filter_map(|group| {
            let mapping = data.titles.get(&group.title)?;
            let listed = data
                .target(group)
                .is_some_and(|(_, target)| lists(&mapping.counts, target.season));
            (mapping.show_is_old && !listed).then_some(mapping.tmdb_id)
        })
        .collect()
}

/// Returns the seasons, as show id and season number, to fetch for the releases: those that are
/// not cached, were cached more than a day ago, or lack one of the episodes or its title.
fn seasons_to_fetch(data: &SeasonData, groups: &[DownloadGroup]) -> BTreeSet<(u32, u32)> {
    groups
        .iter()
        .filter_map(|group| {
            let (id, target) = data.target(group)?;
            let counts = &data.titles.get(&group.title)?.counts;
            if !may_request(counts, target.season) {
                return None;
            }
            let is_good_enough = data
                .seasons
                .get(&(id, target.season))
                .is_some_and(|stored| {
                    !stored.is_old
                        && [target.first, target.last].into_iter().all(|number| {
                            stored
                                .season
                                .episode(number)
                                .is_some_and(CachedEpisode::has_title)
                        })
                });
            (!is_good_enough).then_some((id, target.season))
        })
        .collect()
}

/// Returns the shows to fetch for manual corrections: those without a cached season list, and
/// those, not fetched in the last day, whose list lacks the corrected season.
fn override_shows_to_fetch(incomplete: &[IncompleteOverride]) -> BTreeSet<u32> {
    incomplete
        .iter()
        .filter(|entry| match &entry.counts {
            None => true,
            Some(counts) => entry.show_is_old && !lists(counts, entry.season),
        })
        .map(|entry| entry.tmdb_id)
        .collect()
}

/// Returns the seasons, as show id and season number, to fetch for manual corrections: those
/// that are listed and not cached. A cached season, however old, is left to new releases.
fn override_seasons_to_fetch(incomplete: &[IncompleteOverride]) -> BTreeSet<(u32, u32)> {
    incomplete
        .iter()
        .filter(|entry| {
            !entry.season_is_cached
                && entry
                    .counts
                    .as_ref()
                    .is_some_and(|counts| may_request(counts, entry.season))
        })
        .map(|entry| (entry.tmdb_id, entry.season))
        .collect()
}

/// Returns whether one of the titles is `name`, ignoring case, spacing and punctuation.
fn goes_by<'a>(name: &str, titles: impl IntoIterator<Item = &'a String>) -> bool {
    fn letters_and_digits(text: &str) -> String {
        text.chars()
            .filter(|character| character.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect()
    }
    let wanted = letters_and_digits(name);
    !wanted.is_empty()
        && titles
            .into_iter()
            .any(|title| letters_and_digits(title) == wanted)
}

/// The second search to try for a title, if there is one: without a season suffix such as ` S2`,
/// and without a year such as ` (2026)`.
///
/// The year then limits the results to shows that first aired in it. Release titles carry one to
/// tell a show apart from an older one with the same name, which would otherwise come first.
fn fallback_search(title: &str) -> Option<TvSearchParams> {
    let without_season = split_season_suffix(title).map(|(base, _)| base);
    if let Some((name, year)) = split_year_suffix(without_season.unwrap_or(title)) {
        return Some(TvSearchParams {
            first_air_date_year: Some(year),
            ..TvSearchParams::new(name)
        });
    }
    without_season.map(TvSearchParams::new)
}

/// Splits a trailing year such as ` (2026)` into the rest of the title and the year. Returns
/// `None` when there is no such year.
fn split_year_suffix(title: &str) -> Option<(&str, u16)> {
    let (name, year) = title.strip_suffix(')')?.rsplit_once(" (")?;
    if name.is_empty() || year.len() != 4 || !year.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some((name, year.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use axum::extract::{Path, Query};
    use axum::http::StatusCode;
    use axum::{Json, Router, routing};
    use jiff::Timestamp;
    use serde_json::json;
    use sqlx::postgres::PgPoolOptions;
    use tokio::net::TcpListener;

    use super::*;
    use crate::datasource::repository::seasons::{StoredSeason, TitleMapping};
    use crate::models::{DownloadVariant, Episode};

    fn release(title: &str, episode: u32) -> DownloadGroup {
        DownloadGroup {
            title: title.to_owned(),
            variant: DownloadVariant::Episode(Episode {
                episode,
                decimal: None,
                version: None,
                extra: None,
            }),
            created_at: Timestamp::UNIX_EPOCH,
            updated_at: Timestamp::UNIX_EPOCH,
            downloads: Vec::new(),
            show: None,
            tmdb: None,
        }
    }

    /// Show 7, matched to `title`, with a single season of 12 episodes.
    fn season_data(title: &str, show_is_old: bool) -> SeasonData {
        let mut data = SeasonData::default();
        data.titles.insert(
            title.to_owned(),
            TitleMapping {
                tmdb_id: 7,
                season_override: None,
                counts: vec![SeasonCount {
                    number: 1,
                    episode_count: 12,
                }],
                show_is_old,
            },
        );
        data
    }

    fn cache(data: &mut SeasonData, episode_name: &str, is_old: bool) {
        let season = CachedSeason {
            number: 1,
            overview: String::new(),
            poster_path: None,
            episodes: vec![CachedEpisode {
                number: 3,
                name: episode_name.to_owned(),
                air_date: None,
            }],
        };
        data.seasons.insert((7, 1), StoredSeason { season, is_old });
    }

    #[test]
    fn a_season_is_fetched_when_the_cache_is_not_good_enough() {
        let releases = [release("Show", 3)];
        let wanted = |data: &SeasonData| !seasons_to_fetch(data, &releases).is_empty();
        let mut data = season_data("Show", false);
        assert!(wanted(&data), "not cached");

        cache(&mut data, "A title", false);
        assert!(!wanted(&data), "fresh and complete");
        assert!(
            !seasons_to_fetch(&data, &[release("Show", 4)]).is_empty(),
            "episode missing"
        );

        cache(&mut data, "A title", true);
        assert!(wanted(&data), "old");

        cache(&mut data, "Episode 3", false);
        assert!(wanted(&data), "placeholder title");
    }

    #[test]
    fn unlisted_seasons_are_not_fetched_but_refresh_an_old_show() {
        let releases = [release("Show S2", 1)];
        let old = season_data("Show S2", true);
        let recent = season_data("Show S2", false);

        assert!(seasons_to_fetch(&old, &releases).is_empty());
        assert_eq!(
            shows_with_unknown_seasons(&old, &releases),
            BTreeSet::from([7])
        );
        assert!(shows_with_unknown_seasons(&recent, &releases).is_empty());
    }

    /// A correction pointing to a season of show 7, whose only listed season, when its seasons
    /// have been fetched, is season 1.
    fn incomplete(season: u32, has_counts: bool, show_is_old: bool) -> IncompleteOverride {
        IncompleteOverride {
            tmdb_id: 7,
            season,
            counts: has_counts.then(|| {
                vec![SeasonCount {
                    number: 1,
                    episode_count: 12,
                }]
            }),
            show_is_old,
            season_is_cached: false,
        }
    }

    #[test]
    fn a_correction_fetches_the_show_before_the_season() {
        let corrections = [incomplete(1, false, true)];

        assert_eq!(override_shows_to_fetch(&corrections), BTreeSet::from([7]));
        assert!(override_seasons_to_fetch(&corrections).is_empty());
    }

    #[test]
    fn a_corrected_season_is_fetched_only_when_it_is_not_cached() {
        let missing = [incomplete(1, true, true)];
        let cached = [IncompleteOverride {
            season_is_cached: true,
            ..incomplete(1, true, true)
        }];

        assert!(override_shows_to_fetch(&missing).is_empty());
        assert_eq!(
            override_seasons_to_fetch(&missing),
            BTreeSet::from([(7, 1)])
        );
        assert!(override_seasons_to_fetch(&cached).is_empty());
    }

    #[test]
    fn an_unlisted_corrected_season_only_refreshes_an_old_show() {
        let old = [incomplete(9, true, true)];
        let recent = [incomplete(9, true, false)];

        assert_eq!(override_shows_to_fetch(&old), BTreeSet::from([7]));
        assert!(override_shows_to_fetch(&recent).is_empty());
        assert!(override_seasons_to_fetch(&old).is_empty());
        assert!(override_seasons_to_fetch(&recent).is_empty());
    }

    /// What a fake TMDB knows: the results of each search, as `(id, name, is animation)`, and the
    /// alternative titles of shows. Asking for the titles of any other show fails.
    #[derive(Default)]
    struct FakeTmdb {
        searches: HashMap<&'static str, Vec<(u32, &'static str, bool)>>,
        alternative_titles: HashMap<u32, Vec<&'static str>>,
    }

    /// The show picked for a title, and the requests it took to pick it.
    async fn find_show(fake: FakeTmdb, title: &str) -> (anyhow::Result<Option<u32>>, Vec<String>) {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let fake = Arc::new(fake);
        let search = {
            let (fake, requests) = (fake.clone(), requests.clone());
            move |Query(query): Query<HashMap<String, String>>| async move {
                let text = query["query"].as_str();
                requests.lock().expect("not poisoned").push(text.to_owned());
                let results: Vec<_> = fake
                    .searches
                    .get(text)
                    .into_iter()
                    .flatten()
                    .map(|&(id, name, is_animation)| {
                        let genre_ids = if is_animation { [16] } else { [18] };
                        json!({ "id": id, "name": name, "genre_ids": genre_ids })
                    })
                    .collect();
                Json(json!({
                    "page": 1,
                    "total_pages": 1,
                    "total_results": results.len(),
                    "results": results,
                }))
            }
        };
        let alternative_titles = {
            let requests = requests.clone();
            move |Path(id): Path<u32>| async move {
                let mut requests = requests.lock().expect("not poisoned");
                requests.push(format!("titles of {id}"));
                let titles = fake
                    .alternative_titles
                    .get(&id)
                    .ok_or(StatusCode::NOT_FOUND)?;
                let titles: Vec<_> = titles
                    .iter()
                    .map(|title| json!({ "title": title }))
                    .collect();
                Ok::<_, StatusCode>(Json(json!({ "results": titles })))
            }
        };
        let router = Router::new()
            .route("/search/tv", routing::get(search))
            .route(
                "/tv/{id}/alternative_titles",
                routing::get(alternative_titles),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("binds");
        let address = listener.local_addr().expect("has an address");
        tokio::spawn(async move { axum::serve(listener, router).await });

        let base_url = format!("http://{address}/").parse().expect("valid URL");
        let tmdb = TmdbClient::new(reqwest::Client::new(), "token")
            .expect("valid client")
            .with_base_url(base_url);
        // Picking a show does not touch the database, so this never connects.
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://localhost/unused")
            .expect("valid URL");
        let found = ShowResolver::new(tmdb, pool).find_show(title).await;
        let requests = requests.lock().expect("not poisoned").clone();
        (found, requests)
    }

    #[tokio::test]
    async fn a_namesake_in_the_fallback_search_beats_an_unrelated_result() {
        let fake = FakeTmdb {
            searches: HashMap::from([
                ("Goblin Slayer S2", vec![(1, "Mushoku Tensei", true)]),
                (
                    "Goblin Slayer",
                    vec![(2, "Goblin Slayer", true), (1, "Mushoku Tensei", true)],
                ),
            ]),
            alternative_titles: HashMap::from([(1, vec!["Mushoku Tensei S3"])]),
        };

        let (found, requests) = find_show(fake, "Goblin Slayer S2").await;

        assert_eq!(found.expect("found"), Some(2));
        assert_eq!(
            requests,
            ["Goblin Slayer S2", "titles of 1", "Goblin Slayer"]
        );
    }

    #[tokio::test]
    async fn a_later_result_with_the_name_as_alternative_title_wins() {
        let fake = FakeTmdb {
            searches: HashMap::from([(
                "S-Rank Musume",
                vec![
                    (1, "Beheneko", true),
                    (2, "My Daughter Left the Nest", true),
                ],
            )]),
            alternative_titles: HashMap::from([
                (1, vec!["S-Rank Monster no Behemoth, Elf Musume no Pet"]),
                (2, vec!["S-Rank Musume"]),
            ]),
        };

        let (found, _) = find_show(fake, "S-Rank Musume").await;

        assert_eq!(found.expect("found"), Some(2));
    }

    #[tokio::test]
    async fn the_first_namesake_wins_without_checking_further() {
        let fake = FakeTmdb {
            searches: HashMap::from([(
                "Bucchigiri",
                vec![(1, "BUCCHIGIRI?!", true), (2, "Bucchigiri", true)],
            )]),
            ..FakeTmdb::default()
        };

        let (found, requests) = find_show(fake, "Bucchigiri").await;

        assert_eq!(found.expect("found"), Some(1));
        assert_eq!(requests, ["Bucchigiri"]);
    }

    #[tokio::test]
    async fn without_a_namesake_the_first_result_of_the_title_wins() {
        let fake = FakeTmdb {
            searches: HashMap::from([
                ("Show S2", vec![(1, "First", true)]),
                ("Show", vec![(2, "Second", true)]),
            ]),
            alternative_titles: HashMap::from([(1, vec![]), (2, vec![])]),
        };

        let (found, _) = find_show(fake, "Show S2").await;

        assert_eq!(found.expect("found"), Some(1));
    }

    #[tokio::test]
    async fn a_title_without_results_takes_the_first_of_the_second_search() {
        let fake = FakeTmdb {
            searches: HashMap::from([("Show", vec![(2, "Another name", true)])]),
            alternative_titles: HashMap::from([(2, vec![])]),
        };

        let (found, _) = find_show(fake, "Show S2").await;

        assert_eq!(found.expect("found"), Some(2));
    }

    #[tokio::test]
    async fn a_single_result_needs_no_checking_and_live_action_is_ignored() {
        let fake = FakeTmdb {
            searches: HashMap::from([("Show", vec![(1, "Show", false), (2, "Anime", true)])]),
            ..FakeTmdb::default()
        };

        let (found, requests) = find_show(fake, "Show").await;

        assert_eq!(found.expect("found"), Some(2));
        assert_eq!(requests, ["Show"]);
    }

    #[tokio::test]
    async fn no_animation_result_means_no_match() {
        let fake = FakeTmdb {
            searches: HashMap::from([("Show", vec![(1, "Show", false)])]),
            ..FakeTmdb::default()
        };

        let (found, _) = find_show(fake, "Show").await;

        assert_eq!(found.expect("found"), None);
    }

    #[tokio::test]
    async fn a_failed_check_is_an_error_instead_of_a_guess() {
        let fake = FakeTmdb {
            searches: HashMap::from([("Show", vec![(1, "First", true), (2, "Show", true)])]),
            ..FakeTmdb::default()
        };

        let (found, _) = find_show(fake, "Show").await;

        assert!(found.is_err());
    }

    #[test]
    fn names_are_compared_without_case_spacing_or_punctuation() {
        let goes = |name: &str, title: &str| goes_by(name, [&title.to_owned()]);

        assert!(goes(
            "Cardfight!! Vanguard - Divinez",
            "CARDFIGHT!! VANGUARD Divinez"
        ));
        assert!(goes("S-Rank Musume", "s rank musume"));
        assert!(goes("B\u{14c}KENSHA", "B\u{14d}kensha"));
        assert!(!goes("B\u{14d}kensha", "Boukensha"));
        assert!(!goes("Goblin Slayer S2", "Goblin Slayer"));
        assert!(!goes("!?", "\u{2606}"), "nothing left to compare");
    }

    /// The query and year of the fallback search for a title.
    fn fallback(title: &str) -> Option<(String, Option<u16>)> {
        fallback_search(title).map(|search| (search.query, search.first_air_date_year))
    }

    #[test]
    fn the_fallback_search_drops_a_season_suffix() {
        assert_eq!(fallback("Sample S2"), Some(("Sample".to_owned(), None)));
    }

    #[test]
    fn the_fallback_search_turns_a_year_into_a_filter() {
        for title in ["Keroro Gunsou (2026)", "Keroro Gunsou (2026) S2"] {
            assert_eq!(
                fallback(title),
                Some(("Keroro Gunsou".to_owned(), Some(2026))),
                "{title:?}"
            );
        }
    }

    #[test]
    fn a_title_with_nothing_to_drop_has_no_fallback_search() {
        for title in [
            "Sample",
            "Sample (TV)",
            "Sample (26)",
            "Sample (20266)",
            "Sample (+202)",
            "Sample (2026) Specials",
            "Sample(2026)",
            "Sample 2026",
            "Sample 2026)",
            "(2026)",
            " (2026)",
        ] {
            assert_eq!(fallback(title), None, "{title:?}");
        }
    }
}

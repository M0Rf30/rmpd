// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Library queries (`list`, `find`, `search`, `findadd`, `count`) include the
//! songs and tag values of `OnDemand` sources, which are never in the
//! database.

#[path = "common/tcp_harness.rs"]
mod tcp_harness;

use async_trait::async_trait;
use rmpd_core::config::DatabaseMode;
use rmpd_core::filter::FilterExpression;
use rmpd_core::song::Song;
use rmpd_core::test_utils::create_test_song_with_metadata;
use rmpd_plugin::integration::PlayerHandle;
use rmpd_protocol::{AppState, ServerPlayerHandle};
use rmpd_source::{
    MusicSource, SourceEntry, SourceError, SourceRegistry, SourceResult, SyncPolicy, TagEntry,
};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

/// A song at `path` whose artist is `artist`.
fn song(path: &str, artist: &str) -> Song {
    create_test_song_with_metadata(1, path, None, Some(artist), None)
}

/// A tag entry from `(tag, value)` pairs.
fn entry(pairs: &[(&str, &str)]) -> TagEntry {
    pairs
        .iter()
        .map(|(tag, value)| ((*tag).to_owned(), (*value).to_owned()))
        .collect()
}

/// On-demand source `name`. Its `find_songs` records each filter and answers
/// with `found` (an error when `None`); its `tag_entries` records each tag
/// with its groups and offers `entries` for every tag.
struct Mock {
    name: &'static str,
    found: Option<Vec<Song>>,
    entries: Vec<TagEntry>,
    filters: Arc<Mutex<Vec<FilterExpression>>>,
    tags: Arc<Mutex<Vec<(String, Vec<String>)>>>,
}

impl Mock {
    /// A source whose `find_songs` answers with `found`.
    fn finding(name: &'static str, found: Option<Vec<Song>>) -> Self {
        Self {
            name,
            found,
            entries: Vec::new(),
            filters: Arc::default(),
            tags: Arc::default(),
        }
    }

    /// A source whose `tag_entries` offers `entries`.
    fn listing(name: &'static str, entries: Vec<TagEntry>) -> Self {
        Self {
            name,
            found: Some(Vec::new()),
            entries,
            filters: Arc::default(),
            tags: Arc::default(),
        }
    }
}

#[async_trait]
impl MusicSource for Mock {
    fn scheme(&self) -> &str {
        self.name
    }
    fn name(&self) -> &str {
        self.name
    }
    fn sync_policy(&self) -> SyncPolicy {
        SyncPolicy::OnDemand
    }
    async fn ping(&self) -> SourceResult<()> {
        Ok(())
    }
    async fn browse(&self, _dir: &str) -> SourceResult<Vec<SourceEntry>> {
        Ok(Vec::new())
    }
    async fn list_all(&self) -> SourceResult<Vec<Song>> {
        Ok(Vec::new())
    }
    async fn search(&self, _q: &str) -> SourceResult<Vec<Song>> {
        Ok(Vec::new())
    }
    async fn resolve_stream_uri(&self, id: &str) -> SourceResult<String> {
        Ok(format!("http://stream.example/{id}"))
    }
    async fn find_songs(&self, filter: &FilterExpression) -> SourceResult<Vec<Song>> {
        self.filters.lock().unwrap().push(filter.clone());
        self.found
            .clone()
            .ok_or_else(|| SourceError::Unreachable("down".to_owned()))
    }
    async fn tag_entries(&self, tag: &str, groups: &[String]) -> SourceResult<Vec<TagEntry>> {
        self.tags
            .lock()
            .unwrap()
            .push((tag.to_owned(), groups.to_vec()));
        Ok(self.entries.clone())
    }
}

/// On-demand source `plain` without `find_songs`; its `search` finds
/// `plain/song`.
struct Plain;

#[async_trait]
impl MusicSource for Plain {
    fn scheme(&self) -> &str {
        "plain"
    }
    fn name(&self) -> &str {
        "plain"
    }
    fn sync_policy(&self) -> SyncPolicy {
        SyncPolicy::OnDemand
    }
    async fn ping(&self) -> SourceResult<()> {
        Ok(())
    }
    async fn browse(&self, _dir: &str) -> SourceResult<Vec<SourceEntry>> {
        Ok(Vec::new())
    }
    async fn list_all(&self) -> SourceResult<Vec<Song>> {
        Ok(Vec::new())
    }
    async fn search(&self, _q: &str) -> SourceResult<Vec<Song>> {
        Ok(vec![song("plain/song", "Plain Song")])
    }
    async fn resolve_stream_uri(&self, id: &str) -> SourceResult<String> {
        Ok(format!("http://stream.example/{id}"))
    }
}

/// `od`, which finds `od/hit` by "Ada Example" and `od/miss` by
/// "Someone Else" for any filter.
fn od() -> Mock {
    Mock::finding(
        "od",
        Some(vec![
            song("od/hit", "Ada Example"),
            song("od/miss", "Someone Else"),
        ]),
    )
}

/// A filesystem-mode state with an empty music directory and `sources`.
fn state(tmp: &TempDir, sources: Vec<Box<dyn MusicSource>>) -> AppState {
    let dir = |name: &str| {
        let path = tmp.path().join(name);
        std::fs::create_dir_all(&path).unwrap();
        path.to_string_lossy().into_owned()
    };
    let mut state = AppState::with_all_paths(
        tmp.path().join("db").to_string_lossy().into_owned(),
        dir("music"),
        dir("playlists"),
    );
    state.set_database_mode(DatabaseMode::Filesystem);
    state.set_sources(Arc::new(SourceRegistry { sources }));
    state
}

/// Run `line` on a server for `state`, as a client sends it.
async fn run(state: &AppState, line: &str) -> String {
    let (_server, mut client) = tcp_harness::setup_with_state(state.clone()).await;
    client.command(line).await
}

/// Run `lines` in order on one connection to a server for `state`.
async fn run_all(state: &AppState, lines: &[&str]) -> Vec<String> {
    let (_server, mut client) = tcp_harness::setup_with_state(state.clone()).await;
    let mut responses = Vec::new();
    for line in lines {
        responses.push(client.command(line).await);
    }
    responses
}

/// The values of `key` in `resp`, in order.
fn values<'a>(resp: &'a str, key: &str) -> Vec<&'a str> {
    let prefix = format!("{key}: ");
    resp.lines()
        .filter_map(|l| l.strip_prefix(prefix.as_str()))
        .collect()
}

#[tokio::test]
async fn filtered_list_lists_artists_of_matching_source_songs() {
    let tmp = TempDir::new().unwrap();
    let source = od();
    let filters = source.filters.clone();
    let state = state(&tmp, vec![Box::new(source)]);
    let expr = r#"(Any contains_ci "ada")"#;
    let resp = run(
        &state,
        &format!(r#"list artist "{}""#, expr.replace('"', r#"\""#)),
    )
    .await;
    assert!(resp.ends_with("OK\n"), "{resp}");
    assert_eq!(values(&resp, "Artist"), ["Ada Example"]);
    assert_eq!(
        *filters.lock().unwrap(),
        [FilterExpression::parse(expr, false).unwrap()]
    );
}

#[tokio::test]
async fn search_returns_matching_source_songs() {
    let tmp = TempDir::new().unwrap();
    let state = state(&tmp, vec![Box::new(od())]);
    let resp = run(&state, "search any ada").await;
    assert!(resp.ends_with("OK\n"), "{resp}");
    assert_eq!(values(&resp, "file"), ["od/hit"]);
}

#[tokio::test]
async fn find_matches_source_songs_exactly() {
    let tmp = TempDir::new().unwrap();
    let state = state(&tmp, vec![Box::new(od())]);
    let resp = run(&state, r#"find artist "Ada Example""#).await;
    assert_eq!(values(&resp, "file"), ["od/hit"]);
    let resp = run(&state, r#"find artist "ada example""#).await;
    assert!(resp.ends_with("OK\n"), "{resp}");
    assert!(values(&resp, "file").is_empty(), "{resp}");
}

#[tokio::test]
async fn findadd_queues_and_count_counts_source_songs() {
    let tmp = TempDir::new().unwrap();
    let state = state(&tmp, vec![Box::new(od())]);
    let resp = run_all(
        &state,
        &[
            r#"findadd artist "Ada Example""#,
            "playlistinfo",
            r#"count artist "Ada Example""#,
        ],
    )
    .await;
    assert!(resp[0].ends_with("OK\n"), "{}", resp[0]);
    assert_eq!(values(&resp[1], "file"), ["od/hit"]);
    assert_eq!(values(&resp[2], "songs"), ["1"]);
}

#[tokio::test]
async fn failing_source_is_skipped() {
    let tmp = TempDir::new().unwrap();
    let state = state(
        &tmp,
        vec![Box::new(Mock::finding("broken", None)), Box::new(od())],
    );
    let resp = run(&state, "search any ada").await;
    assert!(resp.ends_with("OK\n"), "{resp}");
    assert_eq!(values(&resp, "file"), ["od/hit"]);
}

#[tokio::test]
async fn sources_without_find_songs_add_nothing() {
    let tmp = TempDir::new().unwrap();
    let state = state(&tmp, vec![Box::new(Plain)]);
    let resp = run(&state, "search any song").await;
    assert!(resp.ends_with("OK\n"), "{resp}");
    assert!(values(&resp, "file").is_empty(), "{resp}");
}

#[tokio::test]
async fn list_merges_source_tag_entries() {
    let tmp = TempDir::new().unwrap();
    let a = Mock::listing(
        "a",
        vec![entry(&[("artist", "Bram")]), entry(&[("artist", "Anna")])],
    );
    let b = Mock::listing("b", vec![entry(&[("artist", "Anna")])]);
    let state = state(&tmp, vec![Box::new(a), Box::new(b)]);
    let resp = run(&state, "list artist").await;
    assert!(resp.ends_with("OK\n"), "{resp}");
    assert_eq!(values(&resp, "Artist"), ["Anna", "Bram"]);
    let resp = run(&state, "list artist window 1:2").await;
    assert_eq!(values(&resp, "Artist"), ["Bram"]);
}

#[tokio::test]
async fn grouped_list_uses_entry_group_tags() {
    let tmp = TempDir::new().unwrap();
    let source = Mock::listing(
        "a",
        vec![entry(&[("album", "Alpha"), ("albumartist", "Anna")])],
    );
    let state = state(&tmp, vec![Box::new(source)]);
    let resp = run(&state, "list album group albumartist").await;
    assert!(
        resp.ends_with("AlbumArtist: Anna\nAlbum: Alpha\nOK\n"),
        "{resp}"
    );
}

#[tokio::test]
async fn entries_fall_back_like_songs() {
    let tmp = TempDir::new().unwrap();
    let source = Mock::listing("a", vec![entry(&[("album", "Alpha"), ("artist", "Anna")])]);
    let state = state(&tmp, vec![Box::new(source)]);
    let resp = run_all(
        &state,
        &["list albumartist", "list album group albumartist"],
    )
    .await;
    assert_eq!(resp[0], "AlbumArtist: Anna\nOK\n");
    assert_eq!(resp[1], "AlbumArtist: Anna\nAlbum: Alpha\nOK\n");
}

#[tokio::test]
async fn entries_without_the_listed_tag_list_nothing() {
    let tmp = TempDir::new().unwrap();
    let source = Mock::listing(
        "a",
        vec![
            entry(&[("album", "Alpha"), ("albumartist", "Anna")]),
            entry(&[("albumartist", "Bram")]),
        ],
    );
    let state = state(&tmp, vec![Box::new(source)]);
    let resp = run_all(&state, &["list album", "list album group albumartist"]).await;
    assert_eq!(resp[0], "Album: Alpha\nOK\n");
    assert_eq!(resp[1], "AlbumArtist: Anna\nAlbum: Alpha\nOK\n");
}

#[tokio::test]
async fn searchaddpl_adds_source_songs() {
    let tmp = TempDir::new().unwrap();
    let state = state(&tmp, vec![Box::new(od())]);
    let resp = run_all(&state, &["searchaddpl mix any ada", "listplaylist mix"]).await;
    assert!(resp[0].ends_with("OK\n"), "{}", resp[0]);
    assert_eq!(values(&resp[1], "file"), ["od/hit"]);
}

#[tokio::test]
async fn plugin_search_includes_source_songs() {
    let tmp = TempDir::new().unwrap();
    let handle = ServerPlayerHandle::new(state(&tmp, vec![Box::new(od())]));
    let paths: Vec<String> = handle
        .search("ada")
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.path.to_string())
        .collect();
    assert_eq!(paths, ["od/hit"]);
}

#[tokio::test]
async fn database_and_source_songs_merge_before_sort_and_window() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("db").to_string_lossy().into_owned();
    rmpd_library::Database::open(&db_path)
        .unwrap()
        .add_song(&song("music/db.flac", "Ada Database"))
        .unwrap();
    let dir = |name: &str| {
        let path = tmp.path().join(name);
        std::fs::create_dir_all(&path).unwrap();
        path.to_string_lossy().into_owned()
    };
    let mut state = AppState::with_all_paths(db_path, dir("music"), dir("playlists"));
    state.disable_actual_mount = true;
    state.set_sources(Arc::new(SourceRegistry {
        sources: vec![Box::new(od())],
    }));
    let resp = run_all(
        &state,
        &[
            "search artist ada sort -artist",
            "search artist ada sort -artist window 0:1",
        ],
    )
    .await;
    assert_eq!(values(&resp[0], "file"), ["od/hit", "music/db.flac"]);
    assert_eq!(values(&resp[1], "file"), ["od/hit"]);
}

#[tokio::test]
async fn list_checks_groups_before_asking_sources() {
    let tmp = TempDir::new().unwrap();
    let source = Mock::listing("a", vec![entry(&[("album", "Alpha")])]);
    let tags = source.tags.clone();
    let state = state(&tmp, vec![Box::new(source)]);
    let resp = run(&state, "list album group bogus").await;
    assert!(resp.starts_with("ACK [2@0] {list}"), "{resp}");
    assert!(tags.lock().unwrap().is_empty());
}

#[tokio::test]
async fn find_checks_sort_before_asking_sources() {
    let tmp = TempDir::new().unwrap();
    let source = od();
    let filters = source.filters.clone();
    let state = state(&tmp, vec![Box::new(source)]);
    let resp = run(&state, r#"find artist "Ada Example" sort bogus"#).await;
    assert!(resp.starts_with("ACK [2@0] {find}"), "{resp}");
    assert!(filters.lock().unwrap().is_empty());
}

#[tokio::test]
async fn count_checks_group_before_asking_sources() {
    let tmp = TempDir::new().unwrap();
    let source = od();
    let filters = source.filters.clone();
    let state = state(&tmp, vec![Box::new(source)]);
    let resp = run(&state, r#"count artist "Ada Example" group bogus"#).await;
    assert!(resp.starts_with("ACK [2@0] {count}"), "{resp}");
    assert!(filters.lock().unwrap().is_empty());
}

#[tokio::test]
async fn tag_entries_get_the_group_tags() {
    let tmp = TempDir::new().unwrap();
    let source = Mock::listing(
        "a",
        vec![entry(&[
            ("album", "Alpha"),
            ("albumartist", "Anna"),
            ("date", "2001"),
        ])],
    );
    let tags = source.tags.clone();
    let state = state(&tmp, vec![Box::new(source)]);
    let resp = run(&state, "list album group albumartist group date").await;
    assert!(
        resp.ends_with("AlbumArtist: Anna\nDate: 2001\nAlbum: Alpha\nOK\n"),
        "{resp}"
    );
    assert_eq!(
        *tags.lock().unwrap(),
        [(
            "album".to_owned(),
            vec!["albumartist".to_owned(), "date".to_owned()]
        )]
    );
}

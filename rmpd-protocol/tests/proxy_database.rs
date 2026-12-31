// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `[database] mode = "proxy"`: a second server uses the first one's database.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use rmpd_core::config::DatabaseProxyConfig;
use rmpd_core::event::Event;
use rmpd_core::song::Song;
use rmpd_core::test_utils::make_test_song;
use rmpd_library::Database;
use rmpd_protocol::AppState;
use rmpd_protocol::commands::database::{
    handle_albumart_command, handle_readpicture_command, handle_update_command,
};
use rmpd_source::{MusicSource, SourceEntry, SourceRegistry, SourceResult, SyncPolicy};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::broadcast;

#[path = "common/tcp_harness.rs"]
mod tcp_harness;
use tcp_harness::MpdTestServer;

fn state(tmp: &TempDir, name: &str) -> AppState {
    let music = tmp.path().join(name);
    std::fs::create_dir_all(&music).unwrap();
    AppState::with_paths(
        tmp.path()
            .join(format!("{name}.db"))
            .to_str()
            .unwrap()
            .to_owned(),
        music.to_str().unwrap().to_owned(),
    )
}

fn db(state: &AppState) -> Database {
    Database::open(state.db_path.as_deref().unwrap()).unwrap()
}

fn proxy_to(port: u16) -> DatabaseProxyConfig {
    DatabaseProxyConfig {
        host: "127.0.0.1".to_owned(),
        port,
        password: None,
    }
}

/// A song with awkward characters in its path and tags.
fn odd_song() -> Song {
    let mut song = make_test_song("Ünï \"q\" \\ b/Disc: 1/a.flac", 1);
    song.sample_rate = Some(96_000);
    song.bits_per_sample = Some(24);
    song.channels = Some(2);
    song.duration = Some(Duration::from_millis(183_040));
    song.last_modified = 1_700_000_000;
    song.tags = vec![
        ("title".into(), "A: b".to_owned()),
        ("artist".into(), "One".to_owned()),
        ("artist".into(), "Two".to_owned()),
    ];
    song
}

fn paths(state: &AppState) -> Vec<String> {
    let mut paths: Vec<String> = db(state)
        .list_all_songs()
        .unwrap()
        .into_iter()
        .map(|s| s.path.into_string())
        .collect();
    paths.sort();
    paths
}

async fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..200 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test]
async fn mirrors_the_catalog_and_follows_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let server_state = state(&tmp, "server");
    for i in 0..40 {
        db(&server_state)
            .add_song(&make_test_song(&format!("dir{i}/song.flac"), i))
            .unwrap();
    }
    db(&server_state)
        .add_song(&make_test_song("top.flac", 0))
        .unwrap();
    db(&server_state).add_song(&odd_song()).unwrap();
    let server = MpdTestServer::start_with_state(server_state.clone()).await;

    let laptop = state(&tmp, "laptop");
    // Left over from an earlier scan of this machine.
    db(&laptop)
        .add_song(&make_test_song("old/gone.flac", 1))
        .unwrap();
    let mut events = laptop.event_bus.subscribe();
    let (shutdown, _) = broadcast::channel(1);
    rmpd_protocol::proxy::spawn(
        laptop.clone(),
        proxy_to(server.port()),
        shutdown.subscribe(),
    );

    let expected = paths(&server_state);
    wait_for("the first sync", || paths(&laptop) == expected).await;
    assert!(db(&laptop).list_directory("old").is_err());
    let odd = odd_song();
    let copy = db(&laptop)
        .get_song_by_path(odd.path.as_str())
        .unwrap()
        .unwrap();
    assert_eq!(copy.tags, odd.tags);
    assert_eq!(copy.duration, odd.duration);
    assert_eq!(copy.last_modified, odd.last_modified);
    assert_eq!(
        (copy.sample_rate, copy.bits_per_sample, copy.channels),
        (Some(96_000), Some(24), Some(2))
    );

    // The server's library changes: only what changed is rewritten.
    db(&server_state).delete_song_by_path("top.flac").unwrap();
    db(&server_state)
        .add_song(&make_test_song("new/x.flac", 1))
        .unwrap();
    server_state.event_bus.emit(Event::DatabaseUpdateFinished);
    let expected = paths(&server_state);
    wait_for("the change", || paths(&laptop) == expected).await;
    let again = db(&laptop)
        .get_song_by_path(odd.path.as_str())
        .unwrap()
        .unwrap();
    assert_eq!(again.id, copy.id);

    let mut finished = 0;
    while let Ok(event) = events.try_recv() {
        finished += usize::from(matches!(event, Event::DatabaseUpdateFinished));
    }
    assert_eq!(finished, 2, "clients are told once per change");
    let _ = shutdown.send(());
}

#[tokio::test]
async fn unchanged_rows_and_an_empty_server_leave_the_copy_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let laptop = state(&tmp, "laptop");
    let songs = [odd_song()];
    let first = db(&laptop).mirror_local_library(&songs, &[]).unwrap();
    assert_eq!(first.added, 1);
    let second = db(&laptop).mirror_local_library(&songs, &[]).unwrap();
    assert!(!second.changed(), "{second:?}");
    assert!(db(&laptop).mirror_local_library(&[], &[]).is_err());
    assert_eq!(paths(&laptop).len(), 1);
}

#[tokio::test]
async fn reconnects_when_the_server_comes_back() {
    let tmp = tempfile::tempdir().unwrap();
    // Reserve a port nobody listens on yet.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let laptop = state(&tmp, "laptop");
    let (shutdown, _) = broadcast::channel(1);
    rmpd_protocol::proxy::spawn(laptop.clone(), proxy_to(port), shutdown.subscribe());
    tokio::time::sleep(Duration::from_millis(100)).await;

    let server_state = state(&tmp, "server");
    db(&server_state)
        .add_song(&make_test_song("a/a.flac", 1))
        .unwrap();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .unwrap();
    let (stop, stop_rx) = broadcast::channel(1);
    let server =
        rmpd_protocol::MpdServer::with_state(format!("127.0.0.1:{port}"), server_state, stop_rx);
    tokio::spawn(async move { server.run_with_listener(listener).await });
    wait_for("the reconnect", || paths(&laptop) == ["a/a.flac"]).await;
    let _ = stop.send(());
    let _ = shutdown.send(());
}

#[tokio::test]
async fn update_is_passed_on_to_the_server() {
    let tmp = tempfile::tempdir().unwrap();
    let server_state = state(&tmp, "server");
    let server = MpdTestServer::start_with_state(server_state.clone()).await;
    let mut laptop = state(&tmp, "laptop");
    laptop.database_proxy = Some(Arc::new(proxy_to(server.port())));

    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../rmpd-library/tests/fixtures/samples/basic.flac"
    );
    std::fs::copy(fixture, tmp.path().join("server/new.flac")).unwrap();
    let resp = handle_update_command(&laptop, None, false).await;
    assert!(resp.starts_with("updating_db: "), "{resp}");
    wait_for("the server's scan", || paths(&server_state) == ["new.flac"]).await;

    let resp = handle_update_command(&laptop, Some("missing"), false).await;
    assert!(resp.starts_with("ACK [50@0] {update}"), "{resp}");
    drop(server);
    tokio::time::sleep(Duration::from_millis(100)).await;
    laptop.database_proxy = Some(Arc::new(proxy_to(1)));
    let resp = handle_update_command(&laptop, None, false).await;
    assert!(
        resp.starts_with("ACK [52@0] {update} database server unavailable"),
        "{resp}"
    );
}

/// Radio-like source: endless when crawled, so listing it is a bug.
struct OnDemand(Arc<AtomicUsize>);

#[async_trait]
impl MusicSource for OnDemand {
    fn scheme(&self) -> &str {
        "radio"
    }
    fn name(&self) -> &str {
        "radio"
    }
    fn sync_policy(&self) -> SyncPolicy {
        SyncPolicy::OnDemand
    }
    async fn ping(&self) -> SourceResult<()> {
        Ok(())
    }
    async fn browse(&self, _dir: &str) -> SourceResult<Vec<SourceEntry>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(vec![SourceEntry::Song(make_test_song("radio/one", 1))])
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
}

#[tokio::test]
async fn on_demand_mounts_of_the_server_are_not_crawled() {
    let tmp = tempfile::tempdir().unwrap();
    let browsed = Arc::new(AtomicUsize::new(0));
    let mut server_state = state(&tmp, "server");
    server_state.set_sources(Arc::new(SourceRegistry {
        sources: vec![Box::new(OnDemand(browsed.clone())) as Box<dyn MusicSource>],
    }));
    db(&server_state)
        .add_song(&make_test_song("a/a.flac", 1))
        .unwrap();
    let server = MpdTestServer::start_with_state(server_state).await;

    let laptop = state(&tmp, "laptop");
    let (shutdown, _) = broadcast::channel(1);
    rmpd_protocol::proxy::spawn(
        laptop.clone(),
        proxy_to(server.port()),
        shutdown.subscribe(),
    );
    wait_for("the first sync", || !paths(&laptop).is_empty()).await;
    assert_eq!(paths(&laptop), ["a/a.flac"]);
    assert_eq!(browsed.load(Ordering::SeqCst), 0);
    let _ = shutdown.send(());
}

/// `basic.flac` with ReplayGain as its only tags.
fn flac_with_replay_gain() -> Vec<u8> {
    let flac = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../rmpd-library/tests/fixtures/samples/basic.flac"
    ))
    .unwrap();
    let mut comment = Vec::new();
    comment.extend(0u32.to_le_bytes());
    let tags = [
        "REPLAYGAIN_TRACK_GAIN=-7.50 dB",
        "REPLAYGAIN_TRACK_PEAK=0.9",
    ];
    comment.extend((tags.len() as u32).to_le_bytes());
    for tag in tags {
        comment.extend((tag.len() as u32).to_le_bytes());
        comment.extend(tag.as_bytes());
    }
    let mut audio = 4;
    loop {
        let header = &flac[audio..audio + 4];
        let last = header[0] & 0x80 != 0;
        audio += 4 + u32::from_be_bytes([0, header[1], header[2], header[3]]) as usize;
        if last {
            break;
        }
    }
    // Magic and STREAMINFO (4 + 4 + 34 bytes), then a last block of type 4.
    let mut out = flac[..42].to_vec();
    out[4] = 0;
    out.push(0x84);
    out.extend(&(comment.len() as u32).to_be_bytes()[1..]);
    out.extend(comment);
    out.extend(&flac[audio..]);
    out
}

#[tokio::test]
async fn replay_gain_comes_from_the_file() {
    let tmp = tempfile::tempdir().unwrap();
    let mut laptop = state(&tmp, "laptop");
    std::fs::write(tmp.path().join("laptop/rg.flac"), flac_with_replay_gain()).unwrap();
    let song = make_test_song("rg.flac", 1);
    laptop.database_proxy = Some(Arc::new(proxy_to(1)));
    let prepared = laptop.prepare_song(&song, None).await.unwrap();
    assert_eq!(prepared.song.replay_gain_track_gain, Some(-7.5));
    // A missing mount is left for the player to report.
    let missing = make_test_song("missing.flac", 1);
    assert!(laptop.prepare_song(&missing, None).await.is_ok());
}

/// MPD lists the tracks of `disc.cue` as `disc.cue/trackNNNN`.
#[tokio::test]
async fn external_cue_track_plays_the_file_its_sheet_names() {
    let tmp = tempfile::tempdir().unwrap();
    let mut laptop = state(&tmp, "laptop");
    laptop.database_proxy = Some(Arc::new(proxy_to(1)));
    let dir = tmp.path().join("laptop/cd");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("two.flac"), flac_with_replay_gain()).unwrap();
    std::fs::write(tmp.path().join("outside.flac"), flac_with_replay_gain()).unwrap();
    std::fs::write(
        dir.join("disc.cue"),
        "FILE \"one.flac\" WAVE\n TRACK 01 AUDIO\n INDEX 01 00:00:00\n\
         FILE \"two.flac\" WAVE\n TRACK 02 AUDIO\n INDEX 01 00:00:10\n\
         FILE \"../../outside.flac\" WAVE\n TRACK 03 AUDIO\n INDEX 01 00:00:00\n",
    )
    .unwrap();
    let mut song = make_test_song("cd/disc.cue/track0002", 2);
    song.range = Some((0.1, 0.0));
    assert_eq!(song.real_uri(), None);
    let prepared = laptop.prepare_song(&song, song.range).await.unwrap();
    assert!(
        prepared.resolved_path.ends_with("cd/two.flac"),
        "{}",
        prepared.resolved_path
    );
    assert_eq!(prepared.song.replay_gain_track_gain, Some(-7.5));

    let mut escaping = make_test_song("cd/disc.cue/track0003", 3);
    escaping.range = Some((0.0, 0.0));
    let prepared = laptop
        .prepare_song(&escaping, escaping.range)
        .await
        .unwrap();
    assert!(!prepared.resolved_path.as_str().contains("outside"));
}

/// Clients wait for the end of the job `update` returned, also when the
/// server found nothing new.
#[tokio::test]
async fn update_without_changes_still_completes() {
    let tmp = tempfile::tempdir().unwrap();
    let server = MpdTestServer::start_with_state(state(&tmp, "server")).await;
    let mut laptop = state(&tmp, "laptop");
    laptop.database_proxy = Some(Arc::new(proxy_to(server.port())));
    let mut events = laptop.event_bus.subscribe();
    let (shutdown, _) = broadcast::channel(1);
    rmpd_protocol::proxy::spawn(
        laptop.clone(),
        proxy_to(server.port()),
        shutdown.subscribe(),
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    while events.try_recv().is_ok() {}

    let resp = handle_update_command(&laptop, None, false).await;
    assert!(resp.starts_with("updating_db: "), "{resp}");
    let finished =
        async { while !matches!(events.recv().await.unwrap(), Event::DatabaseUpdateFinished) {} };
    tokio::time::timeout(Duration::from_secs(5), finished)
        .await
        .expect("no end reported");
    assert_eq!(laptop.status.read().await.updating_db, None);
    let _ = shutdown.send(());
}

#[tokio::test]
async fn scanning_again_completes_the_mirrored_rows() {
    let tmp = tempfile::tempdir().unwrap();
    let laptop = state(&tmp, "laptop");
    let music = tmp.path().join("laptop");
    std::fs::write(music.join("rg.flac"), flac_with_replay_gain()).unwrap();
    let mtime = std::fs::metadata(music.join("rg.flac"))
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut song = make_test_song("rg.flac", 1);
    song.last_modified = i64::try_from(mtime).unwrap();
    let mut track = make_test_song("cd/disc.cue/track0001", 1);
    track.range = Some((0.0, 0.0));
    db(&laptop)
        .mirror_local_library(&[song, track], &[])
        .unwrap();

    // What a start in `scan` mode does.
    assert_eq!(db(&laptop).remove_mirrored_cue_sheets().unwrap(), 1);
    rmpd_library::Scanner::new(laptop.event_bus.clone(), false)
        .scan_directory(&db(&laptop), &music)
        .unwrap();
    assert_eq!(paths(&laptop), ["rg.flac"]);
    let song = db(&laptop).get_song_by_path("rg.flac").unwrap().unwrap();
    assert_eq!(song.replay_gain_track_gain, Some(-7.5));
}

#[tokio::test]
async fn a_server_in_filesystem_mode_does_not_empty_the_copy() {
    let tmp = tempfile::tempdir().unwrap();
    let mut server_state = state(&tmp, "server");
    let music = tmp.path().join("server");
    std::fs::create_dir(music.join("dir")).unwrap();
    std::fs::write(music.join("top.flac"), flac_with_replay_gain()).unwrap();
    std::fs::write(music.join("dir/in.flac"), flac_with_replay_gain()).unwrap();
    server_state.set_database_mode(rmpd_core::config::DatabaseMode::Filesystem);
    let server = MpdTestServer::start_with_state(server_state).await;

    let laptop = state(&tmp, "laptop");
    db(&laptop)
        .add_song(&make_test_song("dir/in.flac", 1))
        .unwrap();
    let (shutdown, _) = broadcast::channel(1);
    rmpd_protocol::proxy::spawn(
        laptop.clone(),
        proxy_to(server.port()),
        shutdown.subscribe(),
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(paths(&laptop), ["dir/in.flac"]);
    let _ = shutdown.send(());
}

/// A server hangs up when one answer outgrows its output buffer.
#[tokio::test]
async fn asks_for_less_at_once_when_the_server_hangs_up() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let (read, mut write) = socket.split();
            let mut lines = BufReader::new(read).lines();
            let _ = write.write_all(b"OK MPD 0.24.0\n").await;
            let mut list: Option<String> = None;
            while let Ok(Some(line)) = lines.next_line().await {
                let answer = if line == "lsinfo" {
                    (0..20).map(|i| format!("directory: d{i}\n")).collect()
                } else if line.starts_with("count") {
                    "songs: 1\nplaytime: 1\n".to_owned()
                } else if let Some(dir) = line.strip_prefix("lsinfo ") {
                    format!("file: {}/a.flac\n", dir.trim_matches('"'))
                } else {
                    String::new()
                };
                match (&mut list, line.as_str()) {
                    (_, "command_list_ok_begin") => list = Some(String::new()),
                    (Some(out), "command_list_end") => {
                        if out.matches("file: ").count() > 4 {
                            break;
                        }
                        let _ = write.write_all(format!("{out}OK\n").as_bytes()).await;
                        list = None;
                    }
                    (Some(out), _) => out.push_str(&format!("{answer}list_OK\n")),
                    (None, l) if l.starts_with("idle") => {}
                    (None, _) => {
                        let _ = write.write_all(format!("{answer}OK\n").as_bytes()).await;
                    }
                }
            }
        }
    });
    let tmp = tempfile::tempdir().unwrap();
    let laptop = state(&tmp, "laptop");
    let (shutdown, _) = broadcast::channel(1);
    rmpd_protocol::proxy::spawn(laptop.clone(), proxy_to(port), shutdown.subscribe());
    wait_for("the copy", || paths(&laptop).len() == 20).await;
    let _ = shutdown.send(());
}

#[tokio::test]
async fn external_cue_track_shows_the_cover_next_to_its_sheet() {
    let tmp = tempfile::tempdir().unwrap();
    let mut laptop = state(&tmp, "laptop");
    laptop.database_proxy = Some(Arc::new(proxy_to(1)));
    let dir = tmp.path().join("laptop/cd");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("disc.flac"), flac_with_replay_gain()).unwrap();
    std::fs::write(dir.join("cover.jpg"), b"\xff\xd8\xff\xe0cover").unwrap();
    std::fs::write(
        dir.join("disc.cue"),
        "FILE \"disc.flac\" WAVE\n TRACK 01 AUDIO\n INDEX 01 00:00:00\n",
    )
    .unwrap();
    let uri = "cd/disc.cue/track0001";
    let art = handle_albumart_command(&laptop, uri, 0, 8192).await;
    assert!(
        art.as_bytes().starts_with(b"file: cd/cover.jpg\nsize: 9\n"),
        "{:?}",
        String::from_utf8_lossy(art.as_bytes())
    );
    let picture = handle_readpicture_command(&laptop, uri, 0, 8192).await;
    assert!(
        !picture.as_bytes().starts_with(b"ACK"),
        "{:?}",
        String::from_utf8_lossy(picture.as_bytes())
    );
}

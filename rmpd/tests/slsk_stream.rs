// SPDX-FileCopyrightText: 2026 Gianluca Boiano
// SPDX-License-Identifier: MIT OR Apache-2.0

//! End to end: an MPD client plays a file of a Soulseek peer through an orfd daemon.
//!
//! Needs the loopback fixture of the orf repository (`scripts/stream-fixture.sh start DIR`, which
//! prints `ORF_FIXTURE_URL`, `ORF_FIXTURE_KEY`, `ORF_FIXTURE_USER` and `ORF_FIXTURE_FILE`):
//!
//! ```text
//! eval "$(scripts/stream-fixture.sh start /tmp/fixture)"
//! cargo test -p rmpd --test slsk_stream -- --ignored
//! ```

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Daemon {
    child: Child,
    _home: tempfile::TempDir,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Client {
    reader: BufReader<TcpStream>,
}

impl Client {
    fn connect(port: u16) -> Self {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match TcpStream::connect(("127.0.0.1", port)) {
                Ok(stream) => {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(60)))
                        .unwrap();
                    let mut reader = BufReader::new(stream);
                    let mut greeting = String::new();
                    reader.read_line(&mut greeting).unwrap();
                    assert!(greeting.starts_with("OK MPD"), "{greeting}");
                    return Self { reader };
                }
                Err(e) => {
                    assert!(Instant::now() < deadline, "rmpd did not listen: {e}");
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }

    /// Sends `command` and returns the response lines up to `OK` (an `ACK` is an error).
    fn command(&mut self, command: &str) -> Result<Vec<String>, String> {
        writeln!(self.reader.get_mut(), "{command}").unwrap();
        let mut lines = Vec::new();
        loop {
            let mut line = String::new();
            assert!(
                self.reader.read_line(&mut line).unwrap() > 0,
                "connection closed"
            );
            let line = line.trim_end().to_owned();
            if line == "OK" {
                return Ok(lines);
            }
            if line.starts_with("ACK") {
                return Err(line);
            }
            lines.push(line);
        }
    }

    fn status(&mut self) -> std::collections::HashMap<String, String> {
        self.command("status")
            .unwrap()
            .into_iter()
            .filter_map(|l| {
                l.split_once(": ")
                    .map(|(k, v)| (k.to_owned(), v.to_owned()))
            })
            .collect()
    }

    fn elapsed(&mut self) -> f64 {
        self.status()
            .get("elapsed")
            .and_then(|e| e.parse().ok())
            .unwrap_or(0.0)
    }

    /// Waits for the playback position to pass `seconds`.
    fn wait_elapsed(&mut self, seconds: f64, what: &str) -> f64 {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let status = self.status();
            let elapsed: f64 = status
                .get("elapsed")
                .and_then(|e| e.parse().ok())
                .unwrap_or(0.0);
            if status.get("state").map(String::as_str) == Some("play") && elapsed >= seconds {
                return elapsed;
            }
            assert!(
                Instant::now() < deadline,
                "{what}: still at {elapsed}s ({status:?})"
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn start_daemon(port: u16, orfd: &str, key: &str) -> Daemon {
    let home = tempfile::tempdir().unwrap();
    let music = home.path().join("music");
    std::fs::create_dir(&music).unwrap();
    let config = home.path().join("rmpd.toml");
    std::fs::write(
        &config,
        format!(
            r#"
[general]
music_directory = "{music}"
db_file = "{db}"
state_file = "{state}"
playlist_directory = "{playlists}"

[network]
bind_address = "127.0.0.1"
port = {port}
zeroconf_enabled = false
media_controls = false

[[output]]
name = "Null"
type = "null"
enabled = true

[stream.soulseek]
url = "{orfd}"
api_key = "{key}"
"#,
            music = music.display(),
            db = home.path().join("db").display(),
            state = home.path().join("state").display(),
            playlists = home.path().join("playlists").display(),
        ),
    )
    .unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_rmpd"))
        .arg("--config")
        .arg(&config)
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join("config"))
        .env("XDG_DATA_HOME", home.path().join("data"))
        .env("XDG_STATE_HOME", home.path().join("state-home"))
        .env("XDG_CACHE_HOME", home.path().join("cache"))
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("rmpd starts");
    Daemon { child, _home: home }
}

#[test]
#[ignore = "needs the orf stream fixture (ORF_FIXTURE_*)"]
fn a_soulseek_file_plays_and_seeks_from_an_mpd_client() {
    let var = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"));
    let port = free_port();
    let _daemon = start_daemon(port, &var("ORF_FIXTURE_URL"), &var("ORF_FIXTURE_KEY"));
    let mut mpd = Client::connect(port);

    let handlers = mpd.command("urlhandlers").unwrap();
    assert!(
        handlers.iter().any(|l| l == "handler: slsk://"),
        "{handlers:?}"
    );

    // The fixture's peer shares one folder, `fixture`, holding the file.
    let uri = format!(
        "slsk://{}/fixture\\{}",
        var("ORF_FIXTURE_USER"),
        var("ORF_FIXTURE_FILE")
    );
    // A quoted MPD argument escapes `\` and `"`: Soulseek paths separate folders with `\`.
    let quoted = uri.replace('\\', "\\\\");
    mpd.command(&format!("add \"{quoted}\""))
        .expect("add accepts a slsk:// URI");
    mpd.command("play").unwrap();

    let first = mpd.wait_elapsed(1.0, "playback does not start");
    let later = mpd.wait_elapsed(first + 1.0, "playback does not advance");
    assert!(later > first);

    // The fixture's tone lasts 20 s: seeking past what is likely buffered must land there.
    mpd.command("seekcur 15").expect("seek is accepted");
    let after = mpd.wait_elapsed(15.0, "the seek does not land");
    assert!(after < 20.0, "seeked to {after}");
    // Back to the start.
    mpd.command("seekcur 2").expect("seek back is accepted");
    let back = mpd.elapsed();
    assert!(back < 10.0, "seeked back to {back}");
}

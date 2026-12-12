use lofty::config::WriteOptions;
use lofty::prelude::{Accessor, ItemKey, TagExt};
use lofty::tag::{Tag, TagType};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use tempfile::TempDir;

fn write_wav(
    path: &Path,
    secs: u32,
    title: &str,
    artist: &str,
    album: &str,
    work: Option<&str>,
    track: u32,
) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let sample_rate: u32 = 44_100;
    let num_frames = sample_rate * secs;
    let data_len = num_frames * 4;
    let riff_len = 36 + data_len;

    let mut f = File::create(path).unwrap();
    f.write_all(b"RIFF").unwrap();
    f.write_all(&riff_len.to_le_bytes()).unwrap();
    f.write_all(b"WAVE").unwrap();
    f.write_all(b"fmt ").unwrap();
    f.write_all(&16u32.to_le_bytes()).unwrap();
    f.write_all(&1u16.to_le_bytes()).unwrap();
    f.write_all(&2u16.to_le_bytes()).unwrap();
    f.write_all(&sample_rate.to_le_bytes()).unwrap();
    f.write_all(&(sample_rate * 4).to_le_bytes()).unwrap();
    f.write_all(&4u16.to_le_bytes()).unwrap();
    f.write_all(&16u16.to_le_bytes()).unwrap();
    f.write_all(b"data").unwrap();
    f.write_all(&data_len.to_le_bytes()).unwrap();
    f.write_all(&vec![0u8; data_len as usize]).unwrap();
    drop(f);

    let mut tag = Tag::new(TagType::Id3v2);
    tag.set_title(title.to_string());
    tag.set_artist(artist.to_string());
    tag.set_album(album.to_string());
    tag.set_track(track);
    tag.insert_text(ItemKey::AlbumArtist, artist.to_string());
    tag.insert_text(ItemKey::RecordingDate, "1981".to_string());
    if let Some(w) = work {
        tag.insert_text(ItemKey::Work, w.to_string());
    }
    tag.save_to_path(path, WriteOptions::default()).unwrap();
}

#[test]
fn cli_playback_daemon_auto_spawn_events_and_resume_persistence() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("music");
    let db = dir.path().join("library.db");
    let sock = dir.path().join("clio.sock");
    let cfg = dir.path().join("config.toml");

    fs::write(&cfg, format!("[library]\nroot = \"{}\"\n", root.display())).unwrap();
    write_wav(
        &root.join("Gould/01 Aria.wav"),
        30,
        "Aria",
        "Glenn Gould",
        "Goldberg Variations",
        Some("BWV 988"),
        1,
    );
    write_wav(
        &root.join("Gould/02 Var 1.wav"),
        30,
        "Variation 1",
        "Glenn Gould",
        "Goldberg Variations",
        Some("BWV 988"),
        2,
    );

    let bin = env!("CARGO_BIN_EXE_clio");
    let base = [
        "--config",
        cfg.to_str().unwrap(),
        "--db",
        db.to_str().unwrap(),
        "--socket",
        sock.to_str().unwrap(),
    ];

    // 1. Scan library
    let scan = Command::new(bin).args(base).arg("scan").output().unwrap();
    assert!(
        scan.status.success(),
        "{}",
        String::from_utf8_lossy(&scan.stderr)
    );

    // 2. `clio play` auto-spawns the daemon cleanly with NullBackend + no MPRIS
    let play = Command::new(bin)
        .env("CLIO_NULL_BACKEND", "1")
        .env("CLIO_NO_MPRIS", "1")
        .args(base)
        .args(["--json", "play", "goldberg"])
        .output()
        .unwrap();
    assert!(
        play.status.success(),
        "{}",
        String::from_utf8_lossy(&play.stderr)
    );
    let snap: serde_json::Value = serde_json::from_slice(&play.stdout).unwrap();
    assert_eq!(snap["state"], "playing");
    assert_eq!(snap["queue_len"], 2);
    assert_eq!(snap["current"]["title"], "Aria");

    // 3. Subscribe to `clio events --jsonl` and verify immediate snapshot + live push on pause
    let mut events_child = Command::new(bin)
        .env("CLIO_NULL_BACKEND", "1")
        .env("CLIO_NO_MPRIS", "1")
        .args(base)
        .args(["events", "--jsonl"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(events_child.stdout.take().unwrap());
    let mut first_line = String::new();
    reader.read_line(&mut first_line).unwrap();
    let ev1: serde_json::Value = serde_json::from_str(&first_line).unwrap();
    assert_eq!(ev1["event"], "state");
    assert_eq!(ev1["snapshot"]["state"], "playing");

    // Seek to 12s, set volume to 75%, then pause
    let seek = Command::new(bin)
        .args(base)
        .args(["--json", "seek", "12"])
        .output()
        .unwrap();
    assert!(seek.status.success());
    let vol = Command::new(bin)
        .args(base)
        .args(["--json", "volume", "75"])
        .output()
        .unwrap();
    assert!(vol.status.success());
    let pause = Command::new(bin)
        .args(base)
        .args(["--json", "pause"])
        .output()
        .unwrap();
    assert!(pause.status.success());

    // Confirm event stream saw the state updates.
    let mut saw_paused = false;
    for _ in 0..8 {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap() == 0 {
            break;
        }
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        if v["event"] == "state" && v["snapshot"]["state"] == "paused" {
            saw_paused = true;
            let pos = v["snapshot"]["position_ms"].as_u64().unwrap();
            assert!(
                (12_000..=15_000).contains(&pos),
                "expected paused position near 12000ms, got {pos}"
            );
            break;
        }
    }
    assert!(saw_paused, "expected paused event on JSONL stream");
    let _ = events_child.kill();
    let _ = events_child.wait();

    // 4. Advance to next track, then shut down daemon cleanly
    let next = Command::new(bin)
        .args(base)
        .args(["--json", "next"])
        .output()
        .unwrap();
    assert!(next.status.success());
    let next_snap: serde_json::Value = serde_json::from_slice(&next.stdout).unwrap();
    assert_eq!(next_snap["current"]["title"], "Variation 1");

    let stop_daemon = Command::new(bin)
        .args(base)
        .args(["daemon", "--stop"])
        .output()
        .unwrap();
    assert!(stop_daemon.status.success());

    // 5. Auto-spawn a fresh daemon and verify persisted queue, cursor, and volume survived!
    let status = Command::new(bin)
        .env("CLIO_NULL_BACKEND", "1")
        .env("CLIO_NO_MPRIS", "1")
        .args(base)
        .args(["--json", "status"])
        .output()
        .unwrap();
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    let restored: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(restored["state"], "paused");
    assert_eq!(restored["current"]["title"], "Variation 1");
    assert_eq!(restored["queue_len"], 2);
    assert!((restored["volume"].as_f64().unwrap() - 0.75).abs() < 0.01);

    let _ = Command::new(bin)
        .args(base)
        .args(["daemon", "--stop"])
        .output();
}

#[test]
fn mpv_ipc_backend_plays_and_pauses_when_mpv_installed() {
    if Command::new("mpv").arg("--version").output().is_err() {
        return;
    }
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("music");
    let db = dir.path().join("library.db");
    let sock = dir.path().join("mpv-test.sock");
    let cfg = dir.path().join("config.toml");

    fs::write(&cfg, format!("[library]\nroot = \"{}\"\n", root.display())).unwrap();
    write_wav(
        &root.join("Tone/01 Sine.wav"),
        5,
        "Sine",
        "Tester",
        "Check",
        None,
        1,
    );

    let bin = env!("CARGO_BIN_EXE_clio");
    let base = [
        "--config",
        cfg.to_str().unwrap(),
        "--db",
        db.to_str().unwrap(),
        "--socket",
        sock.to_str().unwrap(),
    ];

    assert!(
        Command::new(bin)
            .args(base)
            .arg("scan")
            .status()
            .unwrap()
            .success()
    );

    // Launch real mpv with `--ao=null` so playback works headlessly with zero speakers.
    let play = Command::new(bin)
        .env("CLIO_MPV_AO", "null")
        .env("CLIO_NO_MPRIS", "1")
        .args(base)
        .args(["--json", "play", "sine"])
        .output()
        .unwrap();
    assert!(
        play.status.success(),
        "{}",
        String::from_utf8_lossy(&play.stderr)
    );
    let snap: serde_json::Value = serde_json::from_slice(&play.stdout).unwrap();
    assert_eq!(snap["backend"], "mpv");
    assert_eq!(snap["state"], "playing");

    let pause = Command::new(bin)
        .args(base)
        .args(["--json", "pause"])
        .output()
        .unwrap();
    assert!(pause.status.success());
    let paused: serde_json::Value = serde_json::from_slice(&pause.stdout).unwrap();
    assert_eq!(paused["state"], "paused");

    let stop = Command::new(bin)
        .args(base)
        .args(["daemon", "--stop"])
        .output()
        .unwrap();
    assert!(stop.status.success());
}

#[test]
fn queue_edit_flags_reject_invalid_combinations_at_parse_time() {
    let bin = env!("CARGO_BIN_EXE_clio");
    for args in [
        &["queue", "--move", "2"][..],
        &["queue", "--to", "1"],
        &["queue", "--remove", "0"],
        &["queue", "--remove", "1", "--clear"],
        &["queue", "--move", "1", "--to", "2", "--shuffle"],
        &["queue", "--remove", "1", "--move", "2", "--to", "3"],
    ] {
        let out = Command::new(bin).args(args).output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "{args:?} should be a usage error"
        );
    }
}

#[test]
fn cli_queue_move_and_remove_follow_the_current_entry() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("music");
    let db = dir.path().join("library.db");
    let sock = dir.path().join("clio.sock");
    let cfg = dir.path().join("config.toml");
    fs::write(&cfg, format!("[library]\nroot = \"{}\"\n", root.display())).unwrap();
    for (n, title) in ["Alpha", "Bravo", "Charlie"].into_iter().enumerate() {
        write_wav(
            &root.join(format!("Trio/{:02} {title}.wav", n + 1)),
            5,
            title,
            "Tester",
            "Trio",
            None,
            n as u32 + 1,
        );
    }

    let bin = env!("CARGO_BIN_EXE_clio");
    let clio = |args: &[&str]| {
        Command::new(bin)
            .env("CLIO_NULL_BACKEND", "1")
            .env("CLIO_NO_MPRIS", "1")
            .args(["--config", cfg.to_str().unwrap()])
            .args(["--db", db.to_str().unwrap()])
            .args(["--socket", sock.to_str().unwrap()])
            .args(args)
            .output()
            .unwrap()
    };
    let queue = |args: &[&str]| -> (Vec<String>, serde_json::Value) {
        let out = clio(&[&["--json", "queue"], args].concat());
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let titles = v["queue"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["title"].as_str().unwrap().to_string())
            .collect();
        (titles, v["snapshot"].clone())
    };

    assert!(clio(&["scan"]).status.success());
    assert!(clio(&["play", "trio"]).status.success());

    // Moving another entry past the playing one keeps the cursor on it.
    let (titles, snap) = queue(&["--move", "3", "--to", "1"]);
    assert_eq!(titles, ["Charlie", "Alpha", "Bravo"]);
    assert_eq!(
        (snap["cursor"].as_u64(), snap["current"]["title"].as_str()),
        (Some(1), Some("Alpha"))
    );

    // Removing an entry before it shifts the cursor and leaves playback alone.
    let (titles, snap) = queue(&["--remove", "1"]);
    assert_eq!(titles, ["Alpha", "Bravo"]);
    assert_eq!(
        (snap["cursor"].as_u64(), snap["state"].as_str()),
        (Some(0), Some("playing"))
    );

    // Removing the playing entry moves playback on to the next one.
    let (titles, snap) = queue(&["--remove", "1"]);
    assert_eq!(titles, ["Bravo"]);
    assert_eq!(snap["current"]["title"], "Bravo");
    assert_eq!(snap["state"], "playing");

    // Removing the last one stops.
    let (titles, snap) = queue(&["--remove", "1"]);
    assert!(titles.is_empty());
    assert_eq!(snap["state"], "stopped");
    assert!(snap["current"].is_null());

    let missing = clio(&["queue", "--remove", "1"]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("no queue entry at position 1"));

    let _ = clio(&["daemon", "--stop"]);
}

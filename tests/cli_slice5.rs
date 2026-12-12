use lofty::config::WriteOptions;
use lofty::file::AudioFile;
use lofty::flac::FlacFile;
use lofty::tag::{Accessor, ItemKey, Tag, TagType};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::tempdir;

fn write_synthetic_flac(
    path: &Path,
    title: &str,
    artist: &str,
    album: &str,
    album_artist: &str,
    track: u32,
    year: u32,
) {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"fLaC");
    bytes.push(0x80);
    bytes.extend_from_slice(&[0x00, 0x00, 0x22]);
    let mut streaminfo = [0u8; 34];
    streaminfo[0..2].copy_from_slice(&4096u16.to_be_bytes());
    streaminfo[2..4].copy_from_slice(&4096u16.to_be_bytes());
    let sr_ch_bps_samples: u64 =
        (44_100u64 << 44) | (1u64 << 41) | (15u64 << 36) | (44_100u64 * 90);
    streaminfo[10..18].copy_from_slice(&sr_ch_bps_samples.to_be_bytes());
    bytes.extend_from_slice(&streaminfo);
    bytes.extend_from_slice(&[0xFF, 0xF8, 0x69, 0x18, 0x00, 0x00, 0x00, 0x00]);

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();

    let mut flac = FlacFile::read_from(&mut fs::File::open(path).unwrap(), Default::default())
        .expect("parse synthetic flac");
    let mut tag = Tag::new(TagType::VorbisComments);
    tag.set_title(title.to_string());
    tag.set_artist(artist.to_string());
    tag.set_album(album.to_string());
    tag.insert_text(ItemKey::AlbumArtist, album_artist.to_string());
    tag.set_track(track);
    tag.insert_text(ItemKey::RecordingDate, year.to_string());
    flac.set_vorbis_comments(tag.into());
    flac.save_to_path(path, WriteOptions::default())
        .expect("save flac tags");
}

fn clio_cmd(root: &Path, db: &Path, sock: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_clio"));
    cmd.arg("--root")
        .arg(root)
        .arg("--db")
        .arg(db)
        .arg("--socket")
        .arg(sock)
        .env("CLIO_NULL_BACKEND", "1")
        .env("CLIO_NO_MPRIS", "1")
        .env("TERN_TSP", "0");
    cmd
}

#[test]
fn cli_slice5_tsp_fallback_player_and_targeted_play() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("music");
    let db = tmp.path().join("library.db");
    let sock = tmp.path().join("clio.sock");

    write_synthetic_flac(
        &root.join("Soundtracks/Games/T/Tyranny/01 Terratus.flac"),
        "Terratus",
        "Justin Bell",
        "Tyranny",
        "Justin Bell",
        1,
        2016,
    );
    write_synthetic_flac(
        &root.join("Soundtracks/Games/T/Tyranny/02 Tunon.flac"),
        "Tunon",
        "Justin Bell",
        "Tyranny",
        "Justin Bell",
        2,
        2016,
    );
    write_synthetic_flac(
        &root.join("Artists/B/Bach/Goldberg/01 Aria.flac"),
        "Aria",
        "Glenn Gould",
        "Goldberg Variations",
        "Johann Sebastian Bach",
        1,
        1981,
    );

    // 1. Scan library.
    let scan = clio_cmd(&root, &db, &sock)
        .arg("scan")
        .output()
        .expect("run scan");
    assert!(
        scan.status.success(),
        "{:?}",
        String::from_utf8_lossy(&scan.stderr)
    );

    // 2. Verify plain TSP fallback on `ls`, `ls --albums`, and `show` with `TERN_TSP=0`.
    let ls_plain = clio_cmd(&root, &db, &sock).arg("ls").output().unwrap();
    assert!(ls_plain.status.success());
    let ls_text = String::from_utf8_lossy(&ls_plain.stdout);
    assert!(ls_text.contains("Terratus"));
    assert!(ls_text.contains("Aria"));

    let show_plain = clio_cmd(&root, &db, &sock)
        .args(["show", "tyranny"])
        .output()
        .unwrap();
    assert!(show_plain.status.success());
    assert!(String::from_utf8_lossy(&show_plain.stdout).contains("Justin Bell — Tyranny"));

    // 3. Look up exact release & track IDs via JSON (same contract Tern's `cx:pick` uses).
    let rels_out = clio_cmd(&root, &db, &sock)
        .args(["ls", "--albums", "--json"])
        .output()
        .unwrap();
    assert!(rels_out.status.success());
    let rels: Vec<Value> = serde_json::from_slice(&rels_out.stdout).unwrap();
    let tyranny_id = rels
        .iter()
        .find(|r| r["title"] == "Tyranny")
        .and_then(|r| r["id"].as_i64())
        .expect("tyranny release id");

    let tracks_out = clio_cmd(&root, &db, &sock)
        .args(["ls", "--json", "aria"])
        .output()
        .unwrap();
    assert!(tracks_out.status.success());
    let tracks: Vec<Value> = serde_json::from_slice(&tracks_out.stdout).unwrap();
    let aria_id = tracks[0]["id"].as_i64().expect("aria track id");

    // 4. Play exact release by ID, then append exact track by ID.
    let play_rel = clio_cmd(&root, &db, &sock)
        .args(["play", "--release", &tyranny_id.to_string(), "--json"])
        .output()
        .unwrap();
    assert!(
        play_rel.status.success(),
        "{}",
        String::from_utf8_lossy(&play_rel.stderr)
    );
    let snap: Value = serde_json::from_slice(&play_rel.stdout).unwrap();
    assert_eq!(snap["state"], "playing");
    assert_eq!(snap["queue_len"], 2);
    assert_eq!(snap["current"]["title"], "Terratus");

    let append_tr = clio_cmd(&root, &db, &sock)
        .args([
            "play",
            "--track",
            &aria_id.to_string(),
            "--append",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(append_tr.status.success());
    let snap2: Value = serde_json::from_slice(&append_tr.stdout).unwrap();
    assert_eq!(snap2["queue_len"], 3);

    // 5. `clio player` with `TERN_TSP=0` renders a clean plain-text snapshot and exits 0.
    let player_plain = clio_cmd(&root, &db, &sock)
        .args(["player", "tyranny"])
        .output()
        .unwrap();
    assert!(
        player_plain.status.success(),
        "{}",
        String::from_utf8_lossy(&player_plain.stderr)
    );
    let player_text = String::from_utf8_lossy(&player_plain.stdout);
    assert!(player_text.contains("Clio"));
    assert!(player_text.contains("Terratus"));
    assert!(player_text.contains("Tyranny"));

    // 6. `clio player --json` returns snapshot + queue + filtered releases.
    let player_json = clio_cmd(&root, &db, &sock)
        .args(["player", "--json", "bach"])
        .output()
        .unwrap();
    assert!(player_json.status.success());
    let pj: Value = serde_json::from_slice(&player_json.stdout).unwrap();
    assert_eq!(pj["snapshot"]["state"], "playing");
    assert_eq!(pj["queue"].as_array().unwrap().len(), 3);
    assert_eq!(pj["releases"].as_array().unwrap().len(), 1);
    assert_eq!(pj["releases"][0]["title"], "Goldberg Variations");

    // 7. Stop daemon cleanly.
    let stop = clio_cmd(&root, &db, &sock)
        .args(["daemon", "--stop"])
        .output()
        .unwrap();
    assert!(stop.status.success());
}

#[test]
fn tern_plugin_manifest_and_entries_are_valid() {
    let plugin_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tern");
    let manifest_raw = fs::read_to_string(plugin_dir.join("plugin.toml")).unwrap();
    let manifest: toml::Value = toml::from_str(&manifest_raw).expect("valid plugin.toml");

    assert_eq!(manifest["schema"].as_integer(), Some(1));
    assert_eq!(manifest["id"].as_str(), Some("clio"));
    let host = manifest["host"].as_str().expect("host entry");
    let window = manifest["window"].as_str().expect("window entry");

    let host_src = fs::read_to_string(plugin_dir.join(host)).expect("host.luau exists");
    let window_src = fs::read_to_string(plugin_dir.join(window)).expect("window.luau exists");
    assert!(host_src.contains("tern.chrome.widget(\"now-playing\""));
    assert!(host_src.contains("tern.block.define(\"player\""));
    assert!(host_src.contains("tern.process.spawn"));
    assert!(window_src.contains("pick-play"));
    assert!(window_src.contains("cx:pick"));

    let blocks = manifest["blocks"].as_array().expect("blocks declared");
    assert!(blocks.iter().any(|b| b["id"].as_str() == Some("player")));

    // Guard against Lua/Luau reserved keywords used as unquoted field names or dot-properties.
    let kw_re = regex::Regex::new(
        r"(?m)(?:\.(?:and|break|do|else|elseif|end|false|for|function|if|in|local|nil|not|or|repeat|return|then|true|until|while)\b|^\s*(?:and|break|do|else|elseif|end|false|for|function|if|in|local|nil|not|or|repeat|return|then|true|until|while)\s*:)",
    )
    .unwrap();
    for (name, src) in [(host, &host_src), (window, &window_src)] {
        assert!(
            !kw_re.is_match(src),
            "{name} uses a reserved Luau keyword as an unquoted field or dot-property"
        );
    }
}

use lofty::config::WriteOptions;
use lofty::prelude::{Accessor, ItemKey, TagExt};
use lofty::tag::{ItemValue, Tag, TagItem, TagType};
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

fn write_minimal_flac(path: &Path) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut bytes = Vec::with_capacity(42);
    bytes.extend_from_slice(b"fLaC");
    bytes.extend_from_slice(&[0x80, 0x00, 0x00, 0x22]);
    bytes.extend_from_slice(&4096u16.to_be_bytes());
    bytes.extend_from_slice(&4096u16.to_be_bytes());
    bytes.extend_from_slice(&[0; 6]);
    let packed: u64 = (44_100u64 << 44) | (1u64 << 41) | (15u64 << 36) | (44_100u64 * 120);
    bytes.extend_from_slice(&packed.to_be_bytes());
    bytes.extend_from_slice(&[0; 16]);
    let mut f = File::create(path).unwrap();
    f.write_all(&bytes).unwrap();
}

#[test]
fn cli_scan_ls_and_show_end_to_end() {
    let dir = TempDir::new().unwrap();
    let music_root = dir.path().join("music");
    let db_path = dir.path().join("library.db");

    // Track 1: Game soundtrack in NAS depth-5 layout
    let ost = music_root.join("Soundtracks/Games/T/Tyranny/01 Terratus.flac");
    write_minimal_flac(&ost);
    let mut t1 = Tag::new(TagType::VorbisComments);
    t1.set_title("Terratus".to_string());
    t1.set_artist("Justin E. Bell".to_string());
    t1.set_album("Tyranny Official Soundtrack".to_string());
    t1.set_track(1);
    t1.insert_text(ItemKey::AlbumArtist, "Justin E. Bell".to_string());
    t1.insert_text(ItemKey::Composer, "Justin E. Bell".to_string());
    t1.insert_text(ItemKey::RecordingDate, "2016".to_string());
    t1.save_to_path(&ost, WriteOptions::default()).unwrap();
    fs::write(ost.parent().unwrap().join("cover.jpg"), b"jpg").unwrap();

    // Track 2: Classical work with accented performer
    let classical = music_root.join("Artists/O/Olafsson/Bach/01 Aria.flac");
    write_minimal_flac(&classical);
    let mut t2 = Tag::new(TagType::VorbisComments);
    t2.set_title("Goldberg Variations: Aria".to_string());
    t2.set_artist("Víkingur Ólafsson".to_string());
    t2.set_album("Goldberg Variations".to_string());
    t2.set_track(1);
    t2.insert_text(ItemKey::AlbumArtist, "Víkingur Ólafsson".to_string());
    t2.insert_text(ItemKey::Composer, "Johann Sebastian Bach".to_string());
    t2.insert_text(ItemKey::Work, "Goldberg Variations, BWV 988".to_string());
    t2.insert_text(ItemKey::Movement, "Aria".to_string());
    t2.insert_text(ItemKey::RecordingDate, "2023".to_string());
    t2.push(TagItem::new(
        ItemKey::Performer,
        ItemValue::Text("Víkingur Ólafsson (piano)".to_string()),
    ));
    t2.save_to_path(&classical, WriteOptions::default())
        .unwrap();

    let bin = env!("CARGO_BIN_EXE_clio");

    // 1. Scan library
    let scan_out = Command::new(bin)
        .args(["--db", db_path.to_str().unwrap(), "--json", "scan"])
        .arg(&music_root)
        .output()
        .unwrap();
    assert!(
        scan_out.status.success(),
        "scan stderr: {}",
        String::from_utf8_lossy(&scan_out.stderr)
    );
    let scan_json: serde_json::Value = serde_json::from_slice(&scan_out.stdout).unwrap();
    assert_eq!(scan_json["scanned_files"], 2);
    assert_eq!(scan_json["added"], 2);
    assert_eq!(scan_json["errors"].as_array().unwrap().len(), 0);

    // 2. Query accent-insensitively (`olafsson` matches `Víkingur Ólafsson`)
    let ls_out = Command::new(bin)
        .args([
            "--db",
            db_path.to_str().unwrap(),
            "--json",
            "ls",
            "olafsson",
            "composer:bach",
            "work:goldberg",
        ])
        .output()
        .unwrap();
    assert!(ls_out.status.success());
    let rows: serde_json::Value = serde_json::from_slice(&ls_out.stdout).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["idiom"], "classical");

    // 3. List albums filtered by inferred NAS attr `soundtrack:game`
    let albums_out = Command::new(bin)
        .args([
            "--db",
            db_path.to_str().unwrap(),
            "--json",
            "ls",
            "--albums",
            "soundtrack:game",
        ])
        .output()
        .unwrap();
    assert!(albums_out.status.success());
    let albums: serde_json::Value = serde_json::from_slice(&albums_out.stdout).unwrap();
    assert_eq!(albums.as_array().unwrap().len(), 1);
    assert_eq!(albums[0]["title"], "Tyranny Official Soundtrack");
    assert_eq!(albums[0]["idiom"], "score");

    // 4. Show release details (plain text smoke check)
    let show_out = Command::new(bin)
        .args(["--db", db_path.to_str().unwrap(), "show", "tyranny"])
        .output()
        .unwrap();
    assert!(show_out.status.success());
    let stdout = String::from_utf8_lossy(&show_out.stdout);
    assert!(stdout.contains("Justin E. Bell — Tyranny Official Soundtrack (2016)"));
    assert!(stdout.contains("attrs: soundtrack=game"));
    assert!(stdout.contains("art: Soundtracks/Games/T/Tyranny/cover.jpg"));
}

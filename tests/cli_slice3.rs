use lofty::config::WriteOptions;
use lofty::prelude::{Accessor, ItemKey, TagExt};
use lofty::tag::{Tag, TagType};
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

fn write_minimal_flac(path: &Path) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut bytes = Vec::with_capacity(50);
    bytes.extend_from_slice(b"fLaC");
    bytes.extend_from_slice(&[0x80, 0x00, 0x00, 0x22]);
    bytes.extend_from_slice(&4096u16.to_be_bytes());
    bytes.extend_from_slice(&4096u16.to_be_bytes());
    bytes.extend_from_slice(&[0; 6]);
    let packed: u64 = (44_100u64 << 44) | (1u64 << 41) | (15u64 << 36) | (44_100u64 * 90);
    bytes.extend_from_slice(&packed.to_be_bytes());
    bytes.extend_from_slice(&[0; 16]);
    bytes.extend_from_slice(&[0xFF, 0xF8, 0x69, 0x04, 0x00, 0x00, 0x00, 0x00]);
    let mut f = File::create(path).unwrap();
    f.write_all(&bytes).unwrap();
}

#[test]
fn cli_import_review_and_undo_end_to_end() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("library");
    let incoming = dir.path().join("incoming/tyranny");
    let db = dir.path().join("library.db");
    let cfg = dir.path().join("config.toml");

    fs::create_dir_all(&root).unwrap();
    fs::write(
        &cfg,
        format!(
            "[library]\nroot = \"{}\"\npreset = \"nas-depth5\"\nasciify_paths = true\n",
            root.display()
        ),
    )
    .unwrap();

    let src_track = incoming.join("01 Terratus.flac");
    write_minimal_flac(&src_track);
    let mut t = Tag::new(TagType::VorbisComments);
    t.set_title("Terratus".to_string());
    t.set_artist("Justin E. Bell".to_string());
    t.set_album("Tyranny".to_string());
    t.set_track(1);
    t.insert_text(ItemKey::AlbumArtist, "Justin E. Bell".to_string());
    t.insert_text(ItemKey::RecordingDate, "2016".to_string());
    t.save_to_path(&src_track, WriteOptions::default()).unwrap();
    fs::write(incoming.join("cover.jpg"), [0xFF, 0xD8, 0xFF, 0xE0]).unwrap();

    let bin = env!("CARGO_BIN_EXE_clio");
    let base = [
        "--config",
        cfg.to_str().unwrap(),
        "--db",
        db.to_str().unwrap(),
    ];

    // 1. Offline import queues the unmatched release without blocking.
    let imp = Command::new(bin)
        .args(base)
        .args([
            "--json",
            "import",
            "--offline",
            "--no-fingerprint",
            "-s",
            "soundtrack=game",
        ])
        .arg(&incoming)
        .output()
        .unwrap();
    assert!(
        imp.status.success(),
        "{}",
        String::from_utf8_lossy(&imp.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&imp.stdout).unwrap();
    assert_eq!(report["imported"].as_array().unwrap().len(), 0);
    assert_eq!(report["queued"].as_array().unwrap().len(), 1);
    let review_id = report["queued"][0]["review_id"].as_i64().unwrap();

    // 2. `clio review --list` shows the queued item.
    let list = Command::new(bin)
        .args(base)
        .args(["--json", "review", "--list"])
        .output()
        .unwrap();
    assert!(list.status.success());
    let items: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(items.as_array().unwrap().len(), 1);
    assert_eq!(items[0]["id"], review_id);

    // 3. Accept as-is through `clio review --as-is <id>` -> reflinks into NAS layout + copies cover!
    let apply = Command::new(bin)
        .args(base)
        .args(["--json", "review", "--as-is", &review_id.to_string()])
        .output()
        .unwrap();
    assert!(
        apply.status.success(),
        "{}",
        String::from_utf8_lossy(&apply.stderr)
    );
    let dest = root.join("Soundtracks/Games/T/Tyranny/01 Terratus.flac");
    let dest_cover = root.join("Soundtracks/Games/T/Tyranny/cover.jpg");
    assert!(dest.is_file());
    assert!(dest_cover.is_file());
    // Original incoming file remains intact (reflink/copy default).
    assert!(src_track.is_file());

    // 4. Undo removes imported library copy, cover, and DB rows cleanly.
    let undo = Command::new(bin).args(base).arg("undo").output().unwrap();
    assert!(
        undo.status.success(),
        "{}",
        String::from_utf8_lossy(&undo.stderr)
    );
    assert!(!dest.exists());
    assert!(!dest_cover.exists());
    assert!(src_track.is_file());

    let ls = Command::new(bin)
        .args(base)
        .args(["--json", "ls"])
        .output()
        .unwrap();
    let rows: serde_json::Value = serde_json::from_slice(&ls.stdout).unwrap();
    assert!(rows.as_array().unwrap().is_empty());

    // 5. The undone import put its review item back in the queue.
    let list = Command::new(bin)
        .args(base)
        .args(["--json", "review", "--list"])
        .output()
        .unwrap();
    assert!(list.status.success());
    let items: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(items.as_array().unwrap().len(), 1);
    assert_eq!(items[0]["id"], review_id);
    assert_eq!(items[0]["status"], "pending");

    // 6. ...and it applies again.
    let again = Command::new(bin)
        .args(base)
        .args(["--json", "review", "--as-is", &review_id.to_string()])
        .output()
        .unwrap();
    assert!(
        again.status.success(),
        "{}",
        String::from_utf8_lossy(&again.stderr)
    );
    assert!(dest.is_file());
    let list = Command::new(bin)
        .args(base)
        .args(["--json", "review", "--list"])
        .output()
        .unwrap();
    let items: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
    assert!(items.as_array().unwrap().is_empty());
}

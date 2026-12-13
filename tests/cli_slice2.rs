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
    let mut bytes = Vec::with_capacity(42);
    bytes.extend_from_slice(b"fLaC");
    bytes.extend_from_slice(&[0x80, 0x00, 0x00, 0x22]);
    bytes.extend_from_slice(&4096u16.to_be_bytes());
    bytes.extend_from_slice(&4096u16.to_be_bytes());
    bytes.extend_from_slice(&[0; 6]);
    let packed: u64 = (44_100u64 << 44) | (1u64 << 41) | (15u64 << 36) | (44_100u64 * 60);
    bytes.extend_from_slice(&packed.to_be_bytes());
    bytes.extend_from_slice(&[0; 16]);
    bytes.extend_from_slice(&[0xFF, 0xF8, 0x69, 0x04, 0x00, 0x00, 0x00, 0x00]);
    let mut f = File::create(path).unwrap();
    f.write_all(&bytes).unwrap();
}

#[test]
fn cli_attr_organize_retag_and_undo_end_to_end() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("music");
    let db = dir.path().join("library.db");
    let cfg = dir.path().join("config.toml");

    fs::write(
        &cfg,
        format!(
            "[library]\nroot = \"{}\"\npreset = \"nas-depth5\"\nasciify_paths = true\n",
            root.display()
        ),
    )
    .unwrap();

    let src = root.join("inbox/01 Terratus.flac");
    write_minimal_flac(&src);
    let mut t = Tag::new(TagType::VorbisComments);
    t.set_title("Terratus".to_string());
    t.set_artist("Justin E. Bell".to_string());
    t.set_album("Tyranny".to_string());
    t.set_track(1);
    t.insert_text(ItemKey::AlbumArtist, "Justin E. Bell".to_string());
    t.insert_text(ItemKey::RecordingDate, "2016".to_string());
    t.save_to_path(&src, WriteOptions::default()).unwrap();
    fs::write(src.parent().unwrap().join("cover.jpg"), b"cover").unwrap();

    let bin = env!("CARGO_BIN_EXE_clio");
    let base_args = [
        "--config",
        cfg.to_str().unwrap(),
        "--db",
        db.to_str().unwrap(),
    ];

    // 1. Scan
    let out = Command::new(bin)
        .args(base_args)
        .arg("scan")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 2. Attr: classify as game soundtrack
    let out = Command::new(bin)
        .args(base_args)
        .args(["attr", "-s", "soundtrack=game", "tyranny"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 3. Organize dry-run first (must not move file)
    let out = Command::new(bin)
        .args(base_args)
        .args(["--json", "organize", "--dry-run"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let plan: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        plan["moves"][0]["to_rel"],
        "Soundtracks/Games/T/Tyranny/01 Terratus.flac"
    );
    assert!(src.is_file());

    // 4. Organize --yes (moves track + cover and prunes inbox/)
    let out = Command::new(bin)
        .args(base_args)
        .args(["organize", "--yes"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let organized = root.join("Soundtracks/Games/T/Tyranny/01 Terratus.flac");
    let organized_cover = root.join("Soundtracks/Games/T/Tyranny/cover.jpg");
    assert!(organized.is_file());
    assert!(organized_cover.is_file());
    assert!(!root.join("inbox").exists());

    // 5. Retag --composer + --year --yes
    let out = Command::new(bin)
        .args(base_args)
        .args([
            "retag",
            "--composer",
            "Justin E. Bell",
            "--year",
            "2017",
            "--yes",
            "terratus",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let ls_out = Command::new(bin)
        .args(base_args)
        .args(["--json", "ls", "composer:bell", "year:2017"])
        .output()
        .unwrap();
    let rows: serde_json::Value = serde_json::from_slice(&ls_out.stdout).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 1);

    // 6. Undo --list shows 3 active batches (attr, organize, retag)
    let list_out = Command::new(bin)
        .args(base_args)
        .args(["--json", "undo", "--list"])
        .output()
        .unwrap();
    let batches: serde_json::Value = serde_json::from_slice(&list_out.stdout).unwrap();
    assert_eq!(batches.as_array().unwrap().len(), 3);

    // 7. Undo retag, organize, and attr in reverse order
    for _ in 0..3 {
        let undo_out = Command::new(bin)
            .args(base_args)
            .arg("undo")
            .output()
            .unwrap();
        assert!(
            undo_out.status.success(),
            "{}",
            String::from_utf8_lossy(&undo_out.stderr)
        );
    }

    assert!(src.is_file());
    assert!(src.parent().unwrap().join("cover.jpg").is_file());
    assert!(!root.join("Soundtracks").exists());

    let ls_after = Command::new(bin)
        .args(base_args)
        .args(["--json", "ls", "year:2016", "-soundtrack:game"])
        .output()
        .unwrap();
    let rows_after: serde_json::Value = serde_json::from_slice(&ls_after.stdout).unwrap();
    assert_eq!(rows_after.as_array().unwrap().len(), 1);
}

#[cfg(unix)]
#[test]
fn cli_hooks_fire_on_apply_skip_dry_run_and_preserve_json_stdout() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("music");
    let db = dir.path().join("library.db");
    let cfg = dir.path().join("config.toml");
    let org_marker = dir.path().join("org.hook");
    let retag_marker = dir.path().join("retag.hook");

    let write_cfg = |failing_retag: bool| {
        let retag_cmd = if failing_retag {
            r#"["/bin/sh", "-c", "echo cli-hook-fail >&2; exit 7"]"#.to_string()
        } else {
            format!(
                r#"["/bin/sh", "-c", "echo stdout-noise; printf '%s:%s' \"$CLIO_HOOK\" \"$CLIO_CHANGED_COUNT\" > \"$1\"", "sh", "{}"]"#,
                retag_marker.display()
            )
        };
        fs::write(
            &cfg,
            format!(
                "[library]\nroot = \"{}\"\npreset = \"nas-depth5\"\nasciify_paths = true\n\n[hooks]\npost_organize = [\"/bin/sh\", \"-c\", \"echo stdout-noise; printf '%s:%s' \\\"$CLIO_HOOK\\\" \\\"$CLIO_CHANGED_COUNT\\\" > \\\"$1\\\"\", \"sh\", \"{}\"]\npost_retag = {}\n",
                root.display(),
                org_marker.display(),
                retag_cmd
            ),
        )
        .unwrap();
    };
    write_cfg(false);

    let src = root.join("inbox/01 Terratus.flac");
    write_minimal_flac(&src);
    let mut t = Tag::new(TagType::VorbisComments);
    t.set_title("Terratus".to_string());
    t.set_artist("Justin E. Bell".to_string());
    t.set_album("Tyranny".to_string());
    t.set_track(1);
    t.insert_text(ItemKey::AlbumArtist, "Justin E. Bell".to_string());
    t.insert_text(ItemKey::RecordingDate, "2016-11-10".to_string());
    t.save_to_path(&src, WriteOptions::default()).unwrap();

    let bin = env!("CARGO_BIN_EXE_clio");
    let base_args = [
        "--config",
        cfg.to_str().unwrap(),
        "--db",
        db.to_str().unwrap(),
    ];

    assert!(
        Command::new(bin)
            .args(base_args)
            .arg("scan")
            .status()
            .unwrap()
            .success()
    );

    // 1. Dry-run organize must NOT fire post_organize.
    let dry_org = Command::new(bin)
        .args(base_args)
        .args(["--json", "organize", "--dry-run"])
        .output()
        .unwrap();
    assert!(dry_org.status.success());
    assert!(!org_marker.exists());

    // 2. Real organize fires post_organize and keeps --json stdout clean despite hook stdout noise.
    let real_org = Command::new(bin)
        .args(base_args)
        .args(["--json", "organize", "--yes"])
        .output()
        .unwrap();
    assert!(real_org.status.success());
    let org_json: serde_json::Value = serde_json::from_slice(&real_org.stdout).unwrap();
    assert_eq!(org_json["moved_tracks"], 1);
    assert_eq!(fs::read_to_string(&org_marker).unwrap(), "post_organize:1");

    // 3. Dry-run retag must NOT fire post_retag.
    let dry_retag = Command::new(bin)
        .args(base_args)
        .args([
            "--json",
            "retag",
            "--dry-run",
            "--genre",
            "Score",
            "terratus",
        ])
        .output()
        .unwrap();
    assert!(dry_retag.status.success());
    assert!(!retag_marker.exists());

    // 4. Real retag fires post_retag cleanly.
    let real_retag = Command::new(bin)
        .args(base_args)
        .args(["--json", "retag", "--yes", "--genre", "Score", "terratus"])
        .output()
        .unwrap();
    assert!(real_retag.status.success());
    let retag_json: serde_json::Value = serde_json::from_slice(&real_retag.stdout).unwrap();
    assert_eq!(retag_json["updated_tracks"], 1);
    assert_eq!(fs::read_to_string(&retag_marker).unwrap(), "post_retag:1");

    // 5. Failing hook warns on stderr + JSON hook_warnings without rolling back committed retag.
    write_cfg(true);
    let warn_retag = Command::new(bin)
        .args(base_args)
        .args(["--json", "retag", "--yes", "--year", "2017", "terratus"])
        .output()
        .unwrap();
    assert!(warn_retag.status.success());
    let warn_json: serde_json::Value = serde_json::from_slice(&warn_retag.stdout).unwrap();
    assert_eq!(warn_json["updated_tracks"], 1);
    assert_eq!(warn_json["hook_warnings"][0]["hook"], "post_retag");
    let stderr = String::from_utf8_lossy(&warn_retag.stderr);
    assert!(stderr.contains("warning: hook `post_retag` failed"));
    assert!(stderr.contains("cli-hook-fail"));
}

//! Builds a synthetic Clio library for visual checks of the Tern surfaces.
//!
//! `cargo run --example fixture_library -- <out-dir>` wipes `<out-dir>` and writes
//! `music/` (tagged silent FLACs plus PNG covers), `incoming/` (unimported rips),
//! `config.toml`, and a scanned `library.db` whose review queue holds pending items
//! with and without match candidates. Driven by `mise run fixture` and `mise run shots`.

use clio::config::{Config, PathPreset};
use clio::import::{ImportOptions, import_paths, load_review_payload};
use clio::matcher::score_candidate;
use clio::model::ProvenanceSource;
use clio::provider::{CatalogRelease, CatalogTrack};
use clio::scan::{ScanOptions, scan_library};
use clio::store::{Store, unix_now_secs};
use flate2::{Compression, write::ZlibEncoder};
use lofty::config::WriteOptions;
use lofty::file::AudioFile;
use lofty::flac::FlacFile;
use lofty::tag::{Accessor, ItemKey, Tag, TagType};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Generated filler releases; enough to exceed every list and picker cap.
const FILLER_RELEASES: usize = 1100;

struct TrackSpec {
    title: String,
    artist: Option<String>,
    length_s: u64,
    disc: u32,
}

struct ReleaseSpec {
    dir: String,
    album: String,
    album_artist: String,
    year: u32,
    genre: &'static str,
    composer: Option<&'static str>,
    work: Option<&'static str>,
    tracks: Vec<TrackSpec>,
    cover: Cover,
}

#[derive(Clone, Copy)]
enum Cover {
    None,
    Gradient {
        seed: u64,
        size: u32,
    },
    /// Incompressible noise, larger than the player's 2 MB art cap.
    Oversized,
}

fn main() {
    let out = PathBuf::from(
        std::env::args()
            .nth(1)
            .expect("usage: fixture_library <out-dir>"),
    );
    if out.exists() {
        fs::remove_dir_all(&out).expect("remove old fixture");
    }
    let music = out.join("music");
    let incoming = out.join("incoming");
    fs::create_dir_all(&music).unwrap();
    fs::create_dir_all(&incoming).unwrap();
    let music = fs::canonicalize(&music).unwrap();
    let incoming = fs::canonicalize(&incoming).unwrap();

    let mut config = Config::default();
    config.library.root = music.clone();
    config.library.preset = PathPreset::NasDepth5;
    fs::write(
        out.join("config.toml"),
        toml::to_string(&config).expect("serialize config"),
    )
    .unwrap();

    let mut releases = curated_releases();
    releases.extend(filler_releases(FILLER_RELEASES));
    for rel in &releases {
        write_release(&music, rel);
    }

    let mut store = Store::open(&out.join("library.db")).expect("open fixture db");
    let scan_opts = ScanOptions {
        full: true,
        clutter: config.library.clutter.clone(),
    };
    let report = scan_library(&mut store, &music, &scan_opts).expect("scan fixture library");

    // Tracks that vanish after the scan exercise the missing-file paths.
    for name in ["03 Ageispolis.flac", "07 Heliosphan.flac"] {
        fs::remove_file(
            music
                .join("Artists/A/Aphex Twin/Selected Ambient Works 85–92")
                .join(name),
        )
        .unwrap();
    }
    scan_library(&mut store, &music, &scan_opts).expect("rescan for missing files");

    assert!(report.errors.is_empty(), "scan errors: {:?}", report.errors);

    let review_items = seed_review_queue(&mut store, &config, &incoming);
    println!(
        "fixture: {} releases, {} tracks, {} review items in {}",
        releases.len(),
        report.added,
        review_items,
        out.display()
    );
}

fn curated_releases() -> Vec<ReleaseSpec> {
    let goldberg_vars: Vec<TrackSpec> = std::iter::once("Aria".to_string())
        .chain((1..=30).map(|n| {
            let kind = match n % 3 {
                0 => format!("Canone all'{}", ordinal_it(n / 3)),
                1 => "a 1 Clav.".to_string(),
                _ => "a 2 Clav.".to_string(),
            };
            format!("Goldberg-Variationen, BWV 988: Variatio {n}. {kind}")
        }))
        .chain(std::iter::once("Aria da capo è fine".to_string()))
        .enumerate()
        .map(|(i, title)| TrackSpec {
            title,
            artist: None,
            length_s: 70 + (i as u64 * 37) % 260,
            disc: 1,
        })
        .collect();

    let symphony_movements = [
        (
            "Symphony No. 3 in E-flat major, Op. 55 \"Eroica\"",
            &[
                "I. Allegro con brio",
                "II. Marcia funebre. Adagio assai",
                "III. Scherzo. Allegro vivace",
                "IV. Finale. Allegro molto",
            ][..],
        ),
        (
            "Symphony No. 5 in C minor, Op. 67",
            &[
                "I. Allegro con brio",
                "II. Andante con moto",
                "III. Allegro",
                "IV. Allegro",
            ],
        ),
        (
            "Symphony No. 6 in F major, Op. 68 \"Pastoral\"",
            &[
                "I. Erwachen heiterer Empfindungen bei der Ankunft auf dem Lande. Allegro ma non troppo",
                "II. Szene am Bach. Andante molto mosso",
                "III. Lustiges Zusammensein der Landleute. Allegro",
                "IV. Gewitter, Sturm. Allegro",
                "V. Hirtengesang. Frohe und dankbare Gefühle nach dem Sturm. Allegretto",
            ],
        ),
        (
            "Symphony No. 7 in A major, Op. 92",
            &[
                "I. Poco sostenuto – Vivace",
                "II. Allegretto",
                "III. Presto – Assai meno presto",
                "IV. Allegro con brio",
            ],
        ),
        (
            "Symphony No. 9 in D minor, Op. 125 \"Choral\"",
            &[
                "I. Allegro ma non troppo, un poco maestoso",
                "II. Molto vivace",
                "III. Adagio molto e cantabile – Andante moderato",
                "IV. Presto – Allegro assai – Presto: \"O Freunde, nicht diese Töne!\" – Allegro energico, sempre ben marcato",
            ],
        ),
    ];
    let box_set: Vec<TrackSpec> = symphony_movements
        .iter()
        .enumerate()
        .flat_map(|(disc, (work, movements))| {
            movements.iter().enumerate().map(move |(i, mv)| TrackSpec {
                title: format!("{work}: {mv}"),
                artist: None,
                length_s: 420 + ((disc as u64 + 3) * (i as u64 + 7) * 131) % 900,
                disc: disc as u32 + 1,
            })
        })
        .collect();

    let spirited = [
        "あの夏へ",
        "とんねるのむこうは、不思議の町でした",
        "夜来る",
        "竜の少年",
        "ボイラー虫",
        "神さま達",
        "湯屋の朝",
        "あの日の川",
        "6番目の駅",
        "ふたたび",
        "帰る日",
        "いつも何度でも",
    ];

    vec![
        ReleaseSpec {
            dir: "Classical/Bach/Goldberg Variations (Ólafsson)".into(),
            album: "Johann Sebastian Bach: Goldberg-Variationen, BWV 988 — Aria mit verschiedenen Veränderungen".into(),
            album_artist: "Víkingur Ólafsson".into(),
            year: 2023,
            genre: "Classical",
            composer: Some("Johann Sebastian Bach"),
            work: Some("Goldberg Variations, BWV 988"),
            tracks: goldberg_vars,
            cover: Cover::Gradient { seed: 1, size: 600 },
        },
        ReleaseSpec {
            dir: "Classical/Beethoven/Symphonies (Wiener Philharmoniker)".into(),
            album: "Beethoven: Symphonien Nr. 3, 5, 6, 7 & 9 — Gesamtaufnahme".into(),
            album_artist: "Wiener Philharmoniker, Carlos Kleiber & Claudio Abbado".into(),
            year: 1976,
            genre: "Classical",
            composer: Some("Ludwig van Beethoven"),
            work: None,
            tracks: box_set,
            cover: Cover::Gradient { seed: 2, size: 600 },
        },
        ReleaseSpec {
            dir: "Soundtracks/Scores/S/Spirited Away".into(),
            album: "千と千尋の神隠し サウンドトラック".into(),
            album_artist: "久石譲".into(),
            year: 2001,
            genre: "Soundtrack",
            composer: Some("久石譲"),
            work: None,
            tracks: spirited
                .iter()
                .enumerate()
                .map(|(i, t)| TrackSpec {
                    title: (*t).to_string(),
                    artist: None,
                    length_s: 95 + (i as u64 * 53) % 240,
                    disc: 1,
                })
                .collect(),
            cover: Cover::Gradient { seed: 3, size: 500 },
        },
        ReleaseSpec {
            dir: "Soundtracks/Games/T/Tyranny".into(),
            album: "Tyranny".into(),
            album_artist: "Justin E. Bell".into(),
            year: 2016,
            genre: "Soundtrack",
            composer: None,
            work: None,
            tracks: [
                "Terratus",
                "Kyros' Will",
                "The Oldwalls",
                "Spires of the Archon",
                "Edict of the Storm",
                "Vendrien's Well",
            ]
            .iter()
            .enumerate()
            .map(|(i, t)| simple_track(t, 140 + i as u64 * 41))
            .collect(),
            cover: Cover::Gradient { seed: 4, size: 400 },
        },
        ReleaseSpec {
            dir: "Artists/S/Sakamoto/12".into(),
            album: "12".into(),
            album_artist: "坂本龍一".into(),
            year: 2023,
            genre: "Ambient",
            composer: None,
            work: None,
            tracks: [
                "20210310",
                "20211130",
                "20211201",
                "20220123",
                "20220202",
                "20220207",
                "20220214",
                "20220302 - sarabande",
                "20220302",
                "20220304",
                "20220307",
                "20220404",
            ]
            .iter()
            .enumerate()
            .map(|(i, t)| simple_track(t, 120 + (i as u64 * 89) % 400))
            .collect(),
            cover: Cover::Gradient { seed: 5, size: 500 },
        },
        ReleaseSpec {
            dir: "Compilations/L/Late Night Tales - Bonobo".into(),
            album: "Late Night Tales: Bonobo".into(),
            album_artist: "Various Artists".into(),
            year: 2013,
            genre: "Electronic",
            composer: None,
            work: None,
            tracks: [
                ("Mint", "Bonobo"),
                ("Dark Allies", "Tom Waits"),
                ("Jamaica Lu", "Nina Simone"),
                ("Elsewhere", "Pépé Bradock"),
                ("Lost in the Night", "Sun Ra"),
                ("Ghost Ship", "Ólafur Arnalds"),
            ]
            .iter()
            .enumerate()
            .map(|(i, (t, a))| TrackSpec {
                title: (*t).to_string(),
                artist: Some((*a).to_string()),
                length_s: 180 + i as u64 * 33,
                disc: 1,
            })
            .collect(),
            cover: Cover::Gradient { seed: 6, size: 400 },
        },
        ReleaseSpec {
            dir: "Artists/J/Keith Jarrett/The Köln Concert".into(),
            album: "The Köln Concert".into(),
            album_artist: "Keith Jarrett".into(),
            year: 1975,
            genre: "Jazz Live",
            composer: None,
            work: None,
            tracks: vec![
                simple_track("Köln, January 24, 1975, Part I", 26 * 60 + 1),
                simple_track("Köln, January 24, 1975, Part II a", 14 * 60 + 54),
                simple_track("Köln, January 24, 1975, Part II b", 18 * 60 + 14),
                simple_track("Köln, January 24, 1975, Part II c", 6 * 60 + 56),
            ],
            cover: Cover::Gradient { seed: 7, size: 400 },
        },
        ReleaseSpec {
            dir: "Spoken/S/Carl Sagan/Cosmos".into(),
            album: "Cosmos: A Personal Voyage (Audiobook)".into(),
            album_artist: "Carl Sagan".into(),
            year: 1980,
            genre: "Spoken Word",
            composer: None,
            work: None,
            tracks: (1..=13)
                .map(|n| simple_track(&format!("Chapter {n}"), 2400 + n * 97))
                .collect(),
            cover: Cover::None,
        },
        ReleaseSpec {
            dir: "Artists/B/Björk/Singles/Hidden Place".into(),
            album: "Hidden Place".into(),
            album_artist: "Björk".into(),
            year: 2001,
            genre: "Electronic",
            composer: None,
            work: None,
            tracks: vec![simple_track("Hidden Place", 5 * 60 + 28)],
            cover: Cover::Gradient { seed: 9, size: 300 },
        },
        ReleaseSpec {
            dir: "Artists/S/Sigur Rós/( )".into(),
            album: "( )".into(),
            album_artist: "Sigur Rós".into(),
            year: 2002,
            genre: "Post-Rock",
            composer: None,
            work: None,
            tracks: (1..=8)
                .map(|n| simple_track(&format!("Untitled #{n}"), 360 + n * 71))
                .collect(),
            cover: Cover::None,
        },
        ReleaseSpec {
            dir: "Artists/A/Ólafur Arnalds/some kind of peace".into(),
            album: "some kind of peace".into(),
            album_artist: "Ólafur Arnalds".into(),
            year: 2020,
            genre: "Ambient",
            composer: None,
            work: None,
            tracks: [
                "Saman",
                "Woven Song",
                "Spiral",
                "Loom",
                "We Contain Multitudes",
                "The Bottom Line",
                "Still Moving",
                "Undir",
                "Back To The Sky",
                "Zero",
            ]
            .iter()
            .enumerate()
            .map(|(i, t)| simple_track(t, 150 + i as u64 * 29))
            .collect(),
            cover: Cover::Oversized,
        },
        ReleaseSpec {
            dir: "Artists/M/Mahavishnu Orchestra/The Inner Mounting Flame".into(),
            album: "The Inner Mounting Flame".into(),
            album_artist: "The Mahavishnu Orchestra with John McLaughlin".into(),
            year: 1971,
            genre: "Jazz Fusion",
            composer: None,
            work: None,
            tracks: [
                "Meeting of the Spirits",
                "Dawn",
                "The Noonward Race",
                "A Lotus on Irish Streams",
                "Vital Transformation",
                "The Dance of Maya",
                "You Know You Know",
                "Awakening",
            ]
            .iter()
            .enumerate()
            .map(|(i, t)| simple_track(t, 200 + i as u64 * 47))
            .collect(),
            cover: Cover::Gradient { seed: 12, size: 400 },
        },
        ReleaseSpec {
            dir: "Artists/A/Aphex Twin/Selected Ambient Works 85–92".into(),
            album: "Selected Ambient Works 85–92".into(),
            album_artist: "Aphex Twin".into(),
            year: 1992,
            genre: "Electronic",
            composer: None,
            work: None,
            tracks: [
                "Xtal",
                "Tha",
                "Ageispolis",
                "i",
                "Green Calx",
                "Heliosphan",
                "Heliosphan",
                "We Are the Music Makers",
            ]
            .iter()
            .enumerate()
            .map(|(i, t)| simple_track(t, 180 + i as u64 * 61))
            .collect(),
            cover: Cover::Gradient { seed: 13, size: 400 },
        },
    ]
}

fn ordinal_it(n: u32) -> &'static str {
    match n {
        1 => "Unisono",
        2 => "Seconda",
        3 => "Terza",
        4 => "Quarta",
        5 => "Quinta",
        6 => "Sesta",
        7 => "Settima",
        8 => "Ottava",
        9 => "Nona",
        _ => "Decima",
    }
}

fn simple_track(title: &str, length_s: u64) -> TrackSpec {
    TrackSpec {
        title: title.to_string(),
        artist: None,
        length_s,
        disc: 1,
    }
}

fn filler_releases(count: usize) -> Vec<ReleaseSpec> {
    const FIRST: &[&str] = &[
        "Ada", "Bruno", "Clara", "Dmitri", "Elif", "Farah", "Goran", "Hana", "Ines", "Jonas",
        "Kaito", "Lena", "Mateo", "Noor", "Oskar", "Priya", "Quinn", "Rosa", "Sven", "Tala",
    ];
    const LAST: &[&str] = &[
        "Abara",
        "Brandt",
        "Castillo",
        "Dvořák",
        "Eriksen",
        "Fontaine",
        "García",
        "Halloran",
        "Ivanova",
        "Jónsdóttir",
        "Kowalski",
        "Lindqvist",
        "Moreau",
        "Nakamura",
        "Okafor",
        "Petrović",
        "Quiroga",
        "Rossi",
        "Søndergaard",
        "Tanaka",
        "Ueda",
        "Valdés",
        "Weiß",
    ];
    const ADJ: &[&str] = &[
        "Quiet",
        "Electric",
        "Hollow",
        "Golden",
        "Northern",
        "Paper",
        "Velvet",
        "Distant",
        "Broken",
        "Silver",
        "Midnight",
        "Second",
        "Lucid",
        "Wandering",
        "Open",
    ];
    const NOUN: &[&str] = &[
        "Harbors", "Machines", "Gardens", "Signals", "Rivers", "Rooms", "Atlas", "Weather",
        "Lanterns", "Orbits", "Letters", "Islands", "Horizon", "Echoes", "Tides",
    ];
    const GENRES: &[&str] = &[
        "Rock",
        "Electronic",
        "Jazz",
        "Ambient",
        "Hip Hop",
        "Folk",
        "Indie",
        "Soul",
        "Classical",
        "Soundtrack",
    ];
    let mut rng = Rng(0x5eed_c110);
    (0..count)
        .map(|i| {
            let artist = format!(
                "{} {}",
                FIRST[rng.below(FIRST.len())],
                LAST[rng.below(LAST.len())]
            );
            let album = format!(
                "{} {} {}",
                ADJ[rng.below(ADJ.len())],
                NOUN[rng.below(NOUN.len())],
                roman(i % 7 + 1)
            );
            let genre = GENRES[rng.below(GENRES.len())];
            let n_tracks = 4 + rng.below(9);
            let tracks = (0..n_tracks)
                .map(|t| TrackSpec {
                    title: format!(
                        "{} {}",
                        ADJ[(i + t * 3) % ADJ.len()],
                        NOUN[(i * 7 + t) % NOUN.len()]
                    ),
                    artist: None,
                    length_s: 90 + rng.below(480) as u64,
                    disc: 1,
                })
                .collect();
            let initial = artist.chars().next().unwrap_or('X');
            ReleaseSpec {
                dir: format!("Artists/{initial}/{artist}/{album} [{i:04}]"),
                album,
                album_artist: artist,
                year: 1955 + rng.below(71) as u32,
                genre,
                composer: None,
                work: None,
                tracks,
                cover: if i % 3 == 2 {
                    Cover::None
                } else {
                    Cover::Gradient {
                        seed: 100 + i as u64,
                        size: 160,
                    }
                },
            }
        })
        .collect()
}

fn roman(n: usize) -> &'static str {
    ["I", "II", "III", "IV", "V", "VI", "VII"][n - 1]
}

fn write_release(root: &Path, rel: &ReleaseSpec) {
    let dir = root.join(&rel.dir);
    fs::create_dir_all(&dir).unwrap();
    let discs = rel.tracks.iter().map(|t| t.disc).max().unwrap_or(1);
    let mut per_disc = vec![0u32; discs as usize + 1];
    for t in &rel.tracks {
        per_disc[t.disc as usize] += 1;
    }
    let mut numbers = vec![0u32; discs as usize + 1];
    for t in &rel.tracks {
        numbers[t.disc as usize] += 1;
        let n = numbers[t.disc as usize];
        let file = if discs > 1 {
            format!("{}-{n:02} {}.flac", t.disc, safe_name(&t.title))
        } else {
            format!("{n:02} {}.flac", safe_name(&t.title))
        };
        let mut tag = Tag::new(TagType::VorbisComments);
        tag.set_title(t.title.clone());
        tag.set_artist(t.artist.clone().unwrap_or_else(|| rel.album_artist.clone()));
        tag.set_album(rel.album.clone());
        tag.insert_text(ItemKey::AlbumArtist, rel.album_artist.clone());
        tag.set_track(n);
        tag.set_track_total(per_disc[t.disc as usize]);
        if discs > 1 {
            tag.set_disk(t.disc);
            tag.set_disk_total(discs);
        }
        tag.insert_text(ItemKey::RecordingDate, rel.year.to_string());
        tag.set_genre(rel.genre.to_string());
        if let Some(c) = rel.composer {
            tag.insert_text(ItemKey::Composer, c.to_string());
        }
        if let Some(w) = rel.work {
            tag.insert_text(ItemKey::Work, w.to_string());
        }
        write_flac(&dir.join(file), t.length_s, tag);
    }
    match rel.cover {
        Cover::None => {}
        Cover::Gradient { seed, size } => {
            fs::write(dir.join("cover.png"), gradient_png(seed, size)).unwrap();
        }
        Cover::Oversized => fs::write(dir.join("cover.png"), noise_png(1100)).unwrap(),
    }
}

fn safe_name(title: &str) -> String {
    title
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | ':' | '"') {
                '_'
            } else {
                c
            }
        })
        .take(80)
        .collect()
}

/// A valid one-frame FLAC whose STREAMINFO declares `length_s` of 44.1 kHz mono audio.
fn write_flac(path: &Path, length_s: u64, tag: Tag) {
    let mut bytes = Vec::with_capacity(64);
    bytes.extend_from_slice(b"fLaC");
    bytes.extend_from_slice(&[0x80, 0x00, 0x00, 0x22]);
    bytes.extend_from_slice(&4096u16.to_be_bytes());
    bytes.extend_from_slice(&4096u16.to_be_bytes());
    bytes.extend_from_slice(&[0; 6]);
    let packed: u64 = (44_100u64 << 44) | (15u64 << 36) | (44_100u64 * length_s);
    bytes.extend_from_slice(&packed.to_be_bytes());
    bytes.extend_from_slice(&[0; 16]);
    bytes.extend_from_slice(&[0xFF, 0xF8, 0x69, 0x08, 0x00, 0x00, 0x00, 0x00]);
    fs::write(path, bytes).unwrap();

    let mut flac = FlacFile::read_from(&mut fs::File::open(path).unwrap(), Default::default())
        .expect("parse synthetic flac");
    flac.set_vorbis_comments(tag.into());
    flac.save_to_path(path, WriteOptions::default())
        .expect("save flac tags");
}

fn gradient_png(seed: u64, size: u32) -> Vec<u8> {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let a = [rng.byte(), rng.byte(), rng.byte()];
    let b = [rng.byte(), rng.byte(), rng.byte()];
    let band = 4 + rng.below(6) as u32;
    let mut raw = Vec::with_capacity((size * (size * 3 + 1)) as usize);
    for y in 0..size {
        raw.push(0);
        for x in 0..size {
            let t = (x + y) as f32 / (2 * size) as f32;
            let stripe = ((x * band / size) + (y * band / size)).is_multiple_of(2);
            for c in 0..3 {
                let v = a[c] as f32 * (1.0 - t) + b[c] as f32 * t;
                raw.push(if stripe { v as u8 } else { (v * 0.82) as u8 });
            }
        }
    }
    encode_png(size, size, &raw)
}

fn noise_png(size: u32) -> Vec<u8> {
    let mut rng = Rng(0xdead_beef);
    let mut raw = Vec::with_capacity((size * (size * 3 + 1)) as usize);
    for _ in 0..size {
        raw.push(0);
        raw.extend((0..size * 3).map(|_| rng.byte()));
    }
    encode_png(size, size, &raw)
}

fn encode_png(width: u32, height: u32, filtered_rgb: &[u8]) -> Vec<u8> {
    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let mut crc = crc32fast::Hasher::new();
        crc.update(kind);
        crc.update(data);
        out.extend_from_slice(&crc.finalize().to_be_bytes());
    }
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    let mut z = ZlibEncoder::new(Vec::new(), Compression::default());
    z.write_all(filtered_rgb).unwrap();
    let idat = z.finish().unwrap();

    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &idat);
    chunk(&mut out, b"IEND", &[]);
    out
}

/// Queues three incoming rips offline, then attaches synthetic MusicBrainz candidates
/// to two of them so the review surface has a tag diff and several editions to show.
fn seed_review_queue(store: &mut Store, config: &Config, incoming: &Path) -> usize {
    let rainbows: Vec<(&str, u64)> = vec![
        ("15 step", 238),
        ("bodysnatchers", 242),
        ("nude", 255),
        ("weird fishes arpeggi", 318),
        ("all i need", 229),
        ("faust arp", 129),
        ("reckoner", 290),
        ("house of cards", 328),
        ("jigsaw falling into place", 249),
        ("videotape", 279),
    ];
    let rainbows_dir = incoming.join("radiohead - in rainbows (rip)");
    fs::create_dir_all(&rainbows_dir).unwrap();
    for (i, (title, len)) in rainbows.iter().enumerate() {
        let mut tag = Tag::new(TagType::VorbisComments);
        tag.set_title((*title).to_string());
        tag.set_artist("radiohead".to_string());
        tag.set_album("In Rainbows (Disk 1)".to_string());
        tag.set_track(i as u32 + 1);
        write_flac(
            &rainbows_dir.join(format!("{:02} {title}.flac", i + 1)),
            *len,
            tag,
        );
    }
    fs::write(rainbows_dir.join("folder.png"), gradient_png(77, 300)).unwrap();

    let seasons: Vec<(&str, u64)> = vec![
        ("Spring 0", 42),
        ("Spring 1", 203),
        ("Spring 2", 176),
        ("Spring 3", 166),
        ("Summer 1", 255),
        ("Summer 2", 152),
        ("Summer 3", 197),
        ("Autumn 1", 251),
        ("Autumn 2", 162),
        ("Autumn 3", 199),
        ("Winter 1", 214),
        ("Winter 2", 141),
        ("Winter 3", 229),
    ];
    let seasons_dir = incoming.join("Max Richter - Recomposed Vivaldi");
    fs::create_dir_all(&seasons_dir).unwrap();
    for (i, (title, len)) in seasons.iter().enumerate() {
        let mut tag = Tag::new(TagType::VorbisComments);
        tag.set_title((*title).to_string());
        tag.set_artist("Max Richter".to_string());
        tag.set_album("Recomposed by Max Richter: Vivaldi, The Four Seasons".to_string());
        tag.insert_text(ItemKey::AlbumArtist, "Max Richter".to_string());
        tag.insert_text(ItemKey::Composer, "Antonio Vivaldi".to_string());
        tag.set_track(i as u32 + 1);
        tag.insert_text(ItemKey::RecordingDate, "2012".to_string());
        write_flac(
            &seasons_dir.join(format!("{:02} {title}.flac", i + 1)),
            *len,
            tag,
        );
    }

    let unknown_dir = incoming.join("untitled rip 2019-04-11");
    fs::create_dir_all(&unknown_dir).unwrap();
    for i in 1..=5u32 {
        write_flac(
            &unknown_dir.join(format!("track{i:02}.flac")),
            150 + i as u64 * 40,
            Tag::new(TagType::VorbisComments),
        );
    }

    let mut opts = ImportOptions::from_config(config);
    opts.offline = true;
    opts.fingerprint = false;
    opts.fetch_art = false;
    let report = import_paths(
        store,
        config,
        &config.library.root,
        &[rainbows_dir.clone(), seasons_dir.clone(), unknown_dir],
        &opts,
        None,
    )
    .expect("offline import of incoming fixtures");
    assert!(report.errors.is_empty(), "{:?}", report.errors);

    for queued in &report.queued {
        let Some(id) = queued.review_id else { continue };
        let releases = if queued.source_dir == rainbows_dir {
            vec![catalog(
                "In Rainbows",
                "Radiohead",
                2007,
                Some("XL Recordings"),
                &rainbows
                    .iter()
                    .map(|(t, l)| (title_case(t), *l))
                    .collect::<Vec<_>>(),
                None,
            )]
        } else if queued.source_dir == seasons_dir {
            let titles: Vec<(String, u64)> = seasons
                .iter()
                .map(|(t, l)| {
                    (
                        format!("Recomposed by Max Richter: Vivaldi, The Four Seasons: {t}"),
                        *l,
                    )
                })
                .collect();
            vec![
                catalog(
                    "Recomposed by Max Richter: Vivaldi – The Four Seasons",
                    "Max Richter, Daniel Hope, Konzerthaus Kammerorchester Berlin & André de Ridder",
                    2012,
                    Some("Deutsche Grammophon"),
                    &titles,
                    Some("Antonio Vivaldi"),
                ),
                catalog(
                    "Recomposed by Max Richter: Vivaldi – The Four Seasons (2014 Edition)",
                    "Max Richter & Daniel Hope",
                    2014,
                    Some("Deutsche Grammophon"),
                    &titles[..titles.len() - 1],
                    Some("Antonio Vivaldi"),
                ),
            ]
        } else {
            continue;
        };
        let (row, mut payload) = load_review_payload(store, id).expect("load review payload");
        payload.candidates = releases
            .into_iter()
            .map(|r| score_candidate(&payload.group, r))
            .collect();
        payload
            .candidates
            .sort_by(|a, b| b.score.total_cmp(&a.score));
        let best = payload.candidates.first().map(|c| c.score);
        store
            .update_review_payload(
                id,
                &row.reason,
                best,
                &serde_json::to_string(&payload).unwrap(),
                unix_now_secs(),
            )
            .expect("attach synthetic candidates");
    }
    report.queued.len()
}

fn catalog(
    title: &str,
    artist: &str,
    year: i32,
    label: Option<&str>,
    tracks: &[(String, u64)],
    composer: Option<&str>,
) -> CatalogRelease {
    let total = tracks.len() as u32;
    CatalogRelease {
        mb_release_id: format!("00000000-0000-4000-8000-{:012x}", fxhash(title)),
        mb_release_group_id: None,
        title: title.to_string(),
        album_artist: artist.to_string(),
        album_artists: vec![artist.to_string()],
        mb_album_artist_ids: Vec::new(),
        year: Some(year),
        release_date: None,
        original_year: Some(year),
        original_release_date: None,
        label: label.map(str::to_string),
        catalog_number: None,
        country: Some("XW".to_string()),
        idiom_hint: None,
        tracks: tracks
            .iter()
            .enumerate()
            .map(|(i, (t, len))| CatalogTrack {
                disc_number: 1,
                disc_total: 1,
                track_number: i as u32 + 1,
                track_total: total,
                title: t.clone(),
                artist: artist.to_string(),
                artists: vec![artist.to_string()],
                mb_artist_ids: Vec::new(),
                length_ms: Some(len * 1000),
                mb_recording_id: None,
                mb_track_id: None,
                work: composer.map(|_| "The Four Seasons".to_string()),
                mb_work_id: None,
                work_composer: composer.map(str::to_string),
                isrc: None,
                credits: Vec::new(),
            })
            .collect(),
        source: ProvenanceSource::MusicBrainz,
    }
}

fn title_case(s: &str) -> String {
    s.split(' ')
        .map(|w| {
            let mut c = w.chars();
            c.next()
                .map(|f| f.to_uppercase().chain(c).collect::<String>())
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn fxhash(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ b as u64).wrapping_mul(0x100_0000_01b3)
    }) & 0xffff_ffff_ffff
}

/// Deterministic xorshift so every run builds the same library.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn byte(&mut self) -> u8 {
        (self.next() >> 24) as u8
    }
}

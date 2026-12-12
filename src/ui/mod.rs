pub mod player;
pub mod review;

use crate::import::ReviewSummary;
use crate::model::{CreditRole, Idiom, ReleaseDetail, ReleaseRow, TrackRow};
use std::fmt::Write as _;
use tern_sdk::ui::{
    self, BadgeSpec, Column, Node, Span, TableRow, TextAlign, TextCell, Tone, Truncate, View,
};
use tern_sdk::{PrintOptions, spans};

pub fn format_duration(length_ms: u64) -> String {
    let total_secs = length_ms / 1000;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{hours}:{mins:02}:{secs:02}")
    } else {
        format!("{mins}:{secs:02}")
    }
}

pub fn format_track_num(disc_number: Option<u32>, track_number: Option<u32>) -> String {
    match (disc_number, track_number) {
        (Some(d), Some(t)) if d > 1 => format!("{d}-{t:02}"),
        (_, Some(t)) => format!("{t:02}"),
        _ => "--".to_string(),
    }
}

pub fn format_specs(
    format: &str,
    sample_rate: Option<u32>,
    bit_depth: Option<u8>,
    bitrate_kbps: Option<u32>,
) -> String {
    let mut parts = vec![format.to_ascii_uppercase()];
    if let (Some(bits), Some(rate)) = (bit_depth, sample_rate) {
        parts.push(format!("{bits}bit/{:.1}kHz", f64::from(rate) / 1000.0));
    } else if let Some(rate) = sample_rate {
        parts.push(format!("{:.1}kHz", f64::from(rate) / 1000.0));
    }
    if let Some(kbps) = bitrate_kbps {
        parts.push(format!("{kbps}kbps"));
    }
    parts.join(" ")
}

pub fn idiom_tone(idiom: Idiom) -> Tone {
    match idiom {
        Idiom::Album => Tone::Neutral,
        Idiom::Classical => Tone::Info,
        Idiom::Score => Tone::Accent,
        Idiom::Live => Tone::Warning,
        Idiom::Compilation | Idiom::Spoken | Idiom::Single => Tone::Muted,
    }
}

pub fn confidence_tone(score: f64) -> Tone {
    if score >= 0.90 {
        Tone::Success
    } else if score >= 0.75 {
        Tone::Warning
    } else {
        Tone::Error
    }
}

pub fn mono_span(text: impl Into<String>) -> Span {
    ui::span(text).style("mono")
}

pub fn truncate_middle(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars || max_chars < 5 {
        return text.to_string();
    }
    let keep = max_chars - 1;
    let head = keep / 2;
    let tail = keep - head;
    let start: String = chars[..head].iter().collect();
    let end: String = chars[chars.len() - tail..].iter().collect();
    format!("{start}…{end}")
}

pub fn format_track_rows_plain(rows: &[TrackRow]) -> String {
    if rows.is_empty() {
        return "No matching tracks.\n".to_string();
    }
    let mut out = String::new();
    for row in rows {
        let num = format_track_num(row.disc_number, row.track_number);
        let year = row
            .year
            .map(|y| y.to_string())
            .unwrap_or_else(|| "----".to_string());
        let missing = if row.missing { " [missing]" } else { "" };
        let _ = writeln!(
            out,
            "{num:>5}  {} - {}  [{} · {year}]  {}  {}{missing}",
            row.artist,
            row.title,
            row.album,
            format_duration(row.length_ms),
            row.format.to_ascii_uppercase(),
        );
    }
    out
}

pub fn format_release_rows_plain(rows: &[ReleaseRow]) -> String {
    if rows.is_empty() {
        return "No matching releases.\n".to_string();
    }
    let mut out = String::new();
    for row in rows {
        let year = row
            .year
            .map(|y| y.to_string())
            .unwrap_or_else(|| "----".to_string());
        let formats = row
            .formats
            .iter()
            .map(|f| f.to_ascii_uppercase())
            .collect::<Vec<_>>()
            .join("/");
        let missing = if row.missing_tracks > 0 {
            format!(" ({} missing)", row.missing_tracks)
        } else {
            String::new()
        };
        let _ = writeln!(
            out,
            "{} — {}  ({year}, {}, {} tracks, {}, {formats}){missing}",
            row.album_artist,
            row.title,
            row.idiom,
            row.track_count,
            format_duration(row.total_length_ms),
        );
    }
    out
}

pub fn format_release_detail_plain(rel: &ReleaseDetail) -> String {
    let mut out = String::new();
    let year = rel
        .year
        .map(|y| y.to_string())
        .unwrap_or_else(|| "----".to_string());
    let _ = writeln!(out, "{} — {} ({year})", rel.album_artist, rel.title);

    let mut meta = vec![
        format!("idiom: {}", rel.idiom),
        format!("provenance: {}", rel.provenance.source.as_str()),
    ];
    if let Some(label) = &rel.label {
        let cat = rel
            .catalog_number
            .as_deref()
            .map(|c| format!(" [{c}]"))
            .unwrap_or_default();
        meta.push(format!("label: {label}{cat}"));
    }
    if let Some(art) = &rel.art_path {
        meta.push(format!("art: {art}"));
    }
    let _ = writeln!(out, "  {}", meta.join(" · "));

    if let Some(mbid) = &rel.mb_release_id {
        let _ = writeln!(out, "  mb_release: {mbid}");
    }
    if !rel.attrs.is_empty() {
        let pairs = rel
            .attrs
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(out, "  attrs: {pairs}");
    }

    for track in &rel.tracks {
        let num = format_track_num(track.disc_number, track.track_number);
        let specs = format_specs(
            &track.format,
            track.sample_rate,
            track.bit_depth,
            track.bitrate_kbps,
        );
        let missing = if track.missing { " [missing]" } else { "" };
        let _ = writeln!(
            out,
            "  {num:>5}  {}  {}  ({specs}){missing}",
            track.title,
            format_duration(track.length_ms)
        );
        if track.artist != rel.album_artist {
            let _ = writeln!(out, "         artist: {}", track.artist);
        }
        if let Some(work) = &track.work {
            let mov = track
                .movement
                .as_deref()
                .map(|m| format!(" / {m}"))
                .unwrap_or_default();
            let _ = writeln!(out, "         work: {work}{mov}");
        }
        let extra_credits: Vec<String> = track
            .credits
            .iter()
            .filter(|c| !matches!(c.role, CreditRole::Artist | CreditRole::AlbumArtist))
            .map(|c| match &c.instrument {
                Some(inst) => format!("{}: {} ({inst})", c.role.as_str(), c.name),
                None => format!("{}: {}", c.role.as_str(), c.name),
            })
            .collect();
        if !extra_credits.is_empty() {
            let _ = writeln!(out, "         credits: {}", extra_credits.join("; "));
        }
        if !track.attrs.is_empty() {
            let pairs = track
                .attrs
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(", ");
            let _ = writeln!(out, "         attrs: {pairs}");
        }
        let _ = writeln!(out, "         path: {}", track.rel_path);
    }
    out
}

pub fn format_release_details_plain(releases: &[ReleaseDetail]) -> String {
    if releases.is_empty() {
        return "No matching releases.\n".to_string();
    }
    let mut out = String::new();
    for (idx, rel) in releases.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(&format_release_detail_plain(rel));
    }
    out
}

pub fn format_review_list_plain(items: &[ReviewSummary]) -> String {
    if items.is_empty() {
        return "Review queue is empty.\n".to_string();
    }
    let mut out = String::new();
    for item in items {
        let score = item
            .best_score
            .map(|s| format!("{:.0}%", s * 100.0))
            .unwrap_or_else(|| " --".to_string());
        let top = item.top_candidate.as_deref().unwrap_or("no candidates");
        let _ = writeln!(
            out,
            "  #{:<4} [{:<7}] {:<24} {:>4}  {} ({} track(s)) · {top}",
            item.id, item.status, item.reason, score, item.source_dir, item.track_count
        );
    }
    out
}

pub fn build_tracks_view(rows: &[TrackRow]) -> View {
    if rows.is_empty() {
        return View::new().main([ui::text(ui::span("No matching tracks.").style("muted"))]);
    }
    let mut table = ui::table()
        .key("tracks")
        .col(
            Column::new("num", "#")
                .align(TextAlign::End)
                .mono(true)
                .priority(3.0),
        )
        .col(Column::new("title", "Title").grow(1.0).priority(6.0))
        .col(Column::new("artist", "Artist").priority(5.0))
        .col(Column::new("album", "Album").priority(4.0))
        .col(
            Column::new("year", "Year")
                .align(TextAlign::End)
                .mono(true)
                .priority(2.0),
        )
        .col(
            Column::new("length", "Length")
                .align(TextAlign::End)
                .mono(true)
                .priority(4.0),
        )
        .col(Column::new("format", "Fmt").mono(true).priority(1.0));

    for row in rows {
        let mut title_cell = TextCell::new(row.title.clone());
        if row.missing {
            title_cell = title_cell.dot(Tone::Error).title("Missing on disk");
        }
        let year = row
            .year
            .map(|y| y.to_string())
            .unwrap_or_else(|| "----".to_string());
        table = table.row(
            TableRow::new(format!("t{}", row.id))
                .cell("num", format_track_num(row.disc_number, row.track_number))
                .cell("title", title_cell)
                .cell("artist", row.artist.clone())
                .cell("album", row.album.clone())
                .cell("year", year)
                .cell("length", format_duration(row.length_ms))
                .cell("format", row.format.to_ascii_uppercase()),
        );
    }

    View::new().main([ui::col()
        .gap("xs")
        .child(
            ui::row()
                .key("summary")
                .justify("between")
                .align("center")
                .child(ui::text(spans![
                    ui::span(format!("{} track(s)", rows.len())).style("strong"),
                ]))
                .child(
                    ui::text(ui::span(format_duration(
                        rows.iter().map(|r| r.length_ms).sum(),
                    )))
                    .tone(Tone::Muted),
                ),
        )
        .child(table)])
}

pub fn build_releases_view(rows: &[ReleaseRow]) -> View {
    if rows.is_empty() {
        return View::new().main([ui::text(ui::span("No matching releases.").style("muted"))]);
    }
    let mut table = ui::table()
        .key("releases")
        .col(Column::new("album", "Release").grow(1.0).priority(6.0))
        .col(Column::new("artist", "Artist").priority(5.0))
        .col(
            Column::new("year", "Year")
                .align(TextAlign::End)
                .mono(true)
                .priority(4.0),
        )
        .col(Column::new("idiom", "Idiom").priority(3.0))
        .col(
            Column::new("tracks", "Tracks")
                .align(TextAlign::End)
                .mono(true)
                .priority(3.0),
        )
        .col(
            Column::new("length", "Length")
                .align(TextAlign::End)
                .mono(true)
                .priority(4.0),
        )
        .col(Column::new("formats", "Format").mono(true).priority(1.0));

    for row in rows {
        let mut album_cell = TextCell::new(row.title.clone());
        if row.missing_tracks > 0 {
            album_cell = album_cell
                .dot(Tone::Warning)
                .title(format!("{} track(s) missing on disk", row.missing_tracks));
        }
        let year = row
            .year
            .map(|y| y.to_string())
            .unwrap_or_else(|| "----".to_string());
        let formats = row
            .formats
            .iter()
            .map(|f| f.to_ascii_uppercase())
            .collect::<Vec<_>>()
            .join("/");
        table = table.row(
            TableRow::new(format!("r{}", row.id))
                .cell("album", album_cell)
                .cell("artist", row.album_artist.clone())
                .cell("year", year)
                .cell(
                    "idiom",
                    BadgeSpec::new(row.idiom.as_str()).tone(idiom_tone(row.idiom)),
                )
                .cell("tracks", row.track_count.to_string())
                .cell("length", format_duration(row.total_length_ms))
                .cell("formats", formats),
        );
    }

    View::new().main([ui::col()
        .gap("xs")
        .child(
            ui::row()
                .key("summary")
                .justify("between")
                .align("center")
                .child(ui::text(spans![
                    ui::span(format!("{} release(s)", rows.len())).style("strong"),
                ]))
                .child(
                    ui::text(ui::span(format_duration(
                        rows.iter().map(|r| r.total_length_ms).sum(),
                    )))
                    .tone(Tone::Muted),
                ),
        )
        .child(table)])
}

pub fn build_release_details_view(releases: &[ReleaseDetail]) -> View {
    if releases.is_empty() {
        return View::new().main([ui::text(ui::span("No matching releases.").style("muted"))]);
    }
    let mut children: Vec<Node> = Vec::new();
    for (idx, rel) in releases.iter().enumerate() {
        let year = rel
            .year
            .map(|y| y.to_string())
            .unwrap_or_else(|| "----".to_string());
        let meta = format!(
            "{} · {year} · {} track(s)",
            rel.album_artist,
            rel.tracks.len()
        );
        let mut kv = ui::kv().item("Provenance", rel.provenance.source.as_str());
        if let Some(conf) = rel.provenance.confidence {
            kv = kv.item("Confidence", mono_span(format!("{:.0}%", conf * 100.0)));
        }
        if let Some(label) = &rel.label {
            let val = match &rel.catalog_number {
                Some(cat) => format!("{label} [{cat}]"),
                None => label.clone(),
            };
            kv = kv.item("Label", val);
        }
        if let Some(mbid) = &rel.mb_release_id {
            kv = kv.item("MusicBrainz", mono_span(mbid.clone()));
        }
        if let Some(art) = &rel.art_path {
            kv = kv.item("Artwork", ui::span(art.clone()).style("path"));
        }
        if !rel.attrs.is_empty() {
            let pairs = rel
                .attrs
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(", ");
            kv = kv.item("Attrs", mono_span(pairs));
        }

        let card = ui::card()
            .key(format!("card_{idx}"))
            .head(rel.title.clone())
            .meta(meta)
            .end(ui::badge(rel.idiom.as_str()).tone(idiom_tone(rel.idiom)))
            .child(kv.key("kv"));
        children.push(card.into());

        // Per Tern's Designing Views guidance, keep tables as siblings of cards, never nested inside them.
        let mut tracks_table = ui::table()
            .key(format!("tracks_{idx}"))
            .col(
                Column::new("num", "#")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(4.0),
            )
            .col(Column::new("title", "Track").grow(1.0).priority(6.0))
            .col(Column::new("meta", "Work / Credits").priority(3.0))
            .col(
                Column::new("length", "Length")
                    .align(TextAlign::End)
                    .mono(true)
                    .priority(5.0),
            )
            .col(Column::new("specs", "Audio").mono(true).priority(2.0));

        for track in &rel.tracks {
            let mut detail_parts = Vec::new();
            if track.artist != rel.album_artist {
                detail_parts.push(track.artist.clone());
            }
            if let Some(work) = &track.work {
                let mut s = work.clone();
                if let Some(mov) = &track.movement {
                    s.push_str(" / ");
                    s.push_str(mov);
                }
                detail_parts.push(s);
            }
            let extra_credits: Vec<String> = track
                .credits
                .iter()
                .filter(|c| !matches!(c.role, CreditRole::Artist | CreditRole::AlbumArtist))
                .take(3)
                .map(|c| match &c.instrument {
                    Some(inst) => format!("{}: {} ({inst})", c.role.as_str(), c.name),
                    None => format!("{}: {}", c.role.as_str(), c.name),
                })
                .collect();
            if !extra_credits.is_empty() {
                detail_parts.push(extra_credits.join("; "));
            }
            let mut title_cell = TextCell::new(track.title.clone());
            if track.missing {
                title_cell = title_cell.dot(Tone::Error).title("Missing on disk");
            }
            tracks_table = tracks_table.row(
                TableRow::new(format!("r{}_t{}", rel.id, track.id))
                    .cell(
                        "num",
                        format_track_num(track.disc_number, track.track_number),
                    )
                    .cell("title", title_cell)
                    .cell("meta", detail_parts.join(" · "))
                    .cell("length", format_duration(track.length_ms))
                    .cell(
                        "specs",
                        format_specs(
                            &track.format,
                            track.sample_rate,
                            track.bit_depth,
                            track.bitrate_kbps,
                        ),
                    ),
            );
        }
        children.push(tracks_table.into());
    }

    View::new().main(ui::col().gap("md").children(children))
}

pub fn build_review_list_view(items: &[ReviewSummary]) -> View {
    if items.is_empty() {
        return View::new().main([ui::text(ui::span("Review queue is empty.").style("muted"))]);
    }
    let mut table = ui::table()
        .key("reviews")
        .col(
            Column::new("id", "ID")
                .align(TextAlign::End)
                .mono(true)
                .priority(5.0),
        )
        .col(
            Column::new("source", "Source")
                .grow(1.0)
                .truncate(Truncate::Middle)
                .priority(6.0),
        )
        .col(Column::new("status", "Status").priority(4.0))
        .col(Column::new("reason", "Reason").priority(3.0))
        .col(
            Column::new("score", "Best")
                .align(TextAlign::End)
                .mono(true)
                .priority(4.0),
        )
        .col(Column::new("top", "Top Candidate").priority(5.0));

    for item in items {
        let status_tone = match item.status.as_str() {
            "pending" => Tone::Pending,
            "applied" => Tone::Success,
            "skipped" => Tone::Muted,
            _ => Tone::Neutral,
        };
        let score_cell = match item.best_score {
            Some(s) => BadgeSpec::new(format!("{:.0}%", s * 100.0)).tone(confidence_tone(s)),
            None => BadgeSpec::new("--").tone(Tone::Muted),
        };
        table = table.row(
            TableRow::new(format!("rev{}", item.id))
                .cell("id", format!("#{}", item.id))
                .cell(
                    "source",
                    TextCell::new(truncate_middle(&item.source_dir, 48))
                        .title(item.source_dir.clone()),
                )
                .cell(
                    "status",
                    BadgeSpec::new(item.status.clone()).tone(status_tone),
                )
                .cell("reason", item.reason.clone())
                .cell("score", score_cell)
                .cell(
                    "top",
                    item.top_candidate
                        .clone()
                        .unwrap_or_else(|| "no candidates".to_string()),
                ),
        );
    }

    View::new().main([table])
}

pub fn print_tracks(rows: &[TrackRow]) -> Result<(), String> {
    let fallback = format_track_rows_plain(rows);
    tern_sdk::print(
        build_tracks_view(rows),
        PrintOptions::new().fallback(fallback),
    )
    .map_err(|e| e.to_string())
}

pub fn print_releases(rows: &[ReleaseRow]) -> Result<(), String> {
    let fallback = format_release_rows_plain(rows);
    tern_sdk::print(
        build_releases_view(rows),
        PrintOptions::new().fallback(fallback),
    )
    .map_err(|e| e.to_string())
}

pub fn print_release_details(releases: &[ReleaseDetail]) -> Result<(), String> {
    let fallback = format_release_details_plain(releases);
    tern_sdk::print(
        build_release_details_view(releases),
        PrintOptions::new().fallback(fallback),
    )
    .map_err(|e| e.to_string())
}

pub fn print_review_list(items: &[ReviewSummary]) -> Result<(), String> {
    let fallback = format_review_list_plain(items);
    tern_sdk::print(
        build_review_list_view(items),
        PrintOptions::new().fallback(fallback),
    )
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Credit, Provenance, ProvenanceSource, TrackDetail};
    use std::collections::BTreeMap;

    #[test]
    fn static_tsp_views_reconcile_without_duplicate_ids() {
        let tracks = vec![TrackRow {
            id: 1,
            release_id: 10,
            rel_path: "Artists/B/Bach/01.flac".to_string(),
            title: "Prelude".to_string(),
            artist: "Glenn Gould".to_string(),
            album_artist: "Johann Sebastian Bach".to_string(),
            album: "Goldberg Variations".to_string(),
            idiom: Idiom::Classical,
            year: Some(1981),
            disc_number: Some(1),
            track_number: Some(1),
            length_ms: 185_000,
            format: "flac".to_string(),
            lossless: true,
            missing: false,
        }];
        let tv = build_tracks_view(&tracks);
        assert!(tern_sdk::reconcile::Doc::from_view(tv.clone()).is_ok());
        let plain = tv.plain(100);
        assert!(plain.contains("Prelude"));

        let releases = vec![ReleaseRow {
            id: 10,
            title: "Goldberg Variations".to_string(),
            album_artist: "Johann Sebastian Bach".to_string(),
            year: Some(1981),
            idiom: Idiom::Classical,
            track_count: 32,
            total_length_ms: 3_072_000,
            formats: vec!["flac".to_string()],
            label: Some("CBS Masterworks".to_string()),
            missing_tracks: 0,
        }];
        let rv = build_releases_view(&releases);
        assert!(tern_sdk::reconcile::Doc::from_view(rv.clone()).is_ok());
        assert!(rv.plain(100).contains("Goldberg Variations"));

        let detail = vec![ReleaseDetail {
            id: 10,
            title: "Goldberg Variations".to_string(),
            album_artist: "Johann Sebastian Bach".to_string(),
            year: Some(1981),
            original_year: Some(1741),
            idiom: Idiom::Classical,
            label: Some("CBS Masterworks".to_string()),
            catalog_number: Some("IM 37779".to_string()),
            mb_release_id: Some("11111111-1111-1111-1111-111111111111".to_string()),
            mb_release_group_id: None,
            art_path: Some("Artists/B/Bach/cover.jpg".to_string()),
            provenance: Provenance {
                source: ProvenanceSource::MusicBrainz,
                confidence: Some(0.96),
            },
            attrs: BTreeMap::from([("recording".to_string(), "1981".to_string())]),
            tracks: vec![TrackDetail {
                id: 1,
                release_id: 10,
                rel_path: "Artists/B/Bach/01.flac".to_string(),
                size_bytes: 12_000_000,
                head_hash: "deadbeef".to_string(),
                title: "Aria".to_string(),
                artist: "Glenn Gould".to_string(),
                album_artist: "Johann Sebastian Bach".to_string(),
                album: "Goldberg Variations".to_string(),
                genre: Some("Classical".to_string()),
                year: Some(1981),
                disc_number: Some(1),
                disc_total: Some(1),
                track_number: Some(1),
                track_total: Some(32),
                length_ms: 185_000,
                format: "flac".to_string(),
                lossless: true,
                bitrate_kbps: Some(720),
                sample_rate: Some(44_100),
                bit_depth: Some(16),
                channels: Some(2),
                work: Some("Goldberg Variations, BWV 988".to_string()),
                movement: Some("Aria".to_string()),
                movement_number: Some(1),
                mb_recording_id: None,
                mb_track_id: None,
                acoustid_id: None,
                isrc: None,
                provenance: Provenance {
                    source: ProvenanceSource::MusicBrainz,
                    confidence: Some(0.96),
                },
                missing: false,
                credits: vec![Credit {
                    role: CreditRole::Composer,
                    name: "Johann Sebastian Bach".to_string(),
                    instrument: None,
                    mb_artist_id: None,
                }],
                attrs: BTreeMap::new(),
            }],
        }];
        let dv = build_release_details_view(&detail);
        assert!(tern_sdk::reconcile::Doc::from_view(dv.clone()).is_ok());
        assert!(dv.plain(100).contains("CBS Masterworks"));

        let reviews = vec![ReviewSummary {
            id: 4,
            source_dir: "/incoming/some/deep/folder/Tyranny".to_string(),
            status: "pending".to_string(),
            reason: "low_confidence".to_string(),
            best_score: Some(0.78),
            track_count: 12,
            candidates: 2,
            top_candidate: Some("Justin Bell — Tyranny (2016)".to_string()),
        }];
        let rev_v = build_review_list_view(&reviews);
        assert!(tern_sdk::reconcile::Doc::from_view(rev_v.clone()).is_ok());
        assert!(rev_v.plain(100).contains("Justin Bell"));
    }
}

//! Content-addressed cover art cache and OKLab/OKLCH clamped cover light extraction.
//!
//! Pure image/color logic plus filesystem cache helpers, with no database or
//! audio tag library coupling.

use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, RgbImage};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Sizes, in pixels on the long edge, written into the content-addressed cover cache.
pub const COVER_SIZES: [u32; 4] = [64, 128, 256, 512];

/// Errors returned by cover image decoding or cover cache writes.
#[derive(Debug, Error)]
pub enum ArtError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("image decode error: {0}")]
    Image(#[from] image::ImageError),
}

/// Clamped OKLCH cover accent color in ARGB (`0xAARRGGBB`) format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverLight {
    /// Full-opacity accent (`0xFF_RRGGBB`), clamped in OKLCH (`L` in `0.68..=0.80`, `C <= 0.14`).
    pub light: u32,
    /// Low-alpha wash (`0x14_RRGGBB`) for subtle background tinting.
    pub wash: u32,
    /// Dimmed accent (`0x55_RRGGBB`) for secondary highlights.
    pub dim: u32,
}

impl CoverLight {
    /// Builds [`CoverLight`] from an RGB/ARGB accent value.
    pub const fn from_argb(argb: u32) -> Self {
        let rgb = argb & 0x00ff_ffff;
        Self {
            light: rgb | 0xff00_0000,
            wash: rgb | 0x1400_0000,
            dim: rgb | 0x5500_0000,
        }
    }
}

/// Metadata returned after rendering and caching a cover image into a directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedCover {
    /// Lowercase hex BLAKE3 hash of the original image bytes.
    pub hash: String,
    /// Original decoded image width in pixels.
    pub width: u32,
    /// Original decoded image height in pixels.
    pub height: u32,
    /// Extracted clamped OKLCH accent light, or `None` for gray/pale covers.
    pub light: Option<CoverLight>,
    /// Number of newly created cache files (0 when all sizes were already present).
    pub files_written: usize,
}

/// Returns the content-addressed path for a cached cover at `size` (one of [`COVER_SIZES`]).
pub fn cover_file(art_dir: &Path, hash: &str, size: u32) -> PathBuf {
    art_dir.join(format!("{hash}-{size}.jpg"))
}

/// Finds the best candidate folder cover image (`jpg`, `jpeg`, `png`), ranking
/// canonical stems (`cover`, `folder`, `front`, `album`, `albumart`) first.
pub fn find_folder_cover(folder: &Path) -> std::io::Result<Option<PathBuf>> {
    const STEMS: [&str; 5] = ["cover", "folder", "front", "album", "albumart"];
    let mut images = fs::read_dir(folder)?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                    ["jpg", "jpeg", "png"]
                        .iter()
                        .any(|ext| e.eq_ignore_ascii_case(ext))
                })
        })
        .collect::<Vec<_>>();
    images.sort_by(|a, b| {
        let rank = |p: &Path| {
            p.file_stem()
                .and_then(|s| s.to_str())
                .and_then(|s| STEMS.iter().position(|stem| s.eq_ignore_ascii_case(stem)))
                .unwrap_or(STEMS.len())
        };
        rank(a)
            .cmp(&rank(b))
            .then_with(|| a.file_name().cmp(&b.file_name()))
    });
    Ok(images.into_iter().next())
}

/// Reads an image file from disk and caches all [`COVER_SIZES`] in `art_dir`.
pub fn cache_cover_file(path: &Path, art_dir: &Path) -> Result<CachedCover, ArtError> {
    let bytes = fs::read(path)?;
    cache_cover_bytes(&bytes, art_dir)
}

/// Decodes raw image bytes, extracts the clamped OKLCH cover light, and writes
/// any missing size variants into `art_dir` without upscaling small originals.
pub fn cache_cover_bytes(bytes: &[u8], art_dir: &Path) -> Result<CachedCover, ArtError> {
    let image = image::load_from_memory(bytes)?;
    let hash = blake3::hash(bytes);
    let hash_hex = hash.to_hex().to_string();
    fs::create_dir_all(art_dir)?;

    let thumb = sized(&image, COVER_SIZES[0]);
    let light = extract_light(&thumb);

    let orig_long_edge = image.width().max(image.height());
    let mut cached_pixels = Some((COVER_SIZES[0].min(orig_long_edge), thumb));
    let mut files_written = 0usize;

    for size in COVER_SIZES {
        let path = cover_file(art_dir, &hash_hex, size);
        if path.exists() {
            continue;
        }
        let target_edge = size.min(orig_long_edge);
        let pixels = match cached_pixels.take() {
            Some((edge, img)) if edge == target_edge => img,
            _ => sized(&image, size),
        };
        if write_jpeg_atomic(art_dir, &hash_hex, size, &path, &pixels)? {
            files_written += 1;
        }
        cached_pixels = Some((target_edge, pixels));
    }

    Ok(CachedCover {
        hash: hash_hex,
        width: image.width(),
        height: image.height(),
        light,
        files_written,
    })
}

/// Decodes raw image bytes, resizes to the thumbnail edge, and extracts [`CoverLight`].
pub fn extract_light_from_bytes(bytes: &[u8]) -> Result<Option<CoverLight>, ArtError> {
    let image = image::load_from_memory(bytes)?;
    let thumb = sized(&image, COVER_SIZES[0]);
    Ok(extract_light(&thumb))
}

/// Extracts a restrained, OKLCH-clamped accent light from an RGB image, or `None`
/// for gray, pale, or low-coverage covers.
pub fn extract_light(image: &RgbImage) -> Option<CoverLight> {
    #[derive(Clone, Copy, Default)]
    struct Bucket {
        count: usize,
        weight: f64,
        sum: Lab,
    }
    let mut buckets = [Bucket::default(); 24];
    for pixel in image.pixels() {
        let lab = to_lab(pixel.0);
        let chroma = lab.a.hypot(lab.b);
        if lab.l < 0.25 || lab.l > 0.92 || chroma < 0.04 {
            continue;
        }
        let hue = lab.b.atan2(lab.a);
        let bucket = &mut buckets[hue_bucket(hue)];
        bucket.count += 1;
        bucket.weight += chroma;
        bucket.sum.l += lab.l * chroma;
        bucket.sum.a += lab.a * chroma;
        bucket.sum.b += lab.b * chroma;
    }
    let minimum = f64::from(image.width()) * f64::from(image.height()) * 0.05;
    let winner = buckets
        .iter()
        .filter(|b| b.weight > 0.0 && b.count as f64 >= minimum)
        .max_by(|a, b| a.weight.total_cmp(&b.weight))?;
    let mut lab = Lab {
        l: winner.sum.l / winner.weight,
        a: winner.sum.a / winner.weight,
        b: winner.sum.b / winner.weight,
    };
    // Leave an 8-bit rounding margin so the stored color stays in band.
    lab.l = lab.l.clamp(0.682, 0.798);
    let chroma = lab.a.hypot(lab.b);
    if chroma > 0.138 {
        lab.a *= 0.138 / chroma;
        lab.b *= 0.138 / chroma;
    }
    Some(CoverLight::from_argb(to_argb(lab)))
}

/// Maps any radian hue angle into one of 24 buckets (`0..24`), clamping safely
/// against floating-point edge cases where `rem_euclid(TAU)` rounds to `TAU`.
pub(crate) fn hue_bucket(hue: f64) -> usize {
    let wrapped = hue.rem_euclid(std::f64::consts::TAU);
    ((wrapped / std::f64::consts::TAU) * 24.0)
        .floor()
        .clamp(0.0, 23.0) as usize
}

fn sized(image: &DynamicImage, size: u32) -> RgbImage {
    if image.width().max(image.height()) <= size {
        image.to_rgb8()
    } else {
        image.resize(size, size, FilterType::Lanczos3).to_rgb8()
    }
}

struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

static NEXT_TMP: AtomicU64 = AtomicU64::new(0);

fn write_jpeg_atomic(
    art_dir: &Path,
    hash_hex: &str,
    size: u32,
    target: &Path,
    image: &RgbImage,
) -> std::io::Result<bool> {
    const MAX_TMP_ATTEMPTS: usize = 64;

    let mut opened = None;
    for _ in 0..MAX_TMP_ATTEMPTS {
        let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let tmp_path = art_dir.join(format!(
            ".{hash_hex}-{size}.{}.{seq}.tmp",
            std::process::id()
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(file) => {
                opened = Some((file, TempFileGuard::new(tmp_path)));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    let (file, mut guard) = opened.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not allocate unique cover cache temp file",
        )
    })?;

    write_jpeg(file, image)?;

    let created = match fs::hard_link(&guard.path, target) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => false,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) =>
        {
            fs::rename(&guard.path, target)?;
            guard.disarm();
            true
        }
        Err(e) => return Err(e),
    };
    Ok(created)
}

fn write_jpeg(file: File, image: &RgbImage) -> std::io::Result<()> {
    let mut writer = BufWriter::new(file);
    JpegEncoder::new_with_quality(&mut writer, 88)
        .encode_image(image)
        .map_err(std::io::Error::other)?;
    writer.flush()
}

#[derive(Clone, Copy, Debug, Default)]
struct Lab {
    l: f64,
    a: f64,
    b: f64,
}

fn linear(v: u8) -> f64 {
    let v = f64::from(v) / 255.0;
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

fn to_lab(rgb: [u8; 3]) -> Lab {
    let [r, g, b] = rgb.map(linear);
    let l = (0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b).cbrt();
    let m = (0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b).cbrt();
    let s = (0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b).cbrt();
    Lab {
        l: 0.2104542553 * l + 0.7936177850 * m - 0.0040720468 * s,
        a: 1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s,
        b: 0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s,
    }
}

fn to_linear(lab: Lab) -> [f64; 3] {
    let l = (lab.l + 0.3963377774 * lab.a + 0.2158037573 * lab.b).powi(3);
    let m = (lab.l - 0.1055613458 * lab.a - 0.0638541728 * lab.b).powi(3);
    let s = (lab.l - 0.0894841775 * lab.a - 1.2914855480 * lab.b).powi(3);
    [
        4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s,
        -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s,
        -0.0041960863 * l - 0.7034186147 * m + 1.7076147010 * s,
    ]
}

fn to_argb(lab: Lab) -> u32 {
    let gamut = |scale| {
        to_linear(Lab {
            a: lab.a * scale,
            b: lab.b * scale,
            ..lab
        })
    };
    let mut rgb = gamut(1.0);
    if rgb.iter().any(|v| !(0.0..=1.0).contains(v)) {
        let (mut lo, mut hi) = (0.0, 1.0);
        for _ in 0..24 {
            let mid = (lo + hi) / 2.0;
            if gamut(mid).iter().all(|v| (0.0..=1.0).contains(v)) {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        rgb = gamut(lo);
    }
    let [r, g, b] = rgb.map(|v| {
        let v = if v <= 0.0031308 {
            12.92 * v
        } else {
            1.055 * v.powf(1.0 / 2.4) - 0.055
        };
        (v.clamp(0.0, 1.0) * 255.0).round() as u32
    });
    0xff00_0000 | r << 16 | g << 8 | b
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;
    use std::io::Cursor;
    use tempfile::TempDir;

    fn solid_rgb(rgb: [u8; 3]) -> RgbImage {
        RgbImage::from_pixel(64, 64, Rgb(rgb))
    }

    fn png_bytes(image: &RgbImage) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(image.clone())
            .write_to(&mut cursor, image::ImageFormat::Png)
            .unwrap();
        cursor.into_inner()
    }

    fn argb_to_lab(argb: u32) -> Lab {
        to_lab([(argb >> 16) as u8, (argb >> 8) as u8, argb as u8])
    }

    #[test]
    fn gray_and_pale_covers_return_none() {
        assert_eq!(extract_light(&solid_rgb([0, 0, 0])), None);
        assert_eq!(extract_light(&solid_rgb([128, 128, 128])), None);
        assert_eq!(extract_light(&solid_rgb([250, 250, 250])), None);
        assert_eq!(extract_light(&RgbImage::new(0, 0)), None);
    }

    #[test]
    fn orange_is_clamped_inside_light_band_with_wash_and_dim() {
        let cover = extract_light(&solid_rgb([255, 100, 0])).unwrap();
        let lab = argb_to_lab(cover.light);
        assert!((0.68..=0.80).contains(&lab.l), "{lab:?}");
        assert!(lab.a.hypot(lab.b) <= 0.14, "{lab:?}");
        assert_eq!(cover.light >> 24, 0xff);
        assert_eq!(cover.wash, (cover.light & 0x00ff_ffff) | 0x1400_0000);
        assert_eq!(cover.dim, (cover.light & 0x00ff_ffff) | 0x5500_0000);
    }

    #[test]
    fn oxblood_is_lifted_into_light_band() {
        let rgb = [96, 15, 32];
        assert!(to_lab(rgb).l < 0.4);
        let lab = argb_to_lab(extract_light(&solid_rgb(rgb)).unwrap().light);
        assert!(lab.l >= 0.68, "{lab:?}");
    }

    #[test]
    fn saturated_hues_stay_in_band_after_gamut_mapping() {
        for rgb in [
            [255, 0, 0],
            [0, 255, 0],
            [0, 0, 255],
            [255, 0, 255],
            [0, 255, 255],
        ] {
            let lab = argb_to_lab(extract_light(&solid_rgb(rgb)).unwrap().light);
            assert!((0.68..=0.80).contains(&lab.l), "{rgb:?}: {lab:?}");
            assert!(lab.a.hypot(lab.b) <= 0.14, "{rgb:?}: {lab:?}");
        }
    }

    #[test]
    fn hue_bucket_clamps_boundary_angles_without_oob() {
        let tau = std::f64::consts::TAU;
        // Tiny negative angle wraps via rem_euclid(TAU) directly to TAU in f64,
        // which previously indexed bucket 24 and panicked.
        assert_eq!((-1e-17_f64).rem_euclid(tau), tau);
        assert_eq!(hue_bucket(0.0), 0);
        assert_eq!(hue_bucket(-0.0), 0);
        assert_eq!(hue_bucket(tau), 0);
        assert_eq!(hue_bucket(-1e-17), 23);
        assert_eq!(hue_bucket(tau.next_down()), 23);
        assert_eq!(hue_bucket(std::f64::consts::PI), 12);

        // Verify real RGB colors straddling the 0 / TAU hue seam in OKLab
        // (crimson just above 0, magenta-rose just below TAU) never panic and stay in band.
        let just_above_zero = [220, 20, 90];
        let lab_pos = to_lab(just_above_zero);
        assert!(lab_pos.a > 0.0 && lab_pos.b > 0.0, "{lab_pos:?}");
        assert_eq!(hue_bucket(lab_pos.b.atan2(lab_pos.a)), 0);

        let near_tau = [220, 20, 140];
        let lab_neg = to_lab(near_tau);
        assert!(lab_neg.a > 0.0 && lab_neg.b < 0.0, "{lab_neg:?}");
        assert_eq!(hue_bucket(lab_neg.b.atan2(lab_neg.a)), 23);

        for rgb in [just_above_zero, near_tau, [255, 0, 160], [200, 30, 145]] {
            let cover = extract_light(&solid_rgb(rgb)).unwrap();
            let out_lab = argb_to_lab(cover.light);
            assert!((0.68..=0.80).contains(&out_lab.l), "{rgb:?}: {out_lab:?}");
            assert!(out_lab.a.hypot(out_lab.b) <= 0.14, "{rgb:?}: {out_lab:?}");
        }
    }

    #[test]
    fn small_color_patch_below_five_percent_does_not_win() {
        let mut image = solid_rgb([128, 128, 128]);
        for pixel in image.pixels_mut().take(64) {
            *pixel = Rgb([255, 100, 0]);
        }
        assert_eq!(extract_light(&image), None);
    }

    #[test]
    fn cover_cache_writes_all_sizes_once_and_never_upscales() {
        let dir = TempDir::new().unwrap();
        let art_dir = dir.path().join("covers");

        let wide = RgbImage::from_pixel(300, 150, Rgb([255, 100, 0]));
        let bytes = png_bytes(&wide);
        let first = cache_cover_bytes(&bytes, &art_dir).unwrap();
        assert_eq!((first.width, first.height), (300, 150));
        assert_eq!(first.files_written, COVER_SIZES.len());
        assert!(first.light.is_some());
        assert_eq!(extract_light_from_bytes(&bytes).unwrap(), first.light);

        let modified: Vec<_> = COVER_SIZES
            .into_iter()
            .map(|size| {
                let path = cover_file(&art_dir, &first.hash, size);
                let img = image::open(&path).unwrap();
                assert_eq!(
                    (img.width(), img.height()),
                    (size.min(300), size.min(300) / 2)
                );
                fs::metadata(path).unwrap().modified().unwrap()
            })
            .collect();

        // Caching identical bytes again is a no-op and preserves existing files.
        let second = cache_cover_bytes(&bytes, &art_dir).unwrap();
        assert_eq!(second.hash, first.hash);
        assert_eq!(second.files_written, 0);
        for (size, mtime) in COVER_SIZES.into_iter().zip(modified) {
            assert_eq!(
                fs::metadata(cover_file(&art_dir, &first.hash, size))
                    .unwrap()
                    .modified()
                    .unwrap(),
                mtime
            );
        }

        // Tiny originals are never upscaled beyond their native dimensions.
        let tiny = RgbImage::from_pixel(32, 16, Rgb([40, 180, 90]));
        let tiny_path = dir.path().join("tiny.png");
        tiny.save(&tiny_path).unwrap();
        let cached_tiny = cache_cover_file(&tiny_path, &art_dir).unwrap();
        assert_eq!(cached_tiny.files_written, COVER_SIZES.len());
        for size in COVER_SIZES {
            let img = image::open(cover_file(&art_dir, &cached_tiny.hash, size)).unwrap();
            assert_eq!((img.width(), img.height()), (32, 16));
        }

        // No temporary files remain after normal or repeated writes.
        assert_eq!(tmp_files_in(&art_dir), 0);
    }

    fn tmp_files_in(dir: &Path) -> usize {
        fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .count()
    }

    #[test]
    fn atomic_cover_writes_survive_temp_collisions_and_leave_no_leaks_on_error() {
        let dir = TempDir::new().unwrap();
        let art_dir = dir.path().join("covers");
        fs::create_dir_all(&art_dir).unwrap();

        // Corrupt image bytes fail cleanly without creating any temp files.
        assert!(matches!(
            cache_cover_bytes(b"not a valid image", &art_dir),
            Err(ArtError::Image(_))
        ));
        assert_eq!(tmp_files_in(&art_dir), 0);

        // Pre-seed stale .tmp files starting at the current counter so create_new
        // deterministically collides and exercises the retry loop.
        let img = solid_rgb([40, 120, 220]);
        let hash = "stalehash";
        let pid = std::process::id();
        let base_seq = NEXT_TMP.load(Ordering::Relaxed);
        let mut stale = Vec::new();
        for seq in base_seq..base_seq + 16 {
            let p = art_dir.join(format!(".{hash}-64.{pid}.{seq}.tmp"));
            fs::write(&p, b"stale").unwrap();
            stale.push(p);
        }
        let target = cover_file(&art_dir, hash, 64);
        assert!(write_jpeg_atomic(&art_dir, hash, 64, &target, &img).unwrap());
        assert!(target.exists());
        assert!(NEXT_TMP.load(Ordering::Relaxed) > base_seq + 16);
        // Only our 16 pre-seeded stale files exist; zero newly leaked temp files.
        assert_eq!(tmp_files_in(&art_dir), stale.len());
        for p in stale {
            fs::remove_file(p).unwrap();
        }
        assert_eq!(tmp_files_in(&art_dir), 0);

        // Error during hard_link (missing target parent dir) cleans up its temp file.
        let bad_target = dir.path().join("nonexistent-subdir/cover.jpg");
        assert!(write_jpeg_atomic(&art_dir, hash, 64, &bad_target, &img).is_err());
        assert_eq!(tmp_files_in(&art_dir), 0);

        // Target colliding with an existing directory cleans up its temp file without panicking.
        let dir_target = art_dir.join("existing-dir-target.jpg");
        fs::create_dir(&dir_target).unwrap();
        let _ = write_jpeg_atomic(&art_dir, hash, 64, &dir_target, &img);
        assert_eq!(tmp_files_in(&art_dir), 0);
    }

    #[test]
    fn find_folder_cover_ranks_canonical_names_first() {
        let dir = TempDir::new().unwrap();
        solid_rgb([10, 20, 30])
            .save(dir.path().join("a.png"))
            .unwrap();
        solid_rgb([30, 40, 50])
            .save(dir.path().join("FOLDER.PNG"))
            .unwrap();
        solid_rgb([50, 60, 70])
            .save(dir.path().join("CoVeR.png"))
            .unwrap();

        assert_eq!(
            find_folder_cover(dir.path()).unwrap(),
            Some(dir.path().join("CoVeR.png"))
        );
        fs::remove_file(dir.path().join("CoVeR.png")).unwrap();
        assert_eq!(
            find_folder_cover(dir.path()).unwrap(),
            Some(dir.path().join("FOLDER.PNG"))
        );
    }
}

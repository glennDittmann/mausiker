//! Explicit, previewed cover embedding. No network activity during scanning.
use crate::{
    library::{self, Track},
    musicbrainz,
};
use image::{
    DynamicImage, ImageFormat, ImageReader, codecs::jpeg::JpegEncoder, imageops::FilterType,
};
use lofty::{
    config::{ParseOptions, WriteOptions},
    file::AudioFile,
    mp4::{Ilst, Mp4File},
    picture::{Picture, PictureType},
    prelude::TaggedFileExt,
    tag::TagExt,
};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{Cursor, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::Duration,
};

const MAX_IMAGE: u64 = 8 * 1024 * 1024;
const TARGET_EDGE: u32 = 1000;

#[derive(Debug)]
pub struct Cover {
    pub bytes: Vec<u8>,
    pub source: String,
}

impl Cover {
    pub fn preview(&self) -> Result<DynamicImage, String> {
        decode(&self.bytes)
    }
}

pub struct Plan {
    pub title: String,
    pub cover: Cover,
    pub ready: Vec<(PathBuf, [u8; 32])>,
    pub skipped: Vec<String>,
    pub local_image: Option<LocalImage>,
}

enum LocalCoverSource {
    Embedded(PathBuf),
    Image(PathBuf),
}

pub struct LocalImage {
    path: PathBuf,
    hash: [u8; 32],
}

impl LocalImage {
    fn remove_if_unchanged(&self) -> Result<(), String> {
        let path = &self.path;
        if !fs::symlink_metadata(path).map_err(err)?.is_file()
            || hash_reader(File::open(path).map_err(err)?.take(MAX_IMAGE + 1))? != self.hash
        {
            return Err("image changed since preview".into());
        }
        fs::remove_file(path).map_err(err)
    }
}

fn decode(bytes: &[u8]) -> Result<DynamicImage, String> {
    if bytes.len() as u64 > MAX_IMAGE {
        return Err("Cover exceeds 8 MiB".into());
    }
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(err)?;
    if !matches!(reader.format(), Some(ImageFormat::Jpeg | ImageFormat::Png)) {
        return Err("Only JPEG and PNG covers are supported".into());
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8000);
    limits.max_image_height = Some(8000);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    reader.decode().map_err(err)
}

fn normalize(bytes: Vec<u8>) -> Result<Vec<u8>, String> {
    let original = decode(&bytes)?;
    // Never upscale; Lanczos preserves lettering when reducing large artwork.
    let image = if original.width().max(original.height()) > TARGET_EDGE {
        original.resize(TARGET_EDGE, TARGET_EDGE, FilterType::Lanczos3)
    } else {
        original.clone()
    };
    let mut png = Cursor::new(Vec::new());
    image.write_to(&mut png, ImageFormat::Png).map_err(err)?;
    let mut best = png.into_inner();
    // Composite transparency onto white for JPEG, rather than turning it black.
    let mut rgb = image.to_rgb8();
    for (out, pixel) in rgb.pixels_mut().zip(image.to_rgba8().pixels()) {
        for c in 0..3 {
            out[c] =
                ((pixel[c] as u16 * pixel[3] as u16 + 255 * (255 - pixel[3] as u16)) / 255) as u8;
        }
    }
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, 88)
        .encode_image(&DynamicImage::ImageRgb8(rgb))
        .map_err(err)?;
    if jpeg.len() < best.len() {
        best = jpeg;
    }
    if original.width() == image.width()
        && original.height() == image.height()
        && bytes.len() < best.len()
    {
        best = bytes;
    }
    if best.len() > 1024 * 1024 {
        return Err("Optimized cover exceeds 1 MiB".into());
    }
    Ok(best)
}

fn err(error: impl std::fmt::Display) -> String {
    error.to_string()
}
fn is_m4a(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("m4a"))
}
fn same_album(a: &Track, b: &Track) -> bool {
    a.path.parent() == b.path.parent() && a.album == b.album && a.album_artist == b.album_artist
}
fn embedded(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let file = lofty::read_from_path(path).map_err(err)?;
    Ok(file
        .tags()
        .iter()
        .flat_map(|tag| tag.pictures())
        .find(|picture| {
            picture.pic_type() == PictureType::CoverFront
                || (is_m4a(path) && picture.pic_type() == PictureType::Other)
        })
        .map(|picture| picture.data().to_vec()))
}
fn any_art(path: &Path) -> Result<bool, String> {
    Ok(lofty::read_from_path(path)
        .map_err(err)?
        .tags()
        .iter()
        .any(|tag| !tag.pictures().is_empty()))
}

fn local_cover(track: &Track) -> Result<Option<(Vec<u8>, LocalCoverSource)>, String> {
    let parent = track.path.parent().ok_or("Track has no directory")?;
    let mut paths: Vec<_> = fs::read_dir(parent)
        .map_err(err)?
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|t| t.is_file()))
        .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
        .map(|e| e.path())
        .collect();
    paths.sort();
    for (index, path) in paths.iter().enumerate() {
        if !matches!(
            path.extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase)
                .as_deref(),
            Some("m4a" | "mp3" | "flac" | "ogg" | "opus" | "wav")
        ) {
            continue;
        }
        if let Ok(other) = library::read_track(path)
            && same_album(track, &other)
            && let Some(bytes) = embedded(path)?
        {
            return Ok(Some((
                bytes,
                LocalCoverSource::Embedded(paths.swap_remove(index)),
            )));
        }
    }
    for extensions in [&["jpg", "jpeg"][..], &["png"][..]] {
        if let Some(index) = paths.iter().position(|path| {
            path.extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| extensions.iter().any(|e| ext.eq_ignore_ascii_case(e)))
        }) {
            let path = paths.swap_remove(index);
            let mut bytes = Vec::new();
            File::open(&path)
                .map_err(err)?
                .take(MAX_IMAGE + 1)
                .read_to_end(&mut bytes)
                .map_err(err)?;
            return Ok(Some((bytes, LocalCoverSource::Image(path))));
        }
    }
    Ok(None)
}

pub fn prepare(tracks: Vec<Track>) -> Result<Plan, String> {
    let first = tracks.first().ok_or("Select an album, disc, or track")?;
    if tracks.iter().any(|track| !same_album(first, track)) {
        return Err("Selection spans different album tags or directories. Select one disc or track to avoid mixing releases.".into());
    }
    let mut ready = Vec::new();
    let mut skipped = Vec::new();
    for track in &tracks {
        let reason = if !is_m4a(&track.path) {
            Some("convert to M4A first".to_owned())
        } else {
            match any_art(&track.path) {
                Ok(true) => Some("existing artwork preserved".into()),
                Ok(false) => None,
                Err(e) => Some(e),
            }
        };
        if let Some(reason) = reason {
            skipped.push(format!("{}: {reason}", track.path.display()));
        } else {
            ready.push((track.path.clone(), file_hash(&track.path)?));
        }
    }
    if ready.is_empty() {
        return Err(format!(
            "No missing M4A covers to embed.\n{}",
            skipped.join("\n")
        ));
    }
    let (bytes, source, local_image) = match local_cover(first)? {
        Some((bytes, LocalCoverSource::Embedded(path))) => {
            (bytes, format!("Embedded: {}", path.display()), None)
        }
        Some((bytes, LocalCoverSource::Image(path))) => {
            let source = format!("Local: {}", path.display());
            let hash = Sha256::digest(&bytes).into();
            (bytes, source, Some(LocalImage { path, hash }))
        }
        None => {
            if first.album == "Unknown album" || first.album_artist == "Unknown artist" {
                return Err("Set album and album artist before looking up artwork".into());
            }
            let id = musicbrainz::artwork_release(&first.album, &first.album_artist)?;
            let url = format!("https://coverartarchive.org/release/{id}/front-1200");
            let agent: ureq::Agent = ureq::Agent::config_builder()
                .timeout_global(Some(Duration::from_secs(30)))
                .build()
                .into();
            let bytes = agent
                .get(&url)
                .header(
                    "User-Agent",
                    "mausiker/0.1.0 (https://github.com/glennDittmann/mausiker)",
                )
                .call()
                .map_err(err)?
                .body_mut()
                .with_config()
                .limit(MAX_IMAGE)
                .read_to_vec()
                .map_err(err)?;
            (
                bytes,
                format!("Cover Art Archive: https://musicbrainz.org/release/{id}"),
                None,
            )
        }
    };
    Ok(Plan {
        title: format!("{} — {}", first.album_artist, first.album),
        cover: Cover {
            bytes: normalize(bytes)?,
            source,
        },
        ready,
        skipped,
        local_image,
    })
}

fn file_hash(path: &Path) -> Result<[u8; 32], String> {
    hash_reader(File::open(path).map_err(err)?)
}

fn hash_reader(mut reader: impl Read) -> Result<[u8; 32], String> {
    let mut hash = Sha256::new();
    let mut buffer = [0; 65536];
    loop {
        let n = reader.read(&mut buffer).map_err(err)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    Ok(hash.finalize().into())
}

// Hash the actual compressed media payload, independent of changed MP4 offsets.
fn media_hash(path: &Path) -> Result<[u8; 32], String> {
    let mut file = File::open(path).map_err(err)?;
    let length = file.metadata().map_err(err)?.len();
    let mut hash = Sha256::new();
    let mut found = false;
    while file.stream_position().map_err(err)? < length {
        let start = file.stream_position().map_err(err)?;
        let mut header = [0; 8];
        file.read_exact(&mut header).map_err(err)?;
        let size = u32::from_be_bytes(header[..4].try_into().unwrap());
        let (size, header_len) = match size {
            0 => (length - start, 8),
            1 => {
                let mut extended = [0; 8];
                file.read_exact(&mut extended).map_err(err)?;
                (u64::from_be_bytes(extended), 16)
            }
            n => (n as u64, 8),
        };
        if size < header_len || size > length - start {
            return Err("Invalid MP4 atom size".into());
        }
        if &header[4..] == b"mdat" {
            found = true;
            let mut remaining = size - header_len;
            let mut buffer = [0; 65536];
            while remaining > 0 {
                let count = remaining.min(buffer.len() as u64) as usize;
                file.read_exact(&mut buffer[..count]).map_err(err)?;
                hash.update(&buffer[..count]);
                remaining -= count as u64;
            }
        }
        file.seek(SeekFrom::Start(start + size)).map_err(err)?;
    }
    if !found {
        return Err("MP4 contains no media data".into());
    }
    Ok(hash.finalize().into())
}

fn write_cover(path: &Path, cover: &[u8]) -> Result<(), String> {
    let mut file = File::open(path).map_err(err)?;
    let mp4 = Mp4File::read_from(&mut file, ParseOptions::new()).map_err(err)?;
    let mut tag = mp4.ilst().cloned().unwrap_or_else(Ilst::new);
    if tag.pictures().is_some_and(|mut p| p.next().is_some()) {
        return Err("Artwork already exists; preserving it".into());
    }
    let picture = Picture::from_reader(&mut Cursor::new(cover)).map_err(err)?;
    tag.insert_picture(picture);
    tag.save_to_path(path, WriteOptions::default())
        .map_err(err)?;
    let reread = Mp4File::read_from(&mut File::open(path).map_err(err)?, ParseOptions::new())
        .map_err(err)?;
    let mut verified_tag = reread.ilst().cloned().unwrap_or_else(Ilst::new);
    verified_tag.remove_pictures();
    if verified_tag != mp4.ilst().cloned().unwrap_or_else(Ilst::new) {
        return Err("Non-artwork metadata changed during embedding".into());
    }
    if embedded(path)?.as_deref() != Some(cover) {
        return Err("Written cover failed verification".into());
    }
    Ok(())
}

pub fn apply(plan: Plan) -> Vec<String> {
    let mut results = Vec::new();
    let mut all_embedded = true;
    for (path, expected) in plan.ready {
        let result = embed(&path, &expected, &plan.cover.bytes);
        results.push(match result {
            Ok(()) => format!("Embedded: {}", path.display()),
            Err(e) => {
                all_embedded = false;
                format!("Failed: {}: {e}", path.display())
            }
        });
    }
    results.extend(plan.skipped.into_iter().map(|s| format!("Skipped: {s}")));
    if let Some(image) = plan.local_image {
        let path = image.path.display();
        results.push(if all_embedded {
            match image.remove_if_unchanged() {
                Ok(()) => format!("Deleted source image: {path}"),
                Err(error) => format!("Could not delete source image: {path}: {error}"),
            }
        } else {
            format!("Kept source image after embedding failure: {path}")
        });
    }
    results
}

fn embed(path: &Path, expected: &[u8; 32], cover: &[u8]) -> Result<(), String> {
    let metadata = fs::symlink_metadata(path).map_err(err)?;
    if !metadata.file_type().is_file() {
        return Err("Only regular files can be updated".into());
    }
    if &file_hash(path)? != expected {
        return Err("Track changed since preview; review again".into());
    }
    if any_art(path)? {
        return Err("Existing artwork preserved".into());
    }
    let temporary = path.with_file_name(format!(
        ".{}.artwork.partial.m4a",
        path.file_name()
            .ok_or("Missing filename")?
            .to_string_lossy()
    ));
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(err)?;
    let result = (|| {
        let mut input = File::open(path).map_err(err)?;
        std::io::copy(&mut input, &mut output).map_err(err)?;
        output.sync_all().map_err(err)?;
        if &file_hash(&temporary)? != expected {
            return Err("Track changed while copying".into());
        }
        let before = lofty::read_from_path(path).map_err(err)?;
        let audio_hash = media_hash(path)?;
        write_cover(&temporary, cover)?;
        let after = lofty::read_from_path(&temporary).map_err(err)?;
        if before.properties().duration() != after.properties().duration()
            || before.properties().sample_rate() != after.properties().sample_rate()
            || before.properties().channels() != after.properties().channels()
            || audio_hash != media_hash(&temporary)?
        {
            return Err("Audio verification failed".into());
        }
        fs::set_permissions(&temporary, metadata.permissions()).map_err(err)?;
        output.sync_all().map_err(err)?;
        if &file_hash(path)? != expected {
            return Err("Track changed during embedding".into());
        }
        fs::rename(&temporary, path).map_err(err)
    })();
    drop(output);
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

/// Conversion only reuses local artwork; online candidates always need a preview.
pub fn fill_conversion(source: &Path, temporary: &Path) -> Result<(), String> {
    if any_art(temporary)? {
        return Ok(());
    }
    let track = library::read_track(source).map_err(err)?;
    if let Some((bytes, _)) = local_cover(&track)? {
        let cover = normalize(bytes)?;
        let before = media_hash(temporary)?;
        write_cover(temporary, &cover)?;
        if before != media_hash(temporary)? {
            return Err("Artwork changed converted audio payload".into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        process::Command,
        sync::atomic::{AtomicU64, Ordering},
    };
    static NEXT: AtomicU64 = AtomicU64::new(0);
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "mausiker-artwork-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root).unwrap();
            Self(root)
        }
        fn track(&self, name: &str) -> PathBuf {
            let path = self.0.join(name);
            let result = Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:duration=0.1",
                    "-c:a",
                    "aac",
                    "-metadata",
                    "album=Test album",
                    "-metadata",
                    "album_artist=Test artist",
                    "-metadata",
                    "title=Test track",
                    "-metadata",
                    "genre=Test genre",
                ])
                .arg(&path)
                .output()
                .expect("FFmpeg is required for synthetic audio tests");
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            path
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn png(width: u32, height: u32) -> Vec<u8> {
        let image = DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            width,
            height,
            image::Rgb([30, 90, 180]),
        ));
        let mut bytes = Cursor::new(Vec::new());
        image.write_to(&mut bytes, ImageFormat::Png).unwrap();
        bytes.into_inner()
    }

    #[test]
    fn image_size_aspect_ratio_and_small_sources_are_preserved() {
        let image = decode(&normalize(png(2000, 1600)).unwrap()).unwrap();
        assert_eq!((image.width(), image.height()), (1000, 800));
        let bytes = png(1000, 917);
        let cover = normalize(bytes.clone()).unwrap();
        let image = decode(&cover).unwrap();
        assert_eq!((image.width(), image.height()), (1000, 917));
        assert!(cover.len() <= bytes.len());
        let image = decode(&normalize(png(200, 202)).unwrap()).unwrap();
        assert_eq!((image.width(), image.height()), (200, 202));
        assert!(normalize(b"not an image".to_vec()).is_err());
        assert!(decode(&vec![0; MAX_IMAGE as usize + 1]).is_err());
    }

    #[test]
    fn embeds_covr_without_changing_audio_or_other_tags_and_preserves_existing_art() {
        let fixture = Fixture::new();
        let path = fixture.track("one.m4a");
        let before = library::read_track(&path).unwrap();
        assert!(!before.has_embedded_artwork);
        let audio = media_hash(&path).unwrap();
        let cover = normalize(png(1200, 1200)).unwrap();
        embed(&path, &file_hash(&path).unwrap(), &cover).unwrap();
        assert_eq!(embedded(&path).unwrap().unwrap(), cover);
        assert_eq!(media_hash(&path).unwrap(), audio);
        let after = library::read_track(&path).unwrap();
        assert!(after.has_embedded_artwork);
        assert_eq!(
            (
                before.title,
                before.album,
                before.album_artist,
                before.genre
            ),
            (after.title, after.album, after.album_artist, after.genre)
        );
        let unchanged = file_hash(&path).unwrap();
        assert!(embed(&path, &unchanged, &cover).is_err());
        assert_eq!(file_hash(&path).unwrap(), unchanged);
        let decode = Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&path)
            .args(["-map", "0:a", "-f", "null", "-"])
            .output()
            .unwrap();
        assert!(decode.status.success());
    }

    #[test]
    fn stale_preview_and_existing_partial_leave_original_untouched() {
        let fixture = Fixture::new();
        let path = fixture.track("one.m4a");
        let cover = normalize(png(1200, 1200)).unwrap();
        let before = file_hash(&path).unwrap();
        assert!(embed(&path, &[0; 32], &cover).is_err());
        let partial = fixture.0.join(".one.m4a.artwork.partial.m4a");
        fs::write(&partial, b"do not overwrite").unwrap();
        assert!(embed(&path, &before, &cover).is_err());
        assert_eq!(file_hash(&path).unwrap(), before);
        assert_eq!(fs::read(partial).unwrap(), b"do not overwrite");
    }

    #[test]
    fn resolution_prefers_matching_sibling_over_local_image_and_rejects_mixed_selection() {
        let fixture = Fixture::new();
        let one = fixture.track("one.m4a");
        let two = fixture.track("two.m4a");
        let cover = normalize(png(1200, 1200)).unwrap();
        embed(&one, &file_hash(&one).unwrap(), &cover).unwrap();
        let local_image = fixture.0.join("cover.png");
        fs::write(&local_image, png(1200, 1200)).unwrap();
        let track = library::read_track(&two).unwrap();
        let plan = prepare(vec![track.clone()]).unwrap();
        assert!(plan.cover.source.starts_with("Embedded:"));
        assert_eq!(plan.cover.bytes, cover);
        let mut different = track.clone();
        different.album = "Other release".into();
        assert!(prepare(vec![track.clone(), different]).is_err());
        let mut different = track.clone();
        different.path = fixture.0.join("other/two.m4a");
        assert!(prepare(vec![track, different]).is_err());
        apply(plan);
        assert_eq!(embedded(&one).unwrap().as_deref(), Some(cover.as_slice()));
        assert_eq!(embedded(&two).unwrap().unwrap(), cover);
        assert!(local_image.is_file());
    }

    #[test]
    fn local_embed_uses_and_deletes_only_first_jpeg_by_filename() {
        let fixture = Fixture::new();
        let track = library::read_track(&fixture.track("one.m4a")).unwrap();
        let cover = fixture.0.join("Album booklet 01.JpG");
        DynamicImage::new_rgb8(500, 500).save(&cover).unwrap();
        for name in [".hidden.jpg", "00.png", "Z.jpeg"] {
            fs::write(fixture.0.join(name), b"must not be selected").unwrap();
        }
        let plan = prepare(vec![track]).unwrap();
        assert_eq!(plan.cover.source, format!("Local: {}", cover.display()));
        apply(plan);
        assert!(!cover.exists());
        for name in [".hidden.jpg", "00.png", "Z.jpeg"] {
            assert_eq!(
                fs::read(fixture.0.join(name)).unwrap(),
                b"must not be selected"
            );
        }
    }

    #[test]
    fn embeds_small_local_jpeg_without_upscaling() {
        let fixture = Fixture::new();
        let path = fixture.track("one.m4a");
        fs::write(fixture.0.join("cover-art.jpg"), {
            let mut bytes = Vec::new();
            JpegEncoder::new(&mut bytes)
                .encode_image(&DynamicImage::ImageRgb8(image::RgbImage::new(200, 202)))
                .unwrap();
            bytes
        })
        .unwrap();
        let plan = prepare(vec![library::read_track(&path).unwrap()]).unwrap();
        apply(plan);
        let image = decode(&embedded(&path).unwrap().unwrap()).unwrap();
        assert_eq!((image.width(), image.height()), (200, 202));
    }

    #[test]
    fn conversion_fills_local_artwork_and_preserves_media_payload() {
        let fixture = Fixture::new();
        let source = fixture.track("source.wav");
        let output = fixture.track("output.m4a");
        let image = fixture.0.join("cover.png");
        let bytes = png(1200, 1200);
        fs::write(&image, &bytes).unwrap();
        let before = media_hash(&output).unwrap();
        fill_conversion(&source, &output).unwrap();
        assert!(any_art(&output).unwrap());
        assert_eq!(media_hash(&output).unwrap(), before);
        assert_eq!(fs::read(image).unwrap(), bytes);
    }

    #[test]
    fn keeps_source_image_if_any_listed_embedding_fails() {
        let fixture = Fixture::new();
        let one = fixture.track("one.m4a");
        let two = fixture.track("two.m4a");
        let image = fixture.0.join("cover.png");
        let bytes = png(200, 200);
        fs::write(&image, &bytes).unwrap();
        let plan = prepare(vec![
            library::read_track(&one).unwrap(),
            library::read_track(&two).unwrap(),
        ])
        .unwrap();
        fs::write(fixture.0.join(".two.m4a.artwork.partial.m4a"), b"keep").unwrap();

        apply(plan);

        assert!(any_art(&one).unwrap());
        assert!(!any_art(&two).unwrap());
        assert_eq!(fs::read(image).unwrap(), bytes);
    }

    #[test]
    fn keeps_replacement_source_image_after_embedding_the_preview() {
        let fixture = Fixture::new();
        let track = fixture.track("one.m4a");
        let image = fixture.0.join("cover.png");
        let previewed = png(200, 200);
        let replacement = png(200, 201);
        fs::write(&image, &previewed).unwrap();
        let plan = prepare(vec![library::read_track(&track).unwrap()]).unwrap();
        fs::write(&image, &replacement).unwrap();

        apply(plan);

        assert_eq!(
            embedded(&track).unwrap().unwrap(),
            normalize(previewed).unwrap()
        );
        assert_eq!(fs::read(image).unwrap(), replacement);
    }
}

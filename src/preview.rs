//! Reads what the stage shows: small and sharp versions of pictures and the
//! start of text files. It only reads. No GPUI types; everything here blocks,
//! so call it off the UI thread.

use std::fs;
use std::io::{BufReader, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use image::imageops::FilterType;
use image::{DynamicImage, ImageDecoder, ImageReader, Limits, RgbaImage, metadata::Orientation};
use jpeg_decoder::PixelFormat;
use md5::{Digest, Md5};
use resvg::{tiny_skia, usvg};

use crate::pdf;
use crate::preview_cache::{self, Store};
use crate::sandbox::Cancel;
use crate::stage::{self, Quality};
use crate::video;

const MAX_PIXELS: u64 = 200_000_000;
/// Enough for `MAX_PIXELS` of RGBA.
const MAX_ALLOC: u64 = 1 << 30;
/// The largest side of a thumbnail worth reading.
const THUMBNAIL_SIDE: u32 = 4096;
const THUMBNAIL_BYTES: u64 = 16 << 20;
/// The most that is read of a text file.
const TEXT_BYTES: u64 = 256 << 10;
const TEXT_LINES: usize = 200;
/// Characters of a line that are kept; no stage is wider.
const LINE_CHARS: usize = 500;
/// The biggest SVG that is drawn; it is parsed and drawn in this process.
const SVG_BYTES: u64 = 8 << 20;
const SVG_DEPTH: usize = 128;
const SVG_ELEMENTS: usize = 100_000;
/// Pixels of all the pictures held inside one SVG.
const SVG_EMBEDDED: u64 = 40_000_000;
/// Parsing and drawing recurse as deep as the file nests.
const SVG_STACK: usize = 64 << 20;

/// Reads a picture, cropped to the shape of a `width` by `height` stage and no
/// bigger than it, in the BGRA order GPUI draws. A small version comes from the
/// shared thumbnail cache or our own store under `cache`, from the file's EXIF
/// thumbnail or from a scaled JPEG decode; with none of these, the sharp one is
/// read at once. A broken file is an error.
pub fn load(
    path: &Path,
    size: (u32, u32),
    quality: Quality,
    cache: &Path,
) -> Result<(Quality, RgbaImage), String> {
    // A decoder that panics on a strange file must not take the window along.
    catch_unwind(AssertUnwindSafe(|| {
        if quality == Quality::Sharp {
            return decode(path, size).map(|pixels| (Quality::Sharp, pixels));
        }
        let store = Store::under(cache);
        let entry = store.entry(path);
        let kept = || entry.as_ref().and_then(|entry| store.load(entry));
        if let Some(picture) = cached_thumbnail(cache, path)
            .or_else(kept)
            .or_else(|| exif_thumbnail(path))
        {
            return Ok((Quality::Small, fit(picture, size)));
        }
        // A failed write only means it is made again next time.
        let save = |picture: &DynamicImage| {
            if let Some(entry) = &entry {
                let _ = store.save(entry, picture);
            }
        };
        if let Some(picture) = scaled_jpeg(path) {
            save(&picture);
            return Ok((Quality::Small, fit(picture, size)));
        }
        let picture = whole(path)?;
        save(&picture);
        Ok((Quality::Sharp, fit(picture, size)))
    }))
    .unwrap_or_else(|_| Err(format!("{}: the decoder gave up", path.display())))
}

/// A picture smaller than a `width` by `height` stage, whole and enlarged a
/// whole number of times without smoothing, in BGRA: it is drawn as it is.
/// `None` for any other, and for one that cannot be read: `load` tells of that.
pub fn zoomed(path: &Path, size: (u32, u32)) -> Option<RgbaImage> {
    catch_unwind(AssertUnwindSafe(|| {
        let (decoder, orientation) = open(path).ok()?;
        let (mut width, mut height) = decoder.dimensions();
        if matches!(
            orientation,
            Orientation::Rotate90
                | Orientation::Rotate270
                | Orientation::Rotate90FlipH
                | Orientation::Rotate270FlipH
        ) {
            (width, height) = (height, width);
        }
        let times = stage::zoom((width, height), size)?;
        let picture = whole(path).ok()?;
        let picture = picture.resize_exact(width * times, height * times, FilterType::Nearest);
        Some(bgra(picture))
    }))
    .ok()
    .flatten()
}

pub fn bgra(picture: DynamicImage) -> RgbaImage {
    let mut pixels = picture.into_rgba8();
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    pixels
}

/// Puts a small version of `path` into our store, unless there is one there or
/// in the shared cache.
pub fn make_small(path: &Path, cache: &Path) {
    // Whatever goes wrong shows when the picture is looked at.
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let store = Store::under(cache);
        let Some(entry) = store.entry(path) else {
            return;
        };
        if store.holds(&entry) || cached_thumbnail(cache, path).is_some() {
            return;
        }
        if let Some(picture) = scaled_jpeg(path).or_else(|| whole(path).ok()) {
            let _ = store.save(&entry, &picture);
        }
    }));
}

/// A tiny mosaic of up to four of `pictures`, of those that have a small
/// version already; none is made. In the BGRA order GPUI draws.
pub fn folder_miniature(
    pictures: &[PathBuf],
    (width, height): (u32, u32),
    cache: &Path,
) -> Option<RgbaImage> {
    catch_unwind(AssertUnwindSafe(|| {
        let store = Store::under(cache);
        let kept = |path: &PathBuf| {
            cached_thumbnail(cache, path)
                .or_else(|| store.entry(path).and_then(|entry| store.load(&entry)))
        };
        let found: Vec<DynamicImage> = pictures.iter().filter_map(kept).take(4).collect();
        let count = found.len() as u32;
        if count == 0 {
            return None;
        }
        let mut miniature = RgbaImage::new(width, height);
        let columns = count.min(2);
        let rows = count.div_ceil(2);
        for (ix, picture) in (0..).zip(found) {
            let (x, y) = (width / columns * (ix % columns), height / rows * (ix / 2));
            // The last of an odd number takes the room beside it too.
            let wide = if ix + 1 == count && ix % columns == 0 {
                width
            } else if ix % columns + 1 == columns {
                width - x
            } else {
                width / columns
            };
            let high = if ix / 2 + 1 == rows {
                height - y
            } else {
                height / rows
            };
            let part = fit(picture, (wide, high));
            image::imageops::replace(&mut miniature, &part, x.into(), y.into());
        }
        Some(miniature)
    }))
    .ok()
    .flatten()
}

/// A JPEG decoded at an eighth, a quarter or half of its size, whichever is
/// still no smaller than a small version, and turned upright. `None` for
/// anything that does not work out this way.
fn scaled_jpeg(path: &Path) -> Option<DynamicImage> {
    if !is_file(path) {
        return None;
    }
    let mut decoder = jpeg_decoder::Decoder::new(BufReader::new(fs::File::open(path).ok()?));
    decoder.set_max_decoding_buffer_size(MAX_ALLOC as usize);
    decoder.read_info().ok()?;
    let info = decoder.info()?;
    if u64::from(info.width) * u64::from(info.height) > MAX_PIXELS {
        return None;
    }
    let side = preview_cache::SIDE as u16;
    let (width, height) = decoder.scale(side, side).ok()?;
    let pixels = decoder.decode().ok()?;
    let (width, height) = (u32::from(width), u32::from(height));
    let mut picture = match info.pixel_format {
        PixelFormat::L8 => {
            DynamicImage::ImageLuma8(image::GrayImage::from_raw(width, height, pixels)?)
        }
        PixelFormat::RGB24 => {
            DynamicImage::ImageRgb8(image::RgbImage::from_raw(width, height, pixels)?)
        }
        PixelFormat::L16 | PixelFormat::CMYK32 => return None,
    };
    if let Some(orientation) = decoder.exif_data().and_then(Orientation::from_exif_chunk) {
        picture.apply_orientation(orientation);
    }
    Some(picture)
}

/// Opening a pipe would wait for ever.
fn is_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
}

/// A decoder for `path` that has read only as far as the dimensions.
fn open(path: &Path) -> Result<(impl ImageDecoder, Orientation), String> {
    let error = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    if !is_file(path) {
        return Err(error(&"not a file"));
    }
    let mut reader = ImageReader::open(path)
        .and_then(ImageReader::with_guessed_format)
        .map_err(|e| error(&e))?;
    let mut limits = Limits::default();
    limits.max_alloc = Some(MAX_ALLOC);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().map_err(|e| error(&e))?;
    let (w, h) = decoder.dimensions();
    if u64::from(w) * u64::from(h) > MAX_PIXELS {
        return Err(error(&"over 200 megapixels"));
    }
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    Ok((decoder, orientation))
}

/// The whole picture at full size, upright.
fn whole(path: &Path) -> Result<DynamicImage, String> {
    let (decoder, orientation) = open(path)?;
    let mut picture =
        DynamicImage::from_decoder(decoder).map_err(|e| format!("{}: {e}", path.display()))?;
    picture.apply_orientation(orientation);
    Ok(picture)
}

/// A PDF page or an SVG drawing as the stage shows it: whole, never cropped,
/// in BGRA, with the number of pages of a PDF. Page 1 and a drawing have a
/// small version in our store; a sharp one just fits into `size`.
pub fn sheet(
    path: &Path,
    page: u32,
    size: (u32, u32),
    quality: Quality,
    cache: &Path,
    cancel: &Cancel,
) -> Result<(Quality, RgbaImage, Option<u32>), String> {
    catch_unwind(AssertUnwindSafe(|| {
        // Asked first: a locked file says so even if a thumbnail of it is kept.
        let info = stage::is_pdf(path)
            .then(|| pdf::info(path, page, cancel))
            .transpose()?;
        let pages = info.as_ref().map(|info| info.pages);
        let draw = |room| match &info {
            Some(info) => pdf::render(path, page, info, room, cancel),
            None => drawing(path, room),
        };
        if quality == Quality::Small && page == 1 {
            let picture = small(path, cache, || {
                draw((preview_cache::SIDE, preview_cache::SIDE))
            })?;
            return Ok((Quality::Small, bgra(picture), pages));
        }
        Ok((Quality::Sharp, bgra(draw(size)?), pages))
    }))
    .unwrap_or_else(|_| Err(format!("{}: could not be drawn", path.display())))
}

/// The frame at a tenth of a video, cropped to a `size` stage, in BGRA, with
/// its length in seconds.
pub fn film(
    path: &Path,
    size: (u32, u32),
    cancel: &Cancel,
) -> Result<(RgbaImage, Option<f64>), String> {
    catch_unwind(AssertUnwindSafe(|| {
        let info = video::probe(path, cancel)?;
        let room = video::covering(info.size.ok_or("no picture in it")?, size);
        let at = info.seconds.unwrap_or(0.0) / 10.0;
        let draw = |at| video::frame(path, video::Source::Film, at, room, cancel);
        // A broken end may leave nothing there.
        let picture = draw(at).or_else(|_| draw(0.0))?;
        Ok((fit(picture, size), info.seconds))
    }))
    .unwrap_or_else(|_| Err(format!("{}: could not be drawn", path.display())))
}

/// The frames to step through a video, each as `film` gives one, handed over
/// one at a time: from the contact sheet kept in our store, or as they are
/// made, the sheet being kept once it is complete.
pub struct Frames {
    path: PathBuf,
    size: (u32, u32),
    cache: PathBuf,
    state: Making,
}

enum Making {
    New,
    Kept(std::iter::Enumerate<std::vec::IntoIter<DynamicImage>>),
    Drawing(video::Sheet, Option<preview_cache::Entry>),
    Done,
}

impl Frames {
    pub fn new(path: &Path, size: (u32, u32), cache: &Path) -> Frames {
        Frames {
            path: path.to_path_buf(),
            size,
            cache: cache.to_path_buf(),
            state: Making::New,
        }
    }

    /// The next frame and its place among them, or `None` after the last.
    pub fn draw(&mut self, cancel: &Cancel) -> Result<Option<(usize, RgbaImage)>, String> {
        catch_unwind(AssertUnwindSafe(|| self.step(cancel)))
            .unwrap_or_else(|_| Err(format!("{}: could not be drawn", self.path.display())))
    }

    fn step(&mut self, cancel: &Cancel) -> Result<Option<(usize, RgbaImage)>, String> {
        let store = Store::under(&self.cache);
        if matches!(self.state, Making::New) {
            let entry = store.sheet_entry(&self.path);
            let kept = entry
                .as_ref()
                .and_then(|entry| store.load_within(entry, video::SHEET_SIDE));
            self.state = match kept {
                Some(sheet) => Making::Kept(video::cut(&sheet).into_iter().enumerate()),
                None => {
                    let info = video::probe(&self.path, cancel)?;
                    Making::Drawing(video::Sheet::of(&info)?, entry)
                }
            };
        }
        let next = match &mut self.state {
            Making::Kept(frames) => frames.next(),
            Making::Drawing(sheet, _) => sheet.draw(&self.path, cancel),
            Making::New | Making::Done => None,
        };
        if let Some((ix, frame)) = next {
            return Ok(Some((ix, fit(frame, self.size))));
        }
        // A sheet that was not finished is not kept.
        if cancel.is_cancelled() {
            return Err("no longer wanted".into());
        }
        if let Making::Drawing(sheet, entry) = std::mem::replace(&mut self.state, Making::Done) {
            let sheet = sheet.whole()?;
            if let Some(entry) = &entry {
                // A failed write only means it is made again next time.
                let _ = store.save_within(entry, &sheet, video::SHEET_SIDE);
            }
        }
        Ok(None)
    }
}

/// What a sound file says of itself, and its cover, just fitting `size`, in
/// BGRA.
pub struct Song {
    pub title: String,
    pub artist: Option<String>,
    pub seconds: Option<f64>,
    pub cover: Option<RgbaImage>,
}

pub fn song(path: &Path, size: (u32, u32), cancel: &Cancel) -> Result<Song, String> {
    catch_unwind(AssertUnwindSafe(|| {
        let info = video::probe(path, cancel)?;
        let cover = info.cover.and_then(|cover| {
            let room = video::within(cover, size.0.min(size.1).clamp(1, THUMBNAIL_SIDE));
            video::frame(path, video::Source::Cover, 0.0, room, cancel)
                .ok()
                .map(bgra)
        });
        let name = || {
            let stem = path.file_stem().unwrap_or_default();
            stem.to_string_lossy().replace(char::is_control, " ")
        };
        Ok(Song {
            title: info.title.unwrap_or_else(name),
            artist: info.artist,
            seconds: info.seconds,
            cover,
        })
    }))
    .unwrap_or_else(|_| Err(format!("{}: could not be read", path.display())))
}

/// The first frame of a video, kept as its small version.
fn first_frame(path: &Path, cache: &Path, cancel: &Cancel) -> Result<DynamicImage, String> {
    let store = Store::under(cache);
    let entry = store.entry(path);
    if let Some(picture) = entry.as_ref().and_then(|entry| store.load(entry)) {
        return Ok(picture);
    }
    let info = video::probe(path, cancel)?;
    let room = video::within(info.size.ok_or("no picture in it")?, preview_cache::SIDE);
    let picture = video::frame(path, video::Source::Film, 0.0, room, cancel)?;
    if let Some(entry) = &entry {
        let _ = store.save(entry, &picture);
    }
    Ok(picture)
}

/// Page 1 of a PDF, an SVG, or the first frame of a video, for a tile or a
/// row: cropped to `size`.
pub fn thumb(path: &Path, size: (u32, u32), cache: &Path) -> Result<RgbaImage, String> {
    catch_unwind(AssertUnwindSafe(|| {
        let cancel = Cancel::default();
        let room = (preview_cache::SIDE, preview_cache::SIDE);
        // Not from the shared cache: its frame of a video is not the first.
        if stage::is_video(path) {
            return Ok(fit(first_frame(path, cache, &cancel)?, size));
        }
        let picture = small(path, cache, || {
            if stage::is_pdf(path) {
                let info = pdf::info(path, 1, &cancel)?;
                pdf::render(path, 1, &info, room, &cancel)
            } else {
                drawing(path, room)
            }
        })?;
        Ok(fit(picture, size))
    }))
    .unwrap_or_else(|_| Err(format!("{}: could not be drawn", path.display())))
}

/// The kept small version, or else the one `draw` makes, which is then kept.
fn small(
    path: &Path,
    cache: &Path,
    draw: impl FnOnce() -> Result<DynamicImage, String>,
) -> Result<DynamicImage, String> {
    let store = Store::under(cache);
    let entry = store.entry(path);
    let kept = || entry.as_ref().and_then(|entry| store.load(entry));
    if let Some(picture) = cached_thumbnail(cache, path).or_else(kept) {
        return Ok(picture);
    }
    let picture = draw()?;
    if let Some(entry) = &entry {
        // A failed write only means it is made again next time.
        let _ = store.save(entry, &picture);
    }
    Ok(picture)
}

/// Refuses a drawing that nests too deep, has too many parts or defines
/// entities, before the parser sees it.
fn check_svg(bytes: &[u8]) -> Result<(), &'static str> {
    // Unpacking could give any amount.
    if bytes.starts_with(&[0x1f, 0x8b]) {
        return Err("a packed drawing is not opened");
    }
    let past = |from: usize, end: &[u8]| {
        bytes[from..]
            .windows(end.len())
            .position(|part| part == end)
            .map_or(bytes.len(), |at| from + at + end.len())
    };
    let (mut at, mut depth, mut elements) = (0, 0usize, 0usize);
    while at < bytes.len() {
        if bytes[at] != b'<' {
            at += 1;
            continue;
        }
        let rest = &bytes[at..];
        if rest.starts_with(b"<!--") {
            at = past(at + 4, b"-->");
        } else if rest.starts_with(b"<![CDATA[") {
            at = past(at + 9, b"]]>");
        } else if rest.starts_with(b"<!ENTITY") {
            return Err("a drawing with entities is not opened");
        } else if rest.starts_with(b"<!") {
            // A DOCTYPE; what is declared inside it is looked at in turn.
            at += 2;
        } else if rest.starts_with(b"<?") {
            at = past(at + 2, b"?>");
        } else if rest.starts_with(b"</") {
            depth = depth.saturating_sub(1);
            at = past(at + 2, b">");
        } else {
            // To the end of the tag; a `>` may stand inside quotes.
            let mut quote = None;
            let mut end = at + 1;
            while end < bytes.len() {
                match (quote, bytes[end]) {
                    (None, b'>') => break,
                    (None, byte @ (b'"' | b'\'')) => quote = Some(byte),
                    (Some(open), byte) if byte == open => quote = None,
                    _ => {}
                }
                end += 1;
            }
            elements += 1;
            if bytes[end - 1] != b'/' {
                depth += 1;
            }
            if depth > SVG_DEPTH || elements > SVG_ELEMENTS {
                return Err("the drawing is too complex");
            }
            at = end + 1;
        }
    }
    Ok(())
}

fn fonts() -> Arc<usvg::fontdb::Database> {
    static FONTS: OnceLock<Arc<usvg::fontdb::Database>> = OnceLock::new();
    FONTS
        .get_or_init(|| {
            let mut fonts = usvg::fontdb::Database::new();
            fonts.load_system_fonts();
            Arc::new(fonts)
        })
        .clone()
}

/// Nothing outside the file is loaded: no other file and nothing from the
/// network. Of what it holds inside, only pictures of a modest size.
fn svg_options() -> usvg::Options<'static> {
    let budget = AtomicU64::new(0);
    let data = move |_: &str, data: Arc<Vec<u8>>, _: &usvg::Options| {
        let reader = ImageReader::new(std::io::Cursor::new(data.as_slice()))
            .with_guessed_format()
            .ok()?;
        let format = reader.format()?;
        let (width, height) = reader.into_dimensions().ok()?;
        let pixels = u64::from(width) * u64::from(height);
        if budget.fetch_add(pixels, Ordering::Relaxed) + pixels > SVG_EMBEDDED {
            return None;
        }
        match format {
            image::ImageFormat::Png => Some(usvg::ImageKind::PNG(data)),
            image::ImageFormat::Jpeg => Some(usvg::ImageKind::JPEG(data)),
            image::ImageFormat::WebP => Some(usvg::ImageKind::WEBP(data)),
            _ => None,
        }
    };
    usvg::Options {
        fontdb: fonts(),
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_data: Box::new(data),
            resolve_string: Box::new(|_, _| None),
        },
        ..Default::default()
    }
}

/// An SVG drawn to just fit into `room`.
fn drawing(path: &Path, room: (u32, u32)) -> Result<DynamicImage, String> {
    if !is_file(path) {
        return Err("not a file".into());
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .and_then(|file| file.take(SVG_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > SVG_BYTES {
        return Err("the drawing is too big".into());
    }
    check_svg(&bytes)?;
    let draw = || {
        let tree = usvg::Tree::from_data(&bytes, &svg_options())
            .map_err(|_| "not a readable SVG".to_string())?;
        let size = tree.size();
        let scale = (room.0 as f32 / size.width()).min(room.1 as f32 / size.height());
        let side = |length: f32| ((length * scale).round() as u32).clamp(1, THUMBNAIL_SIDE);
        let mut pixmap = tiny_skia::Pixmap::new(side(size.width()), side(size.height()))
            .ok_or("the drawing has no size")?;
        let transform = tiny_skia::Transform::from_scale(scale, scale);
        resvg::render(&tree, transform, &mut pixmap.as_mut());
        let (width, height) = (pixmap.width(), pixmap.height());
        let straight = pixmap.pixels().iter().flat_map(|pixel| {
            let pixel = pixel.demultiply();
            [pixel.red(), pixel.green(), pixel.blue(), pixel.alpha()]
        });
        RgbaImage::from_raw(width, height, straight.collect())
            .map(DynamicImage::ImageRgba8)
            .ok_or_else(|| "the drawing has no size".to_string())
    };
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(SVG_STACK)
            .spawn_scoped(scope, draw)
            .map_err(|e| e.to_string())?
            .join()
            .unwrap_or_else(|_| Err("could not be drawn".into()))
    })
}

/// The whole picture, then fitted to the stage.
fn decode(path: &Path, size: (u32, u32)) -> Result<RgbaImage, String> {
    Ok(fit(whole(path)?, size))
}

/// The largest centred part of `picture` with the shape `wide` by `high`.
fn crop(picture: DynamicImage, wide: u32, high: u32) -> DynamicImage {
    let (w, h) = (picture.width(), picture.height());
    let (wide, high) = (u64::from(wide.max(1)), u64::from(high.max(1)));
    let crop_width = (u64::from(h) * wide / high).clamp(1, u64::from(w)) as u32;
    let crop_height = (u64::from(w) * high / wide).clamp(1, u64::from(h)) as u32;
    if (crop_width, crop_height) == (w, h) {
        return picture;
    }
    picture.crop_imm(
        (w - crop_width) / 2,
        (h - crop_height) / 2,
        crop_width,
        crop_height,
    )
}

/// Crops to the stage's shape, shrinks to its size and orders the bytes BGRA.
/// Small and sharp versions both pass here, so they show the same part.
fn fit(picture: DynamicImage, (width, height): (u32, u32)) -> RgbaImage {
    let mut picture = crop(picture, width, height);
    if picture.width() > width || picture.height() > height {
        picture = picture.thumbnail_exact(width.max(1), height.max(1));
    }
    bgra(picture)
}

/// `$XDG_CACHE_HOME`, or `~/.cache`.
pub fn cache_home() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/".into())).join(".cache")
        })
}

/// The `file://` URI of an absolute path, escaped as GLib does it. Qt leaves
/// `;` as it is, so such a name has a second spelling.
fn file_uris(path: &Path) -> Vec<String> {
    let escaped = |plain: &[u8]| {
        let mut uri = String::from("file://");
        for &byte in path.as_os_str().as_bytes() {
            if byte.is_ascii_alphanumeric() || plain.contains(&byte) {
                uri.push(char::from(byte));
            } else {
                uri.push_str(&format!("%{byte:02X}"));
            }
        }
        uri
    };
    let mut uris = vec![escaped(b"-_.~/!$&'()*+,=:@")];
    if path.as_os_str().as_bytes().contains(&b';') {
        uris.push(escaped(b"-_.~/!$&'()*+,=:@;"));
    }
    uris
}

/// The name a thumbnail of `uri` has in the shared cache.
fn thumbnail_name(uri: &str) -> String {
    let digest = Md5::digest(uri.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("{hex}.png")
}

/// The value of a PNG text chunk that comes before the picture data.
fn png_text<'a>(png: &'a [u8], key: &str) -> Option<&'a [u8]> {
    let mut rest = png.strip_prefix(b"\x89PNG\r\n\x1a\n")?;
    loop {
        let (length, after) = rest.split_first_chunk::<4>()?;
        let length = u32::from_be_bytes(*length) as usize;
        let (kind, after) = after.split_first_chunk::<4>()?;
        if kind == b"IDAT" {
            return None;
        }
        let data = after.get(..length)?;
        if kind == b"tEXt"
            && let Some(value) = data.strip_prefix(key.as_bytes())
            && let Some(value) = value.strip_prefix(&[0])
        {
            return Some(value);
        }
        // Past the data and its checksum.
        rest = after.get(length.checked_add(4)?..)?;
    }
}

/// The freedesktop thumbnail of `path`, if it was made from the file as it is
/// now. The shared cache is only ever read.
fn cached_thumbnail(cache: &Path, path: &Path) -> Option<DynamicImage> {
    let modified = fs::metadata(path).ok()?.mtime().to_string();
    let uris = file_uris(path);
    ["large", "x-large", "normal"].iter().find_map(|folder| {
        let folder = cache.join("thumbnails").join(folder);
        uris.iter().find_map(|uri| {
            let file = folder.join(thumbnail_name(uri));
            if !is_file(&file) {
                return None;
            }
            let mut bytes = Vec::new();
            fs::File::open(file)
                .ok()?
                .take(THUMBNAIL_BYTES)
                .read_to_end(&mut bytes)
                .ok()?;
            if png_text(&bytes, "Thumb::MTime")? != modified.as_bytes() {
                return None;
            }
            small_picture(&bytes)
        })
    })
}

/// Decodes a thumbnail held in memory, refusing one that claims to be big.
fn small_picture(bytes: &[u8]) -> Option<DynamicImage> {
    let mut reader = ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(THUMBNAIL_SIDE);
    limits.max_image_height = Some(THUMBNAIL_SIDE);
    reader.limits(limits);
    reader.decode().ok()
}

/// The thumbnail a camera put inside the file, turned upright and with any
/// black bars around it cut off.
fn exif_thumbnail(path: &Path) -> Option<DynamicImage> {
    if !is_file(path) {
        return None;
    }
    let mut file = BufReader::new(fs::File::open(path).ok()?);
    let exif = exif::Reader::new().read_from_container(&mut file).ok()?;
    let number = |tag| {
        let field = exif.get_field(tag, exif::In::THUMBNAIL)?;
        Some(field.value.get_uint(0)? as usize)
    };
    let start = number(exif::Tag::JPEGInterchangeFormat)?;
    let length = number(exif::Tag::JPEGInterchangeFormatLength)?;
    let bytes = exif.buf().get(start..start.checked_add(length)?)?;
    let thumbnail = small_picture(bytes)?;
    let (decoder, orientation) = open(path).ok()?;
    let (width, height) = decoder.dimensions();
    // The thumbnail lies the same way as the stored picture: cut, then turn.
    let mut thumbnail = crop(thumbnail, width, height);
    thumbnail.apply_orientation(orientation);
    Some(thumbnail)
}

/// Bytes from the start of a file that tell whether it is text.
pub const SNIFF: usize = 8 << 10;

/// Whether `bytes` are text: valid UTF-8 without NUL in the first 8 KB.
pub fn is_text(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(SNIFF)];
    !head.contains(&0)
        && std::str::from_utf8(head)
            .err()
            .is_none_or(|error| error.error_len().is_none())
}

/// The first lines of `bytes`, if [`is_text`]. A character cut off at an end is
/// left out.
pub fn text_lines(bytes: &[u8]) -> Option<Vec<String>> {
    if !is_text(bytes) {
        return None;
    }
    let whole = match std::str::from_utf8(bytes) {
        Err(error) if error.error_len().is_none() => &bytes[..error.valid_up_to()],
        _ => bytes,
    };
    let text = String::from_utf8_lossy(whole);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let clean = |line: &str| {
        line.chars()
            .take(LINE_CHARS)
            .flat_map(|c| {
                let (c, times) = match c {
                    '\t' => (' ', 4),
                    c if c.is_control() => (' ', 1),
                    c => (c, 1),
                };
                std::iter::repeat_n(c, times)
            })
            .collect()
    };
    Some(text.lines().take(TEXT_LINES).map(clean).collect())
}

/// `text_lines` of the start of a file; `None` too if it cannot be read.
pub fn read_text(path: &Path) -> Option<Vec<String>> {
    if !is_file(path) {
        return None;
    }
    let file = fs::OpenOptions::new()
        .read(true)
        // Should a pipe have taken the file's place, do not wait for it.
        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
        .open(path)
        .ok()?;
    let mut bytes = Vec::new();
    file.take(TEXT_BYTES).read_to_end(&mut bytes).ok()?;
    text_lines(&bytes)
}

/// The family fontconfig gives for `monospace`; GPUI only knows real names.
pub fn monospace_family() -> Option<String> {
    let output = Command::new("fc-match")
        .args(["--format=%{family[0]}", "monospace"])
        .output()
        .ok()?;
    let family = String::from_utf8(output.stdout).ok()?;
    (output.status.success() && !family.is_empty()).then_some(family)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dnd::Sample;
    use std::io::Cursor;

    fn crc(bytes: &[u8]) -> u32 {
        !bytes.iter().fold(!0u32, |crc, &byte| {
            (0..8).fold(crc ^ u32::from(byte), |c, _| {
                (c >> 1) ^ (0xedb8_8320 & (c & 1).wrapping_neg())
            })
        })
    }

    /// One PNG chunk, `chunk` being its type and data.
    fn chunk(chunk: &[u8]) -> Vec<u8> {
        let mut bytes = (chunk.len() as u32 - 4).to_be_bytes().to_vec();
        bytes.extend(chunk);
        bytes.extend(crc(chunk).to_be_bytes());
        bytes
    }

    /// A PNG that only declares its dimensions.
    fn png_header(width: u32, height: u32) -> Vec<u8> {
        let mut file = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut header = b"IHDR".to_vec();
        header.extend(width.to_be_bytes());
        header.extend(height.to_be_bytes());
        header.extend([8, 2, 0, 0, 0]);
        for part in [header.as_slice(), b"IDAT", b"IEND"] {
            file.extend(chunk(part));
        }
        file
    }

    fn encoded(width: u32, height: u32, colour: [u8; 3], format: image::ImageFormat) -> Vec<u8> {
        let mut bytes = Cursor::new(Vec::new());
        image::RgbImage::from_pixel(width, height, image::Rgb(colour))
            .write_to(&mut bytes, format)
            .unwrap();
        bytes.into_inner()
    }

    /// Puts a thumbnail of `path` into the shared cache under `cache`.
    fn thumbnail(cache: &Path, folder: &str, path: &Path, modified: i64) {
        let mut png = encoded(32, 8, [0, 255, 0], image::ImageFormat::Png);
        let text = format!("tEXtThumb::MTime\0{modified}");
        // Behind the signature and the header chunk.
        png.splice(33..33, chunk(text.as_bytes()));
        let folder = cache.join("thumbnails").join(folder);
        fs::create_dir_all(&folder).unwrap();
        let name = thumbnail_name(&file_uris(path)[0]);
        fs::write(folder.join(name), png).unwrap();
    }

    #[test]
    fn a_thumbnail_is_found_by_the_md5_of_the_uri_unless_stale() {
        // The example of the freedesktop specification.
        assert_eq!(
            thumbnail_name("file:///home/jens/photos/me.png"),
            "c6ee772d9e49320e97ec29a7eb5b1697.png"
        );
        assert_eq!(
            file_uris(Path::new("/a b/#é(1).png")),
            ["file:///a%20b/%23%C3%A9(1).png"]
        );
        let temp = Sample::create().unwrap();
        let cache = temp.dir().join("cache");
        let path = temp.dir().join("my red.png");
        fs::write(&path, encoded(64, 16, [255, 0, 0], image::ImageFormat::Png)).unwrap();
        let modified = fs::metadata(&path).unwrap().mtime();
        let small = || load(&path, (16, 4), Quality::Small, &cache).unwrap();

        assert_eq!(small().0, Quality::Sharp);
        thumbnail(&cache, "large", &path, modified - 1);
        assert!(cached_thumbnail(&cache, &path).is_none());
        for folder in ["normal", "x-large", "large"] {
            thumbnail(&cache, folder, &path, modified);
            let (quality, pixels) = small();
            assert_eq!(quality, Quality::Small, "{folder}");
            assert_eq!(pixels.dimensions(), (16, 4));
            assert_eq!(pixels.get_pixel(0, 0).0, [0, 255, 0, 255]);
            fs::remove_dir_all(cache.join("thumbnails").join(folder)).unwrap();
        }
        // The sharp one never comes from the cache.
        thumbnail(&cache, "large", &path, modified);
        let (_, sharp) = load(&path, (16, 4), Quality::Sharp, &cache).unwrap();
        assert_eq!(sharp.get_pixel(0, 0).0, [0, 0, 255, 255]);
    }

    /// A blue JPEG with a red thumbnail in its EXIF, bars above and below.
    fn jpeg_with_exif_thumbnail() -> Vec<u8> {
        let mut inner = image::RgbImage::from_pixel(16, 12, image::Rgb([0, 0, 0]));
        for (_, y, pixel) in inner.enumerate_pixels_mut() {
            if (2..10).contains(&y) {
                *pixel = image::Rgb([255, 0, 0]);
            }
        }
        let mut thumbnail = Cursor::new(Vec::new());
        inner
            .write_to(&mut thumbnail, image::ImageFormat::Jpeg)
            .unwrap();
        let thumbnail = thumbnail.into_inner();

        let mut tiff = b"II*\0\x08\0\0\0".to_vec();
        // An empty first directory that points to the thumbnail's.
        tiff.extend(0u16.to_le_bytes());
        tiff.extend(14u32.to_le_bytes());
        tiff.extend(2u16.to_le_bytes());
        for (tag, value) in [(0x0201u16, 44u32), (0x0202, thumbnail.len() as u32)] {
            tiff.extend(tag.to_le_bytes());
            tiff.extend(4u16.to_le_bytes());
            tiff.extend(1u32.to_le_bytes());
            tiff.extend(value.to_le_bytes());
        }
        tiff.extend(0u32.to_le_bytes());
        assert_eq!(tiff.len(), 44);
        tiff.extend(thumbnail);

        let mut file = encoded(96, 48, [0, 0, 255], image::ImageFormat::Jpeg);
        let mut segment = vec![0xff, 0xe1];
        segment.extend((tiff.len() as u16 + 8).to_be_bytes());
        segment.extend(b"Exif\0\0");
        segment.extend(tiff);
        file.splice(2..2, segment);
        file
    }

    #[test]
    fn the_exif_thumbnail_is_the_small_version_without_its_bars() {
        let temp = Sample::create().unwrap();
        let path = temp.dir().join("camera.jpg");
        fs::write(&path, jpeg_with_exif_thumbnail()).unwrap();
        let (quality, pixels) = load(&path, (8, 4), Quality::Small, temp.dir()).unwrap();
        assert_eq!(quality, Quality::Small);
        assert_eq!(pixels.dimensions(), (8, 4));
        for y in [0, 3] {
            let [blue, _, red, _] = pixels.get_pixel(4, y).0;
            assert!(red > 150 && blue < 100, "row {y}: {red} {blue}");
        }
    }

    #[test]
    fn a_jpeg_has_a_scaled_upright_small_version_which_is_kept() {
        let temp = Sample::create().unwrap();
        let cache = temp.dir().join("cache");
        let path = temp.dir().join("big.jpg");
        let mut file = encoded(4096, 2048, [0, 0, 255], image::ImageFormat::Jpeg);
        // EXIF orientation 6: a quarter turn.
        let mut tiff = b"II*\0\x08\0\0\0\x01\0".to_vec();
        tiff.extend([0x12, 0x01, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0]);
        tiff.extend(0u32.to_le_bytes());
        let mut segment = vec![0xff, 0xe1];
        segment.extend((tiff.len() as u16 + 8).to_be_bytes());
        segment.extend(b"Exif\0\0");
        segment.extend(tiff);
        file.splice(2..2, segment);
        fs::write(&path, file).unwrap();

        let scaled = scaled_jpeg(&path).unwrap();
        assert_eq!((scaled.width(), scaled.height()), (256, 512));
        let store = Store::under(&cache);
        let entry = store.entry(&path).unwrap();
        let (quality, _) = load(&path, (100, 200), Quality::Small, &cache).unwrap();
        assert_eq!(quality, Quality::Small);
        assert!(store.holds(&entry));
        let kept = store.load(&entry).unwrap();
        assert_eq!((kept.width(), kept.height()), (256, 512));
    }

    #[test]
    fn small_versions_are_made_ahead_and_only_in_the_store() {
        let temp = Sample::create().unwrap();
        let cache = temp.dir().join("cache");
        let store = Store::under(&cache);
        let path = temp.dir().join("moon.webp");
        make_small(&path, &cache);
        let entry = store.entry(&path).unwrap();
        assert!(store.holds(&entry));
        let (quality, _) = load(&path, (64, 64), Quality::Small, &cache).unwrap();
        assert_eq!(quality, Quality::Small);
        // What cannot be read leaves nothing behind.
        let broken = temp.dir().join("broken.jpg");
        fs::write(&broken, b"not a picture").unwrap();
        make_small(&broken, &cache);
        assert!(!store.holds(&store.entry(&broken).unwrap()));
    }

    #[test]
    fn an_svg_is_drawn_whole_at_the_asked_size_and_kept_small() {
        let temp = Sample::create().unwrap();
        let cache = temp.dir().join("cache");
        let path = temp.dir().join("-a red.svg");
        fs::write(
            &path,
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="10">
                 <rect width="10" height="10" fill="red"/></svg>"#,
        )
        .unwrap();
        let cancel = Cancel::default();
        let sheet = |quality| sheet(&path, 1, (400, 400), quality, &cache, &cancel).unwrap();
        let (quality, pixels, pages) = sheet(Quality::Sharp);
        assert_eq!((quality, pages), (Quality::Sharp, None));
        assert_eq!(pixels.dimensions(), (400, 200));
        assert_eq!(pixels.get_pixel(10, 10).0, [0, 0, 255, 255]);
        assert_eq!(pixels.get_pixel(390, 10).0[3], 0);
        assert_eq!(sheet(Quality::Small).1.dimensions(), (512, 256));
        let store = Store::under(&cache);
        assert!(store.holds(&store.entry(&path).unwrap()));
        assert_eq!(
            thumb(&path, (30, 30), &cache).unwrap().dimensions(),
            (30, 30)
        );
    }

    #[test]
    fn an_svg_loads_no_other_file() {
        let temp = Sample::create().unwrap();
        let red = temp.dir().join("red.png");
        fs::write(&red, encoded(8, 8, [255, 0, 0], image::ImageFormat::Png)).unwrap();
        let path = temp.dir().join("link.svg");
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8">
                 <image href="{}" width="8" height="8"/>
                 <image href="red.png" width="8" height="8"/></svg>"#,
            red.display()
        );
        fs::write(&path, svg).unwrap();
        let drawn = drawing(&path, (8, 8)).unwrap().to_rgba8();
        assert_eq!(drawn.get_pixel(4, 4).0[3], 0);
    }

    #[test]
    fn an_svg_that_is_too_big_or_deep_is_refused() {
        let nested = |depth: usize| {
            format!(
                "<svg>{}{}</svg>",
                "<g a='>/'>".repeat(depth),
                "</g>".repeat(depth)
            )
        };
        assert!(check_svg(nested(SVG_DEPTH - 1).as_bytes()).is_ok());
        assert!(check_svg(nested(100_000).as_bytes()).is_err());
        assert!(check_svg("<a/>".repeat(SVG_ELEMENTS + 1).as_bytes()).is_err());
        assert!(check_svg(b"<!DOCTYPE s [<!ENTITY a \"b\">]><svg/>").is_err());
        assert!(check_svg(&[0x1f, 0x8b, 8, 0]).is_err());
        assert!(check_svg(b"<!-- <g> --><svg><![CDATA[<g>]]></svg>").is_ok());
        let temp = Sample::create().unwrap();
        let path = temp.dir().join("huge.svg");
        fs::write(&path, vec![b' '; SVG_BYTES as usize + 1]).unwrap();
        assert!(drawing(&path, (8, 8)).unwrap_err().contains("too big"));
    }

    #[test]
    fn a_video_gives_a_frame_for_the_stage_a_thumb_and_a_kept_sheet() {
        let temp = Sample::create().unwrap();
        let cache = temp.dir().join("cache");
        let Some(path) = crate::video::tests::film(temp.dir(), "film.mp4", "320x240") else {
            return;
        };
        let cancel = Cancel::default();
        let (shown, seconds) = film(&path, (100, 100), &cancel).unwrap();
        assert_eq!(shown.dimensions(), (100, 100));
        assert!(seconds.is_some());
        assert_eq!(
            thumb(&path, (40, 20), &cache).unwrap().dimensions(),
            (40, 20)
        );
        let store = Store::under(&cache);
        assert!(store.holds(&store.entry(&path).unwrap()));
        let all = |cancel: &Cancel| {
            let mut frames = Frames::new(&path, (100, 100), &cache);
            std::iter::from_fn(|| frames.draw(cancel).unwrap()).collect::<Vec<_>>()
        };
        let stepped = all(&cancel);
        assert_eq!(stepped.len(), 12);
        assert_eq!(stepped[0].0, 6);
        assert_eq!(stepped[0].1.dimensions(), (100, 100));
        assert!(store.holds(&store.sheet_entry(&path).unwrap()));
        // From the store: nothing is run for a request already dropped.
        let ticket = crate::sandbox::Ticket::default();
        ticket.cancel();
        let mut kept = Frames::new(&path, (100, 100), &cache);
        assert_eq!(kept.draw(&ticket.watch()).unwrap().unwrap().0, 0);
    }

    #[test]
    fn a_pdf_page_is_whole_and_only_the_first_is_kept() {
        let temp = Sample::create().unwrap();
        let cache = temp.dir().join("cache");
        let path = temp.dir().join("two.pdf");
        fs::write(&path, pdf::tests::two_pages()).unwrap();
        let cancel = Cancel::default();
        let sheet =
            |page, quality| sheet(&path, page, (300, 300), quality, &cache, &cancel).unwrap();
        let (quality, pixels, pages) = sheet(2, Quality::Small);
        assert_eq!((quality, pages), (Quality::Sharp, Some(2)));
        assert_eq!(pixels.dimensions(), (300, 150));
        let store = Store::under(&cache);
        let entry = store.entry(&path).unwrap();
        assert!(!store.holds(&entry));
        let (quality, pixels, _) = sheet(1, Quality::Small);
        assert_eq!(quality, Quality::Small);
        assert_eq!(pixels.dimensions(), (256, 512));
        assert!(store.holds(&entry));
        assert_eq!(
            thumb(&path, (40, 20), &cache).unwrap().dimensions(),
            (40, 20)
        );
    }

    #[test]
    fn decodes_to_the_stage_size_in_bgra() {
        let temp = Sample::create().unwrap();
        let path = temp.dir().join("red.png");
        image::RgbaImage::from_pixel(400, 100, image::Rgba([255, 0, 0, 255]))
            .save(&path)
            .unwrap();
        let pixels = decode(&path, (50, 50)).unwrap();
        assert_eq!(pixels.dimensions(), (50, 50));
        assert_eq!(pixels.get_pixel(0, 0).0, [0, 0, 255, 255]);
        // Never enlarged, only cropped to the stage's shape.
        assert_eq!(decode(&path, (800, 800)).unwrap().dimensions(), (100, 100));
        let sample = decode(&temp.dir().join("orange.webp"), (640, 360)).unwrap();
        assert_eq!(sample.dimensions(), (640, 360));
    }

    #[test]
    fn a_small_picture_is_enlarged_whole_and_without_smoothing() {
        let temp = Sample::create().unwrap();
        let path = temp.dir().join("dots.png");
        let dots = image::RgbaImage::from_fn(48, 48, |x, _| {
            image::Rgba([if x % 2 == 0 { 255 } else { 0 }, 0, 0, 255])
        });
        dots.save(&path).unwrap();
        // Not cropped to the stage's shape.
        let pixels = zoomed(&path, (400, 800)).unwrap();
        assert_eq!(pixels.dimensions(), (192, 192));
        assert_eq!(pixels.get_pixel(3, 191).0, [0, 0, 255, 255]);
        assert_eq!(pixels.get_pixel(4, 0).0, [0, 0, 0, 255]);
        assert!(zoomed(&path, (47, 800)).is_none());
        assert!(zoomed(&temp.dir().join("missing.png"), (400, 800)).is_none());
    }

    #[test]
    fn corrupt_and_huge_pictures_are_errors() {
        let temp = Sample::create().unwrap();
        let file = |name: &str, bytes: &[u8]| {
            let path = temp.dir().join(name);
            fs::write(&path, bytes).unwrap();
            path
        };
        for (name, bytes) in [
            ("empty.png", &b""[..]),
            ("text.jpg", b"not a picture"),
            ("cut.webp", b"RIFF\x10\0\0\0WEBPVP8 "),
            ("header.png", &png_header(10, 10)),
        ] {
            assert!(decode(&file(name, bytes), (10, 10)).is_err(), "{name}");
        }
        let huge = file("huge.png", &png_header(20_000, 10_001));
        let error = decode(&huge, (10, 10)).unwrap_err();
        assert!(error.contains("200 megapixels"), "{error}");
        assert!(decode(temp.dir(), (10, 10)).is_err());
    }

    #[test]
    fn truncated_and_lying_pictures_never_panic() {
        let temp = Sample::create().unwrap();
        let path = temp.dir().join("cut");
        let mut lying = encoded(8, 8, [1, 2, 3], image::ImageFormat::Png);
        lying.splice(8..33, png_header(9000, 9000)[8..33].to_vec());
        let whole = jpeg_with_exif_thumbnail();
        let webp = fs::read(temp.dir().join("moon.webp")).unwrap();
        let mut files = vec![lying, png_header(u32::MAX, u32::MAX)];
        for bytes in [&whole, &webp] {
            files.extend([2, 3, 10, 100].map(|part| bytes[..bytes.len() / part].to_vec()));
            files.extend([1, 3, 12, 40].map(|length| bytes[..length].to_vec()));
        }
        for bytes in files {
            fs::write(&path, bytes).unwrap();
            for quality in [Quality::Small, Quality::Sharp] {
                // An error or a part of a picture: either will do.
                let _ = load(&path, (20, 20), quality, temp.dir());
            }
        }
    }

    #[test]
    fn text_is_told_from_other_files() {
        let lines = |bytes: &[u8]| text_lines(bytes);
        assert_eq!(
            lines("\u{feff}héllo\r\n\tx\u{1b}\n".as_bytes()).unwrap(),
            ["héllo", "    x "]
        );
        assert_eq!(lines(b"").unwrap(), Vec::<String>::new());
        let utf16: Vec<u8> = "\u{feff}hi"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(lines(&utf16), None);
        assert_eq!(lines(b"\x7fELF\x02\x01\x01\0\0"), None);
        assert_eq!(lines(b"abc\xffdef"), None);
        // Cut in the middle of a character, at the end of the file or of 8 KB.
        assert_eq!(lines(&"aé".as_bytes()[..2]).unwrap(), ["a"]);
        let long = format!("{}é\nmore", "a\n".repeat(SNIFF / 2 - 1) + "a");
        assert!(std::str::from_utf8(&long.as_bytes()[..SNIFF]).is_err());
        assert_eq!(lines(long.as_bytes()).unwrap().len(), TEXT_LINES);
        // A NUL after the first 8 KB does not count.
        let mut late = vec![b'a'; SNIFF];
        late.push(0);
        assert!(lines(&late).is_some());
    }

    #[test]
    fn only_the_start_of_a_file_is_read() {
        let temp = Sample::create().unwrap();
        let path = temp.dir().join("long.txt");
        fs::write(&path, "x\n".repeat(1000)).unwrap();
        assert_eq!(read_text(&path).unwrap().len(), TEXT_LINES);
        fs::write(&path, "é".repeat(TEXT_BYTES as usize)).unwrap();
        assert_eq!(read_text(&path).unwrap()[0].chars().count(), LINE_CHARS);
        assert_eq!(read_text(temp.dir()), None);
        assert_eq!(read_text(&temp.dir().join("missing")), None);
    }

    #[test]
    fn a_folder_miniature_uses_only_the_small_versions_there_are() {
        let temp = crate::dnd::Sample::create().unwrap();
        let cache = temp.dir().join("cache");
        let pictures: Vec<PathBuf> = (0..3)
            .map(|i| {
                let path = temp.dir().join(format!("{i}.png"));
                let colour = image::Rgb([i * 100, 0, 0]);
                image::RgbImage::from_pixel(40, 40, colour)
                    .save(&path)
                    .unwrap();
                path
            })
            .collect();
        let miniature = || folder_miniature(&pictures, (28, 20), &cache);
        assert_eq!(miniature(), None);
        // Nothing was made by asking.
        assert!(!cache.exists());
        make_small(&pictures[1], &cache);
        let one = miniature().unwrap();
        assert_eq!(one.dimensions(), (28, 20));
        // BGRA: the red of the second picture is third.
        assert_eq!(one.get_pixel(27, 19).0, [0, 0, 100, 255]);
        make_small(&pictures[2], &cache);
        let two = miniature().unwrap();
        assert_eq!(two.get_pixel(0, 0).0, [0, 0, 100, 255]);
        assert_eq!(two.get_pixel(27, 0).0, [0, 0, 200, 255]);
        make_small(&pictures[0], &cache);
        let three = miniature().unwrap();
        assert_eq!(three.get_pixel(27, 0).0, [0, 0, 100, 255]);
        assert_eq!(three.get_pixel(27, 19).0, [0, 0, 200, 255]);
    }
}

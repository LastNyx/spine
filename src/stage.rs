//! What the stage shows: which picture is wanted, the decoded ones kept, and
//! decoding. No GPUI types.

use std::path::{Path, PathBuf};

use image::{DynamicImage, ImageDecoder, ImageReader, Limits, RgbaImage, metadata::Orientation};

use crate::listing::Row;

/// Decoded pictures kept.
const KEPT: usize = 8;
/// Decodes running at once; a huge one must not hold up the next selection.
const DECODING: usize = 2;
const MAX_PIXELS: u64 = 200_000_000;
/// Enough for `MAX_PIXELS` of RGBA.
const MAX_ALLOC: u64 = 1 << 30;

/// One picture file, decoded for one stage size in device pixels.
#[derive(Clone, Debug, PartialEq)]
pub struct Picture {
    pub path: PathBuf,
    pub len: u64,
    pub size: (u32, u32),
}

/// What the selection asks the stage to show.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Target {
    #[default]
    Nothing,
    /// The size of a file that is not a picture.
    Number(u64),
    Picture(Picture),
}

impl Target {
    pub fn of(folder: &Path, row: Option<&Row>, size: (u32, u32)) -> Target {
        let Some(row) = row.filter(|row| !row.is_dir) else {
            return Target::Nothing;
        };
        let path = folder.join(row.file_name());
        let is_picture = path.extension().is_some_and(|extension| {
            ["png", "jpg", "jpeg", "webp"]
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        });
        if is_picture {
            Target::Picture(Picture {
                path,
                len: row.size,
                size,
            })
        } else {
            Target::Number(row.size)
        }
    }
}

/// What is on the stage.
#[derive(Default)]
pub enum View<T> {
    #[default]
    Nothing,
    Number(u64),
    Picture(T),
}

/// `T` is a decoded picture, as the window holds it.
pub struct Stage<T> {
    target: Target,
    view: View<T>,
    /// The target is a picture and `view` holds it.
    ready: bool,
    /// The target could not be decoded.
    failed: bool,
    /// The most recently shown last.
    cache: Vec<(Picture, T)>,
    decoding: Vec<Picture>,
}

impl<T> Default for Stage<T> {
    fn default() -> Self {
        Stage {
            target: Target::Nothing,
            view: View::Nothing,
            ready: false,
            failed: false,
            cache: Vec::new(),
            decoding: Vec::new(),
        }
    }
}

impl<T: Clone> Stage<T> {
    pub fn view(&self) -> &View<T> {
        &self.view
    }

    /// The wanted picture, once it is the one on the stage.
    pub fn showing(&self) -> Option<&Picture> {
        match &self.target {
            Target::Picture(picture) if self.ready => Some(picture),
            _ => None,
        }
    }

    /// Takes the selection's target. Returns the picture to decode now, if any.
    pub fn want(&mut self, target: Target) -> Option<Picture> {
        if target == self.target {
            return None;
        }
        self.target = target;
        self.ready = false;
        self.failed = false;
        match &self.target {
            Target::Nothing => self.view = View::Nothing,
            Target::Number(size) => self.view = View::Number(*size),
            Target::Picture(picture) => {
                if let Some(at) = self.cache.iter().position(|(kept, _)| kept == picture) {
                    let entry = self.cache.remove(at);
                    self.view = View::Picture(entry.1.clone());
                    self.ready = true;
                    self.cache.push(entry);
                } else if !matches!(self.view, View::Picture(_)) {
                    // Only an old picture stays while the new one is decoded.
                    self.view = View::Nothing;
                }
            }
        }
        self.next()
    }

    /// Takes the result of a decode, `None` if it failed. Returns the picture
    /// to free and the one to decode now.
    pub fn finish(
        &mut self,
        picture: &Picture,
        decoded: Option<T>,
    ) -> (Option<T>, Option<Picture>) {
        self.decoding.retain(|running| running != picture);
        let mut free = None;
        // A result the selection has moved on from is dropped.
        if matches!(&self.target, Target::Picture(wanted) if wanted == picture) && !self.ready {
            match decoded {
                Some(decoded) => {
                    self.view = View::Picture(decoded.clone());
                    self.ready = true;
                    let same = self
                        .cache
                        .iter()
                        .position(|(kept, _)| kept.path == picture.path);
                    let out = same.or((self.cache.len() == KEPT).then_some(0));
                    free = out.map(|at| self.cache.remove(at).1);
                    self.cache.push((picture.clone(), decoded));
                }
                None => {
                    self.view = View::Number(picture.len);
                    self.failed = true;
                }
            }
        }
        (free, self.next())
    }

    fn next(&mut self) -> Option<Picture> {
        let Target::Picture(wanted) = &self.target else {
            return None;
        };
        if self.ready
            || self.failed
            || self.decoding.len() >= DECODING
            || self.decoding.contains(wanted)
        {
            return None;
        }
        self.decoding.push(wanted.clone());
        Some(wanted.clone())
    }
}

/// Reads a picture, cropped to the shape of a `width` by `height` stage and no
/// bigger than it, in the BGRA order GPUI draws. Blocks: call it off the UI
/// thread.
pub fn decode(path: &Path, (width, height): (u32, u32)) -> Result<RgbaImage, String> {
    let error = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    // Opening a pipe would wait for ever.
    let metadata = std::fs::metadata(path).map_err(|e| error(&e))?;
    if !metadata.is_file() {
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
    let mut picture = DynamicImage::from_decoder(decoder).map_err(|e| error(&e))?;
    picture.apply_orientation(orientation);

    // The largest centred part with the stage's shape.
    let (w, h) = (picture.width(), picture.height());
    let (wide, high) = (u64::from(width.max(1)), u64::from(height.max(1)));
    let crop_width = (u64::from(h) * wide / high).clamp(1, u64::from(w)) as u32;
    let crop_height = (u64::from(w) * high / wide).clamp(1, u64::from(h)) as u32;
    if (crop_width, crop_height) != (w, h) {
        picture = picture.crop_imm(
            (w - crop_width) / 2,
            (h - crop_height) / 2,
            crop_width,
            crop_height,
        );
    }
    if crop_width > width || crop_height > height {
        picture = picture.thumbnail_exact(width.max(1), height.max(1));
    }
    let mut pixels = picture.into_rgba8();
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Ok(pixels)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dnd::Sample;
    use std::fs;
    use std::path::PathBuf;

    fn picture(name: &str) -> Picture {
        Picture {
            path: PathBuf::from(name),
            len: 1,
            size: (100, 100),
        }
    }

    fn target(name: &str) -> Target {
        Target::Picture(picture(name))
    }

    /// Selects `name` and finishes its decode, returning what is to be freed.
    fn show(stage: &mut Stage<u32>, name: &str, value: u32) -> Option<u32> {
        let decode = stage.want(target(name)).expect("not cached");
        stage.finish(&decode, Some(value)).0
    }

    fn shown(stage: &Stage<u32>) -> Option<u32> {
        match stage.view() {
            View::Picture(value) => Some(*value),
            _ => None,
        }
    }

    #[test]
    fn the_cache_evicts_the_oldest_and_reports_what_to_free() {
        let mut stage = Stage::default();
        for i in 0..8 {
            assert_eq!(show(&mut stage, &i.to_string(), i), None);
        }
        // Looking at the first again makes the second the oldest.
        assert_eq!(stage.want(target("0")), None);
        assert_eq!(shown(&stage), Some(0));
        assert_eq!(show(&mut stage, "8", 8), Some(1));
        assert_eq!(show(&mut stage, "9", 9), Some(2));
        assert!(stage.want(target("1")).is_some());
    }

    #[test]
    fn a_new_stage_size_replaces_and_frees_the_old_one() {
        let mut stage = Stage::default();
        show(&mut stage, "a", 1);
        let bigger = Picture {
            size: (200, 200),
            ..picture("a")
        };
        let decode = stage.want(Target::Picture(bigger)).unwrap();
        assert_eq!(shown(&stage), Some(1));
        assert_eq!(stage.finish(&decode, Some(2)).0, Some(1));
        assert_eq!(shown(&stage), Some(2));
    }

    #[test]
    fn a_stale_decode_is_ignored() {
        let mut stage = Stage::default();
        show(&mut stage, "a", 1);
        let b = stage.want(target("b")).unwrap();
        // The old picture stays until the new one is ready.
        assert_eq!(shown(&stage), Some(1));
        let c = stage.want(target("c")).unwrap();
        assert_eq!(stage.finish(&b, Some(2)), (None, None));
        assert_eq!(shown(&stage), Some(1));
        assert_eq!(stage.showing(), None);
        assert_eq!(stage.finish(&c, Some(3)), (None, None));
        assert_eq!(shown(&stage), Some(3));
        assert_eq!(stage.showing(), Some(&picture("c")));
        // The dropped one was not kept.
        assert!(stage.want(target("b")).is_some());
    }

    #[test]
    fn only_two_decodes_run_and_the_latest_wanted_follows() {
        let mut stage = Stage::<u32>::default();
        let a = stage.want(target("a")).unwrap();
        assert!(stage.want(target("b")).is_some());
        assert_eq!(stage.want(target("c")), None);
        assert_eq!(stage.want(target("d")), None);
        assert_eq!(stage.finish(&a, Some(1)), (None, Some(picture("d"))));
    }

    #[test]
    fn a_failed_decode_shows_the_size_and_is_not_repeated() {
        let mut stage = Stage::<u32>::default();
        let a = stage.want(target("a")).unwrap();
        assert_eq!(stage.finish(&a, None), (None, None));
        assert!(matches!(stage.view(), View::Number(1)));
        assert_eq!(stage.want(target("a")), None);
        // Coming back to it tries again.
        stage.want(Target::Number(5));
        assert!(matches!(stage.view(), View::Number(5)));
        assert!(stage.want(target("a")).is_some());
    }

    #[test]
    fn only_pictures_are_decoded() {
        let row = |name: &str, is_dir| {
            let mut row = Row::new(0, name.into(), is_dir);
            row.size = 7;
            row
        };
        let of = |row: &Row| Target::of(Path::new("/d"), Some(row), (10, 20));
        for name in ["a.png", "a.JPG", "a.jpeg", "a.WebP"] {
            let expected = Picture {
                path: Path::new("/d").join(name),
                len: 7,
                size: (10, 20),
            };
            assert_eq!(of(&row(name, false)), Target::Picture(expected));
        }
        for name in ["a.txt", "png", "a.gif"] {
            assert_eq!(of(&row(name, false)), Target::Number(7), "{name}");
        }
        assert_eq!(of(&row("a.png", true)), Target::Nothing);
        assert_eq!(Target::of(Path::new("/d"), None, (1, 1)), Target::Nothing);
    }

    /// A PNG that only declares its dimensions.
    fn png_header(width: u32, height: u32) -> Vec<u8> {
        fn crc(bytes: &[u8]) -> u32 {
            !bytes.iter().fold(!0u32, |crc, &byte| {
                (0..8).fold(crc ^ u32::from(byte), |c, _| {
                    (c >> 1) ^ (0xedb8_8320 & (c & 1).wrapping_neg())
                })
            })
        }
        let mut file = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut header = b"IHDR".to_vec();
        header.extend(width.to_be_bytes());
        header.extend(height.to_be_bytes());
        header.extend([8, 2, 0, 0, 0]);
        for chunk in [header.as_slice(), b"IDAT", b"IEND"] {
            file.extend((chunk.len() as u32 - 4).to_be_bytes());
            file.extend(chunk);
            file.extend(crc(chunk).to_be_bytes());
        }
        file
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
}

//! Videos and sound files through `ffprobe` and `ffmpeg`, both run by
//! `sandbox`. It blocks, so call it off the UI thread. No GPUI types.

use std::path::Path;

use image::{DynamicImage, RgbaImage};

use crate::sandbox::{self, Cancel, Error, Limits};

/// Frames of the contact sheet, in `COLUMNS` columns.
pub const FRAMES: u32 = 12;
const COLUMNS: u32 = 4;
/// The longest side of one frame of the contact sheet.
const CELL: u32 = 640;
/// The longest side of the contact sheet.
pub const SHEET_SIDE: u32 = COLUMNS * CELL;
/// The longest side a single frame is drawn at.
const SIDE: u32 = 4096;
/// Characters of a tag that are kept.
const TAG: usize = 200;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Info {
    pub seconds: Option<f64>,
    /// The picture as it is shown; `None` without one.
    pub size: Option<(u32, u32)>,
    /// Likewise of the picture held by a sound file.
    pub cover: Option<(u32, u32)>,
    pub title: Option<String>,
    pub artist: Option<String>,
}

/// Why there is nothing, in words for the stage.
fn why(error: Error) -> String {
    match error {
        Error::Failed(_) => "not a readable video or sound".into(),
        other => other.to_string(),
    }
}

/// The value of a line of `ffprobe -of flat`.
fn unquote(value: &str) -> String {
    let Some(inner) = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')) else {
        return value.to_string();
    };
    let mut chars = inner.chars();
    let mut plain = String::new();
    while let Some(c) = chars.next() {
        if c != '\\' {
            plain.push(c);
            continue;
        }
        match chars.next() {
            Some('n' | 'r') => plain.push(' '),
            Some(other) => plain.push(other),
            None => {}
        }
    }
    plain
}

#[derive(Default)]
struct Stream {
    video: bool,
    attached: bool,
    width: u32,
    height: u32,
    /// Width over height of one pixel.
    aspect: f64,
    turned: bool,
}

impl Stream {
    fn size(&self) -> Option<(u32, u32)> {
        if !self.video || self.width == 0 || self.height == 0 {
            return None;
        }
        let aspect = if self.aspect > 0.0 { self.aspect } else { 1.0 };
        let width = (f64::from(self.width) * aspect).round().max(1.0) as u32;
        Some(if self.turned {
            (self.height, width)
        } else {
            (width, self.height)
        })
    }
}

fn parse(said: &str) -> Info {
    let mut info = Info::default();
    let mut streams: Vec<(&str, Stream)> = Vec::new();
    for line in said.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = unquote(value);
        let key_lower = key.to_ascii_lowercase();
        let tag = || {
            let clean: String = value
                .chars()
                .take(TAG)
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            Some(clean.trim().to_string()).filter(|tag| !tag.is_empty())
        };
        if key_lower.ends_with(".tags.title") {
            info.title = info.title.take().or_else(tag);
        } else if key_lower.ends_with(".tags.artist") {
            info.artist = info.artist.take().or_else(tag);
        } else if key == "format.duration" {
            info.seconds = value
                .parse()
                .ok()
                .filter(|s: &f64| s.is_finite() && *s > 0.0);
        } else if let Some((number, field)) = key
            .strip_prefix("streams.stream.")
            .and_then(|rest| rest.split_once('.'))
        {
            if streams.last().is_none_or(|(last, _)| *last != number) {
                streams.push((number, Stream::default()));
            }
            let Some((_, stream)) = streams.last_mut() else {
                continue;
            };
            match field {
                "codec_type" => stream.video = value == "video",
                "width" => stream.width = value.parse().unwrap_or(0),
                "height" => stream.height = value.parse().unwrap_or(0),
                "disposition.attached_pic" => stream.attached = value == "1",
                "sample_aspect_ratio" => {
                    stream.aspect = value
                        .split_once(':')
                        .and_then(|(w, h)| Some(w.parse::<f64>().ok()? / h.parse::<f64>().ok()?))
                        .filter(|a| a.is_finite())
                        .unwrap_or(1.0);
                }
                _ if field.ends_with(".rotation") => {
                    let turn: f64 = value.parse().unwrap_or(0.0);
                    stream.turned = (turn.abs() - 90.0).abs() < 1.0 || turn.abs() == 270.0;
                }
                _ => {}
            }
        }
    }
    let of = |attached: bool| {
        streams
            .iter()
            .filter(|(_, stream)| stream.attached == attached)
            .find_map(|(_, stream)| stream.size())
    };
    (info.size, info.cover) = (of(false), of(true));
    info
}

pub fn probe(path: &Path, cancel: &Cancel) -> Result<Info, String> {
    let args = [
        "-v",
        "error",
        "-protocol_whitelist",
        "file",
        "-show_entries",
        "format=duration:format_tags:stream=codec_type,width,height,sample_aspect_ratio\
         :stream_tags:stream_disposition=attached_pic:stream_side_data=rotation",
        "-of",
        "flat",
        sandbox::INPUT,
    ];
    let said = sandbox::run("ffprobe", &args, path, Limits::default(), cancel).map_err(why)?;
    Ok(parse(&String::from_utf8_lossy(&said)))
}

/// The stream of a frame: a moving picture, or else the cover.
#[derive(Clone, Copy)]
pub enum Source {
    Film,
    Cover,
}

/// The frame at `seconds`, drawn at exactly `size`.
pub fn frame(
    path: &Path,
    source: Source,
    seconds: f64,
    (width, height): (u32, u32),
    cancel: &Cancel,
) -> Result<DynamicImage, String> {
    let at = format!("{:.3}", seconds.max(0.0));
    let scale = format!("scale={width}:{height}");
    // `V` leaves out the pictures that are only attached.
    let map = match source {
        Source::Film => "0:V:0",
        Source::Cover => "0:v:0",
    };
    // Seeking would pass over a cover, which is a single frame.
    let seek: &[&str] = if seconds > 0.0 { &["-ss", &at] } else { &[] };
    let before = [
        "-v",
        "error",
        "-nostdin",
        "-filter_threads",
        "1",
        "-threads",
        "1",
        "-protocol_whitelist",
        "file",
    ];
    let after = [
        "-i",
        sandbox::INPUT,
        "-map",
        map,
        "-frames:v",
        "1",
        "-vf",
        &scale,
        "-threads",
        "1",
        "-f",
        "image2pipe",
        "-c:v",
        "png",
        "-pix_fmt",
        "rgb24",
        "pipe:1",
    ];
    let args = [&before[..], seek, &after[..]].concat();
    let png = sandbox::run("ffmpeg", &args, path, Limits::default(), cancel).map_err(why)?;
    image::load_from_memory_with_format(&png, image::ImageFormat::Png)
        .map_err(|_| "no frame could be read".into())
}

/// The size a picture of `size` is drawn at to cover `room`, never enlarged.
pub fn covering(size: (u32, u32), room: (u32, u32)) -> (u32, u32) {
    let scale = |room: u32, side: u32| f64::from(room) / f64::from(side.max(1));
    let by = scale(room.0, size.0)
        .max(scale(room.1, size.1))
        .min(1.0)
        .min(scale(SIDE, size.0.max(size.1)));
    let side = |length: u32| ((f64::from(length) * by).round() as u32).max(1);
    (side(size.0), side(size.1))
}

/// The size a picture of `size` has when it fits whole into a square of `side`.
pub fn within(size: (u32, u32), side: u32) -> (u32, u32) {
    let by = (f64::from(side) / f64::from(size.0.max(size.1).max(1))).min(1.0);
    let part = |length: u32| ((f64::from(length) * by).round() as u32).max(1);
    (part(size.0), part(size.1))
}

/// The order the frames are made in, so that the whole length is covered
/// early.
const ORDER: [usize; FRAMES as usize] = [6, 3, 9, 0, 11, 1, 2, 4, 5, 7, 8, 10];

/// A contact sheet in the making: `FRAMES` frames from all over the video.
pub struct Sheet {
    cell: (u32, u32),
    seconds: f64,
    drawn: Vec<Option<DynamicImage>>,
    tried: usize,
}

impl Sheet {
    pub fn of(info: &Info) -> Result<Sheet, String> {
        let (Some(size), Some(seconds)) = (info.size, info.seconds) else {
            return Err("no length to step through".into());
        };
        Ok(Sheet {
            cell: within(size, CELL),
            seconds,
            drawn: vec![None; FRAMES as usize],
            tried: 0,
        })
    }

    /// The next frame that can be read, with its place; `None` once all have
    /// been tried or it is no longer wanted.
    pub fn draw(&mut self, path: &Path, cancel: &Cancel) -> Option<(usize, DynamicImage)> {
        while let Some(&ix) = ORDER.get(self.tried) {
            let at = self.seconds * (ix as f64 + 0.5) / f64::from(FRAMES);
            let found = frame(path, Source::Film, at, self.cell, cancel);
            if cancel.is_cancelled() {
                return None;
            }
            self.tried += 1;
            if let Ok(found) = found {
                self.drawn[ix] = Some(found.clone());
                return Some((ix, found));
            }
        }
        None
    }

    /// All in one picture, row by row. A frame that could not be read, past a
    /// broken end, is the one before it.
    pub fn whole(self) -> Result<DynamicImage, String> {
        let cell = self.cell;
        let mut before = self
            .drawn
            .iter()
            .flatten()
            .next()
            .cloned()
            .ok_or("no frame could be read")?;
        let mut sheet = RgbaImage::new(cell.0 * COLUMNS, cell.1 * FRAMES.div_ceil(COLUMNS));
        for (ix, found) in (0..).zip(self.drawn) {
            before = found.unwrap_or(before);
            let (x, y) = (cell.0 * (ix % COLUMNS), cell.1 * (ix / COLUMNS));
            image::imageops::replace(&mut sheet, &before.to_rgba8(), x.into(), y.into());
        }
        // Without alpha it is kept as a JPEG.
        Ok(DynamicImage::ImageRgb8(
            DynamicImage::ImageRgba8(sheet).to_rgb8(),
        ))
    }
}

/// The frames of a contact sheet, in their order.
pub fn cut(sheet: &DynamicImage) -> Vec<DynamicImage> {
    let (width, height) = (
        sheet.width() / COLUMNS,
        sheet.height() / FRAMES.div_ceil(COLUMNS),
    );
    (0..FRAMES)
        .map(|ix| {
            let (x, y) = (width * (ix % COLUMNS), height * (ix / COLUMNS));
            sheet.crop_imm(x, y, width, height)
        })
        .collect()
}

/// A length as "12:40", or "1:02:03" from an hour on.
pub fn clock(seconds: f64) -> String {
    let all = seconds.max(0.0).round() as u64;
    let (hours, minutes, seconds) = (all / 3600, all / 60 % 60, all % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::dnd::Sample;
    use std::fs;
    use std::path::PathBuf;
    use std::process::Command;

    /// Runs `ffmpeg` to make `name` in `dir`; `None`, with a message, without
    /// it.
    pub fn make(dir: &Path, name: &str, args: &[&str]) -> Option<PathBuf> {
        let path = dir.join(name);
        let made = Command::new("/usr/bin/ffmpeg")
            .args(["-v", "error", "-nostdin"])
            .args(args)
            .arg(&path)
            .status();
        match made {
            Ok(status) => {
                assert!(status.success(), "ffmpeg could not make {name}");
                Some(path)
            }
            Err(_) => {
                eprintln!("skipped: ffmpeg is not installed");
                None
            }
        }
    }

    /// One second of `testsrc` of `size`.
    pub fn film(dir: &Path, name: &str, size: &str) -> Option<PathBuf> {
        let source = format!("testsrc=duration=1:size={size}:rate=24");
        let args = [
            "-f",
            "lavfi",
            "-i",
            &source,
            "-c:v",
            "mpeg4",
            "-movflags",
            "+faststart",
        ];
        make(dir, name, &args)
    }

    /// Every frame of a sheet, in the order they arrive, and the sheet.
    fn contact_sheet(
        path: &Path,
        info: &Info,
        cancel: &Cancel,
    ) -> Result<(Vec<usize>, DynamicImage), String> {
        let mut sheet = Sheet::of(info)?;
        let places = std::iter::from_fn(|| sheet.draw(path, cancel))
            .map(|(ix, _)| ix)
            .collect();
        Ok((places, sheet.whole()?))
    }

    #[test]
    fn frames_arrive_from_all_over_the_video_first() {
        let temp = Sample::create().unwrap();
        let Some(path) = film(temp.dir(), "film.mp4", "160x120") else {
            return;
        };
        let cancel = Cancel::default();
        let info = probe(&path, &cancel).unwrap();
        let places = contact_sheet(&path, &info, &cancel).unwrap().0;
        assert_eq!(places, [6, 3, 9, 0, 11, 1, 2, 4, 5, 7, 8, 10]);
        // Nothing more for a request dropped on the way.
        let ticket = crate::sandbox::Ticket::default();
        let mut sheet = Sheet::of(&info).unwrap();
        assert_eq!(sheet.draw(&path, &ticket.watch()).unwrap().0, 6);
        ticket.cancel();
        assert!(sheet.draw(&path, &ticket.watch()).is_none());
    }

    #[test]
    fn frames_arrive_from_a_video_with_a_broken_end() {
        let temp = Sample::create().unwrap();
        let Some(path) = film(temp.dir(), "film.mp4", "160x120") else {
            return;
        };
        let whole = fs::read(&path).unwrap();
        let cut_short = temp.dir().join("cut.mp4");
        fs::write(&cut_short, &whole[..whole.len() * 2 / 3]).unwrap();
        let cancel = Cancel::default();
        let info = probe(&cut_short, &cancel).unwrap();
        let (places, sheet) = contact_sheet(&cut_short, &info, &cancel).unwrap();
        // The end is not handed over, and the sheet is complete all the same.
        assert!(places.contains(&0) && !places.contains(&11), "{places:?}");
        assert_eq!(cut(&sheet).len(), 12);
    }

    #[test]
    fn a_video_is_measured_and_its_frames_are_drawn() {
        let temp = Sample::create().unwrap();
        let Some(path) = film(temp.dir(), "-a film.mp4", "320x240") else {
            return;
        };
        let cancel = Cancel::default();
        let info = probe(&path, &cancel).unwrap();
        assert_eq!(info.size, Some((320, 240)));
        assert!((info.seconds.unwrap() - 1.0).abs() < 0.1);
        let one = frame(&path, Source::Film, 0.1, (160, 120), &cancel).unwrap();
        assert_eq!((one.width(), one.height()), (160, 120));
        let sheet = contact_sheet(&path, &info, &cancel).unwrap().1;
        assert_eq!((sheet.width(), sheet.height()), (1280, 720));
        let frames = cut(&sheet);
        assert_eq!(frames.len(), 12);
        assert_ne!(frames[0].to_rgb8(), frames[11].to_rgb8());
    }

    #[test]
    fn portrait_and_broken_videos_still_give_frames() {
        let temp = Sample::create().unwrap();
        let cancel = Cancel::default();
        let Some(tall) = film(temp.dir(), "tall.mp4", "120x320") else {
            return;
        };
        let info = probe(&tall, &cancel).unwrap();
        assert_eq!(info.size, Some((120, 320)));
        assert_eq!(
            contact_sheet(&tall, &info, &cancel).unwrap().1.height(),
            960
        );

        let whole = fs::read(&tall).unwrap();
        let cut_short = temp.dir().join("cut.mp4");
        fs::write(&cut_short, &whole[..whole.len() * 2 / 3]).unwrap();
        let info = probe(&cut_short, &cancel).unwrap();
        assert!(frame(&cut_short, Source::Film, 0.0, (60, 160), &cancel).is_ok());
        assert_eq!(
            cut(&contact_sheet(&cut_short, &info, &cancel).unwrap().1).len(),
            12
        );

        let junk = temp.dir().join("junk.mp4");
        fs::write(&junk, b"not a video").unwrap();
        assert!(probe(&junk, &cancel).is_err());
    }

    #[test]
    fn a_sound_has_its_tags_and_perhaps_a_cover() {
        let temp = Sample::create().unwrap();
        let tone = [
            "-f",
            "lavfi",
            "-i",
            "sine=duration=1",
            "-metadata",
            "title=A \"Song\" = 1",
            "-metadata",
            "artist=Some One",
        ];
        let Some(plain) = make(temp.dir(), "plain.flac", &tone) else {
            return;
        };
        let cancel = Cancel::default();
        let info = probe(&plain, &cancel).unwrap();
        assert_eq!(info.title.as_deref(), Some("A \"Song\" = 1"));
        assert_eq!(info.artist.as_deref(), Some("Some One"));
        assert_eq!((info.size, info.cover), (None, None));

        let covered = [
            "-f",
            "lavfi",
            "-i",
            "sine=duration=1",
            "-f",
            "lavfi",
            "-i",
            "color=red:size=64x64:duration=1",
            "-map",
            "0",
            "-map",
            "1",
            "-frames:v",
            "1",
            "-c:v",
            "png",
            "-disposition:v",
            "attached_pic",
        ];
        let path = make(temp.dir(), "covered.mp3", &covered).unwrap();
        let info = probe(&path, &cancel).unwrap();
        assert_eq!((info.size, info.cover), (None, Some((64, 64))));
        let cover = frame(&path, Source::Cover, 0.0, (64, 64), &cancel).unwrap();
        assert!(cover.to_rgb8().get_pixel(32, 32).0[0] > 200);
    }

    #[test]
    fn lengths_and_sizes() {
        assert_eq!(clock(760.0), "12:40");
        assert_eq!(clock(5.4), "0:05");
        assert_eq!(clock(3723.0), "1:02:03");
        assert_eq!(covering((1920, 1080), (900, 800)), (1422, 800));
        assert_eq!(covering((100, 50), (900, 800)), (100, 50));
        assert_eq!(covering((100_000, 10), (900, 800)), (4096, 1));
        assert_eq!(within((1920, 1080), 640), (640, 360));
        let said = "streams.stream.0.codec_type=\"video\"\nstreams.stream.0.width=200\n\
                    streams.stream.0.height=100\nstreams.stream.0.side_data_list.side_data.0.rotation=-90\n";
        assert_eq!(parse(said).size, Some((100, 200)));
    }
}

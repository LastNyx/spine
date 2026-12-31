//! PDF pages through `pdfinfo` and `pdftoppm`, both run by `sandbox`. It
//! blocks, so call it off the UI thread. No GPUI types.

use std::path::Path;

use image::DynamicImage;

use crate::sandbox::{self, Cancel, Error, Limits};

/// The longest side a page is drawn at.
const SIDE: u32 = 4096;

#[derive(Debug, PartialEq)]
pub struct Info {
    pub pages: u32,
    /// The asked page as it is shown, in points.
    pub size: (f32, f32),
    /// Turned by 90 or 270 degrees.
    pub turned: bool,
}

/// Why there is no page, in words for the stage.
fn why(error: Error) -> String {
    match error {
        Error::Failed(said) if said.contains("Incorrect password") => {
            "encrypted: it needs a password".into()
        }
        Error::Failed(_) => "not a readable PDF".into(),
        other => other.to_string(),
    }
}

/// What `pdfinfo -f page -l page` printed.
fn parse(said: &str, page: u32) -> Option<Info> {
    let (mut pages, mut size, mut turned) = (None, None, false);
    for line in said.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let words: Vec<&str> = key.split_whitespace().collect();
        let value = value.trim();
        match words.as_slice() {
            ["Pages"] => pages = value.parse().ok(),
            ["Page", n, "size"] if n.parse() == Ok(page) => {
                let mut parts = value.split_whitespace();
                let wide: f32 = parts.next()?.parse().ok()?;
                let high: f32 = parts.nth(1)?.parse().ok()?;
                size = Some((wide, high));
            }
            ["Page", n, "rot"] if n.parse() == Ok(page) => {
                turned = value == "90" || value == "270";
            }
            _ => {}
        }
    }
    let (wide, high) = size.filter(|&(w, h): &(f32, f32)| w > 0.0 && h > 0.0)?;
    Some(Info {
        pages: pages.filter(|&pages| pages > 0)?,
        size: if turned { (high, wide) } else { (wide, high) },
        turned,
    })
}

/// The number of pages and the size of `page`, counted from 1.
pub fn info(path: &Path, page: u32, cancel: &Cancel) -> Result<Info, String> {
    let number = page.to_string();
    let args = ["-f", &number, "-l", &number, sandbox::INPUT];
    let said = sandbox::run("pdfinfo", &args, path, Limits::default(), cancel).map_err(why)?;
    parse(&String::from_utf8_lossy(&said), page).ok_or_else(|| "not a readable PDF".into())
}

/// Bytes of text taken from one PDF. A `Vec` that grows by doubling ends at
/// this, not past it.
const TEXT: usize = 16 << 20;

/// Whether `text` has what it needs to run.
pub fn has_text_tool() -> bool {
    Path::new("/usr/bin/pdftotext").exists() && Path::new(sandbox::BWRAP).exists()
}

/// The text of all pages, in UTF-8, as a run in the background. What was read
/// before an error comes too.
pub fn text(path: &Path, cancel: &Cancel) -> (Vec<u8>, Result<(), Error>) {
    sandbox::run_spare("pdftotext", &TEXT_ARGS, path, text_limits(), cancel)
}

/// `text` for the file on show, which does not wait behind the background run.
pub fn text_on_show(path: &Path, cancel: &Cancel) -> (Vec<u8>, Result<(), Error>) {
    sandbox::run_partial("pdftotext", &TEXT_ARGS, path, text_limits(), cancel)
}

const TEXT_ARGS: [&str; 4] = ["-enc", "UTF-8", sandbox::INPUT, "-"];

fn text_limits() -> Limits {
    Limits {
        output: TEXT,
        ..Limits::default()
    }
}

/// A word on a page and the box around it, in points from the upper left of the
/// page as it is shown.
#[derive(Debug, PartialEq)]
pub struct Word {
    pub text: String,
    /// Left, top, right, bottom.
    pub frame: [f32; 4],
}

/// The words of `page`, counted from 1, and where they are.
pub fn words(path: &Path, page: u32, cancel: &Cancel) -> Result<Vec<Word>, Error> {
    let number = page.to_string();
    // `-cropbox` as `render` draws it, so that the places fit the picture.
    let args = [
        "-f",
        &number,
        "-l",
        &number,
        "-cropbox",
        "-bbox",
        "-enc",
        "UTF-8",
        sandbox::INPUT,
        "-",
    ];
    let said = sandbox::run("pdftotext", &args, path, Limits::default(), cancel)?;
    Ok(parse_words(&String::from_utf8_lossy(&said)))
}

/// The `<word>` lines of what `pdftotext -bbox` printed. Its boxes are of the
/// turned page, though the size it gives for the page is not.
pub fn parse_words(said: &str) -> Vec<Word> {
    said.lines().filter_map(parse_word).collect()
}

fn parse_word(line: &str) -> Option<Word> {
    let rest = line.trim().strip_prefix("<word ")?;
    let (attributes, rest) = rest.split_once('>')?;
    let (text, _) = rest.rsplit_once("</word>")?;
    let number = |name: &str| -> Option<f32> {
        let (_, after) = attributes.split_once(name)?;
        let (value, _) = after.strip_prefix("=\"")?.split_once('"')?;
        value.parse().ok()
    };
    Some(Word {
        // `&amp;` last, so that `&amp;lt;` stays `&lt;`.
        text: text
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&"),
        frame: [
            number("xMin")?,
            number("yMin")?,
            number("xMax")?,
            number("yMax")?,
        ],
    })
}

/// The size a page of `page` points has when it fits whole into `room` pixels.
fn fitted(page: (f32, f32), room: (u32, u32)) -> (u32, u32) {
    let scale = (room.0 as f32 / page.0).min(room.1 as f32 / page.1);
    let side = |points: f32| ((points * scale).round() as u32).clamp(1, SIDE);
    (side(page.0), side(page.1))
}

/// `page` as a picture that just fits into `room`.
pub fn render(
    path: &Path,
    page: u32,
    info: &Info,
    room: (u32, u32),
    cancel: &Cancel,
) -> Result<DynamicImage, String> {
    let (mut wide, mut high) = fitted(info.size, room);
    // `pdftoppm` scales the page before it turns it.
    if info.turned {
        (wide, high) = (high, wide);
    }
    let (number, wide, high) = (page.to_string(), wide.to_string(), high.to_string());
    let args = [
        "-f",
        &number,
        "-l",
        &number,
        "-singlefile",
        "-png",
        "-cropbox",
        "-scale-to-x",
        &wide,
        "-scale-to-y",
        &high,
        sandbox::INPUT,
    ];
    let png = sandbox::run("pdftoppm", &args, path, Limits::default(), cancel).map_err(why)?;
    image::load_from_memory_with_format(&png, image::ImageFormat::Png)
        .map_err(|_| "the page could not be drawn".into())
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::dnd::Sample;
    use std::fs;

    /// A PDF of two pages, 200 by 400 and 400 by 200 points, each half black.
    pub fn two_pages() -> Vec<u8> {
        document((200, 400, 0), (400, 200, 0))
    }

    /// A PDF of two pages, each of a width, a height and a `/Rotate`, with a
    /// black square of 100 points at its lower left before it is turned.
    fn document(first: (u32, u32, u32), second: (u32, u32, u32)) -> Vec<u8> {
        let content = "0 0 100 100 re f";
        let stream = format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        );
        let page = |(wide, high, turn): (u32, u32, u32)| {
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {wide} {high}] /Rotate {turn} \
                 /Contents 5 0 R >>"
            )
        };
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_string(),
            page(first),
            page(second),
            stream,
        ];
        let mut pdf = String::from("%PDF-1.4\n");
        let mut at = Vec::new();
        for (ix, object) in objects.iter().enumerate() {
            at.push(pdf.len());
            pdf += &format!("{} 0 obj\n{object}\nendobj\n", ix + 1);
        }
        let xref = pdf.len();
        pdf += &format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
        for offset in at {
            pdf += &format!("{offset:010} 00000 n \n");
        }
        pdf += &format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        );
        pdf.into_bytes()
    }

    #[test]
    fn pages_are_counted_measured_and_drawn() {
        let temp = Sample::create().unwrap();
        let path = temp.dir().join("two pages.pdf");
        fs::write(&path, two_pages()).unwrap();
        let cancel = Cancel::default();
        let first = info(&path, 1, &cancel).unwrap();
        assert_eq!((first.pages, first.size), (2, (200.0, 400.0)));
        let second = info(&path, 2, &cancel).unwrap();
        assert_eq!(second.size, (400.0, 200.0));
        let tall = render(&path, 1, &first, (300, 300), &cancel).unwrap();
        assert_eq!((tall.width(), tall.height()), (150, 300));
        let wide = render(&path, 2, &second, (300, 300), &cancel).unwrap();
        assert_eq!((wide.width(), wide.height()), (300, 150));
        // Paper, with the black square at the lower left.
        let pixels = wide.to_rgb8();
        assert_eq!(pixels.get_pixel(290, 10).0, [255, 255, 255]);
        assert_eq!(pixels.get_pixel(10, 140).0, [0, 0, 0]);
    }

    /// Draws a page of 200 by 400 points turned by `turn` at two pixels to the
    /// point, and checks that the square is still square and in `corner`.
    fn turned(turn: u32, shown: (u32, u32), corner: (u32, u32)) {
        let temp = Sample::create().unwrap();
        let path = temp.dir().join("turned.pdf");
        fs::write(&path, document((200, 400, turn), (200, 400, 0))).unwrap();
        let cancel = Cancel::default();
        let info = info(&path, 1, &cancel).unwrap();
        let page = render(&path, 1, &info, (800, 800), &cancel).unwrap();
        assert_eq!((page.width(), page.height()), shown);
        let pixels = page.to_rgb8();
        let black: Vec<(u32, u32)> = pixels
            .enumerate_pixels()
            .filter(|(_, _, pixel)| pixel.0[0] < 128)
            .map(|(x, y, _)| (x, y))
            .collect();
        let left = black.iter().map(|&(x, _)| x).min().unwrap();
        let right = black.iter().map(|&(x, _)| x).max().unwrap();
        let top = black.iter().map(|&(_, y)| y).min().unwrap();
        let bottom = black.iter().map(|&(_, y)| y).max().unwrap();
        assert_eq!((left, top), corner);
        assert_eq!((right - left + 1, bottom - top + 1), (200, 200));
    }

    #[test]
    fn turned_page_0_is_drawn_upright() {
        turned(0, (400, 800), (0, 600));
    }

    #[test]
    fn turned_page_90_is_drawn_to_the_right() {
        turned(90, (800, 400), (0, 0));
    }

    #[test]
    fn turned_page_180_is_drawn_upside_down() {
        turned(180, (400, 800), (200, 0));
    }

    #[test]
    fn turned_page_270_is_drawn_to_the_left() {
        turned(270, (800, 400), (600, 200));
    }

    #[test]
    fn broken_files_say_why_and_odd_names_work() {
        let temp = Sample::create().unwrap();
        let cancel = Cancel::default();
        let broken = temp.dir().join("broken.pdf");
        fs::write(&broken, b"%PDF-1.4\nnothing else").unwrap();
        assert_eq!(info(&broken, 1, &cancel).unwrap_err(), "not a readable PDF");
        for name in ["-dash.pdf", "with a space.pdf"] {
            let path = temp.dir().join(name);
            fs::write(&path, two_pages()).unwrap();
            assert_eq!(info(&path, 1, &cancel).unwrap().pages, 2, "{name}");
        }
        assert_eq!(
            why(Error::Failed(
                "Command Line Error: Incorrect password".into()
            )),
            "encrypted: it needs a password"
        );
    }

    #[test]
    fn a_turned_page_is_measured_as_it_is_shown() {
        let said = "Pages: 3\nPage    2 size:  200 x 400 pts\nPage    2 rot:   90\n";
        assert_eq!(parse(said, 2).unwrap().size, (400.0, 200.0));
        assert_eq!(parse(said, 1), None);
        assert_eq!(fitted((1.0, 100_000.0), (900, 800)), (1, 800));
    }
}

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
    })
}

/// The number of pages and the size of `page`, counted from 1.
pub fn info(path: &Path, page: u32, cancel: &Cancel) -> Result<Info, String> {
    let number = page.to_string();
    let args = ["-f", &number, "-l", &number, sandbox::INPUT];
    let said = sandbox::run("pdfinfo", &args, path, Limits::default(), cancel).map_err(why)?;
    parse(&String::from_utf8_lossy(&said), page).ok_or_else(|| "not a readable PDF".into())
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
    let (wide, high) = fitted(info.size, room);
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
        let content = "0 0 100 100 re f";
        let stream = format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        );
        let page = |wide: u32, high: u32| {
            format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {wide} {high}] /Contents 5 0 R >>")
        };
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_string(),
            page(200, 400),
            page(400, 200),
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

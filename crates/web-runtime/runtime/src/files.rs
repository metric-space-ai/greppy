//! What a reader sees at an address that is a file instead of a page.
//! A PDF shows its text page by page, an office file its text and tables, text
//! files their text, and everything else its name and size. The file itself is stored for other programs.

use std::io::Read;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Text beyond this is left to the stored file.
const SHOWN_BYTES: usize = 2 * 1024 * 1024;
const EXTRACTION_TIME: Duration = Duration::from_secs(20);
/// What a page of a PDF is drawn with, unpacked. Reading it takes about seventy
/// times as much memory.
const PDF_PAGE_BYTES: u64 = 8 * 1024 * 1024;
const PDF_PART_BYTES: u64 = 4 * PDF_PAGE_BYTES;
const UNREADABLE_PAGE: &str = "(The text of this page cannot be read.)";

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Shown {
    /// What the reader should know about the text, or in place of one.
    pub note: String,
    pub pages: Vec<String>,
    /// What to write over each page; for none, their numbers.
    pub headings: Vec<String>,
}

pub(crate) fn shown(name: &str, bytes: &[u8]) -> Shown {
    let size = readable_size(bytes.len());
    if is_pdf(bytes) {
        return pdf(name, &size, bytes.to_vec());
    }
    if let Some(office) = crate::office::read(bytes, SHOWN_BYTES) {
        return office_file(name, &size, office);
    }
    let text = std::str::from_utf8(bytes).ok();
    if let Some(text) = text.filter(|text| !text.contains('\0')) {
        let (pages, cut) = fitted(vec![text.to_owned()]);
        let more = if cut { "; its beginning" } else { "" };
        return Shown {
            note: format!("Text file {name}, {size}{more}"),
            pages,
            headings: Vec::new(),
        };
    }
    Shown {
        note: format!("File {name}, {size}. A browser cannot show this kind of file."),
        pages: Vec::new(),
        headings: Vec::new(),
    }
}

fn office_file(name: &str, size: &str, office: crate::office::Office) -> Shown {
    let kind = office.kind;
    let left_out = office.cut;
    let (headings, pages): (Vec<_>, Vec<_>) = office
        .parts
        .into_iter()
        .map(|(heading, text)| (heading, tidy(&text)))
        .filter(|(_, text)| !text.is_empty())
        .unzip();
    if pages.is_empty() {
        return Shown {
            note: format!("{kind} {name}, {size}. It contains no text."),
            pages,
            headings,
        };
    }
    let (pages, cut) = fitted(pages);
    let more = if cut || left_out {
        "; its beginning"
    } else {
        ""
    };
    Shown {
        note: format!("{kind} {name}, {size}{more}"),
        pages,
        headings,
    }
}

/// The header may follow a few stray bytes.
fn is_pdf(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(1024)]
        .windows(5)
        .any(|window| window == b"%PDF-")
}

fn pdf(name: &str, size: &str, bytes: Vec<u8>) -> Shown {
    let (send, receive) = mpsc::sync_channel(1);
    // Deeply nested files need a deep stack, and a malformed one may panic.
    let _ = std::thread::Builder::new()
        .name("pdf-text".into())
        .stack_size(64 * 1024 * 1024)
        .spawn(move || pdf_pages(&bytes, &send));
    let failed = |why: &str| Shown {
        note: format!("PDF {name}, {size}. {why}"),
        pages: Vec::new(),
        headings: Vec::new(),
    };
    let damaged = "Its text cannot be read; the file is damaged or unusual.";
    let until = Instant::now() + EXTRACTION_TIME;
    let next = || receive.recv_timeout(until.saturating_duration_since(Instant::now()));
    let count = match next() {
        Ok(PdfPart::Count(count)) => count,
        Ok(PdfPart::Encrypted) => {
            return failed("It is encrypted, so its text cannot be read.");
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            return failed("Reading its text took too long.");
        }
        _ => return failed(damaged),
    };
    let mut pages = Vec::new();
    let mut length = 0;
    let (mut readable, mut in_time) = (false, true);
    while pages.len() < count && length <= SHOWN_BYTES {
        let page = match next() {
            Ok(PdfPart::Page(Some(page))) => {
                readable = true;
                tidy(&page)
            }
            Ok(_) => UNREADABLE_PAGE.to_owned(),
            Err(why) => {
                in_time = why != mpsc::RecvTimeoutError::Timeout;
                break;
            }
        };
        length += page.len();
        pages.push(page);
    }
    // Whoever still reads finds nobody listening and stops.
    drop(receive);
    if !readable {
        return failed(if in_time {
            damaged
        } else {
            "Reading its text took too long."
        });
    }
    if pages.len() == count && pages.iter().all(|page| page.is_empty()) {
        return failed(&format!(
            "Its {count} page(s) contain no text, only pictures such as a scan."
        ));
    }
    let (pages, cut) = fitted(pages);
    let shown = if cut || pages.len() < count {
        format!(", the first {} here", pages.len())
    } else {
        String::new()
    };
    Shown {
        note: format!("PDF {name}, {size}, {count} page(s){shown}"),
        pages,
        headings: Vec::new(),
    }
}

enum PdfPart {
    Encrypted,
    Count(usize),
    /// Nothing for a page that cannot be read.
    Page(Option<String>),
}

/// Sends the number of pages and then their texts, until nobody listens.
fn pdf_pages(bytes: &[u8], send: &mpsc::SyncSender<PdfPart>) {
    let Ok(mut document) = pdf_extract::Document::load_mem(bytes) else {
        return;
    };
    if document.is_encrypted() && document.decrypt("").is_err() {
        let _ = send.send(PdfPart::Encrypted);
        return;
    }
    // Pictures would be unpacked and read as if they were text, and nothing
    // else in a file that can be read is larger than this.
    for object in document.objects.values_mut() {
        let Ok(stream) = object.as_stream_mut() else {
            continue;
        };
        let kind = stream.dict.get(b"Subtype").and_then(|kind| kind.as_name());
        let picture = kind.is_ok_and(|kind| kind == b"Image");
        if picture || unpacked(stream, PDF_PART_BYTES).is_none() {
            stream.dict.remove(b"Filter");
            stream.content = Vec::new();
        }
    }
    // A plot of a million points hides only itself, not the text around it.
    for id in drawings_too_large(&document) {
        if let Ok(stream) = document
            .get_object_mut(id)
            .and_then(|it| it.as_stream_mut())
        {
            stream.dict.remove(b"Filter");
            stream.content = Vec::new();
        }
    }
    let pages = document.get_pages();
    if pages.is_empty() || send.send(PdfPart::Count(pages.len())).is_err() {
        return;
    }
    for (number, id) in pages {
        let read = || {
            let mut text = String::new();
            let mut output = pdf_extract::PlainTextOutput::new(&mut text);
            pdf_extract::output_doc_page(&document, &mut output, number).ok()?;
            Some(text)
        };
        let text = if pdf_page_fits(&document, id) {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(read)).unwrap_or(None)
        } else {
            None
        };
        if send.send(PdfPart::Page(text)).is_err() {
            return;
        }
    }
}

/// Whether what the page is drawn with has a size that can be read. A few
/// packed kilobytes can stand for gigabytes, and a drawing used in a page may
/// use others, or itself.
fn pdf_page_fits(document: &pdf_extract::Document, page: pdf_extract::ObjectId) -> bool {
    let mut content = Vec::new();
    for id in document.get_page_contents(page) {
        if let Ok(stream) = document
            .get_object(id)
            .and_then(|object| object.as_stream())
        {
            let Some(part) = unpacked(stream, PDF_PAGE_BYTES - content.len() as u64) else {
                return false;
            };
            content.extend(part);
        }
    }
    let mut left = Reading {
        document,
        // Drawings used many times are unpacked for each use here.
        parts: 2000,
        bytes: 4 * PDF_PAGE_BYTES,
    };
    let size = left.size(&content, page_resources(document, page), 0);
    size.is_some_and(|size| size <= PDF_PAGE_BYTES)
}

fn drawings_too_large(document: &pdf_extract::Document) -> Vec<pdf_extract::ObjectId> {
    let mut left = Reading {
        document,
        parts: 20_000,
        bytes: 32 * PDF_PAGE_BYTES,
    };
    let mut too_large = Vec::new();
    for (id, object) in &document.objects {
        let Ok(stream) = object.as_stream() else {
            continue;
        };
        let kind = stream.dict.get(b"Subtype").and_then(|kind| kind.as_name());
        if !kind.is_ok_and(|kind| kind == b"Form") {
            continue;
        }
        let resources = dictionary(document, &stream.dict, b"Resources");
        let size =
            unpacked(stream, PDF_PAGE_BYTES).and_then(|content| left.size(&content, resources, 0));
        if size.is_none_or(|size| size > PDF_PAGE_BYTES) {
            too_large.push(*id);
        }
    }
    too_large
}

/// The resources of a page may be those of the group it is in.
fn page_resources(
    document: &pdf_extract::Document,
    page: pdf_extract::ObjectId,
) -> Option<&pdf_extract::Dictionary> {
    let mut at = document.get_dictionary(page).ok()?;
    for _ in 0..32 {
        if let Some(resources) = dictionary(document, at, b"Resources") {
            return Some(resources);
        }
        at = dictionary(document, at, b"Parent")?;
    }
    None
}

fn dictionary<'a>(
    document: &'a pdf_extract::Document,
    of: &'a pdf_extract::Dictionary,
    key: &[u8],
) -> Option<&'a pdf_extract::Dictionary> {
    of.get_deref(key, document).ok()?.as_dict().ok()
}

struct Reading<'a> {
    document: &'a pdf_extract::Document,
    parts: usize,
    bytes: u64,
}

impl<'a> Reading<'a> {
    /// At most this much is read for `content` with every drawing it uses;
    /// nothing when that is too much to find out.
    fn size(
        &mut self,
        content: &[u8],
        resources: Option<&'a pdf_extract::Dictionary>,
        depth: usize,
    ) -> Option<u64> {
        let own = content.len() as u64;
        let uses = content.windows(2).filter(|name| name == b"Do").count() as u64;
        let drawings = resources.and_then(|its| dictionary(self.document, its, b"XObject"));
        let (true, Some(drawings)) = (uses > 0, drawings) else {
            return Some(own);
        };
        if depth > 16 {
            return None;
        }
        let mut largest = 0;
        for (_, drawing) in drawings {
            let (_, drawing) = self.document.dereference(drawing).ok()?;
            let Ok(stream) = drawing.as_stream() else {
                continue;
            };
            let kind = stream.dict.get(b"Subtype").and_then(|kind| kind.as_name());
            if kind.is_ok_and(|kind| kind == b"Image") {
                continue;
            }
            self.parts = self.parts.checked_sub(1)?;
            let inner = unpacked(stream, PDF_PAGE_BYTES)?;
            self.bytes = self.bytes.checked_sub(inner.len() as u64)?;
            let its = dictionary(self.document, &stream.dict, b"Resources").or(resources);
            largest = largest.max(self.size(&inner, its, depth + 1)?);
        }
        Some(own.saturating_add(uses.saturating_mul(largest)))
    }
}

/// Nothing when it is larger than `most`.
fn unpacked(stream: &pdf_extract::Stream, most: u64) -> Option<Vec<u8>> {
    let packed = stream.content.as_slice();
    let filters = stream.filters().unwrap_or_default();
    let growing = |name: &&&[u8]| matches!(**name, b"FlateDecode" | b"LZWDecode");
    let out = match filters.iter().filter(growing).count() {
        0 if packed.len() as u64 <= most => packed.to_vec(),
        1 if filters[0] == b"FlateDecode" => {
            let out = beginning(flate2::read::ZlibDecoder::new(packed), most);
            if out.is_empty() {
                // Read without its header then.
                let bare = packed.get(2..).unwrap_or_default();
                beginning(flate2::read::DeflateDecoder::new(bare), most)
            } else {
                out
            }
        }
        // Rare, and its size not known: taken only when it is small.
        1.. if packed.len() as u64 * 16 <= most => stream.decompressed_content().ok()?,
        _ => return None,
    };
    (out.len() as u64 <= most).then_some(out)
}

/// The first bytes, with one more than `most` when there are more.
fn beginning(packed: impl Read, most: u64) -> Vec<u8> {
    let mut out = Vec::new();
    // What a damaged file still gave is used.
    let _ = packed.take(most + 1).read_to_end(&mut out);
    out
}

/// Joined letters apart, and no runs of blank lines.
fn tidy(page: &str) -> String {
    let mut out = String::with_capacity(page.len());
    let mut blank = 0;
    for line in page.lines() {
        let line = line.trim_end();
        blank = if line.is_empty() { blank + 1 } else { 0 };
        if blank > 1 || (blank == 1 && out.is_empty()) {
            continue;
        }
        for letter in line.chars() {
            match letter {
                '\u{fb00}' => out.push_str("ff"),
                '\u{fb01}' => out.push_str("fi"),
                '\u{fb02}' => out.push_str("fl"),
                '\u{fb03}' => out.push_str("ffi"),
                '\u{fb04}' => out.push_str("ffl"),
                '\u{ad}' | '\0' => {}
                letter => out.push(letter),
            }
        }
        out.push('\n');
    }
    out.trim_end().to_owned()
}

/// Whole pages up to the limit, and whether anything is missing.
fn fitted(pages: Vec<String>) -> (Vec<String>, bool) {
    let mut room = SHOWN_BYTES;
    let mut kept = Vec::new();
    for mut page in pages {
        if page.len() > room {
            if kept.is_empty() {
                let mut end = room;
                while !page.is_char_boundary(end) {
                    end -= 1;
                }
                page.truncate(end);
                kept.push(page);
            }
            return (kept, true);
        }
        room -= page.len();
        kept.push(page);
    }
    (kept, false)
}

pub(crate) fn readable_size(bytes: usize) -> String {
    match bytes {
        0..=1023 => format!("{bytes} bytes"),
        1024..=1_048_575 => format!("{} KB", bytes.div_ceil(1024)),
        _ => format!("{:.1} MB", bytes as f64 / 1_048_576.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A PDF of one page per text, uncompressed.
    pub(crate) fn pdf_of(texts: &[&str]) -> Vec<u8> {
        let mut objects = vec![
            "<</Type/Catalog/Pages 2 0 R>>".to_owned(),
            format!(
                "<</Type/Pages/Count {}/Kids[{}]>>",
                texts.len(),
                (0..texts.len())
                    .map(|page| format!("{} 0 R ", 4 + 2 * page))
                    .collect::<String>()
            ),
            "<</Type/Font/Subtype/Type1/BaseFont/Helvetica/Encoding/WinAnsiEncoding>>".to_owned(),
        ];
        for (page, text) in texts.iter().enumerate() {
            let content = format!("BT /F1 12 Tf 72 720 Td ({text}) Tj ET");
            objects.push(format!(
                "<</Type/Page/Parent 2 0 R/MediaBox[0 0 612 792]/Resources<</Font<</F1 3 0 R>>>>/Contents {} 0 R>>",
                5 + 2 * page
            ));
            objects.push(format!(
                "<</Length {}>>\nstream\n{content}\nendstream",
                content.len()
            ));
        }
        file_of(&objects)
    }

    fn file_of(objects: &[String]) -> Vec<u8> {
        let mut file = "%PDF-1.4\n".to_owned();
        let mut offsets = Vec::new();
        for (index, object) in objects.iter().enumerate() {
            offsets.push(file.len());
            file.push_str(&format!("{} 0 obj\n{object}\nendobj\n", index + 1));
        }
        let table = file.len();
        file.push_str(&format!(
            "xref\n0 {}\n0000000000 65535 f \n",
            objects.len() + 1
        ));
        for offset in offsets {
            file.push_str(&format!("{offset:010} 00000 n \n"));
        }
        file.push_str(&format!(
            "trailer\n<</Size {}/Root 1 0 R>>\nstartxref\n{table}\n%%EOF",
            objects.len() + 1
        ));
        file.into_bytes()
    }

    #[test]
    fn a_pdf_shows_its_text_by_page() {
        let shown = shown("bericht.pdf", &pdf_of(&["Bilanzsumme 1234", "Anhang"]));
        assert!(shown.note.contains("2 page(s)"), "{}", shown.note);
        assert_eq!(shown.pages, ["Bilanzsumme 1234", "Anhang"]);
    }

    #[test]
    fn a_pdf_without_text_or_sense_says_so() {
        let scan = shown("scan.pdf", &pdf_of(&[""]));
        assert!(
            scan.pages.is_empty() && scan.note.contains("no text"),
            "{}",
            scan.note
        );
        let broken = shown("x.pdf", b"%PDF-1.7 nothing of the kind");
        assert!(broken.pages.is_empty(), "{:?}", broken.pages);
        assert!(broken.note.contains("cannot be read"), "{}", broken.note);
    }

    #[test]
    fn one_bad_page_does_not_hide_the_others() {
        let file = pdf_of(&["Anfang", "ohne Rahmen", "Ende"]);
        let at = file
            .windows(9)
            .enumerate()
            .filter(|(_, part)| part == b"/MediaBox")
            .nth(1)
            .unwrap()
            .0;
        let mut file = file;
        file[at + 1] = b'X';
        let shown = shown("a.pdf", &file);
        assert!(shown.note.contains("3 page(s)"), "{}", shown.note);
        assert_eq!(shown.pages, ["Anfang", UNREADABLE_PAGE, "Ende"]);
    }

    #[test]
    fn a_page_too_large_to_read_is_left_out() {
        let large = "x".repeat(PDF_PAGE_BYTES as usize + 1);
        let shown = shown("a.pdf", &pdf_of(&["Anfang", &large, "Ende"]));
        assert_eq!(shown.pages, ["Anfang", UNREADABLE_PAGE, "Ende"]);
    }

    /// A page with a drawing that uses itself ended the whole browser process.
    #[test]
    fn drawings_in_drawings_are_read_within_limits() {
        // The page draws "Seite" and then the drawing X.
        let with = |drawing: &str, resources: &str| {
            let stream = |about: &str, content: &str| {
                let length = content.len();
                format!("<<{about}/Length {length}>>\nstream\n{content}\nendstream")
            };
            let text = |text: &str| format!("BT /F1 12 Tf 72 720 Td ({text}) Tj ET");
            let used = |text: String| format!("{text} /X Do");
            let file = file_of(&[
                "<</Type/Catalog/Pages 2 0 R>>".to_owned(),
                "<</Type/Pages/Count 1/Kids[4 0 R]/Resources<</Font<</F1 3 0 R>>/XObject<</X 6 0 R>>>>>>".to_owned(),
                "<</Type/Font/Subtype/Type1/BaseFont/Helvetica/Encoding/WinAnsiEncoding>>".to_owned(),
                "<</Type/Page/Parent 2 0 R/MediaBox[0 0 612 792]/Contents 5 0 R>>".to_owned(),
                stream("", &used(text("Seite"))),
                stream(&format!("/Type/XObject/Subtype/Form{resources}"), drawing),
            ]);
            shown("a.pdf", &file)
        };
        let own = "/Resources<</Font<</F1 3 0 R>>>>";
        let itself = "/Resources<</Font<</F1 3 0 R>>/XObject<</X 6 0 R>>>>";
        let both = with("BT /F1 12 Tf 72 600 Td (Vorlage) Tj ET", own);
        assert_eq!(both.pages, ["Seite\n\nVorlage"]);
        // Only the drawing is left out.
        let large = format!("% {}", "x".repeat(PDF_PAGE_BYTES as usize));
        assert_eq!(with(&large, own).pages, ["Seite"]);
        assert_eq!(with("/X Do", itself).pages, ["Seite"]);
        // Without resources of its own it has those of the page.
        let page = with("/X Do", "");
        assert!(page.note.contains("cannot be read"), "{}", page.note);
    }

    #[test]
    fn text_is_shown_and_other_files_are_named() {
        assert_eq!(shown("a.csv", b"a;b\n1;2").pages, ["a;b\n1;2"]);
        let zip = shown("a.zip", b"PK\x03\x04\0\0\xff");
        assert!(zip.pages.is_empty() && zip.note.contains("a.zip, 7 bytes"));
    }

    #[test]
    fn joined_letters_come_apart() {
        assert_eq!(tidy("\n\n\u{fb01}nal\n\n\n\nend \n"), "final\n\nend");
    }
}

//! What a reader sees at an address that is a file instead of a page.
//! A PDF shows its text page by page, an office file its text and tables, text
//! files their text, and everything else its name and size. The file itself is stored for other programs.

use pdf_extract::{Dictionary, Document, ObjectId, Stream};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Text beyond this is left to the stored file.
const SHOWN_BYTES: usize = 2 * 1024 * 1024;
const EXTRACTION_TIME: Duration = Duration::from_secs(20);
/// The same by the clock, which runs on while other programs have the processor.
const EXTRACTION_PATIENCE: Duration = Duration::from_secs(40);
/// What a page or a drawing of a PDF consists of, unpacked. Reading it takes
/// about seventy times as much memory.
const PDF_CONTENT_BYTES: u64 = 10 * 1024 * 1024;
/// A page with each drawing as often as it is used; this takes time.
const PDF_PAGE_BYTES: u64 = 48 * 1024 * 1024;
const PDF_PART_BYTES: u64 = 32 * 1024 * 1024;
const LEFT_OUT: &str = "(A drawing on this page is too large to read; text in it is missing.)";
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
            note: if left_out {
                format!("{kind} {name}, {size}. It is too large to read.")
            } else {
                format!("{kind} {name}, {size}. It contains no text.")
            },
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

/// The next part, unless the time is over. Then also one that is there already
/// is left, or a file whose pages come quickly is read until this process is
/// ended, and all of them are lost.
fn next_until<T>(
    receive: &mpsc::Receiver<T>,
    is_over: &dyn Fn() -> bool,
) -> Result<T, mpsc::RecvTimeoutError> {
    while !is_over() {
        match receive.recv_timeout(Duration::from_millis(100)) {
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            part => return part,
        }
    }
    Err(mpsc::RecvTimeoutError::Timeout)
}

/// What this process has used of the processor.
fn processor_time() -> Duration {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut time) };
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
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
    let (began, used) = (Instant::now(), processor_time());
    let is_over = || {
        began.elapsed() >= EXTRACTION_PATIENCE
            || processor_time().saturating_sub(used) >= EXTRACTION_TIME
    };
    let next = || next_until(&receive, &is_over);
    let (count, whole) = match next() {
        Ok(PdfPart::Count(count, whole)) => (count, whole),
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
    let missing = if whole {
        ""
    } else {
        "; parts of it are too large to read"
    };
    Shown {
        note: format!("PDF {name}, {size}, {count} page(s){shown}{missing}"),
        pages,
        headings: Vec::new(),
    }
}

enum PdfPart {
    Encrypted,
    /// And whether nothing had to be left out for its size.
    Count(usize, bool),
    /// Nothing for a page that cannot be read.
    Page(Option<String>),
}

/// Sends the number of pages and then their texts, until nobody listens.
fn pdf_pages(bytes: &[u8], send: &mpsc::SyncSender<PdfPart>) {
    let Ok(mut document) = Document::load_mem(bytes) else {
        return;
    };
    if document.is_encrypted() && document.decrypt("").is_err() {
        let _ = send.send(PdfPart::Encrypted);
        return;
    }
    // Pictures would be unpacked and read as if they were text, and nothing
    // else in a file that can be read is larger than this.
    let mut left_out = HashSet::new();
    let mut pictures = Vec::new();
    for (id, object) in &document.objects {
        let Ok(stream) = object.as_stream() else {
            continue;
        };
        if is_kind(stream, b"Image") {
            pictures.push(*id);
        } else if unpacked(stream, PDF_PART_BYTES).is_none() {
            left_out.insert(*id);
        }
    }
    empty(&mut document, pictures.iter().chain(&left_out));
    let pages = document.get_pages();
    let whole = left_out.is_empty();
    let count = pages.len();
    if count == 0 || send.send(PdfPart::Count(count, whole)).is_err() {
        return;
    }
    // Reading a page looks it up in the list of all, which is made anew for
    // each: so that list holds only the page whose turn it is.
    let list = document.new_object_id();
    let Ok(catalog) = document.catalog_mut() else {
        return;
    };
    catalog.set("Pages", list);
    let mut known = HashMap::new();
    for id in pages.into_values() {
        let mut only = Dictionary::new();
        only.set("Type", "Pages");
        only.set("Kids", vec![id.into()]);
        only.set("Count", 1);
        document.objects.insert(list, only.into());
        let before = left_out.len();
        let mut sizes = Sizes {
            document: &document,
            known: std::mem::take(&mut known),
            left_out: std::mem::take(&mut left_out),
        };
        let page = sizes.page(id);
        (known, left_out) = (sizes.known, sizes.left_out);
        if left_out.len() > before {
            // A plot of a million points hides itself, not the text around it.
            empty(&mut document, left_out.iter());
        }
        let read = || {
            let mut text = String::new();
            let mut output = pdf_extract::PlainTextOutput::new(&mut text);
            pdf_extract::output_doc_page(&document, &mut output, 1).ok()?;
            Some(text)
        };
        let text = page.and_then(|page| {
            let read = std::panic::catch_unwind(std::panic::AssertUnwindSafe(read));
            let text = read.unwrap_or(None)?;
            Some(if page.whole {
                text
            } else {
                format!("{text}\n\n{LEFT_OUT}")
            })
        });
        if send.send(PdfPart::Page(text)).is_err() {
            return;
        }
    }
}

fn is_kind(stream: &Stream, wanted: &[u8]) -> bool {
    let kind = stream.dict.get(b"Subtype").and_then(|kind| kind.as_name());
    kind.is_ok_and(|kind| kind == wanted)
}

fn empty<'a>(document: &mut Document, streams: impl Iterator<Item = &'a ObjectId>) {
    for id in streams {
        let object = document.get_object_mut(*id);
        if let Ok(stream) = object.and_then(|object| object.as_stream_mut()) {
            stream.dict.remove(b"Filter");
            stream.content = Vec::new();
        }
    }
}

/// What it takes to read a page. A few packed kilobytes can stand for
/// gigabytes, and a drawing used in a page may use others, or itself.
struct Sizes<'a> {
    document: &'a Document,
    /// Of drawings, with the resources they are read with; nothing for those
    /// whose size is just being found out.
    known: HashMap<(ObjectId, usize), Option<Size>>,
    left_out: HashSet<ObjectId>,
}

#[derive(Clone, Copy)]
struct Size {
    bytes: u64,
    /// Without a drawing that is left out.
    whole: bool,
}

impl<'a> Sizes<'a> {
    /// Nothing when the page itself is too large.
    fn page(&mut self, page: ObjectId) -> Option<Size> {
        let mut content = Vec::new();
        for id in self.document.get_page_contents(page) {
            if self.left_out.contains(&id) {
                return None;
            }
            let object = self.document.get_object(id);
            if let Ok(stream) = object.and_then(|object| object.as_stream()) {
                content.extend(unpacked(stream, PDF_CONTENT_BYTES - content.len() as u64)?);
            }
        }
        let size = self.size(&content, page_resources(self.document, page), 0);
        (size.bytes <= PDF_PAGE_BYTES).then_some(size)
    }

    /// Of the content with each drawing as often as it is used.
    fn size(&mut self, content: &[u8], resources: Option<&'a Dictionary>, depth: usize) -> Size {
        let mut size = Size {
            bytes: content.len() as u64,
            whole: true,
        };
        let drawings = resources.and_then(|its| dictionary(self.document, its, b"XObject"));
        let Some(drawings) = drawings else {
            return size;
        };
        for name in drawn(content) {
            let Ok(id) = drawings
                .get(&name)
                .and_then(|drawing| drawing.as_reference())
            else {
                continue;
            };
            let drawing = self.drawing(id, resources, depth);
            size.bytes = size.bytes.saturating_add(drawing.bytes);
            size.whole &= drawing.whole;
        }
        size
    }

    fn drawing(&mut self, id: ObjectId, around: Option<&'a Dictionary>, depth: usize) -> Size {
        let nothing = |whole| Size { bytes: 0, whole };
        if self.left_out.contains(&id) {
            return nothing(false);
        }
        let object = self.document.get_object(id);
        let Ok(stream) = object.and_then(|object| object.as_stream()) else {
            return nothing(true);
        };
        if is_kind(stream, b"Image") {
            return nothing(true);
        }
        let resources = dictionary(self.document, &stream.dict, b"Resources").or(around);
        let key = (
            id,
            resources.map_or(0, |its| std::ptr::from_ref(its) as usize),
        );
        let size = match self.known.get(&key) {
            Some(Some(size)) => return *size,
            // It is used within itself.
            Some(None) => None,
            None if depth >= 32 => None,
            None => {
                self.known.insert(key, None);
                unpacked(stream, PDF_CONTENT_BYTES)
                    .map(|content| self.size(&content, resources, depth + 1))
            }
        };
        let size = size.filter(|size| size.bytes <= PDF_PAGE_BYTES);
        let size = size.unwrap_or_else(|| {
            self.left_out.insert(id);
            nothing(false)
        });
        self.known.insert(key, Some(size));
        size
    }
}

/// The names of the drawings that `content` shows, once for each time.
fn drawn(content: &[u8]) -> Vec<Vec<u8>> {
    let is_space = |byte: &u8| matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | 0x0c | 0);
    let ends = |byte: &u8| is_space(byte) || b"()<>[]{}/%".contains(byte);
    let mut names = Vec::new();
    for (at, _) in content.windows(2).enumerate().filter(|(_, it)| it == b"Do") {
        if !content.get(at + 2).is_none_or(ends) {
            continue;
        }
        let before = content[..at].iter().rposition(|byte| !is_space(byte));
        let Some(last) = before else { continue };
        let Some(start) = content[..=last].iter().rposition(ends) else {
            continue;
        };
        if content[start] == b'/' && start < last {
            names.push(plain_name(&content[start + 1..=last]));
        }
    }
    names
}

/// In a name `#20` stands for a space.
fn plain_name(name: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(name.len());
    let mut rest = name;
    while let Some((first, after)) = rest.split_first() {
        let digits = after.get(..2).and_then(|two| std::str::from_utf8(two).ok());
        match digits.and_then(|two| u8::from_str_radix(two, 16).ok()) {
            Some(byte) if *first == b'#' => {
                out.push(byte);
                rest = &after[2..];
            }
            _ => {
                out.push(*first);
                rest = after;
            }
        }
    }
    out
}

/// The resources of a page may be those of the group it is in.
fn page_resources(document: &Document, page: ObjectId) -> Option<&Dictionary> {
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
    document: &'a Document,
    of: &'a Dictionary,
    key: &[u8],
) -> Option<&'a Dictionary> {
    of.get_deref(key, document).ok()?.as_dict().ok()
}

/// Nothing when it is larger than `most`.
fn unpacked(stream: &Stream, most: u64) -> Option<Vec<u8>> {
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
        for size in [PDF_CONTENT_BYTES, PDF_PART_BYTES] {
            let large = "x".repeat(size as usize + 1);
            let shown = shown("a.pdf", &pdf_of(&["Anfang", &large, "Ende"]));
            assert_eq!(shown.pages, ["Anfang", UNREADABLE_PAGE, "Ende"]);
        }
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
        // Only the drawing is left out, and the reader hears of it.
        let without = format!("Seite\n\n{LEFT_OUT}");
        let large = format!("% {}", "x".repeat(PDF_CONTENT_BYTES as usize));
        assert_eq!(with(&large, own).pages, [&*without]);
        assert_eq!(with("/X Do", itself).pages, [&*without]);
        // Without resources of its own it has those of the page.
        assert_eq!(with("/X Do", "").pages, [&*without]);
    }

    #[test]
    fn only_drawings_that_are_shown_count() {
        let content = b"(Dortmund /A Do) Tj /B Do\n/Im#20 1 Do/C  Do /D Dog /Fm0\nDo";
        assert_eq!(drawn(content), [&b"A"[..], b"B", b"C", b"Fm0"]);
        assert_eq!(drawn(b"/Im#201 Do"), [b"Im 1"]);
    }

    #[test]
    fn text_is_shown_and_other_files_are_named() {
        assert_eq!(shown("a.csv", b"a;b\n1;2").pages, ["a;b\n1;2"]);
        let zip = shown("a.zip", b"PK\x03\x04\0\0\xff");
        assert!(zip.pages.is_empty() && zip.note.contains("a.zip, 7 bytes"));
    }

    #[test]
    fn no_page_is_taken_after_the_time() {
        let (send, receive) = mpsc::sync_channel(1);
        send.send("page").unwrap();
        assert!(next_until(&receive, &|| true).is_err());
        assert_eq!(next_until(&receive, &|| false), Ok("page"));
    }

    #[test]
    fn joined_letters_come_apart() {
        assert_eq!(tidy("\n\n\u{fb01}nal\n\n\n\nend \n"), "final\n\nend");
    }
}

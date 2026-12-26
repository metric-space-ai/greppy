//! What a reader sees at an address that is a file instead of a page.
//! A PDF shows its text page by page, an office file its text and tables, text
//! files their text, and everything else its name and size. The file itself is stored for other programs.

use std::sync::mpsc;
use std::time::Duration;

/// Text beyond this is left to the stored file.
const SHOWN_BYTES: usize = 2 * 1024 * 1024;
const EXTRACTION_TIME: Duration = Duration::from_secs(20);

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
    if let Some(office) = crate::office::read(bytes) {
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
    let more = if cut { "; its beginning" } else { "" };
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
    let (send, receive) = mpsc::channel();
    // Deeply nested files need a deep stack, and a malformed one may panic.
    let _ = std::thread::Builder::new()
        .name("pdf-text".into())
        .stack_size(64 * 1024 * 1024)
        .spawn(move || {
            let pages = pdf_extract::extract_text_from_mem_by_pages(&bytes);
            let _ = send.send(pages.map_err(|error| error.to_string()));
        });
    let failed = |why: &str| Shown {
        note: format!("PDF {name}, {size}. {why}"),
        pages: Vec::new(),
        headings: Vec::new(),
    };
    let pages = match receive.recv_timeout(EXTRACTION_TIME) {
        Ok(Ok(pages)) => pages,
        Ok(Err(error)) if error.to_lowercase().contains("crypt") => {
            return failed("It is encrypted, so its text cannot be read.");
        }
        Ok(Err(_)) | Err(mpsc::RecvTimeoutError::Disconnected) => {
            return failed("Its text cannot be read; the file is damaged or unusual.");
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            return failed("Reading its text took too long.");
        }
    };
    let count = pages.len();
    let pages: Vec<String> = pages.iter().map(|page| tidy(page)).collect();
    if pages.iter().all(|page| page.is_empty()) {
        return failed(&format!(
            "Its {count} page(s) contain no text, only pictures such as a scan."
        ));
    }
    let (pages, cut) = fitted(pages);
    let shown = if cut {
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

fn readable_size(bytes: usize) -> String {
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

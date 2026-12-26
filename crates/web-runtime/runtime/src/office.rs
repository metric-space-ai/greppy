//! Text and tables of Word, Excel and PowerPoint files (`.docx`, `.xlsx`,
//! `.pptx`): a zip archive with XML in it. Only what a reader sees of them is
//! taken; how it is laid out is not.

use std::io::Read;

/// A part larger than this once unpacked is no document for a reader.
const PART_BYTES: u64 = 64 * 1024 * 1024;

pub(crate) struct Office {
    pub kind: &'static str,
    /// Heading and text of each part: a sheet, a slide, or the whole document.
    pub parts: Vec<(String, String)>,
}

/// Nothing for a file of another kind.
pub(crate) fn read(bytes: &[u8]) -> Option<Office> {
    let archive = Archive::open(bytes)?;
    let (kind, parts) = if archive.has("word/document.xml") {
        ("Word document", word(&archive))
    } else if archive.has("xl/workbook.xml") {
        ("Excel workbook", excel(&archive))
    } else if archive.has("ppt/presentation.xml") {
        ("PowerPoint presentation", powerpoint(&archive))
    } else {
        return None;
    };
    Some(Office { kind, parts })
}

struct Archive<'a> {
    bytes: &'a [u8],
    entries: Vec<Entry>,
}

struct Entry {
    name: String,
    method: u16,
    packed: usize,
    header: usize,
}

impl<'a> Archive<'a> {
    fn open(bytes: &'a [u8]) -> Option<Self> {
        if !bytes.starts_with(b"PK\x03\x04") {
            return None;
        }
        // The list of files is at the end, before a comment of any length.
        let from = bytes.len().saturating_sub(22 + 65_535);
        let end = from
            + bytes[from..]
                .windows(4)
                .rposition(|at| at == b"PK\x05\x06")?;
        let count = number(bytes, end + 10, 2)?;
        let mut at = number(bytes, end + 16, 4)?;
        let mut entries = Vec::new();
        for _ in 0..count {
            if bytes.get(at..at + 4)? != b"PK\x01\x02" {
                return None;
            }
            let name = number(bytes, at + 28, 2)?;
            let next = at + 46 + name + number(bytes, at + 30, 2)? + number(bytes, at + 32, 2)?;
            entries.push(Entry {
                name: String::from_utf8_lossy(bytes.get(at + 46..at + 46 + name)?).into_owned(),
                method: number(bytes, at + 10, 2)? as u16,
                packed: number(bytes, at + 20, 4)?,
                header: number(bytes, at + 42, 4)?,
            });
            at = next;
        }
        Some(Self { bytes, entries })
    }

    fn has(&self, name: &str) -> bool {
        self.entries.iter().any(|entry| entry.name == name)
    }

    /// The XML of one file in it; empty when it is missing or damaged.
    fn text(&self, name: &str) -> String {
        self.unpacked(name).unwrap_or_default()
    }

    fn unpacked(&self, name: &str) -> Option<String> {
        let entry = self.entries.iter().find(|entry| entry.name == name)?;
        let from = entry.header
            + 30
            + number(self.bytes, entry.header + 26, 2)?
            + number(self.bytes, entry.header + 28, 2)?;
        let packed = self.bytes.get(from..from.checked_add(entry.packed)?)?;
        let mut out = Vec::new();
        match entry.method {
            0 => out.extend_from_slice(packed),
            8 => {
                let mut data = flate2::read::DeflateDecoder::new(packed).take(PART_BYTES);
                data.read_to_end(&mut out).ok()?;
            }
            _ => return None,
        }
        Some(String::from_utf8_lossy(&out).into_owned())
    }

    /// Files like `folder/slide12.xml`, in the order of their numbers.
    fn numbered(&self, start: &str) -> Vec<&str> {
        let mut found: Vec<(u32, &str)> = self
            .entries
            .iter()
            .filter_map(|entry| {
                let number = entry.name.strip_prefix(start)?.strip_suffix(".xml")?;
                Some((
                    if number.is_empty() {
                        0
                    } else {
                        number.parse().ok()?
                    },
                    entry.name.as_str(),
                ))
            })
            .collect();
        found.sort_unstable();
        found.into_iter().map(|(_, name)| name).collect()
    }
}

fn number(bytes: &[u8], at: usize, size: usize) -> Option<usize> {
    let field = bytes.get(at..at.checked_add(size)?)?;
    Some(
        field
            .iter()
            .rev()
            .fold(0, |sum, byte| (sum << 8) | usize::from(*byte)),
    )
}

enum Piece<'a> {
    /// Name without its prefix, attributes, and whether it is closed at once.
    Start(&'a str, &'a str, bool),
    End(&'a str),
    Text(&'a str),
}

/// Calls `each` with every tag and text of `xml`, in order.
fn walk<'a>(xml: &'a str, mut each: impl FnMut(Piece<'a>)) {
    let mut rest = xml;
    while let Some(at) = rest.find('<') {
        if at > 0 {
            each(Piece::Text(&rest[..at]));
        }
        rest = &rest[at..];
        let ends = if rest.starts_with("<!--") { "-->" } else { ">" };
        let Some(end) = rest.find(ends) else { return };
        let tag = rest[1..end].trim_end();
        rest = &rest[end + ends.len()..];
        if tag.starts_with(['!', '?']) {
            continue;
        }
        let local = |name: &'a str| name.rsplit(':').next().unwrap_or(name);
        if let Some(name) = tag.strip_prefix('/') {
            each(Piece::End(local(name)));
            continue;
        }
        let closed = tag.ends_with('/');
        let tag = tag.trim_end_matches('/');
        let (name, attributes) = tag.split_once(char::is_whitespace).unwrap_or((tag, ""));
        each(Piece::Start(local(name), attributes, closed));
        if closed {
            each(Piece::End(local(name)));
        }
    }
}

/// The attribute with exactly this name, prefix included.
fn attribute(attributes: &str, name: &str) -> Option<String> {
    let mut rest = attributes;
    loop {
        let (key, after) = rest.split_once('=')?;
        let after = after.trim_start();
        let quote = after.chars().next().filter(|c| matches!(c, '"' | '\''))?;
        let (value, next) = after[1..].split_once(quote)?;
        if key.trim() == name {
            return Some(unescaped(value));
        }
        rest = next;
    }
}

fn unescaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let known = rest[1..].split_once(';').and_then(|(name, after)| {
            let letter = match name {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                _ => {
                    let code = name.strip_prefix('#')?;
                    let code = match code.strip_prefix(['x', 'X']) {
                        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                        None => code.parse().ok()?,
                    };
                    char::from_u32(code)?
                }
            };
            Some((letter, after))
        });
        match known {
            Some((letter, after)) => {
                out.push(letter);
                rest = after;
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Paragraphs as lines, rows of a table as `a | b`. Word and PowerPoint name
/// the parts alike.
fn flowing(xml: &str) -> String {
    let mut out = String::new();
    // Text of the cells that are open, for tables in tables.
    let mut cells: Vec<String> = Vec::new();
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut in_text = false;
    let mut left_out = 0;
    walk(xml, |piece| match piece {
        // The same content once more, for old programs.
        Piece::Start("Fallback", _, _) => left_out += 1,
        Piece::End("Fallback") => left_out -= 1,
        _ if left_out > 0 => {}
        Piece::Start("tr", _, _) => rows.push(Vec::new()),
        Piece::Start("tc", _, _) => cells.push(String::new()),
        Piece::Start("t", _, _) => in_text = true,
        Piece::End("t") => in_text = false,
        Piece::Text(text) if in_text => cells
            .last_mut()
            .unwrap_or(&mut out)
            .push_str(&unescaped(text)),
        Piece::Start("tab", "", _) => cells.last_mut().unwrap_or(&mut out).push('\t'),
        Piece::Start("br" | "cr", _, _) | Piece::End("p") => {
            cells.last_mut().unwrap_or(&mut out).push('\n');
        }
        Piece::End("tc") => {
            if let (Some(cell), Some(row)) = (cells.pop(), rows.last_mut()) {
                row.push(cell.split_whitespace().collect::<Vec<_>>().join(" "));
            }
        }
        Piece::End("tr") => {
            if let Some(row) = rows.pop() {
                let into = cells.last_mut().unwrap_or(&mut out);
                into.push_str(&row.join(" | "));
                into.push('\n');
            }
        }
        _ => {}
    });
    out
}

fn word(archive: &Archive) -> Vec<(String, String)> {
    let mut parts = vec![(String::new(), flowing(&archive.text("word/document.xml")))];
    let mut seen = Vec::new();
    for (heading, start) in [
        ("Footnotes", "word/footnotes"),
        ("Endnotes", "word/endnotes"),
        ("Page header", "word/header"),
        ("Page footer", "word/footer"),
    ] {
        for name in archive.numbered(start) {
            let text = flowing(&archive.text(name)).trim().to_owned();
            if !text.is_empty() && !seen.contains(&text) {
                parts.push((heading.to_owned(), text.clone()));
                seen.push(text);
            }
        }
    }
    parts
}

fn powerpoint(archive: &Archive) -> Vec<(String, String)> {
    let slides = archive.numbered("ppt/slides/slide");
    slides
        .iter()
        .enumerate()
        .map(|(index, name)| (format!("Slide {}", index + 1), flowing(&archive.text(name))))
        .collect()
}

#[derive(Clone, Copy, PartialEq)]
enum Format {
    Plain,
    Date,
    Percent,
}

fn excel(archive: &Archive) -> Vec<(String, String)> {
    let mut targets = Vec::new();
    walk(&archive.text("xl/_rels/workbook.xml.rels"), |piece| {
        if let Piece::Start("Relationship", its, _) = piece {
            targets.extend(attribute(its, "Id").zip(attribute(its, "Target")));
        }
    });
    let mut sheets = Vec::new();
    let mut from_1904 = false;
    walk(&archive.text("xl/workbook.xml"), |piece| match piece {
        Piece::Start("sheet", its, _) => {
            let hidden = attribute(its, "state").is_some_and(|state| state != "visible");
            let target = its
                .split_whitespace()
                .find_map(|part| {
                    part.split_once(":id=")?
                        .1
                        .get(1..)?
                        .split(['"', '\''])
                        .next()
                })
                .and_then(|id| targets.iter().find(|(known, _)| known == id));
            if let (Some(name), Some((_, target))) = (attribute(its, "name"), target) {
                let path = match target.strip_prefix('/') {
                    Some(path) => path.to_owned(),
                    None => format!("xl/{target}"),
                };
                sheets.push((name, path, hidden));
            }
        }
        Piece::Start("workbookPr", its, _) => {
            from_1904 = matches!(attribute(its, "date1904").as_deref(), Some("1" | "true"));
        }
        _ => {}
    });
    let shared = shared_texts(&archive.text("xl/sharedStrings.xml"));
    let formats = formats(&archive.text("xl/styles.xml"));
    sheets
        .into_iter()
        .map(|(name, path, hidden)| {
            let hidden = if hidden { " (hidden)" } else { "" };
            let rows = sheet(&archive.text(&path), &shared, &formats, from_1904);
            (format!("Sheet {name}{hidden}"), rows)
        })
        .collect()
}

fn shared_texts(xml: &str) -> Vec<String> {
    let mut texts: Vec<String> = Vec::new();
    let (mut in_text, mut in_reading) = (false, false);
    walk(xml, |piece| match piece {
        Piece::Start("si", _, _) => texts.push(String::new()),
        // How Japanese words are read aloud.
        Piece::Start("rPh", _, _) => in_reading = true,
        Piece::End("rPh") => in_reading = false,
        Piece::Start("t", _, _) => in_text = true,
        Piece::End("t") => in_text = false,
        Piece::Text(text) if in_text && !in_reading => {
            if let Some(last) = texts.last_mut() {
                last.push_str(&unescaped(text));
            }
        }
        _ => {}
    });
    texts
}

/// How the cells of each style show their numbers.
fn formats(xml: &str) -> Vec<Format> {
    let mut own = Vec::new();
    let mut styles = Vec::new();
    let mut in_cells = false;
    walk(xml, |piece| match piece {
        Piece::Start("numFmt", its, _) => {
            if let (Some(id), Some(code)) =
                (attribute(its, "numFmtId"), attribute(its, "formatCode"))
            {
                own.push((id, format_of(&code)));
            }
        }
        Piece::Start("cellXfs", _, _) => in_cells = true,
        Piece::End("cellXfs") => in_cells = false,
        Piece::Start("xf", its, _) if in_cells => {
            let id = attribute(its, "numFmtId").unwrap_or_default();
            styles.push(match id.as_str() {
                "9" | "10" => Format::Percent,
                "14" | "15" | "16" | "17" | "18" | "19" | "20" | "21" | "22" | "45" | "46"
                | "47" => Format::Date,
                _ => own
                    .iter()
                    .find(|(known, _)| *known == id)
                    .map_or(Format::Plain, |(_, format)| *format),
            });
        }
        _ => {}
    });
    styles
}

fn format_of(code: &str) -> Format {
    // Text in quotes and colours in brackets say nothing about the number.
    let mut bare = String::new();
    let mut until = None;
    let mut letters = code.chars();
    while let Some(letter) = letters.next() {
        match (until, letter) {
            (Some(end), _) if end == letter => until = None,
            (Some(_), _) => {}
            (None, '"') => until = Some('"'),
            (None, '[') => until = Some(']'),
            (None, '\\' | '_' | '*') => drop(letters.next()),
            (None, letter) => bare.push(letter.to_ascii_lowercase()),
        }
    }
    if bare.contains('%') {
        Format::Percent
    } else if !bare.contains("general") && bare.contains(['y', 'm', 'd', 'h', 's']) {
        Format::Date
    } else {
        Format::Plain
    }
}

/// Rows as lines and cells as `a | b`, each in its column. Rows without
/// content are left out.
fn sheet(xml: &str, shared: &[String], formats: &[Format], from_1904: bool) -> String {
    let mut out = String::new();
    let mut row: Vec<String> = Vec::new();
    let (mut kind, mut style, mut column) = (String::new(), 0, 0);
    let mut value = String::new();
    let mut in_value = false;
    walk(xml, |piece| match piece {
        Piece::Start("row", _, _) => {
            row.clear();
            column = 0;
        }
        Piece::Start("c", its, _) => {
            kind = attribute(its, "t").unwrap_or_default();
            style = attribute(its, "s")
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            // A sheet has 16384 columns; what is beyond is not believed.
            column = attribute(its, "r")
                .map(|cell| column_of(&cell))
                .filter(|column| (1..=16_384).contains(column))
                .unwrap_or(column + 1);
            value.clear();
        }
        Piece::Start("v" | "t", _, _) => in_value = true,
        Piece::End("v" | "t") => in_value = false,
        Piece::Text(text) if in_value => value.push_str(&unescaped(text)),
        Piece::End("c") => {
            let shown = match kind.as_str() {
                "s" => value
                    .trim()
                    .parse()
                    .ok()
                    .and_then(|at: usize| shared.get(at))
                    .cloned(),
                "b" => Some(if value == "1" { "TRUE" } else { "FALSE" }.to_owned()),
                "" | "n" => {
                    let format = formats.get(style).copied().unwrap_or(Format::Plain);
                    Some(number_text(&value, format, from_1904))
                }
                _ => Some(value.clone()),
            };
            let shown = shown.unwrap_or_default();
            let shown = shown.split_whitespace().collect::<Vec<_>>().join(" ");
            if !shown.is_empty() {
                row.resize(row.len().max(column), String::new());
                row[column - 1] = shown;
            }
        }
        Piece::End("row") if !row.is_empty() => {
            out.push_str(&row.join(" | "));
            out.push('\n');
        }
        _ => {}
    });
    out
}

/// `AB12` is in column 28.
fn column_of(cell: &str) -> usize {
    cell.bytes()
        .take_while(u8::is_ascii_alphabetic)
        .take(4)
        .fold(0, |sum, letter| {
            sum * 26 + usize::from(letter.to_ascii_uppercase() - b'A') + 1
        })
}

fn number_text(value: &str, format: Format, from_1904: bool) -> String {
    let Ok(number) = value.trim().parse::<f64>() else {
        return value.to_owned();
    };
    // 0.1 + 0.2 is stored as 0.30000000000000004 and shown as 0.3.
    let rounded = |number: f64| {
        let text = format!("{number:.14e}");
        text.parse::<f64>().unwrap_or(number).to_string()
    };
    match format {
        Format::Percent => format!("{}%", rounded(number * 100.0)),
        Format::Date if (0.0..2_958_466.0).contains(&number) => date(number, from_1904),
        _ => rounded(number),
    }
}

/// Excel counts the days from 1900 and takes that for a leap year.
fn date(number: f64, from_1904: bool) -> String {
    let seconds = (number.fract() * 86_400.0).round() as i64;
    let mut days = number.trunc() as i64 + seconds / 86_400;
    let seconds = seconds % 86_400;
    let time = match (seconds / 3600, seconds / 60 % 60, seconds % 60) {
        (h, m, 0) => format!("{h:02}:{m:02}"),
        (h, m, s) => format!("{h:02}:{m:02}:{s:02}"),
    };
    if number < 1.0 && !from_1904 {
        return time;
    }
    if from_1904 {
        days += 1462;
    } else if days < 60 {
        days += 1;
    }
    // Days since 0000-03-01, by the calendar's cycle of 400 years.
    let days = days - 25_569 + 719_468;
    let era = days.div_euclid(146_097);
    let of_era = days.rem_euclid(146_097);
    let year = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year + year / 4 - year / 100);
    let month = (5 * of_year + 2) / 153;
    let day = of_year - (153 * month + 2) / 5 + 1;
    let month = if month < 10 { month + 3 } else { month - 9 };
    let year = year + era * 400 + i64::from(month <= 2);
    let date = format!("{year:04}-{month:02}-{day:02}");
    if seconds == 0 {
        date
    } else {
        format!("{date} {time}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn archive(files: &[(&str, &str)]) -> Vec<u8> {
        let (mut out, mut list) = (Vec::new(), Vec::new());
        for (index, (name, content)) in files.iter().enumerate() {
            // One stored, the others packed.
            let (method, data) = if index == 0 {
                (0u16, content.as_bytes().to_vec())
            } else {
                let mut packer =
                    flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
                packer.write_all(content.as_bytes()).unwrap();
                (8, packer.finish().unwrap())
            };
            let header = out.len() as u32;
            let mut about = Vec::new();
            about.extend([20, 0, 0, 0]);
            about.extend(method.to_le_bytes());
            about.extend([0; 8]);
            about.extend((data.len() as u32).to_le_bytes());
            about.extend((content.len() as u32).to_le_bytes());
            about.extend((name.len() as u16).to_le_bytes());
            about.extend([0, 0]);
            out.extend(b"PK\x03\x04");
            out.extend(&about);
            out.extend(name.as_bytes());
            out.extend(data);
            list.extend(b"PK\x01\x02\x14\0");
            list.extend(&about);
            list.extend([0; 10]);
            list.extend(header.to_le_bytes());
            list.extend(name.as_bytes());
        }
        let start = out.len() as u32;
        out.extend(&list);
        out.extend(b"PK\x05\x06\0\0\0\0");
        out.extend([(files.len() as u16).to_le_bytes(); 2].concat());
        out.extend((list.len() as u32).to_le_bytes());
        out.extend(start.to_le_bytes());
        out.extend([0, 0]);
        out
    }

    #[test]
    fn a_word_document_shows_text_tables_and_notes() {
        let file = archive(&[
            ("[Content_Types].xml", "<Types/>"),
            (
                "word/document.xml",
                "<?xml version=\"1.0\"?><w:document><w:body><w:p><w:pPr><w:tabs><w:tab w:val=\"left\"/></w:tabs></w:pPr>\
                 <w:r><w:t>M\u{fc}ller &amp; S\u{f6}hne</w:t></w:r><w:r><w:tab/><w:t xml:space=\"preserve\"> KG &#8364;</w:t></w:r></w:p>\
                 <w:p><w:del><w:r><w:delText>gone</w:delText></w:r></w:del><w:r><w:t>a</w:t><w:br/><w:t>b</w:t></w:r></w:p>\
                 <w:tbl><w:tr><w:tc><w:p><w:r><w:t>Name</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>x</w:t></w:r></w:p>\
                 <w:p><w:r><w:t>y</w:t></w:r></w:p></w:tc></w:tr></w:tbl>\
                 <mc:AlternateContent><mc:Choice><w:p><w:r><w:t>Box</w:t></w:r></w:p></mc:Choice>\
                 <mc:Fallback><w:p><w:r><w:t>Box</w:t></w:r></w:p></mc:Fallback></mc:AlternateContent></w:body></w:document>",
            ),
            ("word/footer1.xml", "<w:ftr><w:p><w:r><w:t>HRB 123</w:t></w:r></w:p></w:ftr>"),
            ("word/footer2.xml", "<w:ftr><w:p><w:r><w:t>HRB 123</w:t></w:r></w:p></w:ftr>"),
        ]);
        let office = read(&file).unwrap();
        assert_eq!(office.kind, "Word document");
        assert_eq!(
            office.parts,
            [
                (
                    String::new(),
                    "M\u{fc}ller & S\u{f6}hne\t KG \u{20ac}\na\nb\nName | x y\nBox\n".to_owned()
                ),
                ("Page footer".to_owned(), "HRB 123".to_owned()),
            ]
        );
    }

    #[test]
    fn a_workbook_shows_its_sheets_as_rows() {
        let file = archive(&[
            (
                "xl/workbook.xml",
                "<workbook><sheets><sheet name=\"Umsatz &amp; EK\" sheetId=\"1\" r:id=\"rId2\"/>\
                 <sheet name=\"B\" sheetId=\"2\" state=\"hidden\" r:id=\"rId1\"/></sheets></workbook>",
            ),
            (
                "xl/_rels/workbook.xml.rels",
                "<Relationships><Relationship Id=\"rId1\" Target=\"/xl/worksheets/sheet2.xml\"/>\
                 <Relationship Id=\"rId2\" Target=\"worksheets/sheet1.xml\"/></Relationships>",
            ),
            (
                "xl/sharedStrings.xml",
                "<sst><si><t>Jahr</t></si><si><r><t>Um</t></r><r><t>satz</t></r><rPh><t>no</t></rPh></si></sst>",
            ),
            (
                "xl/styles.xml",
                "<styleSheet><numFmts><numFmt numFmtId=\"164\" formatCode=\"dd\\.mm\\.yyyy\"/>\
                 <numFmt numFmtId=\"165\" formatCode=\"#,##0.00\\ [$\u{20ac}-407]&quot;mdy&quot;\"/></numFmts>\
                 <cellStyleXfs><xf numFmtId=\"14\"/></cellStyleXfs>\
                 <cellXfs><xf numFmtId=\"0\"/><xf numFmtId=\"164\"/><xf numFmtId=\"10\"/><xf numFmtId=\"165\"/><xf numFmtId=\"22\"/></cellXfs></styleSheet>",
            ),
            (
                "xl/worksheets/sheet1.xml",
                "<worksheet><sheetData><row r=\"1\"><c r=\"A1\" t=\"s\"><v>0</v></c><c r=\"C1\" t=\"s\"><v>1</v></c></row>\
                 <row r=\"2\"><c r=\"A2\" s=\"1\"><v>45291</v></c><c r=\"B2\" s=\"2\"><v>0.123</v></c>\
                 <c r=\"C2\" s=\"3\"><f>1+1</f><v>0.30000000000000004</v></c><c r=\"D2\" s=\"4\"><v>45292.75</v></c></row>\
                 <row r=\"3\"><c r=\"A3\" s=\"1\"/></row>\
                 <row r=\"4\"><c r=\"A4\" t=\"inlineStr\"><is><t>in\nline</t></is></c><c r=\"B4\" t=\"b\"><v>1</v></c><c r=\"C4\" t=\"e\"><v>#N/A</v></c></row>\
                 </sheetData></worksheet>",
            ),
            ("xl/worksheets/sheet2.xml", "<worksheet><sheetData><row><c><v>1</v></c><c><v>2</v></c></row></sheetData></worksheet>"),
        ]);
        let office = read(&file).unwrap();
        assert_eq!(office.kind, "Excel workbook");
        assert_eq!(
            office.parts,
            [
                (
                    "Sheet Umsatz & EK".to_owned(),
                    "Jahr |  | Umsatz\n2023-12-31 | 12.3% | 0.3 | 2024-01-01 18:00\nin line | TRUE | #N/A\n".to_owned()
                ),
                ("Sheet B (hidden)".to_owned(), "1 | 2\n".to_owned()),
            ]
        );
    }

    #[test]
    fn dates_of_both_counts() {
        for (number, from_1904, expected) in [
            (1.0, false, "1900-01-01"),
            (59.0, false, "1900-02-28"),
            (61.0, false, "1900-03-01"),
            (0.5, false, "12:00"),
            (45_351.0, false, "2024-02-29"),
            (43_830.0, true, "2024-01-01"),
            (45_291.999_999_9, false, "2024-01-01"),
        ] {
            assert_eq!(date(number, from_1904), expected, "{number}");
        }
    }

    #[test]
    fn slides_are_in_order_and_other_archives_are_none() {
        let slide = |text: &str| format!("<p:sld><a:p><a:r><a:t>{text}</a:t></a:r></a:p></p:sld>");
        let (two, ten) = (slide("two"), slide("ten"));
        let file = archive(&[
            ("ppt/presentation.xml", "<p/>"),
            ("ppt/slides/slide10.xml", &ten),
            ("ppt/slides/slide2.xml", &two),
        ]);
        let parts = read(&file).unwrap().parts;
        assert_eq!(parts[0], ("Slide 1".to_owned(), "two\n".to_owned()));
        assert_eq!(parts[1].1, "ten\n");
        assert!(read(&archive(&[("a.txt", "a")])).is_none());
        // Damaged at any place, it is refused or read in part, never a crash.
        for end in 0..file.len() {
            let _ = read(&file[..end]);
            let mut damaged = file.clone();
            damaged[end] ^= 0xff;
            let _ = read(&damaged);
        }
    }
}

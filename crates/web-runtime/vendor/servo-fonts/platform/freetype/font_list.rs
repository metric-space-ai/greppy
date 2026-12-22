/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The installed fonts, without fontconfig.
//!
//! greppy: Servo asks libfontconfig here. A server often has neither that
//! library nor its configuration nor a single font. This version reads the font
//! directories itself, and brings four fonts for a machine that has none, so
//! that text has the width and lines it has elsewhere.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use fonts_traits::{FontTemplate, FontTemplateDescriptor, LocalFontIdentifier};
use icu_locid::subtags::language;
use log::debug;
use servo_base::text::{UnicodeBlock, UnicodeBlockMethod};
use skrifa::attribute::{Attributes, Style};
use skrifa::raw::FileRef;
use skrifa::string::StringId;
use skrifa::{FontRef, MetadataProvider, Tag};
use style::Atom;
use style::values::computed::font::GenericFontFamily;
use style::values::computed::{FontStretch, FontStyle, FontWeight};
use unicode_script::Script;

use crate::platform::add_noto_fallback_families;
use crate::{
    EmojiPresentationPreference, FallbackFontSelectionOptions, FontIdentifier,
    LowercaseFontFamilyName,
};

/// One style of a family: a face of a file, or a named instance of it.
struct Variation {
    families: Vec<String>,
    path: Atom,
    face_index: u16,
    /// Counted from one, as FreeType does; zero is the font as it is.
    named_instance_index: u16,
    /// 1 to 1000.
    weight: f32,
    /// 1.0 is normal.
    stretch: f32,
    style: Style,
}

static FONTS: LazyLock<Vec<Variation>> = LazyLock::new(|| {
    let mut fonts = Vec::new();
    let mut seen = HashSet::new();
    for directory in font_directories() {
        read_directory(&directory, 0, &mut seen, &mut fonts);
    }
    if fonts.is_empty() {
        debug!("No fonts installed, using the bundled ones");
        read_bundled(&mut fonts);
    }
    fonts
});

/// Where fontconfig looks by default.
fn font_directories() -> Vec<PathBuf> {
    let mut directories: Vec<PathBuf> = Vec::new();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let user_data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| Some(home.as_ref()?.join(".local/share")));
    directories.extend(user_data.map(|path| path.join("fonts")));
    directories.extend(home.map(|path| path.join(".fonts")));
    let system = std::env::var_os("XDG_DATA_DIRS").unwrap_or_default();
    directories.extend(std::env::split_paths(&system).map(|path| path.join("fonts")));
    directories.push("/usr/local/share/fonts".into());
    directories.push("/usr/share/fonts".into());
    directories.retain(|path| path.is_absolute());
    directories
}

fn read_directory(
    directory: &Path,
    depth: usize,
    seen: &mut HashSet<PathBuf>,
    fonts: &mut Vec<Variation>,
) {
    // A link may lead back up, and one directory may be reached twice.
    let Ok(real) = directory.canonicalize() else {
        return;
    };
    if depth > 8 || !seen.insert(real) {
        return;
    }
    let Ok(entries) = directory.read_dir() else {
        return;
    };
    let mut paths: Vec<_> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            read_directory(&path, depth + 1, seen, fonts);
            continue;
        }
        let extension = path.extension().and_then(|extension| extension.to_str());
        let is_font = extension.is_some_and(|extension| {
            ["ttf", "otf", "ttc", "otc"]
                .iter()
                .any(|known| known.eq_ignore_ascii_case(extension))
        });
        if is_font && path.canonicalize().is_ok_and(|real| seen.insert(real)) {
            read_file(&path, fonts);
        }
    }
}

fn read_file(path: &Path, fonts: &mut Vec<Variation>) {
    let Some(name) = path.to_str() else {
        return;
    };
    // SAFETY: as for every font that is drawn, the file must not change while
    // it is mapped. Only the few pages with names and styles are read.
    let Ok(data) =
        std::fs::File::open(path).and_then(|file| unsafe { memmap2::Mmap::map(&file) })
    else {
        return;
    };
    read_faces(&data, name, fonts);
}

fn read_faces(data: &[u8], path: &str, fonts: &mut Vec<Variation>) {
    match FileRef::new(data) {
        Ok(FileRef::Font(font)) => read_face(&font, path, 0, fonts),
        Ok(FileRef::Collection(collection)) => {
            for (index, font) in collection.iter().enumerate() {
                if let Ok(font) = font {
                    read_face(&font, path, index as u16, fonts);
                }
            }
        },
        Err(error) => debug!("Ignoring {path}: {error}"),
    }
}

fn read_face(font: &FontRef<'_>, path: &str, face_index: u16, fonts: &mut Vec<Variation>) {
    let mut families: Vec<String> = Vec::new();
    for id in [StringId::TYPOGRAPHIC_FAMILY_NAME, StringId::FAMILY_NAME] {
        for name in font.localized_strings(id) {
            let name = name.to_string();
            if !name.is_empty() && !families.contains(&name) {
                families.push(name);
            }
        }
    }
    if families.is_empty() {
        return;
    }
    let attributes = Attributes::new(font);
    let mut add = |named_instance_index, weight: f32, stretch: f32, style| {
        fonts.push(Variation {
            families: families.clone(),
            path: Atom::from(path),
            face_index,
            named_instance_index,
            // Old fonts count from 1 to 9.
            weight: if weight < 10. { weight * 100. } else { weight }.clamp(1., 1000.),
            stretch,
            style,
        });
    };
    let axes = font.axes();
    let instances = font.named_instances();
    if axes.is_empty() || instances.is_empty() {
        add(
            0,
            attributes.weight.value(),
            attributes.stretch.ratio(),
            attributes.style,
        );
        return;
    }
    for (index, instance) in instances.iter().enumerate() {
        let coordinate = |tag: &[u8; 4]| {
            axes.iter()
                .zip(instance.user_coords())
                .find(|(axis, _)| axis.tag() == Tag::new(tag))
                .map(|(_, value)| value)
        };
        let slanted = coordinate(b"ital").is_some_and(|value| value > 0.) ||
            coordinate(b"slnt").is_some_and(|value| value != 0.);
        add(
            index as u16 + 1,
            coordinate(b"wght").unwrap_or(attributes.weight.value()),
            coordinate(b"wdth").map_or(attributes.stretch.ratio(), |value| value / 100.),
            if slanted {
                Style::Italic
            } else {
                attributes.style
            },
        );
    }
}

const BUNDLED: [&[u8]; 4] = [
    include_bytes!("fonts/DejaVuSans.ttf"),
    include_bytes!("fonts/DejaVuSans-Bold.ttf"),
    include_bytes!("fonts/DejaVuSerif.ttf"),
    include_bytes!("fonts/DejaVuSansMono.ttf"),
];

/// Fonts are opened by path. These get one without being written to a disk: a
/// file in memory, open as long as the process lives.
fn read_bundled(fonts: &mut Vec<Variation>) {
    use std::io::Write;
    use std::os::fd::{FromRawFd, IntoRawFd};

    for data in BUNDLED {
        // SAFETY: a new descriptor that nobody else owns.
        let mut file = unsafe {
            let descriptor = libc::memfd_create(c"greppy-font".as_ptr(), libc::MFD_CLOEXEC);
            if descriptor < 0 {
                log::error!("No memory file for a font");
                return;
            }
            std::fs::File::from_raw_fd(descriptor)
        };
        if let Err(error) = file.write_all(data) {
            log::error!("Could not keep a bundled font: {error}");
            continue;
        }
        let path = format!("/proc/self/fd/{}", file.into_raw_fd());
        read_faces(data, &path, fonts);
    }
}

pub(crate) fn for_each_available_family<F>(mut callback: F)
where
    F: FnMut(String),
{
    let mut told = HashSet::new();
    for family in FONTS.iter().flat_map(|font| &font.families) {
        if told.insert(family) {
            callback(family.clone());
        }
    }
}

pub(crate) fn for_each_variation<F>(family_name: &str, mut callback: F)
where
    F: FnMut(FontTemplate),
{
    let wanted = family_name.to_lowercase();
    for font in FONTS.iter() {
        if !font
            .families
            .iter()
            .any(|family| family.to_lowercase() == wanted)
        {
            continue;
        }
        let style = match font.style {
            Style::Normal => FontStyle::NORMAL,
            Style::Italic => FontStyle::ITALIC,
            Style::Oblique(_) => FontStyle::OBLIQUE,
        };
        callback(FontTemplate::new(
            FontIdentifier::Local(LocalFontIdentifier {
                path: font.path.clone(),
                face_index: font.face_index,
                named_instance_index: font.named_instance_index,
            }),
            FontTemplateDescriptor::new(
                FontWeight::from_float(font.weight),
                FontStretch::from_percentage(font.stretch),
                style,
            ),
            None,
        ))
    }
}

// Based on gfxPlatformGtk::GetCommonFallbackFonts() in Gecko
pub fn fallback_font_families(options: FallbackFontSelectionOptions) -> Vec<&'static str> {
    let mut families = Vec::new();
    if options.presentation_preference == EmojiPresentationPreference::Emoji {
        families.push("Noto Color Emoji");
    }

    add_noto_fallback_families(options.clone(), &mut families);

    if let Some(block) = options.character.block() {
        match block {
            // In Japanese typography, it is not common to use different fonts
            // for Kanji(Han), Hiragana, and Katakana within the same document.
            // We uniformly fallback to Japanese fonts when the document language is Japanese.
            _ if options.language == language!("ja") => {
                families.push("TakaoPGothic");
            },
            _ if matches!(
                Script::from(options.character),
                Script::Bopomofo | Script::Han
            ) && options.language != language!("ja") =>
            {
                families.push("WenQuanYi Micro Hei");
            },
            UnicodeBlock::HalfwidthandFullwidthForms |
            UnicodeBlock::EnclosedIdeographicSupplement => families.push("WenQuanYi Micro Hei"),
            UnicodeBlock::Hiragana |
            UnicodeBlock::Katakana |
            UnicodeBlock::KatakanaPhoneticExtensions => {
                families.push("TakaoPGothic");
            },
            _ => {},
        }
    }

    families.push("DejaVu Serif");
    families.push("FreeSerif");
    families.push("DejaVu Sans");
    families.push("DejaVu Sans Mono");
    families.push("FreeSans");
    families.push("Symbola");
    families.push("Droid Sans Fallback");

    families
}

/// The order of fontconfig's own configuration.
pub(crate) fn default_system_generic_font_family(
    generic: GenericFontFamily,
) -> LowercaseFontFamilyName {
    let preferred: &[&str] = match generic {
        GenericFontFamily::None | GenericFontFamily::Serif => &[
            "DejaVu Serif",
            "Noto Serif",
            "Liberation Serif",
            "Times New Roman",
            "FreeSerif",
        ],
        GenericFontFamily::SansSerif | GenericFontFamily::SystemUi => &[
            "DejaVu Sans",
            "Noto Sans",
            "Verdana",
            "Liberation Sans",
            "Arial",
            "FreeSans",
        ],
        GenericFontFamily::Monospace => &[
            "DejaVu Sans Mono",
            "Noto Sans Mono",
            "Liberation Mono",
            "Courier New",
            "FreeMono",
        ],
        GenericFontFamily::Cursive => &["ITC Zapf Chancery Std", "Comic Sans MS", "DejaVu Sans"],
        GenericFontFamily::Fantasy => &["Impact", "DejaVu Sans"],
    };
    let installed = |name: &str| {
        FONTS
            .iter()
            .flat_map(|font| &font.families)
            .any(|family| family.eq_ignore_ascii_case(name))
    };
    let found = preferred.iter().find(|name| installed(name)).copied();
    // Any font is better than none.
    found
        .or_else(|| Some(FONTS.first()?.families.first()?.as_str()))
        .unwrap_or(preferred[0])
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_machine_without_fonts_gets_the_bundled_ones() {
        let mut fonts = Vec::new();
        read_bundled(&mut fonts);
        let told: Vec<_> = fonts
            .iter()
            .map(|font| (font.families[0].as_str(), font.weight as u32))
            .collect();
        assert_eq!(
            told,
            [
                ("DejaVu Sans", 400),
                ("DejaVu Sans", 700),
                ("DejaVu Serif", 400),
                ("DejaVu Sans Mono", 400)
            ]
        );
        // Readable by path, like an installed font.
        let data = std::fs::read(fonts[1].path.to_string()).unwrap();
        assert_eq!(data, BUNDLED[1]);
    }

    #[test]
    fn a_directory_is_read_once_and_only_for_fonts() {
        let root = std::env::temp_dir().join(format!("greppy-fonts-{}", std::process::id()));
        std::fs::create_dir_all(root.join("deep")).unwrap();
        std::fs::write(root.join("deep/A.TTF"), BUNDLED[0]).unwrap();
        std::fs::write(root.join("broken.ttf"), b"no font").unwrap();
        std::fs::write(root.join("notes.txt"), b"text").unwrap();
        std::os::unix::fs::symlink(&root, root.join("deep/loop")).unwrap();
        let (mut fonts, mut seen) = (Vec::new(), HashSet::new());
        read_directory(&root, 0, &mut seen, &mut fonts);
        read_directory(&root, 0, &mut seen, &mut fonts);
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(fonts.len(), 1);
        assert_eq!(fonts[0].families, ["DejaVu Sans"]);
        assert_eq!((fonts[0].stretch, fonts[0].style), (1.0, Style::Normal));
    }
}

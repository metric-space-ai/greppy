/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The `@font-face` rules of a page whose fonts nobody has needed so far. A family
//! is often declared in dozens of files, one for every script and weight, of which
//! a page shows text from two or three: only those are fetched.
//! <https://drafts.csswg.org/css-fonts-4/#font-face-loading>

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use fonts_traits::{
    FontDescriptor, FontFaceRuleWithOrigin, FontIdentifier, FontTemplate, FontTemplateDescriptor,
    FontTemplateRef, FontTemplateRefMethods, WebFontSetDifference,
};
use malloc_size_of_derive::MallocSizeOf;
use parking_lot::{Mutex, RwLock};
use servo_arc::Arc as ServoArc;
use style::shared_lock::StylesheetGuards;
use style::stylesheets::LockedFontFaceRule;
use uuid::Uuid;

use crate::LowercaseFontFamilyName;

const UNUSED: u8 = 0;
/// Text needs the font, the next layout starts to load it.
const WANTED: u8 = 1;
const LOADING: u8 = 2;
/// Loaded, or none of its sources could be.
const SETTLED: u8 = 3;

#[derive(MallocSizeOf)]
pub(crate) struct DeclaredFontFace {
    rule: FontFaceRuleWithOrigin,
    /// Stands for the font while there is none, to match it by its descriptors.
    template: FontTemplateRef,
    state: AtomicU8,
}

impl DeclaredFontFace {
    fn want(&self) -> bool {
        self.state
            .compare_exchange(UNUSED, WANTED, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }
}

pub(crate) type DeclaredFontFaces = Vec<Arc<DeclaredFontFace>>;

#[derive(Default, MallocSizeOf)]
pub(crate) struct DeclaredFonts {
    #[ignore_malloc_size_of = "Arc"]
    families: RwLock<HashMap<LowercaseFontFamilyName, DeclaredFontFaces>>,
    /// The families that text was laid out with, whether they were declared or not.
    used_families: Mutex<HashSet<LowercaseFontFamilyName>>,
    some_are_wanted: AtomicBool,
    declared_after_use: AtomicBool,
    started_loading: AtomicBool,
}

impl DeclaredFonts {
    pub(crate) fn update(&self, difference: &WebFontSetDifference, guards: &StylesheetGuards<'_>) {
        let mut families = self.families.write();
        for removed in &difference.removed_font_faces {
            for faces in families.values_mut() {
                faces.retain(|face| !FontFaceRuleWithOrigin::ptr_eq(&face.rule, removed));
            }
        }
        for added in &difference.added_font_faces {
            let rule = added.read_with(guards);
            let Some(family) = rule.descriptors.font_family.as_ref() else {
                continue;
            };
            let mut descriptor = FontTemplateDescriptor::default();
            descriptor.override_values_with_css_font_template_descriptors(&rule.into());
            let identifier = FontIdentifier::ArrayBuffer(Uuid::nil());
            let family: LowercaseFontFamilyName = family.name.clone().into();
            if self.used_families.lock().contains(&family) {
                self.declared_after_use.store(true, Ordering::SeqCst);
            }
            families
                .entry(family)
                .or_default()
                .push(Arc::new(DeclaredFontFace {
                    rule: added.clone(),
                    template: FontTemplateRef::new(FontTemplate::new(identifier, descriptor, None)),
                    state: AtomicU8::new(UNUSED),
                }));
        }
    }

    /// The faces of a family that come closest to what a style asks for. More than
    /// one if they share the characters among them.
    pub(crate) fn matching(
        &self,
        family: LowercaseFontFamilyName,
        descriptor: &FontDescriptor,
    ) -> DeclaredFontFaces {
        let mut closest = Vec::new();
        let mut least = f32::MAX;
        for face in self.families.read().get(&family).into_iter().flatten() {
            let distance = face.template.descriptor_distance(descriptor);
            if distance < least {
                least = distance;
                closest.clear();
            }
            if distance == least {
                closest.push(face.clone());
            }
        }
        self.used_families.lock().insert(family);
        closest
    }

    /// Ask for the face among these which has this character. Whether it will be
    /// there later, so that no other family needs to be asked.
    pub(crate) fn want(&self, faces: &DeclaredFontFaces, character: char) -> bool {
        let mut comes_later = false;
        for face in faces {
            let state = face.state.load(Ordering::Relaxed);
            if state == SETTLED || !face.template.char_in_unicode_range(character) {
                continue;
            }
            comes_later = true;
            if state == UNUSED && face.want() {
                self.some_are_wanted.store(true, Ordering::SeqCst);
            }
        }
        comes_later
    }

    /// The faces of all families which are named in the value of a `font` property,
    /// with characters of a text.
    fn named(&self, font: &str, text: &str) -> DeclaredFontFaces {
        let font = font.to_lowercase();
        let has_some = |face: &&Arc<DeclaredFontFace>| {
            text.chars()
                .any(|character| face.template.char_in_unicode_range(character))
        };
        let families = self.families.read();
        let named = families
            .iter()
            .filter(|(family, _)| font.contains(&***family));
        named
            .flat_map(|(_, faces)| faces.iter().filter(has_some).cloned())
            .collect()
    }

    /// For `document.fonts.load()`. Whether there are any not asked for before.
    pub(crate) fn want_all_named(&self, font: &str, text: &str) -> bool {
        let found = self
            .named(font, text)
            .iter()
            .fold(false, |found, face| face.want() || found);
        if found {
            self.some_are_wanted.store(true, Ordering::SeqCst);
        }
        found
    }

    /// For `document.fonts.check()`.
    pub(crate) fn all_named_are_settled(&self, font: &str, text: &str) -> bool {
        self.named(font, text)
            .iter()
            .all(|face| face.state.load(Ordering::Relaxed) == SETTLED)
    }

    pub(crate) fn some_are_wanted(&self) -> bool {
        self.some_are_wanted.load(Ordering::Relaxed)
    }

    /// The rules whose fonts are to be loaded now.
    pub(crate) fn take_wanted(&self) -> Vec<FontFaceRuleWithOrigin> {
        if !self.some_are_wanted.swap(false, Ordering::SeqCst) {
            return Vec::new();
        }
        let families = self.families.read();
        let wanted: Vec<_> = families
            .values()
            .flatten()
            .filter(|face| {
                face.state
                    .compare_exchange(WANTED, LOADING, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
            })
            .map(|face| face.rule.clone())
            .collect();
        if !wanted.is_empty() {
            self.started_loading.store(true, Ordering::SeqCst);
        }
        wanted
    }

    pub(crate) fn settle(&self, rule: &ServoArc<LockedFontFaceRule>) {
        for face in self.families.read().values().flatten() {
            if ServoArc::ptr_eq(&face.rule.rule, rule) {
                face.state.store(SETTLED, Ordering::SeqCst);
            }
        }
    }

    pub(crate) fn take_declared_after_use(&self) -> bool {
        self.declared_after_use.swap(false, Ordering::SeqCst)
    }

    pub(crate) fn take_started_loading(&self) -> bool {
        self.started_loading.swap(false, Ordering::SeqCst)
    }
}

/// What a font group remembers of [`DeclaredFonts::matching`]; empty once there is
/// nothing left to ask for.
pub(crate) fn unsettled(faces: DeclaredFontFaces) -> DeclaredFontFaces {
    let settled = |face: &Arc<DeclaredFontFace>| face.state.load(Ordering::Relaxed) == SETTLED;
    if faces.iter().all(settled) {
        return Vec::new();
    }
    faces
}

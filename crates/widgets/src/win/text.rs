//! Typefaces and text for the renderer: the system's fonts, the app's own and a widget's.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use windows::Win32::Graphics::Direct2D::Common::ID2D1SimplifiedGeometrySink;
use windows::Win32::Graphics::Direct2D::{
    ID2D1Factory, ID2D1Geometry, ID2D1PathGeometry, ID2D1TransformedGeometry,
};
use windows::Win32::Graphics::DirectWrite::*;
use windows::core::{BOOL, IUnknown, Interface, PCWSTR, Ref, Result, implement, w};
use windows_numerics::Matrix3x2;

use crate::fonts;
use crate::format::{Align, VerticalAlign, Weight};

/// Used when no family is named, and for scripts a chosen family cannot write.
const PLAIN_FAMILY: &str = "Segoe UI";

/// How a text is set.
pub struct Style<'a> {
    pub font: &'a str,
    pub size: f32,
    pub weight: Weight,
    pub italic: bool,
    pub align: Align,
    pub valign: VerticalAlign,
    pub wrap: bool,
    pub fit: bool,
    pub line_height: Option<f32>,
    pub spacing: f32,
}

impl Default for Style<'_> {
    fn default() -> Self {
        Self {
            font: "",
            size: 16.0,
            weight: Weight::Regular,
            italic: false,
            align: Align::Center,
            valign: VerticalAlign::Middle,
            wrap: false,
            fit: false,
            line_height: None,
            spacing: 0.0,
        }
    }
}

/// A typeface as DirectWrite has to be asked for it.
struct Face {
    /// The name it goes by there: `Barlow Condensed` is the condensed cut of `Barlow`.
    name: String,
    font: Option<IDWriteFont>,
    collection: Option<IDWriteFontCollection>,
    stretch: DWRITE_FONT_STRETCH,
}

pub struct Typesetter {
    write: IDWriteFactory5,
    loader: IDWriteInMemoryFontFileLoader,
    /// The app's families, made when first used.
    ours: RefCell<HashMap<&'static str, Option<IDWriteFontCollection>>>,
    /// The fonts of the widget being drawn, and those of others drawn before.
    theirs: RefCell<HashMap<PathBuf, Option<IDWriteFontCollection>>>,
    folder: RefCell<Option<PathBuf>>,
}

impl Drop for Typesetter {
    fn drop(&mut self) {
        self.ours.borrow_mut().clear();
        // SAFETY: registered in `new`, and nothing made from it is left.
        unsafe {
            let _ = self.write.UnregisterFontFileLoader(&self.loader);
        }
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

fn weight_of(weight: Weight) -> DWRITE_FONT_WEIGHT {
    match weight {
        Weight::Thin => DWRITE_FONT_WEIGHT_THIN,
        Weight::Light => DWRITE_FONT_WEIGHT_LIGHT,
        Weight::Regular => DWRITE_FONT_WEIGHT_REGULAR,
        Weight::Medium => DWRITE_FONT_WEIGHT_MEDIUM,
        Weight::Semibold => DWRITE_FONT_WEIGHT_SEMI_BOLD,
        Weight::Bold => DWRITE_FONT_WEIGHT_BOLD,
        Weight::Black => DWRITE_FONT_WEIGHT_BLACK,
    }
}

/// The name of a family, in English when it has one.
fn first_name(family: &IDWriteFontFamily) -> Option<String> {
    // SAFETY: reads a string within the length it is said to have.
    unsafe {
        let strings = family.GetFamilyNames().ok()?;
        let (mut at, mut exists) = (0, BOOL::default());
        strings
            .FindLocaleName(w!("en-us"), &mut at, &mut exists)
            .ok()?;
        let at = if exists.as_bool() { at } else { 0 };
        let mut name = vec![0u16; strings.GetStringLength(at).ok()? as usize + 1];
        strings.GetString(at, &mut name).ok()?;
        Some(String::from_utf16_lossy(&name[..name.len() - 1]))
    }
}

impl Typesetter {
    /// # Errors
    /// When DirectWrite cannot be started.
    pub fn new() -> Result<Self> {
        // SAFETY: plain factory creation; the loader is unregistered in `drop`.
        unsafe {
            let write: IDWriteFactory5 = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let loader = write.CreateInMemoryFontFileLoader()?;
            write.RegisterFontFileLoader(&loader)?;
            Ok(Self {
                write,
                loader,
                ours: RefCell::default(),
                theirs: RefCell::default(),
                folder: RefCell::default(),
            })
        }
    }

    fn collect(
        &self,
        files: impl Iterator<Item = Result<IDWriteFontFile>>,
    ) -> Result<IDWriteFontCollection> {
        // SAFETY: builds a set of font files that are references this factory made.
        unsafe {
            let builder: IDWriteFontSetBuilder1 = self.write.CreateFontSetBuilder()?;
            for file in files {
                builder.AddFontFile(&file?)?;
            }
            self.write
                .CreateFontCollectionFromFontSet(&builder.CreateFontSet()?)?
                .cast()
        }
    }

    /// Makes the fonts of a widget's folder known until the next call.
    pub fn use_folder(&self, folder: Option<&Path>, files: &[String]) {
        let folder = folder.filter(|_| !files.is_empty());
        *self.folder.borrow_mut() = folder.map(Path::to_path_buf);
        let Some(folder) = folder else { return };
        self.theirs
            .borrow_mut()
            .entry(folder.to_path_buf())
            .or_insert_with(|| {
                let paths = files
                    .iter()
                    .take(8)
                    .filter_map(|name| crate::library::inside(folder, name))
                    .filter(|path| path.is_file());
                self.collect(paths.map(|path| {
                    let path = wide(&path.to_string_lossy());
                    // SAFETY: a nul-terminated path that lives over the call.
                    unsafe {
                        self.write
                            .CreateFontFileReference(PCWSTR(path.as_ptr()), None)
                    }
                }))
                .inspect_err(|err| tracing::warn!("fonts of {}: {err}", folder.display()))
                .ok()
            });
    }

    /// Forgets the fonts read from folders, whose files may have changed.
    pub fn forget_folders(&self) {
        self.theirs.borrow_mut().clear();
    }

    fn ours(&self, family: &str) -> Option<IDWriteFontCollection> {
        let (name, files) = fonts::FAMILIES
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(family))?;
        self.ours
            .borrow_mut()
            .entry(name)
            .or_insert_with(|| {
                self.collect(files.iter().map(|bytes| {
                    // SAFETY: the bytes are part of the program and never move; without an owner
                    // object DirectWrite copies them.
                    unsafe {
                        self.loader.CreateInMemoryFontFileReference(
                            &self.write,
                            bytes.as_ptr().cast(),
                            bytes.len() as u32,
                            None,
                        )
                    }
                }))
                .inspect_err(|err| tracing::warn!("font {name}: {err}"))
                .ok()
            })
            .clone()
    }

    /// The font of `family` nearest to the weight and slant.
    /// Whether a family of that name is there.
    #[must_use]
    pub fn has_family(&self, family: &str) -> bool {
        self.find(family, DWRITE_FONT_WEIGHT_REGULAR, DWRITE_FONT_STYLE_NORMAL)
            .is_some_and(|face| face.name.eq_ignore_ascii_case(family))
    }

    fn find(
        &self,
        family: &str,
        weight: DWRITE_FONT_WEIGHT,
        style: DWRITE_FONT_STYLE,
    ) -> Option<Face> {
        let name = wide(family);
        let within = |collection: &IDWriteFontCollection, only: bool| {
            let (mut index, mut exists) = (0, BOOL::default());
            // SAFETY: a nul-terminated name and out parameters; the index is used when found.
            unsafe {
                collection
                    .FindFamilyName(PCWSTR(name.as_ptr()), &mut index, &mut exists)
                    .ok()?;
                if !exists.as_bool() {
                    // One of ours, filed under another name.
                    if !only {
                        return None;
                    }
                    index = 0;
                }
                let family = collection.GetFontFamily(index).ok()?;
                let font = family
                    .GetFirstMatchingFont(weight, DWRITE_FONT_STRETCH_NORMAL, style)
                    .ok()?;
                Some(Face {
                    name: first_name(&family)?,
                    stretch: font.GetStretch(),
                    font: Some(font),
                    collection: Some(collection.clone()),
                })
            }
        };
        let theirs = self
            .folder
            .borrow()
            .as_ref()
            .and_then(|folder| self.theirs.borrow().get(folder).cloned().flatten());
        let found = theirs
            .and_then(|own| within(&own, false))
            .or_else(|| self.ours(family).and_then(|own| within(&own, true)));
        if found.is_some() {
            return found;
        }
        let mut system = None;
        // SAFETY: an out parameter of the right type.
        unsafe {
            IDWriteFactory::GetSystemFontCollection(&self.write, &mut system, false).ok()?;
        }
        within(&system?, false)
    }

    /// Lays `text` out in a box of `width` by `height`.
    ///
    /// # Errors
    /// When DirectWrite refuses it.
    pub fn layout(
        &self,
        text: &str,
        style: &Style,
        width: f32,
        height: f32,
    ) -> Result<IDWriteTextLayout> {
        let weight = weight_of(style.weight);
        let slant = if style.italic {
            DWRITE_FONT_STYLE_ITALIC
        } else {
            DWRITE_FONT_STYLE_NORMAL
        };
        let asked = style.font.trim();
        // A word half in one typeface and half in another looks broken, so a family that lacks
        // one of its letters gives way for the whole text.
        let chosen = Some(asked).filter(|f| !f.is_empty()).and_then(|family| {
            let face = self.find(family, weight, slant)?;
            let font = face.font.as_ref()?;
            let writes = text.chars().filter(|c| c.is_alphanumeric()).all(|c| {
                // SAFETY: a plain question to the font.
                unsafe { font.HasCharacter(u32::from(c)) }.is_ok_and(|has| has.as_bool())
            });
            writes.then_some(face)
        });
        let face = chosen.unwrap_or_else(|| Face {
            name: PLAIN_FAMILY.to_string(),
            font: None,
            collection: None,
            stretch: DWRITE_FONT_STRETCH_NORMAL,
        });
        let mut size = style.size.clamp(1.0, 1000.0);
        let mut layout = self.set(text, &face, size, weight, slant, style, width, height)?;
        if style.fit && width > 0.0 {
            let mut metrics = DWRITE_TEXT_METRICS::default();
            // SAFETY: an out parameter of the right type.
            unsafe { layout.GetMetrics(&mut metrics)? };
            // Measured without a limit, as a trimmed text always seems to fit.
            let free = self.set(text, &face, size, weight, slant, style, 1e5, height)?;
            // SAFETY: as above.
            unsafe { free.GetMetrics(&mut metrics)? };
            if metrics.width > width {
                size = (size * width / metrics.width * 0.995).max(1.0);
                layout = self.set(text, &face, size, weight, slant, style, width, height)?;
            }
        }
        Ok(layout)
    }

    #[allow(clippy::too_many_arguments)]
    fn set(
        &self,
        text: &str,
        face: &Face,
        size: f32,
        weight: DWRITE_FONT_WEIGHT,
        slant: DWRITE_FONT_STYLE,
        style: &Style,
        width: f32,
        height: f32,
    ) -> Result<IDWriteTextLayout> {
        let name = wide(&face.name);
        let content: Vec<u16> = text.encode_utf16().collect();
        // SAFETY: the strings are nul-terminated or passed with their length, and live over the
        // calls.
        unsafe {
            let format = self.write.CreateTextFormat(
                PCWSTR(name.as_ptr()),
                face.collection.as_ref(),
                weight,
                slant,
                face.stretch,
                size,
                w!(""),
            )?;
            format.SetTextAlignment(match style.align {
                Align::Left => DWRITE_TEXT_ALIGNMENT_LEADING,
                Align::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
                Align::Right => DWRITE_TEXT_ALIGNMENT_TRAILING,
            })?;
            format.SetParagraphAlignment(match style.valign {
                VerticalAlign::Top => DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
                VerticalAlign::Middle => DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                VerticalAlign::Bottom => DWRITE_PARAGRAPH_ALIGNMENT_FAR,
            })?;
            if let Some(share) = style.line_height {
                let line = size * share.clamp(0.3, 5.0);
                format.SetLineSpacing(DWRITE_LINE_SPACING_METHOD_UNIFORM, line, line * 0.8)?;
            }
            if style.fit {
                // It has been made to fit; a hair too wide must not cost it its letters.
                format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            } else if !style.wrap {
                format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
                let trimming = DWRITE_TRIMMING {
                    granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                    ..Default::default()
                };
                let sign = self.write.CreateEllipsisTrimmingSign(&format)?;
                format.SetTrimming(&trimming, &sign)?;
            }
            let layout =
                self.write
                    .CreateTextLayout(&content, &format, width.max(0.0), height.max(0.0))?;
            if style.spacing != 0.0 {
                // Between the letters only: after the last one it would push centred and
                // right-aligned text off its place.
                let last = text.chars().next_back().map_or(0, char::len_utf16);
                layout.cast::<IDWriteTextLayout1>()?.SetCharacterSpacing(
                    0.0,
                    style.spacing * size / style.size.max(1.0),
                    0.0,
                    DWRITE_TEXT_RANGE {
                        startPosition: 0,
                        length: (content.len() - last) as u32,
                    },
                )?;
            }
            Ok(layout)
        }
    }

    /// The edges of a layout's letters, placed as they would be drawn at `x`, `y`.
    ///
    /// # Errors
    /// When Direct2D cannot make them.
    pub fn edges(
        &self,
        factory: &ID2D1Factory,
        layout: &IDWriteTextLayout,
        x: f32,
        y: f32,
    ) -> Result<Vec<ID2D1Geometry>> {
        LETTERS.with_borrow_mut(|(known, found)| {
            *known = Some(factory.clone());
            found.clear();
        });
        let taker: IDWriteTextRenderer = Edges.into();
        // SAFETY: the renderer only collects geometry and does not outlive the call.
        let drawn = unsafe { layout.Draw(None, &taker, x, y) };
        let found = LETTERS.with_borrow_mut(|(known, found)| {
            *known = None;
            std::mem::take(found)
        });
        drawn.map(|()| found)
    }
}

thread_local! {
    /// Where `Edges` puts the letters, and the factory it makes them with: COM classes of this
    /// kind have to be free of single-threaded parts.
    static LETTERS: RefCell<(Option<ID2D1Factory>, Vec<ID2D1Geometry>)> =
        const { RefCell::new((None, Vec::new())) };
}

/// Collects letters as shapes instead of drawing them.
#[implement(IDWriteTextRenderer)]
struct Edges;

impl IDWritePixelSnapping_Impl for Edges_Impl {
    fn IsPixelSnappingDisabled(&self, _: *const core::ffi::c_void) -> Result<BOOL> {
        Ok(true.into())
    }

    fn GetCurrentTransform(
        &self,
        _: *const core::ffi::c_void,
        transform: *mut DWRITE_MATRIX,
    ) -> Result<()> {
        // SAFETY: DirectWrite passes a place for the answer.
        unsafe {
            *transform = DWRITE_MATRIX {
                m11: 1.0,
                m22: 1.0,
                ..Default::default()
            };
        }
        Ok(())
    }

    fn GetPixelsPerDip(&self, _: *const core::ffi::c_void) -> Result<f32> {
        Ok(1.0)
    }
}

impl IDWriteTextRenderer_Impl for Edges_Impl {
    fn DrawGlyphRun(
        &self,
        _: *const core::ffi::c_void,
        x: f32,
        y: f32,
        _: DWRITE_MEASURING_MODE,
        run: *const DWRITE_GLYPH_RUN,
        _: *const DWRITE_GLYPH_RUN_DESCRIPTION,
        _: Ref<IUnknown>,
    ) -> Result<()> {
        // SAFETY: the run is valid during the call; each sink is closed before its geometry is
        // read.
        unsafe {
            let run = &*run;
            let Some(factory) = LETTERS.with_borrow(|(factory, _)| factory.clone()) else {
                return Ok(());
            };
            let Some(face) = run.fontFace.as_ref() else {
                return Ok(());
            };
            let letters: ID2D1PathGeometry = factory.CreatePathGeometry()?;
            let sink = letters.Open()?;
            face.GetGlyphRunOutline(
                run.fontEmSize,
                run.glyphIndices,
                (!run.glyphAdvances.is_null()).then_some(run.glyphAdvances),
                (!run.glyphOffsets.is_null()).then_some(run.glyphOffsets),
                run.glyphCount,
                run.isSideways.as_bool(),
                run.bidiLevel % 2 == 1,
                &sink.cast::<ID2D1SimplifiedGeometrySink>()?,
            )?;
            sink.Close()?;
            // Letters of variable fonts are made of parts that overlap; joined, their inner
            // edges are gone.
            let joined: ID2D1PathGeometry = factory.CreatePathGeometry()?;
            let sink = joined.Open()?;
            letters.Outline(None, 0.05, &sink.cast::<ID2D1SimplifiedGeometrySink>()?)?;
            sink.Close()?;
            let placed: ID2D1TransformedGeometry =
                factory.CreateTransformedGeometry(&joined, &Matrix3x2::translation(x, y))?;
            let placed = placed.cast()?;
            LETTERS.with_borrow_mut(|(_, found)| found.push(placed));
        }
        Ok(())
    }

    fn DrawUnderline(
        &self,
        _: *const core::ffi::c_void,
        _: f32,
        _: f32,
        _: *const DWRITE_UNDERLINE,
        _: Ref<IUnknown>,
    ) -> Result<()> {
        Ok(())
    }

    fn DrawStrikethrough(
        &self,
        _: *const core::ffi::c_void,
        _: f32,
        _: f32,
        _: *const DWRITE_STRIKETHROUGH,
        _: Ref<IUnknown>,
    ) -> Result<()> {
        Ok(())
    }

    fn DrawInlineObject(
        &self,
        _: *const core::ffi::c_void,
        _: f32,
        _: f32,
        _: Ref<IDWriteInlineObject>,
        _: BOOL,
        _: BOOL,
        _: Ref<IUnknown>,
    ) -> Result<()> {
        Ok(())
    }
}

/// Names of the families installed on the system, sorted.
#[must_use]
pub fn installed_families() -> Vec<String> {
    let read = || -> Result<Vec<String>> {
        let mut names = Vec::new();
        // SAFETY: reads the names of the system's families within their counts and lengths.
        unsafe {
            let write: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let mut system = None;
            write.GetSystemFontCollection(&mut system, false)?;
            let Some(system) = system else {
                return Ok(names);
            };
            for index in 0..system.GetFontFamilyCount() {
                names.extend(first_name(&system.GetFontFamily(index)?));
            }
        }
        Ok(names)
    };
    let mut names = read().unwrap_or_default();
    names.sort_by_key(|name| name.to_lowercase());
    names.dedup();
    names
}

/// Latin letters without their marks: `ÇARŞAMBA` becomes `CARSAMBA`.
#[must_use]
pub fn without_marks(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            'Ç' | 'Ć' | 'Č' => 'C',
            'ç' | 'ć' | 'č' => 'c',
            'Ğ' => 'G',
            'ğ' => 'g',
            'İ' | 'Í' | 'Ì' | 'Î' | 'Ï' => 'I',
            'ı' | 'í' | 'ì' | 'î' | 'ï' => 'i',
            'Ö' | 'Ó' | 'Ò' | 'Ô' | 'Õ' | 'Ø' => 'O',
            'ö' | 'ó' | 'ò' | 'ô' | 'õ' | 'ø' => 'o',
            'Ş' | 'Š' | 'Ś' => 'S',
            'ş' | 'š' | 'ś' => 's',
            'Ü' | 'Ú' | 'Ù' | 'Û' => 'U',
            'ü' | 'ú' | 'ù' | 'û' => 'u',
            'Á' | 'À' | 'Â' | 'Ä' | 'Ã' | 'Å' => 'A',
            'á' | 'à' | 'â' | 'ä' | 'ã' | 'å' => 'a',
            'É' | 'È' | 'Ê' | 'Ë' | 'Ě' => 'E',
            'é' | 'è' | 'ê' | 'ë' | 'ě' => 'e',
            'Ñ' | 'Ń' | 'Ň' => 'N',
            'ñ' | 'ń' | 'ň' => 'n',
            'Ž' | 'Ź' | 'Ż' => 'Z',
            'ž' | 'ź' | 'ż' => 'z',
            other => other,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn our_families_are_found_with_their_weights() {
        let set = Typesetter::new().unwrap();
        for (family, _) in fonts::FAMILIES {
            let found = set.find(family, DWRITE_FONT_WEIGHT_REGULAR, DWRITE_FONT_STYLE_NORMAL);
            assert!(
                found.is_some_and(|face| face.collection.is_some()),
                "{family}"
            );
        }
        for family in ["Big Shoulders Display", "Jost", "Bodoni Moda"] {
            let face = set
                .find(family, DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_STYLE_NORMAL)
                .unwrap();
            // SAFETY: a plain question to the font.
            let weight = unsafe { face.font.unwrap().GetWeight() };
            assert_eq!(weight, DWRITE_FONT_WEIGHT_BOLD, "{family}");
        }
        assert!(installed_families().iter().any(|f| f == "Segoe UI"));
        assert_eq!(without_marks("ÇARŞAMBA İğne"), "CARSAMBA Igne");
    }

    #[test]
    fn a_text_is_shrunk_to_its_box() {
        let set = Typesetter::new().unwrap();
        let width = |fit| {
            let style = Style {
                size: 60.0,
                fit,
                font: "Jost",
                ..Style::default()
            };
            let layout = set
                .layout("a rather long title", &style, 100.0, 80.0)
                .unwrap();
            let mut metrics = DWRITE_TEXT_METRICS::default();
            // SAFETY: an out parameter of the right type.
            unsafe { layout.GetMetrics(&mut metrics).unwrap() };
            (metrics.width, metrics.height)
        };
        let (fitted, height) = width(true);
        assert!(fitted <= 100.0 && fitted > 90.0, "{fitted}");
        assert!(height < width(false).1 / 2.0);
    }
}

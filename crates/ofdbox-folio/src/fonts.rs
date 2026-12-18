//! System font resolution: maps "font family name + bold/italic" to a local font file.
//!
//! Line breaking, page count and glyphs during layout all depend on the font that is
//! actually resolved, so this mapping must have exactly one implementation and produce
//! explainable results: resolved family names and the actual files are both recorded in
//! `SystemFonts::used_fonts` for `--report` output.
//!
//! Only the minimal "family name → file" mapping is done; font internals are not parsed.
//! When nothing matches, resolution falls back through generic fonts that carry CJK
//! glyphs, so Chinese text never ends up entirely on a Latin-only font.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ofdbox_folio_ir::{FontError, FontProvider, FontRequest};

/// One successful resolution: family name and actual font file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedFont {
    /// Requested font family name (may be empty).
    pub family: String,
    /// Font file that was actually hit.
    pub path: PathBuf,
}

/// A face of a font found while indexing the font directories.
#[derive(Clone, Debug)]
struct FaceEntry {
    /// Font file holding the face.
    path: PathBuf,
    /// Face reports a bold style.
    bold: bool,
    /// Face reports an italic or oblique style.
    italic: bool,
}

/// Lower-cased family names of the faces that can be loaded.
///
/// Only face 0 of a collection is recorded, because the font provider returns
/// file bytes without a face index.
type FontIndex = HashMap<String, Vec<FaceEntry>>;

/// A [`FontProvider`] that picks fonts by family name from the local font directories.
#[derive(Debug, Default)]
pub struct SystemFonts {
    dirs: Vec<PathBuf>,
    /// `family|bold|italic` → file; `None` means resolution failed (cached as well, to
    /// avoid rescanning the directories over and over).
    resolved: Mutex<HashMap<String, Option<PathBuf>>>,
    /// File → bytes.
    bytes: Mutex<HashMap<PathBuf, Option<Arc<[u8]>>>>,
    /// Family name → actual file, for reporting.
    used: Mutex<HashMap<String, PathBuf>>,
    /// Family names read from the font files, built on first indexed lookup.
    index: Mutex<Option<FontIndex>>,
}

impl SystemFonts {
    /// Uses the default font directories of the current platform.
    pub fn new() -> Self {
        Self {
            dirs: default_font_dirs(),
            resolved: Mutex::new(HashMap::new()),
            bytes: Mutex::new(HashMap::new()),
            used: Mutex::new(HashMap::new()),
            index: Mutex::new(None),
        }
    }

    /// Font directories to use (searched in order; for tests or custom font bundles).
    pub fn with_dirs(dirs: Vec<PathBuf>) -> Self {
        Self {
            dirs,
            ..Self::new()
        }
    }

    /// Fonts resolved so far, sorted by family name.
    pub fn used_fonts(&self) -> Vec<ResolvedFont> {
        let used = self.used.lock().expect("font usage table");
        let mut items: Vec<ResolvedFont> = used
            .iter()
            .map(|(family, path)| ResolvedFont {
                family: family.clone(),
                path: path.clone(),
            })
            .collect();
        items.sort_by(|left, right| left.family.cmp(&right.family));
        items
    }

    /// Resolves a family name to a font file; returns `None` when nothing is found.
    pub fn resolve(&self, family: &str) -> Option<PathBuf> {
        resolve_in(
            &self.dirs,
            family,
            false,
            false,
            &self.resolved,
            &self.index,
        )
    }

    fn load_bytes(&self, path: &Path) -> Option<Arc<[u8]>> {
        let mut bytes = self.bytes.lock().expect("font byte cache");
        if let Some(cached) = bytes.get(path) {
            return cached.clone();
        }
        let loaded = std::fs::read(path).ok().map(Arc::<[u8]>::from);
        bytes.insert(path.to_path_buf(), loaded.clone());
        loaded
    }
}

impl FontProvider for SystemFonts {
    fn load(&mut self, request: &FontRequest<'_>) -> Result<Option<Arc<[u8]>>, FontError> {
        let family = request
            .family_name
            .or(request.font_name)
            .unwrap_or_default()
            .to_owned();
        let Some(path) = resolve_in(
            &self.dirs,
            &family,
            request.bold,
            request.italic,
            &self.resolved,
            &self.index,
        ) else {
            return Ok(None);
        };
        let Some(bytes) = self.load_bytes(&path) else {
            return Ok(None);
        };
        self.used
            .lock()
            .expect("font usage table")
            .entry(family)
            .or_insert(path);
        Ok(Some(bytes))
    }
}

/// Default font directories of the current platform.
pub fn default_font_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if cfg!(windows) {
        dirs.push(PathBuf::from("C:/Windows/Fonts"));
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            dirs.push(PathBuf::from(local).join("Microsoft/Windows/Fonts"));
        }
    }
    dirs.extend([
        PathBuf::from("/usr/share/fonts"),
        PathBuf::from("/usr/local/share/fonts"),
        PathBuf::from("/System/Library/Fonts"),
        PathBuf::from("/Library/Fonts"),
        PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".fonts"),
    ]);
    dirs.retain(|dir| !dir.as_os_str().is_empty());
    dirs
}

/// Candidate file names for a family name after bold/italic adjustment, in priority order.
///
/// A pure function so it is easy to unit test: it never touches the filesystem.
pub fn font_candidates(family: &str, bold: bool, italic: bool) -> Vec<String> {
    let name = family.to_ascii_lowercase();
    let mut candidates: Vec<String> = Vec::new();
    let mut push = |items: &[&str]| {
        for item in items {
            let item = item.to_string();
            if !candidates.contains(&item) {
                candidates.push(item);
            }
        }
    };

    // Common CJK family names (including Word's Chinese and English aliases).
    let cjk_serif = name.contains("sun")
        || name.contains("song")
        || name.contains("ming")
        || name.contains("宋")
        || name.contains("明")
        || name.contains("serif");
    let cjk_kai = name.contains("kai") || name.contains("楷");
    let cjk_hei = name.contains("hei")
        || name.contains("黑")
        || name.contains("yahei")
        || name.contains("雅黑");
    if cjk_serif {
        push(&["simsun.ttc", "simsun.ttf", "times.ttf", "DejaVuSerif.ttf"]);
    } else if cjk_kai {
        push(&["simkai.ttf", "simsun.ttc", "DejaVuSerif.ttf"]);
    } else if cjk_hei {
        push(&["simhei.ttf", "msyh.ttc", "simsun.ttc"]);
    } else if name.contains("courier") || name.contains("mono") {
        push(&["cour.ttf", "consola.ttf", "DejaVuSansMono.ttf"]);
    } else if let Some(faces) = office_faces(&name) {
        // Pick the bold/italic file when the run asks for it; the regular face
        // stays as the fallback for families that ship a single file.
        let chosen = match (bold, italic) {
            (true, true) => faces[3],
            (true, false) => faces[1],
            (false, true) => faces[2],
            (false, false) => faces[0],
        };
        push(&[chosen]);
        push(&faces);
    }
    if italic && !cjk_serif && !cjk_kai && !cjk_hei {
        // CJK fonts generally have no separate italic file, so insert these only once
        // among the Latin families.
        push(&["ariali.ttf", "timesi.ttf"]);
    }

    // Generic fallback: even when the family name is completely unknown, prefer fonts that
    // carry CJK glyphs so Chinese text does not turn into whole blocks of tofu. A regular
    // face comes first: resolving an unstyled run (for example the default TOC title) to a
    // heavy face such as SimHei makes ordinary text look accidentally bold.
    push(&[
        "simsun.ttc",
        "simsun.ttf",
        "simhei.ttf",
        "msyh.ttc",
        "HarmonyOS_Sans_SC_Regular.ttf",
        "NotoSansCJK-Regular.ttc",
        "NotoSansSC-Regular.otf",
        "arial.ttf",
        "DejaVuSans.ttf",
        "LiberationSans-Regular.ttf",
    ]);
    candidates
}

/// Regular, bold, italic and bold-italic files of the families PowerPoint decks
/// use — including the Office fonts (Constantia, Corbel, Candara, ...) that ship
/// with Office. PowerPoint picks the real face, so a serif theme font must not
/// fall through to the generic sans fallback first.
fn office_faces(name: &str) -> Option<[&'static str; 4]> {
    const TABLE: &[(&[&str], [&str; 4])] = &[
        (
            &["constantia"],
            [
                "constan.ttf",
                "constanb.ttf",
                "constani.ttf",
                "constanz.ttf",
            ],
        ),
        (
            &["corbel"],
            ["corbel.ttf", "corbelb.ttf", "corbeli.ttf", "corbelz.ttf"],
        ),
        (
            &["candara"],
            [
                "Candara.ttf",
                "Candarab.ttf",
                "Candarai.ttf",
                "Candaraz.ttf",
            ],
        ),
        (
            &["calibri"],
            [
                "calibri.ttf",
                "calibrib.ttf",
                "calibrii.ttf",
                "calibriz.ttf",
            ],
        ),
        (
            &["cambria"],
            [
                "cambria.ttc",
                "cambriab.ttf",
                "cambriai.ttf",
                "cambriaz.ttf",
            ],
        ),
        (
            &["segoe"],
            [
                "segoeui.ttf",
                "segoeuib.ttf",
                "segoeuii.ttf",
                "segoeuiz.ttf",
            ],
        ),
        (
            &["consolas"],
            [
                "consola.ttf",
                "consolab.ttf",
                "consolai.ttf",
                "consolaz.ttf",
            ],
        ),
        (
            &["book antiqua"],
            ["BKANT.TTF", "BKANT.TTF", "BKANT.TTF", "BKANT.TTF"],
        ),
        (
            &["bookman"],
            ["BOOKOS.TTF", "BOOKOSB.TTF", "BOOKOSI.TTF", "BOOKOSBI.TTF"],
        ),
        (
            &["century gothic"],
            ["GOTHIC.TTF", "GOTHICB.TTF", "GOTHICI.TTF", "GOTHICBI.TTF"],
        ),
        (
            &["garamond"],
            ["GARA.TTF", "GARABD.TTF", "GARAIT.TTF", "GARABD.TTF"],
        ),
        (
            &["georgia"],
            [
                "georgia.ttf",
                "georgiab.ttf",
                "georgiai.ttf",
                "georgiaz.ttf",
            ],
        ),
        (
            &["palatino"],
            ["pala.ttf", "palab.ttf", "palai.ttf", "palabi.ttf"],
        ),
        (
            &["rockwell"],
            ["ROCK.TTF", "ROCKB.TTF", "ROCKI.TTF", "ROCKBI.TTF"],
        ),
        (
            &["trebuchet"],
            ["trebuc.ttf", "trebucbd.ttf", "trebucit.ttf", "trebucbi.ttf"],
        ),
        (
            &["verdana"],
            [
                "verdana.ttf",
                "verdanab.ttf",
                "verdanai.ttf",
                "verdanaz.ttf",
            ],
        ),
        (
            &["tahoma"],
            ["tahoma.ttf", "tahomabd.ttf", "tahoma.ttf", "tahomabd.ttf"],
        ),
        (
            &["times"],
            ["times.ttf", "timesbd.ttf", "timesi.ttf", "timesbi.ttf"],
        ),
        (
            &["arial"],
            ["arial.ttf", "arialbd.ttf", "ariali.ttf", "arialbi.ttf"],
        ),
        (
            &["courier"],
            ["cour.ttf", "courbd.ttf", "couri.ttf", "courbi.ttf"],
        ),
        (
            &["wingdings 2"],
            [
                "WINGDNG2.TTF",
                "WINGDNG2.TTF",
                "WINGDNG2.TTF",
                "WINGDNG2.TTF",
            ],
        ),
        (
            &["wingdings 3"],
            [
                "WINGDNG3.TTF",
                "WINGDNG3.TTF",
                "WINGDNG3.TTF",
                "WINGDNG3.TTF",
            ],
        ),
        (
            &["wingdings"],
            [
                "wingding.ttf",
                "wingding.ttf",
                "wingding.ttf",
                "wingding.ttf",
            ],
        ),
        (
            &["webdings"],
            [
                "Webdings.ttf",
                "Webdings.ttf",
                "Webdings.ttf",
                "Webdings.ttf",
            ],
        ),
        (
            &["symbol"],
            ["symbol.ttf", "symbol.ttf", "symbol.ttf", "symbol.ttf"],
        ),
    ];
    TABLE
        .iter()
        .find(|(keys, _)| keys.iter().any(|key| name.contains(key)))
        .map(|(_, faces)| *faces)
}

/// Looks files up in the given directories in candidate order; the result is written into `cache`.
fn resolve_in(
    dirs: &[PathBuf],
    family: &str,
    bold: bool,
    italic: bool,
    cache: &Mutex<HashMap<String, Option<PathBuf>>>,
    index: &Mutex<Option<FontIndex>>,
) -> Option<PathBuf> {
    let key = format!("{family}|{bold}|{italic}");
    if let Some(cached) = cache.lock().expect("font resolution cache").get(&key) {
        return cached.clone();
    }
    // Installed files are looked up by their own family names first, so a
    // family such as "Arial Black" is not shadowed by a broader table key
    // ("arial"); the candidate table remains the fallback for aliases and
    // fonts that are not installed.
    let found = indexed_family(dirs, index, family, bold, italic)
        .or_else(|| find_font(dirs, &font_candidates(family, bold, italic)));

    cache
        .lock()
        .expect("font resolution cache")
        .insert(key, found.clone());
    found
}

/// Normalises a family name for the font index: case-folded and with runs of
/// whitespace collapsed to one space.
fn normalize_family(name: &str) -> String {
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Builds the family-name index from the font directories when first needed.
fn indexed_family(
    dirs: &[PathBuf],
    index: &Mutex<Option<FontIndex>>,
    family: &str,
    bold: bool,
    italic: bool,
) -> Option<PathBuf> {
    let key = normalize_family(family);
    if key.is_empty() {
        return None;
    }
    let mut guard = index.lock().expect("font index");
    if guard.is_none() {
        *guard = Some(build_font_index(dirs));
    }
    let faces = guard.as_ref()?.get(&key)?;
    // Prefer an exact style match; a family with a single face still resolves
    // when the run asks for another style.
    faces
        .iter()
        .min_by_key(|face| u8::from(face.bold != bold) * 2 + u8::from(face.italic != italic))
        .map(|face| face.path.clone())
}

/// Reads the family names of the font files in `dirs`.
fn build_font_index(dirs: &[PathBuf]) -> FontIndex {
    let mut index: FontIndex = HashMap::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| is_font_file(path))
            .collect();
        files.sort();
        for path in files {
            let Ok(data) = std::fs::read(&path) else {
                continue;
            };
            let count = ttf_parser::fonts_in_collection(&data).unwrap_or(1);
            if count == 0 {
                continue;
            }
            // Only face 0 is reachable: the provider hands back bytes without
            // a face index, and the engine uses face 0 of a collection.
            let Ok(face) = ttf_parser::Face::parse(&data, 0) else {
                continue;
            };
            let bold = face.is_bold();
            let italic = face.is_italic() || face.is_oblique();
            let mut names: Vec<String> = Vec::new();
            for name in face.names() {
                // Only the legacy family name (ID 1) is indexed: a
                // typographic-family record can borrow a broader family's name
                // (Arial Narrow's points at "Arial"), which would make a
                // request for "Arial" resolve to a Narrow face.
                if name.name_id != ttf_parser::name_id::FAMILY {
                    continue;
                }
                let Some(text) = name.to_string() else {
                    continue;
                };
                let key = normalize_family(&text);
                if !key.is_empty() && !names.contains(&key) {
                    names.push(key);
                }
            }
            let entry = FaceEntry { path, bold, italic };
            for key in names {
                let faces = index.entry(key).or_default();
                // One directory earlier in `dirs` wins for the same family.
                if faces.last().is_none_or(|face| face.path != entry.path) {
                    faces.push(entry.clone());
                }
            }
        }
    }
    index
}

/// Whether `path` has a font file extension.
fn is_font_file(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("ttf")
                || extension.eq_ignore_ascii_case("ttc")
                || extension.eq_ignore_ascii_case("otf")
                || extension.eq_ignore_ascii_case("otc")
        })
}

/// Looks up by candidate file name, finally degrading to "the first font in the directory
/// sorted by name".
fn find_font(dirs: &[PathBuf], candidates: &[String]) -> Option<PathBuf> {
    for dir in dirs {
        for candidate in candidates {
            let path = dir.join(candidate);
            if path.is_file() {
                return Some(path);
            }
        }
    }
    // Fallback: scan the directory and take the first font sorted by file name, so the
    // result stays stable and reproducible.
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut names: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_file()
                    && path
                        .extension()
                        .and_then(|extension| extension.to_str())
                        .is_some_and(|extension| {
                            extension.eq_ignore_ascii_case("ttf")
                                || extension.eq_ignore_ascii_case("ttc")
                                || extension.eq_ignore_ascii_case("otf")
                        })
            })
            .collect();
        names.sort();
        if let Some(path) = names.into_iter().next() {
            return Some(path);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cjk_family_names_prefer_cjk_fonts() {
        let candidates = font_candidates("宋体", false, false);
        assert_eq!(candidates[0], "simsun.ttc");
        let candidates = font_candidates("SimSun", false, false);
        assert_eq!(candidates[0], "simsun.ttc");
        let candidates = font_candidates("黑体", false, false);
        assert_eq!(candidates[0], "simhei.ttf");
        let candidates = font_candidates("楷体", false, false);
        assert_eq!(candidates[0], "simkai.ttf");
    }

    #[test]
    fn latin_families_respect_bold() {
        let regular = font_candidates("Arial", false, false);
        assert_eq!(regular[0], "arial.ttf");
        let bold = font_candidates("Arial", true, false);
        assert_eq!(bold[0], "arialbd.ttf");
        let italic = font_candidates("Arial", false, true);
        assert!(italic.iter().any(|name| name == "ariali.ttf"));
    }

    #[test]
    fn unknown_family_falls_back_to_cjk_capable_fonts() {
        let candidates = font_candidates("", false, false);
        assert_eq!(candidates[0], "simsun.ttc");
        assert!(candidates.contains(&"arial.ttf".to_owned()));
        // Unknown Latin family names also rank after the CJK fallback.
        let candidates = font_candidates("SomeUnknownFace", false, false);
        assert_eq!(candidates[0], "simsun.ttc");
    }

    #[test]
    fn a_condensed_face_does_not_shadow_its_broader_family() {
        let source = PathBuf::from("C:/Windows/Fonts");
        let find = |names: &[&str]| {
            names
                .iter()
                .map(|name| source.join(name))
                .find(|path| path.is_file())
        };
        let (Some(regular), Some(bold), Some(narrow)) = (
            find(&["arial.ttf"]),
            find(&["arialbd.ttf"]),
            find(&["arialn.ttf"]),
        ) else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("ofdbox-fonts-narrow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create directory");
        std::fs::copy(&regular, dir.join("regular.ttf")).expect("copy regular");
        std::fs::copy(&bold, dir.join("bold.ttf")).expect("copy bold");
        std::fs::copy(&narrow, dir.join("narrow.ttf")).expect("copy narrow");
        let fonts = SystemFonts::with_dirs(vec![dir.clone()]);
        assert_eq!(fonts.resolve("Arial"), Some(dir.join("regular.ttf")));
        assert_eq!(fonts.resolve("Arial Narrow"), Some(dir.join("narrow.ttf")));
        let mut fonts = SystemFonts::with_dirs(vec![dir.clone()]);
        let loaded = fonts
            .load(&FontRequest {
                family_name: Some("Arial"),
                bold: true,
                italic: false,
                ..FontRequest::default()
            })
            .expect("load");
        assert!(loaded.is_some());
        assert_eq!(fonts.used_fonts()[0].path, dir.join("bold.ttf"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn installed_families_resolve_from_their_name_tables() {
        let source = PathBuf::from("C:/Windows/Fonts");
        let Some(impact) = ["impact.ttf"]
            .into_iter()
            .map(|name| source.join(name))
            .find(|path| path.is_file())
        else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("ofdbox-fonts-index-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create directory");
        std::fs::copy(&impact, dir.join("impact.ttf")).expect("copy impact");
        let mut copied_comic = false;
        for name in ["comic.ttf", "comicbd.ttf", "comici.ttf", "comicz.ttf"] {
            let path = source.join(name);
            if path.is_file() && std::fs::copy(&path, dir.join(name)).is_ok() {
                copied_comic = true;
            }
        }
        // A family the candidate table does not know resolves to its own
        // installed file through the name table.
        let fonts = SystemFonts::with_dirs(vec![dir.clone()]);
        assert_eq!(fonts.resolve("Impact"), Some(dir.join("impact.ttf")));
        if copied_comic {
            let fonts = SystemFonts::with_dirs(vec![dir.clone()]);
            // The regular face of Comic Sans MS.
            assert_eq!(fonts.resolve("Comic Sans MS"), Some(dir.join("comic.ttf")));
            let mut fonts = SystemFonts::with_dirs(vec![dir.clone()]);
            let loaded = fonts
                .load(&FontRequest {
                    family_name: Some("Comic Sans MS"),
                    bold: true,
                    italic: true,
                    ..FontRequest::default()
                })
                .expect("load");
            assert!(loaded.is_some());
            assert_eq!(fonts.used_fonts()[0].path, dir.join("comicz.ttf"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolves_in_custom_directory_and_records_usage() {
        let dir = std::env::temp_dir().join(format!("ofdbox-fonts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create directory");
        std::fs::write(dir.join("simhei.ttf"), b"fake").expect("write file");
        std::fs::write(dir.join("arial.ttf"), b"fake").expect("write file");

        let mut fonts = SystemFonts::with_dirs(vec![dir.clone()]);
        let bytes = fonts
            .load(&FontRequest {
                family_name: Some("黑体"),
                ..FontRequest::default()
            })
            .expect("load")
            .expect("hit");
        assert_eq!(&bytes[..], b"fake");

        let used = fonts.used_fonts();
        assert_eq!(used.len(), 1);
        assert_eq!(used[0].family, "黑体");
        assert_eq!(used[0].path, dir.join("simhei.ttf"));

        // An unknown family name falls back to the CJK-capable candidates (the directory
        // contains simhei.ttf).
        let path = fonts.resolve("NoSuchFontFaceExists");
        assert_eq!(path, Some(dir.join("simhei.ttf")));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_names_fall_back_to_sorted_directory_scan() {
        let dir = std::env::temp_dir().join(format!("ofdbox-fonts-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create directory");
        // None of the candidates exist, so the first font sorted by file name is taken to
        // keep the result reproducible.
        std::fs::write(dir.join("zzz-face.ttf"), b"fake").expect("write file");
        std::fs::write(dir.join("aaa-face.ttf"), b"fake").expect("write file");

        let fonts = SystemFonts::with_dirs(vec![dir.clone()]);
        assert_eq!(fonts.resolve("Arial"), Some(dir.join("aaa-face.ttf")));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_directory_resolves_to_nothing() {
        let fonts = SystemFonts::with_dirs(vec![std::env::temp_dir().join("ofdbox-no-such-dir")]);
        assert_eq!(fonts.resolve("Arial"), None);
    }
}

//! Fonts Office documents name: the installed or metric-compatible faces that stand in for
//! Microsoft's fonts, fonts a document embeds, and the symbol fonts' characters.

use pdf_compose::print::Fonts;

/// Each Office font and what stands in for it, best first: metric-compatible fonts
/// (Carlito, Caladea, Liberation) where installed, then the closest installed design.
const SUBSTITUTES: &[(&str, &[&str])] = &[
    (
        "calibri",
        &["carlito", "seravek", "helvetica neue", "arial"],
    ),
    (
        "calibri light",
        &["carlito", "seravek", "helvetica neue", "arial"],
    ),
    (
        "cambria",
        &["caladea", "charter", "georgia", "times new roman"],
    ),
    ("cambria math", &["stix two text", "times new roman"]),
    ("aptos", &["seravek", "helvetica neue", "arial"]),
    ("aptos display", &["seravek", "helvetica neue", "arial"]),
    ("aptos narrow", &["arial narrow", "helvetica neue"]),
    ("segoe ui", &["helvetica neue", "arial"]),
    ("segoe ui light", &["helvetica neue", "arial"]),
    ("segoe ui semibold", &["helvetica neue", "arial"]),
    ("candara", &["seravek", "gill sans", "helvetica neue"]),
    ("corbel", &["seravek", "helvetica neue"]),
    ("constantia", &["charter", "georgia"]),
    ("franklin gothic book", &["helvetica neue", "arial"]),
    ("franklin gothic medium", &["helvetica neue", "arial"]),
    (
        "century gothic",
        &["avenir next", "futura", "helvetica neue"],
    ),
    (
        "garamond",
        &["hoefler text", "baskerville", "times new roman"],
    ),
    ("book antiqua", &["palatino", "times new roman"]),
    ("palatino linotype", &["palatino", "times new roman"]),
    ("bookman old style", &["charter", "georgia"]),
    ("century schoolbook", &["charter", "georgia"]),
    ("century", &["charter", "georgia"]),
    ("consolas", &["menlo", "courier new"]),
    ("lucida console", &["menlo", "courier new"]),
    ("lucida sans unicode", &["lucida grande", "helvetica neue"]),
    ("arial", &["liberation sans", "arimo", "helvetica"]),
    ("arial mt", &["arial", "liberation sans", "helvetica"]),
    ("helvetica", &["arial", "liberation sans"]),
    ("times new roman", &["liberation serif", "tinos", "times"]),
    ("times", &["times new roman", "liberation serif"]),
    ("courier new", &["liberation mono", "cousine", "courier"]),
    ("courier", &["courier new", "liberation mono"]),
    ("tahoma", &["verdana", "dejavu sans"]),
    ("verdana", &["dejavu sans", "tahoma"]),
    ("georgia", &["gelasio", "charter", "times new roman"]),
    ("trebuchet ms", &["helvetica neue", "arial"]),
    (
        "arial narrow",
        &["liberation sans narrow", "helvetica neue"],
    ),
    ("ms sans serif", &["microsoft sans serif", "arial"]),
    ("ms mincho", &["hiragino mincho pron", "songti sc"]),
    ("ms gothic", &["hiragino sans", "hiragino kaku gothic pron"]),
    (
        "ms pgothic",
        &["hiragino sans", "hiragino kaku gothic pron"],
    ),
    ("yu gothic", &["hiragino sans", "hiragino kaku gothic pron"]),
    ("meiryo", &["hiragino sans", "hiragino kaku gothic pron"]),
    ("simsun", &["songti sc", "stsong"]),
    ("microsoft yahei", &["pingfang sc", "heiti sc"]),
    ("malgun gothic", &["apple sd gothic neo", "applegothic"]),
    ("batang", &["applemyungjo"]),
    ("gulim", &["apple sd gothic neo", "applegothic"]),
    ("arial unicode ms", &["arial unicode"]),
    ("symbol", &["symbol"]),
];

/// Carlito and Caladea, metric-compatible with Calibri and Cambria, subset to Latin,
/// Greek, and Cyrillic (see `data/README.md`): text set in them breaks into lines
/// where Office breaks it.
static CARLITO: &[&[u8]] = &[
    include_bytes!("../data/fonts/Carlito-Regular.ttf"),
    include_bytes!("../data/fonts/Carlito-Bold.ttf"),
    include_bytes!("../data/fonts/Carlito-Italic.ttf"),
    include_bytes!("../data/fonts/Carlito-BoldItalic.ttf"),
];
static CALADEA: &[&[u8]] = &[
    include_bytes!("../data/fonts/Caladea-Regular.ttf"),
    include_bytes!("../data/fonts/Caladea-Bold.ttf"),
    include_bytes!("../data/fonts/Caladea-Italic.ttf"),
    include_bytes!("../data/fonts/Caladea-BoldItalic.ttf"),
];

/// Registers the bundled metric-compatible fonts and every Office font's substitutes.
pub fn register_substitutes(fonts: &mut Fonts) {
    fonts.provide("carlito", CARLITO);
    fonts.provide("caladea", CALADEA);
    for (family, substitutes) in SUBSTITUTES {
        fonts.alias(family, substitutes);
    }
}

/// Like faces for a font that is not installed, best first. macOS has these faces at
/// known paths; elsewhere they are looked up in the system font database by name.
#[cfg(target_os = "macos")]
const SANS: &[&str] = &["helvetica neue"];
#[cfg(target_os = "macos")]
const SERIF: &[&str] = &["times new roman"];
#[cfg(not(target_os = "macos"))]
const SANS: &[&str] = &["arial", "liberation sans", "dejavu sans"];
#[cfg(not(target_os = "macos"))]
const SERIF: &[&str] = &["times new roman", "liberation serif", "dejavu serif"];

fn generic(serif: bool) -> &'static [&'static str] {
    if serif { SERIF } else { SANS }
}

/// Weight words font names end in, and the weights they name.
const WEIGHTS: &[(&str, u16)] = &[
    ("extralight", 200),
    ("ultralight", 200),
    ("semibold", 600),
    ("demibold", 600),
    ("extrabold", 800),
    ("ultrabold", 800),
    ("thin", 100),
    ("light", 300),
    ("medium", 500),
    ("bold", 700),
    ("heavy", 800),
    ("black", 900),
];

/// A font name that ends in a weight word (`Helvetica Light`) as its family and weight.
pub fn weighted(name: &str) -> Option<(String, u16)> {
    let lower = name.to_lowercase();
    let (base, last) = lower.trim().rsplit_once([' ', '-'])?;
    let weight = WEIGHTS.iter().find(|(word, _)| *word == last)?.1;
    let base = base.trim();
    (!base.is_empty()).then(|| (base.to_owned(), weight))
}

/// The family chain for a run: its primary font, that font's family without a weight
/// word, a generic face of the primary font's classification, then the fonts for other
/// scripts, which supply only characters the faces before them lack. A document naming a
/// font that is not installed gets a like face for its text, never its East Asian or
/// complex-script font.
pub fn chain(primary: &[String], scripts: &[String]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let mut add = |name: &str| {
        let lower = name.trim().to_lowercase();
        if !lower.is_empty() && !names.contains(&lower) {
            names.push(lower);
        }
    };
    for name in primary {
        add(name);
        if let Some((base, _)) = weighted(name) {
            add(&base);
        }
    }
    let serif = primary.first().is_some_and(|name| looks_serif(name));
    for name in generic(serif) {
        add(name);
    }
    for name in scripts {
        add(name);
    }
    names
}

/// Whether a font name suggests serifs, for choosing a fallback.
pub fn looks_serif(name: &str) -> bool {
    let name = name.to_lowercase();
    [
        "times",
        "cambria",
        "georgia",
        "garamond",
        "palatino",
        "book",
        "century",
        "serif",
        "minion",
        "baskerville",
        "constantia",
        "charter",
        "roman",
        "mincho",
        "song",
        "batang",
        "caslon",
        "bodoni",
        "didot",
    ]
    .iter()
    .any(|word| name.contains(word))
        && !name.contains("sans")
}

/// An embedded font program from its obfuscated part: Word XORs the first 32 bytes with
/// the 16 bytes of the font key, a GUID, read from its end.
pub fn deobfuscate(mut data: Vec<u8>, key: &str) -> Option<Vec<u8>> {
    let digits: Vec<u8> = key.bytes().filter(u8::is_ascii_hexdigit).collect();
    if digits.len() != 32 {
        return None;
    }
    let mut bytes = [0u8; 16];
    for (index, pair) in digits.chunks(2).enumerate() {
        let text = std::str::from_utf8(pair).ok()?;
        bytes[index] = u8::from_str_radix(text, 16).ok()?;
    }
    bytes.reverse();
    if data.len() < 32 {
        return None;
    }
    for (index, byte) in data.iter_mut().take(32).enumerate() {
        *byte ^= bytes[index % 16];
    }
    Some(data)
}

/// The Unicode character a symbol font's code stands for, for the common bullets and
/// marks of Symbol, Wingdings, and Webdings. Codes may carry the private-use F000 offset.
pub fn symbol_char(font: &str, code: u32) -> Option<char> {
    let code = if (0xF000..=0xF0FF).contains(&code) {
        code - 0xF000
    } else {
        code
    };
    let font = font.to_lowercase();
    let mapped = if font.starts_with("wingdings") {
        match code {
            0x6C => '●',
            0x6E => '■',
            0x6F => '□',
            0x71 => '❑',
            0x75 => '◆',
            0x76 => '❖',
            0x77 => '⬥',
            0x9F => '•',
            0xA1 => '○',
            0xA7 => '▪',
            0xA8 => '◻',
            0xAA => '✦',
            0xD8 => '➢',
            0xE0 => '→',
            0xE8 => '➔',
            0xF0 => '⇨',
            0xFB => '✗',
            0xFC => '✓',
            0xFD => '☒',
            0xFE => '☑',
            0x4A => '☺',
            0x4C => '☹',
            0x21 => '✏',
            0x22 => '✂',
            0x28 => '☎',
            0x2A => '✉',
            0x3F => '✍',
            0x46 => '☞',
            0x9E => '·',
            0x81..=0x8A => char::from_u32(0x2460 + code - 0x81)?,
            0x8C..=0x95 => char::from_u32(0x2776 + code - 0x8C)?,
            _ => return None,
        }
    } else if font == "symbol" {
        match code {
            0xB7 => '•',
            0xD8 => '¬',
            0xA7 => '♣',
            0xA8 => '♦',
            0xA9 => '♥',
            0xAA => '♠',
            0xAB => '↔',
            0xAC => '←',
            0xAD => '↑',
            0xAE => '→',
            0xAF => '↓',
            0xB0 => '°',
            0xB1 => '±',
            0xB4 => '×',
            0xB8 => '÷',
            0xB9 => '≠',
            0xBA => '≡',
            0xBB => '≈',
            0xA3 => '≤',
            0xB3 => '≥',
            0xA5 => '∞',
            0xD6 => '√',
            0xE5 => '∑',
            0xF2 => '∫',
            0xC5 => '⊕',
            0xC6 => '∅',
            0xC7 => '∩',
            0xC8 => '∪',
            0xCE => '∈',
            0xD1 => '∇',
            0xB6 => '∂',
            0x41..=0x5A | 0x61..=0x7A => greek(code)?,
            0x20..=0x7E => char::from_u32(code)?,
            _ => return None,
        }
    } else {
        return None;
    };
    Some(mapped)
}

/// The Greek letter on a Latin key of the Symbol font.
fn greek(code: u32) -> Option<char> {
    let upper = "ΑΒΧΔΕΦΓΗΙϑΚΛΜΝΟΠΘΡΣΤΥςΩΞΨΖ";
    let lower = "αβχδεφγηιϕκλμνοπθρστυϖωξψζ";
    match code {
        0x41..=0x5A => upper.chars().nth((code - 0x41) as usize),
        0x61..=0x7A => lower.chars().nth((code - 0x61) as usize),
        _ => None,
    }
}

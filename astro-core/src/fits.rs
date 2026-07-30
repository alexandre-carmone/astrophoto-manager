//! A pure-Rust FITS reader, scoped to what an amateur astrophotography library
//! actually needs.
//!
//! # Why hand-rolled
//!
//! `fitsio` binds the cfitsio C library: it needs a C toolchain and pkg-config
//! at build time, it cannot target `wasm32` (so header types could not be shared
//! with the frontend), and it hard-errors on the malformed headers that capture
//! software really does produce. `fitrs` is pure Rust but minimal and gives no
//! help with the vendor quirks that are the actual difficulty here.
//!
//! The subset of the format we need is small and fully specified: a header made
//! of 80-byte fixed-format ASCII cards padded to 2880-byte blocks, terminated by
//! `END`, followed by big-endian pixel data whose type is given by `BITPIX` and
//! whose physical values are `BZERO + BSCALE * raw`.
//!
//! # Reading strategy
//!
//! [`parse_header`] only ever touches the leading blocks, so ingesting 500 files
//! costs 500 small reads rather than 500 full-frame reads. Pixel data is only
//! decoded for frames we actually want to measure, via [`read_image`].

use std::collections::HashMap;
use std::fmt;

/// FITS blocks are always this size; headers are padded up to a multiple of it.
pub const BLOCK_SIZE: usize = 2880;
/// Every header card is exactly 80 bytes of ASCII.
pub const CARD_SIZE: usize = 80;
/// Guard against a corrupt file with no `END` making us scan gigabytes looking
/// for one. 256 blocks is ~23000 cards — far beyond any real header.
const MAX_HEADER_BLOCKS: usize = 256;

#[derive(Debug, thiserror::Error)]
pub enum FitsError {
    #[error("file is too short to be a FITS file ({0} bytes)")]
    TooShort(usize),
    #[error("missing SIMPLE keyword — not a FITS file")]
    NotFits,
    #[error("header has no END card within {0} blocks")]
    UnterminatedHeader(usize),
    #[error("missing required keyword {0}")]
    MissingKeyword(&'static str),
    #[error("unsupported BITPIX value {0}")]
    UnsupportedBitpix(i64),
    #[error(
        "tile-compressed FITS (ZIMAGE/.fz) is not supported; decompress with `funpack` first"
    )]
    TileCompressed,
    #[error("expected a {0}-dimensional image, found NAXIS={1}")]
    UnsupportedDimensions(&'static str, i64),
    #[error("pixel data is truncated: expected {expected} bytes, found {found}")]
    TruncatedData { expected: usize, found: usize },
    #[error("row range {y0}..{y1} is outside an image of height {height}")]
    RowRange {
        y0: usize,
        y1: usize,
        height: usize,
    },
    #[error("output buffer holds {found} samples, expected {expected}")]
    BufferSize { expected: usize, found: usize },
    #[error("card `{0}` does not fit in 80 columns")]
    CardTooLong(String),
    #[error("keyword `{0}` is longer than 8 characters")]
    KeywordTooLong(String),
    #[error("{0} is not representable in a FITS header card")]
    UnrepresentableValue(f64),
}

/// One header card, preserved as written.
///
/// We keep the raw string value rather than a parsed variant because the whole
/// header is archived verbatim into the database. That archive is what lets us
/// re-derive a column months later, after fixing a parser bug, without having to
/// re-read every file off a NAS.
#[derive(Debug, Clone, PartialEq)]
pub struct Card {
    pub index: usize,
    pub keyword: String,
    pub value: Option<String>,
    pub comment: Option<String>,
}

/// A parsed FITS header: the ordered card list plus a lookup index.
#[derive(Debug, Clone, Default)]
pub struct Header {
    pub cards: Vec<Card>,
    /// Keyword → index of the *first* card with that keyword. FITS allows
    /// repeats (`COMMENT`, `HISTORY`); for those the ordered `cards` list is
    /// the source of truth.
    index: HashMap<String, usize>,
    /// Byte offset in the file where the pixel data of this HDU begins.
    pub data_offset: usize,
}

impl Header {
    /// Raw string value of a keyword, quotes already stripped and trimmed.
    pub fn get(&self, keyword: &str) -> Option<&str> {
        let i = *self.index.get(keyword)?;
        self.cards[i].value.as_deref()
    }

    /// First keyword in `keywords` that has a value. This is the shape almost
    /// every mapping in [`crate::headers`] takes, because the same datum lives
    /// under different names depending on who wrote the file.
    /// Returns the *card's* keyword rather than the one that was searched for,
    /// so callers logging "which source won" get the canonical spelling.
    pub fn get_any<'a>(&'a self, keywords: &[&str]) -> Option<(&'a str, &'a str)> {
        for k in keywords {
            if let Some(&i) = self.index.get(*k) {
                let card = &self.cards[i];
                if let Some(v) = card.value.as_deref() {
                    if !v.is_empty() {
                        return Some((card.keyword.as_str(), v));
                    }
                }
            }
        }
        None
    }

    pub fn get_f64(&self, keyword: &str) -> Option<f64> {
        parse_f64(self.get(keyword)?)
    }

    pub fn get_i64(&self, keyword: &str) -> Option<i64> {
        parse_i64(self.get(keyword)?)
    }

    pub fn get_bool(&self, keyword: &str) -> Option<bool> {
        match self.get(keyword)?.trim() {
            "T" => Some(true),
            "F" => Some(false),
            _ => None,
        }
    }

    pub fn contains(&self, keyword: &str) -> bool {
        self.index.contains_key(keyword)
    }

    fn build_index(&mut self) {
        self.index.clear();
        for (i, card) in self.cards.iter().enumerate() {
            self.index.entry(card.keyword.clone()).or_insert(i);
        }
    }
}

/// Numeric type of the pixel data, from `BITPIX`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitPix {
    U8,
    I16,
    I32,
    I64,
    F32,
    F64,
}

impl BitPix {
    pub fn from_code(code: i64) -> Result<Self, FitsError> {
        match code {
            8 => Ok(BitPix::U8),
            16 => Ok(BitPix::I16),
            32 => Ok(BitPix::I32),
            64 => Ok(BitPix::I64),
            -32 => Ok(BitPix::F32),
            -64 => Ok(BitPix::F64),
            other => Err(FitsError::UnsupportedBitpix(other)),
        }
    }

    pub fn bytes(self) -> usize {
        match self {
            BitPix::U8 => 1,
            BitPix::I16 => 2,
            BitPix::I32 | BitPix::F32 => 4,
            BitPix::I64 | BitPix::F64 => 8,
        }
    }

    pub fn code(self) -> i64 {
        match self {
            BitPix::U8 => 8,
            BitPix::I16 => 16,
            BitPix::I32 => 32,
            BitPix::I64 => 64,
            BitPix::F32 => -32,
            BitPix::F64 => -64,
        }
    }
}

/// The geometry needed to decode the pixel array.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ImageSpec {
    pub width: usize,
    pub height: usize,
    /// Third axis, for the rare RGB-planar FITS. 1 for the normal mono/CFA case.
    pub planes: usize,
    pub bitpix: BitPix,
    pub bzero: f64,
    pub bscale: f64,
}

impl ImageSpec {
    pub fn pixel_count(&self) -> usize {
        self.width * self.height * self.planes
    }

    pub fn data_bytes(&self) -> usize {
        self.pixel_count() * self.bitpix.bytes()
    }

    /// Highest physical value the sample type can express, used as the
    /// saturation threshold when the camera's bit depth is unknown.
    ///
    /// `BITPIX=16` with `BZERO=32768` is the ubiquitous unsigned-16 encoding, so
    /// its ceiling is 65535 rather than 32767.
    pub fn saturation_value(&self) -> f64 {
        let raw_max = match self.bitpix {
            BitPix::U8 => 255.0,
            BitPix::I16 => 32767.0,
            BitPix::I32 => 2147483647.0,
            BitPix::I64 | BitPix::F32 | BitPix::F64 => return f64::MAX,
        };
        self.bzero + self.bscale * raw_max
    }
}

/// Decoded pixel data in physical units, plus the geometry it came with.
#[derive(Debug, Clone)]
pub struct Image {
    pub spec: ImageSpec,
    /// Row-major, `width * height` samples. Multi-plane input is collapsed to
    /// its first plane — colour handling happens downstream via the CFA.
    pub data: Vec<f32>,
}

impl Image {
    pub fn width(&self) -> usize {
        self.spec.width
    }

    pub fn height(&self) -> usize {
        self.spec.height
    }

    #[inline]
    pub fn at(&self, x: usize, y: usize) -> f32 {
        self.data[y * self.spec.width + x]
    }
}

/// Parse the primary HDU header from the leading bytes of a file.
///
/// `bytes` may be the whole file or just a prefix — only the header blocks are
/// read. Callers ingesting many files should pass a small mapped prefix.
pub fn parse_header(bytes: &[u8]) -> Result<Header, FitsError> {
    if bytes.len() < BLOCK_SIZE {
        return Err(FitsError::TooShort(bytes.len()));
    }
    if !bytes.starts_with(b"SIMPLE") {
        return Err(FitsError::NotFits);
    }

    let mut header = Header::default();
    let mut card_index = 0usize;
    // Tracks the card a CONTINUE should append to. FITS long-string convention:
    // a value ending in `&` is continued by the next CONTINUE card.
    let mut pending_continuation: Option<usize> = None;

    for block in 0..MAX_HEADER_BLOCKS {
        let start = block * BLOCK_SIZE;
        let end = start + BLOCK_SIZE;
        if end > bytes.len() {
            return Err(FitsError::TooShort(bytes.len()));
        }

        for card_bytes in bytes[start..end].chunks_exact(CARD_SIZE) {
            let raw = String::from_utf8_lossy(card_bytes);
            let keyword = raw[..8.min(raw.len())].trim().to_ascii_uppercase();

            if keyword == "END" {
                header.data_offset = end;
                header.build_index();
                return Ok(header);
            }
            // Blank filler cards between the last real card and END.
            if keyword.is_empty() && raw.trim().is_empty() {
                continue;
            }

            if keyword == "CONTINUE" {
                if let Some(target) = pending_continuation {
                    let (value, comment) = parse_value_and_comment(&raw[8..]);
                    let (fragment, continues) = strip_continuation_marker(value.as_deref());
                    let card: &mut Card = &mut header.cards[target];
                    if let Some(existing) = card.value.as_mut() {
                        existing.push_str(&fragment);
                    }
                    if let Some(c) = comment {
                        match card.comment.as_mut() {
                            Some(existing) => {
                                existing.push(' ');
                                existing.push_str(&c);
                            }
                            None => card.comment = Some(c),
                        }
                    }
                    if !continues {
                        pending_continuation = None;
                    }
                    continue;
                }
                // A CONTINUE with nothing to continue: keep it as a plain card
                // rather than dropping data on the floor.
            }

            let card = parse_card(card_index, &raw);
            let continues = card
                .value
                .as_deref()
                .map(|v| v.ends_with('&'))
                .unwrap_or(false);

            header.cards.push(card);
            if continues {
                // Drop the trailing `&`; it is syntax, not content.
                let last = header.cards.len() - 1;
                if let Some(v) = header.cards[last].value.as_mut() {
                    v.pop();
                }
                pending_continuation = Some(last);
            } else {
                pending_continuation = None;
            }
            card_index += 1;
        }
    }

    Err(FitsError::UnterminatedHeader(MAX_HEADER_BLOCKS))
}

/// Derive the image geometry from a parsed header.
pub fn image_spec(header: &Header) -> Result<ImageSpec, FitsError> {
    // Tile-compressed data lives in a binary table extension with a completely
    // different layout. Detect and refuse rather than producing garbage.
    if header.get_bool("ZIMAGE").unwrap_or(false) || header.contains("ZCMPTYPE") {
        return Err(FitsError::TileCompressed);
    }

    let bitpix = BitPix::from_code(
        header
            .get_i64("BITPIX")
            .ok_or(FitsError::MissingKeyword("BITPIX"))?,
    )?;
    let naxis = header
        .get_i64("NAXIS")
        .ok_or(FitsError::MissingKeyword("NAXIS"))?;
    if !(2..=3).contains(&naxis) {
        return Err(FitsError::UnsupportedDimensions("2 or 3", naxis));
    }

    let width = header
        .get_i64("NAXIS1")
        .ok_or(FitsError::MissingKeyword("NAXIS1"))? as usize;
    let height = header
        .get_i64("NAXIS2")
        .ok_or(FitsError::MissingKeyword("NAXIS2"))? as usize;
    let planes = if naxis == 3 {
        header.get_i64("NAXIS3").unwrap_or(1).max(1) as usize
    } else {
        1
    };

    Ok(ImageSpec {
        width,
        height,
        planes,
        bitpix,
        bzero: header.get_f64("BZERO").unwrap_or(0.0),
        bscale: header.get_f64("BSCALE").unwrap_or(1.0),
    })
}

/// Decode the primary HDU's pixel data into physical `f32` values.
///
/// For multi-plane (`NAXIS=3`) input only the first plane is returned: the
/// downstream star detector and thumbnail generator work from a single channel,
/// and planar-RGB FITS is vanishingly rare in capture output.
pub fn read_image(bytes: &[u8], header: &Header) -> Result<Image, FitsError> {
    let spec = image_spec(header)?;
    let mut data = vec![0f32; spec.width * spec.height];
    read_rows_with_spec(bytes, header.data_offset, &spec, 0, spec.height, &mut data)?;
    Ok(Image { spec, data })
}

/// Decode rows `[y0, y1)` of the primary HDU into `out`, which must hold exactly
/// `(y1 - y0) * width` samples.
///
/// This is what lets the stacker combine N frames in O(strip) memory rather than
/// O(N × frame): a 40-frame stack of 26 MP images is 4.2 GB if every frame is
/// held decoded, and a few megabytes if it walks the images in strips.
pub fn read_rows(
    bytes: &[u8],
    header: &Header,
    y0: usize,
    y1: usize,
    out: &mut [f32],
) -> Result<(), FitsError> {
    let spec = image_spec(header)?;
    read_rows_with_spec(bytes, header.data_offset, &spec, y0, y1, out)
}

/// [`read_rows`] with the geometry already in hand.
///
/// The stacker calls this once per frame per strip, so re-deriving the spec from
/// the header each time would be pure waste — it caches the spec instead.
pub fn read_rows_with_spec(
    bytes: &[u8],
    data_offset: usize,
    spec: &ImageSpec,
    y0: usize,
    y1: usize,
    out: &mut [f32],
) -> Result<(), FitsError> {
    if y0 > y1 || y1 > spec.height {
        return Err(FitsError::RowRange {
            y0,
            y1,
            height: spec.height,
        });
    }
    let wanted = (y1 - y0) * spec.width;
    if out.len() != wanted {
        return Err(FitsError::BufferSize {
            expected: wanted,
            found: out.len(),
        });
    }

    // Truncation is judged against the whole first plane, not just the requested
    // strip: a file missing its last row is broken however little of it we read,
    // and finding that out at strip 0 beats finding it out twenty minutes in.
    let sample = spec.bitpix.bytes();
    let plane_bytes = spec.width * spec.height * sample;
    let available = bytes.len().saturating_sub(data_offset);
    if available < plane_bytes {
        return Err(FitsError::TruncatedData {
            expected: plane_bytes,
            found: available,
        });
    }
    if wanted == 0 {
        return Ok(());
    }

    let start = data_offset + y0 * spec.width * sample;
    let raw = &bytes[start..start + wanted * sample];
    let bzero = spec.bzero as f32;
    let bscale = spec.bscale as f32;

    // FITS is big-endian regardless of host. The `from_be_bytes` calls compile
    // to a bswap on x86, so this stays memory-bound rather than compute-bound.
    match spec.bitpix {
        BitPix::U8 => {
            for (o, &b) in out.iter_mut().zip(raw.iter()) {
                *o = bzero + bscale * b as f32;
            }
        }
        BitPix::I16 => {
            for (o, c) in out.iter_mut().zip(raw.chunks_exact(2)) {
                *o = bzero + bscale * i16::from_be_bytes([c[0], c[1]]) as f32;
            }
        }
        BitPix::I32 => {
            for (o, c) in out.iter_mut().zip(raw.chunks_exact(4)) {
                *o = bzero + bscale * i32::from_be_bytes([c[0], c[1], c[2], c[3]]) as f32;
            }
        }
        BitPix::I64 => {
            for (o, c) in out.iter_mut().zip(raw.chunks_exact(8)) {
                let v = i64::from_be_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]);
                *o = bzero + bscale * v as f32;
            }
        }
        BitPix::F32 => {
            for (o, c) in out.iter_mut().zip(raw.chunks_exact(4)) {
                *o = bzero + bscale * f32::from_be_bytes([c[0], c[1], c[2], c[3]]);
            }
        }
        BitPix::F64 => {
            for (o, c) in out.iter_mut().zip(raw.chunks_exact(8)) {
                let v = f64::from_be_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]);
                *o = (spec.bzero + spec.bscale * v) as f32;
            }
        }
    }

    Ok(())
}

/// How many leading bytes of a file are worth mapping to be sure of catching the
/// whole header. Real headers are 2–10 blocks; this is generous.
pub const HEADER_PREFIX_BYTES: usize = BLOCK_SIZE * 32;

// ── Card parsing ─────────────────────────────────────────────────────────────

fn parse_card(index: usize, raw: &str) -> Card {
    let keyword_field = &raw[..8.min(raw.len())];
    let mut keyword = keyword_field.trim().to_ascii_uppercase();
    let rest = if raw.len() > 8 { &raw[8..] } else { "" };

    // ESO-style HIERARCH: `HIERARCH LONG KEY NAME = value`. Flatten to a
    // dot-joined keyword so it is still addressable.
    if keyword == "HIERARCH" {
        if let Some(eq) = rest.find('=') {
            let hier = rest[..eq].trim();
            if !hier.is_empty() {
                keyword = hier
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(".")
                    .to_ascii_uppercase();
                let (value, comment) = parse_value_and_comment(&rest[eq..]);
                return Card {
                    index,
                    keyword,
                    value,
                    comment,
                };
            }
        }
    }

    // COMMENT/HISTORY and other valueless cards carry free text in columns 9-80.
    if matches!(keyword.as_str(), "COMMENT" | "HISTORY" | "") || !rest.trim_start().starts_with('=')
    {
        let text = rest.trim();
        return Card {
            index,
            keyword,
            value: None,
            comment: (!text.is_empty()).then(|| text.to_string()),
        };
    }

    let (value, comment) = parse_value_and_comment(rest);
    Card {
        index,
        keyword,
        value,
        comment,
    }
}

/// Split the post-keyword remainder of a card into value and comment.
///
/// The subtlety is that `/` is only a comment delimiter *outside* a quoted
/// string — `FILTER = 'Ha 3nm / 2"' / narrowband` must not split at the first
/// slash. FITS escapes an embedded quote by doubling it.
fn parse_value_and_comment(rest: &str) -> (Option<String>, Option<String>) {
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('=').unwrap_or(rest).trim_start();

    if rest.is_empty() {
        return (None, None);
    }

    if let Some(after_quote) = rest.strip_prefix('\'') {
        let mut value = String::new();
        let mut chars = after_quote.char_indices();
        let mut end_byte = after_quote.len();

        while let Some((i, ch)) = chars.next() {
            if ch == '\'' {
                // A doubled quote is a literal quote, not the terminator.
                if after_quote[i + 1..].starts_with('\'') {
                    value.push('\'');
                    chars.next();
                    continue;
                }
                end_byte = i + 1;
                break;
            }
            value.push(ch);
        }

        let tail = after_quote.get(end_byte..).unwrap_or("").trim_start();
        let comment = tail
            .strip_prefix('/')
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty());
        // Trailing spaces inside a quoted FITS string are not significant.
        return (Some(value.trim_end().to_string()), comment);
    }

    match rest.split_once('/') {
        Some((v, c)) => {
            let value = v.trim();
            let comment = c.trim();
            (
                (!value.is_empty()).then(|| value.to_string()),
                (!comment.is_empty()).then(|| comment.to_string()),
            )
        }
        None => {
            let value = rest.trim();
            ((!value.is_empty()).then(|| value.to_string()), None)
        }
    }
}

/// A value ending in `&` signals a CONTINUE card follows.
fn strip_continuation_marker(value: Option<&str>) -> (String, bool) {
    match value {
        Some(v) if v.ends_with('&') => (v[..v.len() - 1].to_string(), true),
        Some(v) => (v.to_string(), false),
        None => (String::new(), false),
    }
}

/// Lenient float parsing. Handles the Fortran `D` exponent that some older
/// writers still emit (`1.5D2`), and tolerates a `+` prefix.
pub fn parse_f64(s: &str) -> Option<f64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    if let Ok(v) = t.parse::<f64>() {
        return Some(v);
    }
    let swapped = t.replace(['D', 'd'], "E");
    swapped.parse::<f64>().ok()
}

/// Lenient integer parsing. Some writers store integers as `100.0`, so fall
/// back to a float parse and truncate rather than losing the value.
pub fn parse_i64(s: &str) -> Option<i64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    if let Ok(v) = t.parse::<i64>() {
        return Some(v);
    }
    parse_f64(t).map(|f| f as i64)
}

impl fmt::Display for Card {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (&self.value, &self.comment) {
            (Some(v), Some(c)) => write!(f, "{} = {} / {}", self.keyword, v, c),
            (Some(v), None) => write!(f, "{} = {}", self.keyword, v),
            (None, Some(c)) => write!(f, "{} {}", self.keyword, c),
            (None, None) => write!(f, "{}", self.keyword),
        }
    }
}

// ── Writing ──────────────────────────────────────────────────────────────────
//
// Reading is lenient because capture software writes whatever it likes; writing
// is strict, because everything we emit has to be readable by Siril, PixInsight
// and by our own parser, and a card we silently mangle would only be discovered
// by a user whose stack came out wrong.
//
// One property is load-bearing throughout: **the output is a pure function of
// the inputs**. No wall clock, no hash map iteration order, no thread count.
// `calibration_masters.content_hash` is UNIQUE, so re-running an identical stack
// has to produce identical bytes for that to mean "already built" rather than
// "write a second near-identical 100 MB file".

/// The sample type of a file being written.
///
/// Deliberately narrower than [`BitPix`]: nothing here needs to emit i32, i64 or
/// f64, and offering them would only invite someone to write a master in a format
/// that costs twice the disk for no precision that survives the arithmetic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SampleFormat {
    /// `BITPIX = -32`, no scaling. The default for anything that will be
    /// arithmetic'd again — which is every product this crate writes.
    F32,
    /// `BITPIX = 16` with `BZERO = 32768`, the ubiquitous unsigned-16 encoding.
    /// Values are rounded and clamped to `[0, 65535]`.
    U16,
}

impl SampleFormat {
    pub fn bitpix(self) -> BitPix {
        match self {
            SampleFormat::F32 => BitPix::F32,
            SampleFormat::U16 => BitPix::I16,
        }
    }

    pub fn bytes(self) -> usize {
        self.bitpix().bytes()
    }
}

/// A value as it should be *written*.
///
/// Reading gives back strings because the header is archived verbatim; writing
/// needs the type, because FITS lays strings out differently from numbers (left
/// justified from column 11 versus right justified to column 30).
#[derive(Debug, Clone, PartialEq)]
pub enum CardValue {
    Str(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    /// A valueless card carrying free text in columns 9-80: `COMMENT`, `HISTORY`.
    Text(String),
}

/// One card to emit.
#[derive(Debug, Clone, PartialEq)]
pub struct OutCard {
    pub keyword: String,
    pub value: CardValue,
    pub comment: Option<String>,
}

impl OutCard {
    pub fn str(keyword: &str, value: impl Into<String>) -> Self {
        Self::new(keyword, CardValue::Str(value.into()))
    }

    pub fn int(keyword: &str, value: i64) -> Self {
        Self::new(keyword, CardValue::Int(value))
    }

    pub fn float(keyword: &str, value: f64) -> Self {
        Self::new(keyword, CardValue::Float(value))
    }

    pub fn bool(keyword: &str, value: bool) -> Self {
        Self::new(keyword, CardValue::Bool(value))
    }

    fn new(keyword: &str, value: CardValue) -> Self {
        OutCard {
            keyword: keyword.to_ascii_uppercase(),
            value,
            comment: None,
        }
    }

    pub fn with_comment(mut self, comment: &str) -> Self {
        self.comment = Some(comment.to_string());
        self
    }
}

/// Split provenance text into as many `HISTORY` cards as it takes.
///
/// Splitting rather than truncating: a HISTORY line is the only record of how a
/// master was built, and losing its tail loses exactly the parameters someone
/// would be reading it for. Breaks on whitespace where it can.
pub fn history_cards(text: &str) -> Vec<OutCard> {
    const WIDTH: usize = CARD_SIZE - 8;
    let mut out = Vec::new();
    let mut rest = text.trim();
    while !rest.is_empty() {
        if rest.len() <= WIDTH {
            out.push(history_card(rest));
            break;
        }
        // Prefer a word boundary, but never make no progress on a long token.
        let split = rest[..=WIDTH]
            .rfind(char::is_whitespace)
            .filter(|&i| i > 0)
            .unwrap_or(WIDTH);
        out.push(history_card(rest[..split].trim_end()));
        rest = rest[split..].trim_start();
    }
    out
}

fn history_card(text: &str) -> OutCard {
    OutCard {
        keyword: "HISTORY".to_string(),
        value: CardValue::Text(text.to_string()),
        comment: None,
    }
}

/// Keywords the writer synthesizes from the actual image, and therefore drops
/// from any carried-over set rather than letting a stale copy shadow the truth.
///
/// The `Z*` entries matter more than they look: a source frame that was once
/// tile-compressed can carry them, and leaving them in would make [`image_spec`]
/// refuse to read the very file we just wrote.
pub const RESERVED_KEYWORDS: &[&str] = &[
    "SIMPLE", "BITPIX", "NAXIS", "NAXIS1", "NAXIS2", "NAXIS3", "BZERO", "BSCALE", "BLANK", "END",
    "EXTEND", "CONTINUE", "ZIMAGE", "ZCMPTYPE", "ZBITPIX", "ZNAXIS", "ZNAXIS1", "ZNAXIS2",
    "DATAMIN", "DATAMAX",
];

/// Cards worth carrying from a source frame into *any* derived product.
///
/// Everything here is sensor or geometry identity, which the matcher and the
/// calibrator both key on: a master that lost its `XBINNING` cannot be matched
/// back to the frames it serves, and one that lost its `BAYERPAT` would be
/// subtracted red-from-green.
pub const CARRY_ALWAYS: &[&str] = &[
    "INSTRUME", "XBINNING", "YBINNING", "GAIN", "OFFSET", "READOUTM", "BAYERPAT", "XBAYROFF",
    "YBAYROFF", "ROWORDER", "XPIXSZ", "YPIXSZ", "SET-TEMP", "CCD-TEMP",
];

/// Cards carried into a calibrated *light* but not into a master.
///
/// A master dark has no sky position and no target, so propagating pointing into
/// one would be a lie the matcher could later act on. A calibrated light is the
/// same exposure of the same sky, so dropping its WCS would throw away a plate
/// solve that cost real time to obtain.
pub const CARRY_LIGHT_ONLY: &[&str] = &[
    "OBJECT", "TELESCOP", "FOCALLEN", "FILTER", "DATE-OBS", "DATE-LOC", "OBJCTRA", "OBJCTDEC",
    "RA", "DEC", "AIRMASS", "OBJCTALT", "OBJCTAZ", "SITELAT", "SITELONG", "CRVAL1", "CRVAL2",
    "CRPIX1", "CRPIX2", "CD1_1", "CD1_2", "CD2_1", "CD2_2", "CDELT1", "CDELT2", "CTYPE1", "CTYPE2",
    "CROTA1", "CROTA2", "EQUINOX", "EXPTIME", "EXPOSURE",
];

/// Re-type the requested cards from a source header so they can be written back.
///
/// Values come out of the parser as strings because the header is archived
/// verbatim, so the type has to be recovered here. Order follows `keywords`, not
/// the source header, which is one more thing keeping the output deterministic.
pub fn carry_cards(src: &Header, keywords: &[&str]) -> Vec<OutCard> {
    let mut out = Vec::new();
    for &kw in keywords {
        if kw.len() > 8 || RESERVED_KEYWORDS.contains(&kw) {
            continue;
        }
        let Some(raw) = src.get(kw) else { continue };
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let value = match raw {
            "T" => CardValue::Bool(true),
            "F" => CardValue::Bool(false),
            _ => {
                if let Ok(i) = raw.parse::<i64>() {
                    CardValue::Int(i)
                } else if let Some(f) = parse_f64(raw).filter(|f| f.is_finite()) {
                    CardValue::Float(f)
                } else {
                    CardValue::Str(raw.to_string())
                }
            }
        };
        let comment = src
            .cards
            .iter()
            .find(|c| c.keyword == kw)
            .and_then(|c| c.comment.clone());
        out.push(OutCard {
            keyword: kw.to_string(),
            value,
            comment,
        });
    }
    out
}

/// Format one 80-byte fixed-format card (FITS 4.0 §4.1.2).
///
/// Keyword left justified and upper-cased in columns 1-8; `= ` in 9-10; strings
/// quoted from column 11 and padded to at least 8 characters; numeric and logical
/// values right justified to column 30; the comment follows as ` / …`.
///
/// A value that will not fit is an error rather than a truncation — silently
/// shortening an `OBJECT` name inside a master's provenance is the kind of bug
/// that surfaces months later. A *comment* that will not fit is dropped, since it
/// carries no data.
fn format_card(card: &OutCard) -> Result<[u8; CARD_SIZE], FitsError> {
    let mut buf = [b' '; CARD_SIZE];
    let keyword = card.keyword.to_ascii_uppercase();
    if keyword.len() > 8 || !keyword.is_ascii() {
        return Err(FitsError::KeywordTooLong(keyword));
    }
    buf[..keyword.len()].copy_from_slice(keyword.as_bytes());

    if let CardValue::Text(text) = &card.value {
        let text = text.trim_end();
        if !text.is_ascii() || text.len() > CARD_SIZE - 8 {
            return Err(FitsError::CardTooLong(keyword));
        }
        buf[8..8 + text.len()].copy_from_slice(text.as_bytes());
        return Ok(buf);
    }

    buf[8] = b'=';

    let (rendered, left_justified) = match &card.value {
        CardValue::Str(s) => (format_string_value(s)?, true),
        CardValue::Int(i) => (i.to_string(), false),
        CardValue::Float(f) => (format_float_value(*f)?, false),
        CardValue::Bool(b) => ((if *b { "T" } else { "F" }).to_string(), false),
        CardValue::Text(_) => unreachable!("handled above"),
    };
    if !rendered.is_ascii() {
        return Err(FitsError::CardTooLong(keyword));
    }

    // Column 11 is index 10; the conventional value field ends at column 30
    // (index 29). Anything longer simply runs on, which is legal.
    let start = if left_justified || rendered.len() > 20 {
        10
    } else {
        30 - rendered.len()
    };
    let end = start + rendered.len();
    if end > CARD_SIZE {
        return Err(FitsError::CardTooLong(keyword));
    }
    buf[start..end].copy_from_slice(rendered.as_bytes());

    if let Some(comment) = card.comment.as_deref() {
        let comment = comment.trim();
        // ` / ` plus at least one character, or there is no point.
        if comment.is_ascii() && !comment.is_empty() && end + 4 <= CARD_SIZE {
            let room = CARD_SIZE - end - 3;
            let text = &comment[..room.min(comment.len())];
            buf[end + 1] = b'/';
            buf[end + 3..end + 3 + text.len()].copy_from_slice(text.as_bytes());
        }
    }

    Ok(buf)
}

/// Quote a string value, doubling any embedded quote.
///
/// The 8-character minimum is the convention every reader expects, and it is what
/// makes `parse_value_and_comment`'s trailing-space trim safe to rely on.
fn format_string_value(s: &str) -> Result<String, FitsError> {
    let escaped = s.replace('\'', "''");
    let padded = if escaped.len() < 8 {
        format!("{escaped:<8}")
    } else {
        escaped
    };
    Ok(format!("'{padded}'"))
}

/// Render a float so that parsing it back gives the same value.
///
/// Rust's `{:?}` is the shortest round-trip representation and switches to
/// exponent form for extreme magnitudes, which is exactly the trade FITS wants.
/// The mantissa gets a decimal point put back where Rust omitted it, because a
/// bare `1E-30` is an integer-with-exponent to a strict reader.
fn format_float_value(v: f64) -> Result<String, FitsError> {
    if !v.is_finite() {
        return Err(FitsError::UnrepresentableValue(v));
    }
    let s = format!("{v:?}");
    let s = s.to_ascii_uppercase();
    Ok(match s.split_once('E') {
        Some((mantissa, exponent)) => {
            let mantissa = if mantissa.contains('.') {
                mantissa.to_string()
            } else {
                format!("{mantissa}.0")
            };
            let exponent = if exponent.starts_with('-') {
                exponent.to_string()
            } else {
                format!("+{exponent}")
            };
            format!("{mantissa}E{exponent}")
        }
        None => s,
    })
}

/// Rewrite a FITS file's header with extra cards added, leaving the pixels
/// untouched.
///
/// # Why bytes rather than a re-encode
///
/// The obvious way to produce a stamped copy of a master is to read its pixels,
/// add the cards and call [`write_image`]. That is wrong in two ways that matter.
/// It re-encodes the data unit — for a `BITPIX = 16` master with a `BZERO` that
/// means a float round-trip and a re-quantization of somebody's calibration
/// frame — and it can only re-emit the cards the caller thought to carry, so
/// everything the original recorded about how it was built (`NCOMBINE`,
/// `HISTORY`, the stacking parameters) quietly disappears.
///
/// So this works on the file as bytes. Every source card is copied verbatim from
/// the original 80-column record, the data unit is appended unchanged, and the
/// only thing that differs is the cards named in `extra` — which replace a source
/// card of the same keyword if there is one, and are otherwise appended before
/// `END`. Reserved structural keywords in `extra` are ignored, since changing
/// `BITPIX` here would describe pixels that were not rewritten.
///
/// The result is deterministic: same input bytes and same `extra` give the same
/// output bytes, which is what lets a copy be content-addressed like anything
/// else this crate writes.
pub fn restamp_header(
    bytes: &[u8],
    data_offset: usize,
    extra: &[OutCard],
) -> Result<Vec<u8>, FitsError> {
    if data_offset > bytes.len() || data_offset % BLOCK_SIZE != 0 {
        return Err(FitsError::TooShort(bytes.len()));
    }

    let replaced: Vec<String> = extra
        .iter()
        .map(|c| c.keyword.to_ascii_uppercase())
        .filter(|k| !RESERVED_KEYWORDS.contains(&k.as_str()))
        .collect();

    let mut out: Vec<u8> = Vec::with_capacity(bytes.len() + BLOCK_SIZE);
    // A CONTINUE card carries the tail of the value above it, so dropping a
    // replaced card has to drop its continuations too — otherwise the fragments
    // reattach to whatever card ends up above them.
    let mut dropping_continuations = false;
    for card in bytes[..data_offset].chunks_exact(CARD_SIZE) {
        let raw = String::from_utf8_lossy(card);
        let keyword = raw[..8.min(raw.len())].trim().to_ascii_uppercase();
        // END and the blank filler after it are re-emitted below, once the added
        // cards are in.
        if keyword == "END" {
            break;
        }
        if keyword.is_empty() && raw.trim().is_empty() {
            continue;
        }
        if keyword == "CONTINUE" && dropping_continuations {
            continue;
        }
        dropping_continuations = replaced.iter().any(|k| *k == keyword);
        if dropping_continuations {
            continue;
        }
        out.extend_from_slice(card);
    }

    for card in extra {
        let keyword = card.keyword.to_ascii_uppercase();
        if RESERVED_KEYWORDS.contains(&keyword.as_str()) {
            continue;
        }
        out.extend_from_slice(&format_card(card)?);
    }

    let mut end = [b' '; CARD_SIZE];
    end[..3].copy_from_slice(b"END");
    out.extend_from_slice(&end);
    while out.len() % BLOCK_SIZE != 0 {
        out.push(b' ');
    }

    out.extend_from_slice(&bytes[data_offset..]);
    Ok(out)
}

/// Build the padded header blocks for a 2-D image HDU.
///
/// `extra` is appended after the mandatory cards in the order given. Cards whose
/// keyword is in [`RESERVED_KEYWORDS`] are dropped rather than rejected, because
/// the caller is usually forwarding a whole source header and should not have to
/// filter it twice.
pub fn write_header(
    width: usize,
    height: usize,
    format: SampleFormat,
    extra: &[OutCard],
) -> Result<Vec<u8>, FitsError> {
    let mut cards = vec![
        OutCard::bool("SIMPLE", true).with_comment("conforms to FITS standard"),
        OutCard::int("BITPIX", format.bitpix().code()),
        OutCard::int("NAXIS", 2),
        OutCard::int("NAXIS1", width as i64),
        OutCard::int("NAXIS2", height as i64),
    ];
    if format == SampleFormat::U16 {
        cards.push(OutCard::float("BZERO", 32768.0).with_comment("unsigned 16-bit offset"));
        cards.push(OutCard::float("BSCALE", 1.0));
    }
    for card in extra {
        let keyword = card.keyword.to_ascii_uppercase();
        if RESERVED_KEYWORDS.contains(&keyword.as_str()) {
            continue;
        }
        cards.push(card.clone());
    }

    let mut out = Vec::with_capacity((cards.len() + 1) * CARD_SIZE + BLOCK_SIZE);
    for card in &cards {
        out.extend_from_slice(&format_card(card)?);
    }
    let mut end = [b' '; CARD_SIZE];
    end[..3].copy_from_slice(b"END");
    out.extend_from_slice(&end);
    // Headers pad with spaces; only the data unit pads with zeros.
    while out.len() % BLOCK_SIZE != 0 {
        out.push(b' ');
    }
    Ok(out)
}

/// Append `data` as big-endian samples of `format`. Does not pad — call
/// [`pad_to_block`] once the last strip has been written.
///
/// Returns how many samples had to be clamped, which the caller surfaces as a
/// warning: a bias-subtracted master dark written as `U16` is centred near zero
/// and loses its entire lower half, and the user should hear about that rather
/// than discover it in the stack.
pub fn write_pixels(out: &mut Vec<u8>, data: &[f32], format: SampleFormat) -> u64 {
    let mut clamped = 0u64;
    match format {
        SampleFormat::F32 => {
            out.reserve(data.len() * 4);
            for &v in data {
                out.extend_from_slice(&v.to_be_bytes());
            }
        }
        SampleFormat::U16 => {
            out.reserve(data.len() * 2);
            for &v in data {
                // NaN is not orderable, so it is handled before the clamp rather
                // than by it; it becomes 0 and counts as clamped.
                let rounded = if v.is_nan() { f32::NAN } else { v.round() };
                let physical = if rounded.is_nan() {
                    clamped += 1;
                    0.0
                } else if rounded < 0.0 {
                    clamped += 1;
                    0.0
                } else if rounded > 65535.0 {
                    clamped += 1;
                    65535.0
                } else {
                    rounded
                };
                let raw = (physical - 32768.0) as i16;
                out.extend_from_slice(&raw.to_be_bytes());
            }
        }
    }
    clamped
}

/// Pad the data unit out to a whole 2880-byte block with zeros.
pub fn pad_to_block(out: &mut Vec<u8>) {
    while out.len() % BLOCK_SIZE != 0 {
        out.push(0);
    }
}

/// Header, pixels and padding in one buffer. Returns the buffer and the number of
/// clamped samples.
pub fn write_image(
    width: usize,
    height: usize,
    data: &[f32],
    format: SampleFormat,
    extra: &[OutCard],
) -> Result<(Vec<u8>, u64), FitsError> {
    if data.len() != width * height {
        return Err(FitsError::BufferSize {
            expected: width * height,
            found: data.len(),
        });
    }
    let mut out = write_header(width, height, format, extra)?;
    out.reserve(data.len() * format.bytes() + BLOCK_SIZE);
    let clamped = write_pixels(&mut out, data, format);
    pad_to_block(&mut out);
    Ok((out, clamped))
}

// ── Test helpers ─────────────────────────────────────────────────────────────

/// Build a valid FITS header block from `(keyword, value)` pairs.
///
/// Public because the server's integration tests need to synthesize files too,
/// and duplicating the padding rules there would be a second place to get them
/// wrong.
pub fn build_header_blocks(cards: &[(&str, &str)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (k, v) in cards {
        let card = if v.is_empty() {
            format!("{k:<80}")
        } else {
            format!("{:<8}= {:<70}", k, v)
        };
        out.extend_from_slice(&card.as_bytes()[..CARD_SIZE]);
    }
    out.extend_from_slice(format!("{:<80}", "END").as_bytes());
    while out.len() % BLOCK_SIZE != 0 {
        out.push(b' ');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_cards() -> Vec<(&'static str, &'static str)> {
        vec![
            ("SIMPLE", "T"),
            ("BITPIX", "16"),
            ("NAXIS", "2"),
            ("NAXIS1", "4"),
            ("NAXIS2", "2"),
            ("BZERO", "32768"),
            ("BSCALE", "1"),
        ]
    }

    #[test]
    fn parses_a_minimal_header() {
        let bytes = build_header_blocks(&minimal_cards());
        let h = parse_header(&bytes).unwrap();
        assert_eq!(h.get_i64("BITPIX"), Some(16));
        assert_eq!(h.get_i64("NAXIS1"), Some(4));
        assert_eq!(h.get_f64("BZERO"), Some(32768.0));
        assert_eq!(h.get_bool("SIMPLE"), Some(true));
        assert_eq!(h.data_offset, BLOCK_SIZE);
    }

    #[test]
    fn rejects_non_fits_input() {
        let bytes = vec![b'x'; BLOCK_SIZE];
        assert!(matches!(parse_header(&bytes), Err(FitsError::NotFits)));
    }

    #[test]
    fn rejects_short_input() {
        assert!(matches!(parse_header(b"SIMPLE"), Err(FitsError::TooShort(_))));
    }

    #[test]
    fn strips_quotes_and_trailing_padding_from_strings() {
        let mut cards = minimal_cards();
        cards.push(("OBJECT", "'M 31            '"));
        let bytes = build_header_blocks(&cards);
        let h = parse_header(&bytes).unwrap();
        assert_eq!(h.get("OBJECT"), Some("M 31"));
    }

    #[test]
    fn slash_inside_a_quoted_value_is_not_a_comment() {
        // A real-world filter name with a slash in it. Splitting naively on the
        // first '/' would truncate this to "Ha 3nm".
        let mut cards = minimal_cards();
        cards.push(("FILTER", "'Ha 3nm / 2in' / narrowband filter"));
        let bytes = build_header_blocks(&cards);
        let h = parse_header(&bytes).unwrap();
        assert_eq!(h.get("FILTER"), Some("Ha 3nm / 2in"));
        assert_eq!(
            h.cards.iter().find(|c| c.keyword == "FILTER").unwrap().comment,
            Some("narrowband filter".to_string())
        );
    }

    #[test]
    fn doubled_quote_is_a_literal_quote() {
        let mut cards = minimal_cards();
        cards.push(("TELESCOP", "'8'''"));
        let bytes = build_header_blocks(&cards);
        let h = parse_header(&bytes).unwrap();
        assert_eq!(h.get("TELESCOP"), Some("8'"));
    }

    #[test]
    fn numeric_comment_is_split_off() {
        let mut cards = minimal_cards();
        cards.push(("EXPTIME", "300.0 / seconds"));
        let bytes = build_header_blocks(&cards);
        let h = parse_header(&bytes).unwrap();
        assert_eq!(h.get_f64("EXPTIME"), Some(300.0));
    }

    #[test]
    fn comment_cards_keep_their_text_and_do_not_shadow_values() {
        let mut cards = minimal_cards();
        cards.push(("COMMENT", ""));
        let mut bytes = build_header_blocks(&cards);
        // Rewrite the COMMENT card with free text in columns 9-80.
        let comment_card = format!("{:<80}", "COMMENT  dew heater at 40%");
        let pos = cards.len() - 1;
        bytes[pos * CARD_SIZE..(pos + 1) * CARD_SIZE]
            .copy_from_slice(&comment_card.as_bytes()[..CARD_SIZE]);
        let h = parse_header(&bytes).unwrap();
        let c = h.cards.iter().find(|c| c.keyword == "COMMENT").unwrap();
        assert_eq!(c.value, None);
        assert_eq!(c.comment.as_deref(), Some("dew heater at 40%"));
    }

    #[test]
    fn continue_cards_join_a_long_string() {
        let mut cards = minimal_cards();
        cards.push(("OBJECT", "'a very long target name that &'"));
        cards.push(("CONTINUE", "'spills over two cards'"));
        let bytes = build_header_blocks(&cards);
        let h = parse_header(&bytes).unwrap();
        assert_eq!(
            h.get("OBJECT"),
            Some("a very long target name that spills over two cards")
        );
    }

    #[test]
    fn hierarch_keywords_are_flattened() {
        let mut cards = minimal_cards();
        let bytes_prefix = build_header_blocks(&cards);
        let _ = bytes_prefix;
        cards.push(("PLACEHLD", "0"));
        let mut bytes = build_header_blocks(&cards);
        let hier = format!("{:<80}", "HIERARCH ESO DET CHIP ID = 'ccd68'");
        let pos = cards.len() - 1;
        bytes[pos * CARD_SIZE..(pos + 1) * CARD_SIZE]
            .copy_from_slice(&hier.as_bytes()[..CARD_SIZE]);
        let h = parse_header(&bytes).unwrap();
        assert_eq!(h.get("ESO.DET.CHIP.ID"), Some("ccd68"));
    }

    #[test]
    fn fortran_d_exponent_parses() {
        assert_eq!(parse_f64("1.5D2"), Some(150.0));
        assert_eq!(parse_f64("1.5E2"), Some(150.0));
        assert_eq!(parse_f64("  -3.25  "), Some(-3.25));
        assert_eq!(parse_f64(""), None);
    }

    #[test]
    fn integer_written_as_float_still_parses() {
        // Some writers emit GAIN = 100.0 rather than GAIN = 100.
        assert_eq!(parse_i64("100.0"), Some(100));
        assert_eq!(parse_i64("100"), Some(100));
    }

    #[test]
    fn get_any_returns_the_first_present_keyword() {
        let mut cards = minimal_cards();
        cards.push(("EXPOSURE", "60.0"));
        let bytes = build_header_blocks(&cards);
        let h = parse_header(&bytes).unwrap();
        assert_eq!(h.get_any(&["EXPTIME", "EXPOSURE"]), Some(("EXPOSURE", "60.0")));
        assert_eq!(h.get_any(&["NOPE", "ALSONOPE"]), None);
    }

    #[test]
    fn unterminated_header_is_an_error_not_a_hang() {
        // A block full of valid-looking cards but no END.
        let card = format!("{:<8}= {:<70}", "FOO", "1");
        let mut bytes = Vec::new();
        for _ in 0..(MAX_HEADER_BLOCKS + 1) * (BLOCK_SIZE / CARD_SIZE) {
            bytes.extend_from_slice(&card.as_bytes()[..CARD_SIZE]);
        }
        bytes[..6].copy_from_slice(b"SIMPLE");
        assert!(matches!(
            parse_header(&bytes),
            Err(FitsError::UnterminatedHeader(_))
        ));
    }

    #[test]
    fn tile_compressed_files_are_refused_clearly() {
        let mut cards = minimal_cards();
        cards.push(("ZIMAGE", "T"));
        cards.push(("ZCMPTYPE", "'RICE_1'"));
        let bytes = build_header_blocks(&cards);
        let h = parse_header(&bytes).unwrap();
        assert!(matches!(image_spec(&h), Err(FitsError::TileCompressed)));
    }

    #[test]
    fn reads_unsigned_16bit_pixels_through_bzero() {
        let cards = minimal_cards();
        let mut bytes = build_header_blocks(&cards);
        // 4x2 image. Raw i16 -32768 maps to physical 0, and 0 maps to 32768.
        let raw: [i16; 8] = [-32768, -32767, 0, 32767, -32768, 0, 100, -100];
        for v in raw {
            bytes.extend_from_slice(&v.to_be_bytes());
        }
        let h = parse_header(&bytes).unwrap();
        let img = read_image(&bytes, &h).unwrap();
        assert_eq!(img.width(), 4);
        assert_eq!(img.height(), 2);
        assert_eq!(img.at(0, 0), 0.0);
        assert_eq!(img.at(1, 0), 1.0);
        assert_eq!(img.at(2, 0), 32768.0);
        assert_eq!(img.at(3, 0), 65535.0);
        assert_eq!(img.at(2, 1), 32868.0);
    }

    #[test]
    fn saturation_accounts_for_the_unsigned_offset() {
        let cards = minimal_cards();
        let bytes = build_header_blocks(&cards);
        let h = parse_header(&bytes).unwrap();
        let spec = image_spec(&h).unwrap();
        assert_eq!(spec.saturation_value(), 65535.0);
    }

    #[test]
    fn truncated_pixel_data_is_reported() {
        let cards = minimal_cards();
        let mut bytes = build_header_blocks(&cards);
        bytes.extend_from_slice(&[0u8; 4]); // needs 16 bytes for 4x2 i16
        let h = parse_header(&bytes).unwrap();
        assert!(matches!(
            read_image(&bytes, &h),
            Err(FitsError::TruncatedData { .. })
        ));
    }

    #[test]
    fn float_pixels_are_read_without_scaling_surprises() {
        let cards = vec![
            ("SIMPLE", "T"),
            ("BITPIX", "-32"),
            ("NAXIS", "2"),
            ("NAXIS1", "2"),
            ("NAXIS2", "1"),
        ];
        let mut bytes = build_header_blocks(&cards);
        bytes.extend_from_slice(&1.5f32.to_be_bytes());
        bytes.extend_from_slice(&(-2.25f32).to_be_bytes());
        let h = parse_header(&bytes).unwrap();
        let img = read_image(&bytes, &h).unwrap();
        assert_eq!(img.data, vec![1.5, -2.25]);
    }

    // ── Writing ──────────────────────────────────────────────────────────────

    /// Write, then read back with our own parser. Every writer test goes through
    /// this, because "the bytes look right" is a much weaker claim than "the
    /// reader that has to consume them agrees".
    fn round_trip(
        width: usize,
        height: usize,
        data: &[f32],
        format: SampleFormat,
        extra: &[OutCard],
    ) -> (Header, Image) {
        let (bytes, _) = write_image(width, height, data, format, extra).unwrap();
        assert_eq!(bytes.len() % BLOCK_SIZE, 0, "output is not block-aligned");
        let header = parse_header(&bytes).unwrap();
        let image = read_image(&bytes, &header).unwrap();
        (header, image)
    }

    #[test]
    fn a_written_f32_image_reads_back_identically() {
        // Deliberately awkward: signed zero, a subnormal-ish magnitude, and the
        // extremes. A writer that round-trips through a decimal string with too
        // few digits fails here and nowhere else.
        let data = vec![
            0.0f32,
            -0.0,
            1e-30,
            -12345.678,
            f32::MAX,
            f32::MIN,
            1.0 / 3.0,
        ];
        let (header, image) = round_trip(7, 1, &data, SampleFormat::F32, &[]);
        assert_eq!(header.get_i64("BITPIX"), Some(-32));
        assert_eq!(header.data_offset % BLOCK_SIZE, 0);
        assert_eq!(image.data, data);
        // No BZERO/BSCALE for float output: the samples are already physical.
        assert!(!header.contains("BZERO"));
    }

    #[test]
    fn a_written_u16_image_round_trips_through_bzero() {
        let data = vec![0.0f32, 1.0, 32767.0, 32768.0, 65535.0, 1234.0];
        let (header, image) = round_trip(3, 2, &data, SampleFormat::U16, &[]);
        assert_eq!(header.get_i64("BITPIX"), Some(16));
        assert_eq!(header.get_f64("BZERO"), Some(32768.0));
        assert_eq!(image.data, data);
        assert_eq!(image.spec.saturation_value(), 65535.0);
    }

    #[test]
    fn u16_output_clamps_out_of_range_samples_and_counts_them() {
        let data = vec![-500.0f32, 70000.0, f32::NAN, 100.0];
        let (bytes, clamped) = write_image(4, 1, &data, SampleFormat::U16, &[]).unwrap();
        assert_eq!(clamped, 3);
        let header = parse_header(&bytes).unwrap();
        let image = read_image(&bytes, &header).unwrap();
        // Clamped, never wrapped: -500 must not come back as 65036.
        assert_eq!(image.data, vec![0.0, 65535.0, 0.0, 100.0]);
    }

    #[test]
    fn every_output_is_a_multiple_of_2880() {
        // 1440 f32 samples is exactly two blocks; 1441 spills into a third and
        // must be padded.
        for pixels in [1usize, 1439, 1440, 1441, 5000] {
            let data = vec![1.0f32; pixels];
            let (bytes, _) = write_image(pixels, 1, &data, SampleFormat::F32, &[]).unwrap();
            assert_eq!(bytes.len() % BLOCK_SIZE, 0, "{pixels} samples");
        }
    }

    #[test]
    fn string_values_are_quoted_and_embedded_quotes_doubled() {
        let extra = vec![
            OutCard::str("TELESCOP", "8\""),
            OutCard::str("OBJECT", "O'Brien's 'Nebula'"),
            OutCard::str("FILTER", "Ha"),
        ];
        let (header, _) = round_trip(2, 1, &[1.0, 2.0], SampleFormat::F32, &extra);
        assert_eq!(header.get("TELESCOP"), Some("8\""));
        assert_eq!(header.get("OBJECT"), Some("O'Brien's 'Nebula'"));
        // Short values are padded to 8 characters inside the quotes; the reader
        // trims the padding back off.
        assert_eq!(header.get("FILTER"), Some("Ha"));
    }

    #[test]
    fn numeric_and_logical_values_round_trip_with_their_types() {
        let extra = vec![
            OutCard::int("GAIN", 100),
            OutCard::int("OFFSET", -30),
            OutCard::float("EXPTIME", 300.0),
            OutCard::float("SET-TEMP", -10.5),
            OutCard::float("XPIXSZ", 3.76),
            OutCard::bool("SWMODIFY", false),
        ];
        let (header, _) = round_trip(2, 1, &[1.0, 2.0], SampleFormat::F32, &extra);
        assert_eq!(header.get_i64("GAIN"), Some(100));
        assert_eq!(header.get_i64("OFFSET"), Some(-30));
        assert_eq!(header.get_f64("EXPTIME"), Some(300.0));
        assert_eq!(header.get_f64("SET-TEMP"), Some(-10.5));
        assert_eq!(header.get_f64("XPIXSZ"), Some(3.76));
        assert_eq!(header.get_bool("SWMODIFY"), Some(false));
    }

    #[test]
    fn extreme_floats_use_exponent_notation_and_survive() {
        let extra = vec![
            OutCard::float("TINY", 1e-30),
            OutCard::float("HUGE", 1.5e300),
        ];
        let (header, _) = round_trip(1, 1, &[0.0], SampleFormat::F32, &extra);
        assert_eq!(header.get_f64("TINY"), Some(1e-30));
        assert_eq!(header.get_f64("HUGE"), Some(1.5e300));
    }

    /// Stamping a header must keep the pixels bit-identical and keep every card
    /// the source had — that is the whole difference between a copy and a
    /// re-encode. And it must change the bytes, or a copy could never be filed
    /// alongside its original under a UNIQUE content hash.
    #[test]
    fn restamping_a_header_adds_cards_without_touching_the_pixels() {
        let mut cards = minimal_cards();
        cards.push(("INSTRUME", "'ZWO ASI2600MM Pro'"));
        cards.push(("NCOMBINE", "30"));
        cards.push(("HISTORY", ""));
        let pixels = [1.0f32, -2.5, 3.75, 4.0];
        let (original, _) = write_image(
            2,
            2,
            &pixels,
            SampleFormat::F32,
            &carry_cards(&parse_header(&build_header_blocks(&cards)).unwrap(), CARRY_ALWAYS)
                .into_iter()
                .chain([OutCard::int("NCOMBINE", 30)])
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let header = parse_header(&original).unwrap();

        let stamped = restamp_header(
            &original,
            header.data_offset,
            &[
                OutCard::int("SESSION", 12),
                OutCard::int("MSTRCOPY", 41),
                // Replaces the source's own card rather than duplicating it.
                OutCard::int("NCOMBINE", 99),
                // Reserved: describes pixels that were not rewritten.
                OutCard::int("BITPIX", 8),
            ],
        )
        .unwrap();

        let reparsed = parse_header(&stamped).unwrap();
        assert_eq!(reparsed.get_i64("SESSION"), Some(12));
        assert_eq!(reparsed.get_i64("MSTRCOPY"), Some(41));
        assert_eq!(reparsed.get_i64("NCOMBINE"), Some(99));
        assert_eq!(reparsed.get("INSTRUME"), Some("ZWO ASI2600MM Pro"));
        assert_eq!(reparsed.get_i64("BITPIX"), Some(-32), "BITPIX was rewritten");
        assert_eq!(
            reparsed.cards.iter().filter(|c| c.keyword == "NCOMBINE").count(),
            1,
            "the replaced card was duplicated instead of replaced"
        );

        let image = read_image(&stamped, &reparsed).unwrap();
        assert_eq!(image.data, pixels, "the pixels were re-encoded");
        assert_ne!(
            &original[..], &stamped[..],
            "a stamped copy must differ in bytes, or it cannot be content-addressed apart"
        );
    }

    #[test]
    fn bayer_pattern_and_roworder_survive_a_carry() {
        // The whole "calibrate in the CFA domain" decision rests on this: a
        // master or calibrated light that loses its mosaic description would be
        // debayered wrongly, or subtracted red-from-green.
        let mut cards = minimal_cards();
        cards.push(("BAYERPAT", "'RGGB'"));
        cards.push(("ROWORDER", "'BOTTOM-UP'"));
        cards.push(("XBINNING", "1"));
        cards.push(("INSTRUME", "'ZWO ASI2600MC Pro'"));
        let source = parse_header(&build_header_blocks(&cards)).unwrap();

        let carried = carry_cards(&source, CARRY_ALWAYS);
        let (header, _) = round_trip(2, 1, &[1.0, 2.0], SampleFormat::F32, &carried);

        assert_eq!(header.get("BAYERPAT"), Some("RGGB"));
        assert_eq!(header.get("ROWORDER"), Some("BOTTOM-UP"));
        assert_eq!(header.get_i64("XBINNING"), Some(1));
        assert_eq!(header.get("INSTRUME"), Some("ZWO ASI2600MC Pro"));
    }

    #[test]
    fn carrying_light_only_cards_keeps_a_plate_solve() {
        let mut cards = minimal_cards();
        cards.push(("CTYPE1", "'RA---TAN'"));
        cards.push(("CRVAL1", "10.6847"));
        cards.push(("CD1_1", "-0.000123"));
        cards.push(("OBJECT", "'M 31'"));
        let source = parse_header(&build_header_blocks(&cards)).unwrap();

        let carried = carry_cards(&source, CARRY_LIGHT_ONLY);
        let (header, _) = round_trip(2, 1, &[1.0, 2.0], SampleFormat::F32, &carried);

        assert_eq!(header.get("CTYPE1"), Some("RA---TAN"));
        assert_eq!(header.get_f64("CRVAL1"), Some(10.6847));
        assert_eq!(header.get_f64("CD1_1"), Some(-0.000123));
        assert_eq!(header.get("OBJECT"), Some("M 31"));
    }

    #[test]
    fn reserved_cards_from_the_source_do_not_shadow_the_written_geometry() {
        // Carrying a whole source header is the normal case, and that header
        // describes a *different* image. The writer's geometry has to win.
        let extra = vec![
            OutCard::int("NAXIS1", 99),
            OutCard::int("BITPIX", 8),
            OutCard::bool("ZIMAGE", true),
            OutCard::str("ZCMPTYPE", "RICE_1"),
            OutCard::int("GAIN", 100),
        ];
        let (header, image) = round_trip(2, 3, &[1.0; 6], SampleFormat::F32, &extra);
        assert_eq!(header.get_i64("NAXIS1"), Some(2));
        assert_eq!(header.get_i64("NAXIS2"), Some(3));
        assert_eq!(header.get_i64("BITPIX"), Some(-32));
        // Had ZIMAGE survived, image_spec would have refused the file outright.
        assert!(!header.contains("ZIMAGE"));
        assert_eq!(header.get_i64("GAIN"), Some(100));
        assert_eq!(image.spec.width, 2);
    }

    #[test]
    fn history_longer_than_a_card_is_split_not_truncated() {
        let text = "astro-manager stack v1: combine=mean reject=winsorized_sigma(3.00/3.00, \
                    iterations=3) norm=multiplicative pedestal=0 output=f32 frames=42";
        let cards = history_cards(text);
        assert!(cards.len() >= 2, "expected a split, got {cards:?}");

        let (header, _) = round_trip(1, 1, &[0.0], SampleFormat::F32, &cards);
        let rejoined = header
            .cards
            .iter()
            .filter(|c| c.keyword == "HISTORY")
            .filter_map(|c| c.comment.as_deref())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(rejoined, text);
    }

    #[test]
    fn a_history_line_with_no_whitespace_still_makes_progress() {
        let text = "x".repeat(200);
        let cards = history_cards(&text);
        assert_eq!(cards.len(), 3);
        let (header, _) = round_trip(1, 1, &[0.0], SampleFormat::F32, &cards);
        let rejoined = header
            .cards
            .iter()
            .filter(|c| c.keyword == "HISTORY")
            .filter_map(|c| c.comment.as_deref())
            .collect::<String>();
        assert_eq!(rejoined, text);
    }

    #[test]
    fn an_over_long_value_is_refused_rather_than_truncated() {
        let extra = vec![OutCard::str("OBJECT", "M".repeat(80))];
        assert!(matches!(
            write_header(1, 1, SampleFormat::F32, &extra),
            Err(FitsError::CardTooLong(_))
        ));
    }

    #[test]
    fn a_comment_that_does_not_fit_is_dropped_but_the_value_survives() {
        let extra =
            vec![OutCard::str("OBJECT", "M 31").with_comment(&"very wordy ".repeat(20))];
        let (header, _) = round_trip(1, 1, &[0.0], SampleFormat::F32, &extra);
        assert_eq!(header.get("OBJECT"), Some("M 31"));
    }

    #[test]
    fn writing_is_deterministic() {
        // `calibration_masters.content_hash` is UNIQUE, so identical inputs must
        // give identical bytes or every re-stack writes a second copy.
        let data = vec![1.5f32, 2.5, 3.5, 4.5];
        let extra = vec![OutCard::str("IMAGETYP", "Master Dark"), OutCard::int("STACKCNT", 42)];
        let (a, _) = write_image(2, 2, &data, SampleFormat::F32, &extra).unwrap();
        let (b, _) = write_image(2, 2, &data, SampleFormat::F32, &extra).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn a_written_file_carries_no_wall_clock() {
        let (bytes, _) = write_image(
            1,
            1,
            &[0.0],
            SampleFormat::F32,
            &[OutCard::str("DATE-OBS", "2026-07-21T21:04:11")],
        )
        .unwrap();
        let header = parse_header(&bytes).unwrap();
        // DATE is the "when was this file written" card; DATE-OBS is the source
        // frame's and is fine. Emitting DATE would break determinism.
        assert!(!header.contains("DATE"));
        assert_eq!(header.get("DATE-OBS"), Some("2026-07-21T21:04:11"));
    }

    // ── read_rows ────────────────────────────────────────────────────────────

    #[test]
    fn read_rows_agrees_with_read_image_on_every_bitpix() {
        for (bitpix, sample_bytes) in [(8i64, 1usize), (16, 2), (32, 4), (64, 8), (-32, 4), (-64, 8)]
        {
            let (w, h) = (5usize, 4usize);
            let mut bytes = build_header_blocks(&[
                ("SIMPLE", "T"),
                ("BITPIX", &bitpix.to_string()),
                ("NAXIS", "2"),
                ("NAXIS1", &w.to_string()),
                ("NAXIS2", &h.to_string()),
            ]);
            // Deterministic filler; the exact values do not matter, only that the
            // two code paths agree on them.
            for i in 0..(w * h * sample_bytes) {
                bytes.push((i % 251) as u8);
            }
            while bytes.len() % BLOCK_SIZE != 0 {
                bytes.push(0);
            }

            let header = parse_header(&bytes).unwrap();
            let whole = read_image(&bytes, &header).unwrap();

            // Read the same image one row at a time and reassemble it.
            let mut striped = vec![0f32; w * h];
            for y in 0..h {
                read_rows(&bytes, &header, y, y + 1, &mut striped[y * w..(y + 1) * w]).unwrap();
            }
            assert_eq!(striped, whole.data, "BITPIX={bitpix}");

            // And in one uneven strip, to catch an offset bug that a
            // row-at-a-time walk would hide.
            let mut middle = vec![0f32; w * 2];
            read_rows(&bytes, &header, 1, 3, &mut middle).unwrap();
            assert_eq!(middle, whole.data[w..3 * w], "BITPIX={bitpix}");
        }
    }

    #[test]
    fn read_rows_refuses_a_bad_range_or_buffer() {
        let mut bytes = build_header_blocks(&minimal_cards());
        bytes.extend(std::iter::repeat(0u8).take(BLOCK_SIZE));
        let header = parse_header(&bytes).unwrap();

        let mut buf = vec![0f32; 4];
        assert!(matches!(
            read_rows(&bytes, &header, 0, 9, &mut buf),
            Err(FitsError::RowRange { .. })
        ));
        assert!(matches!(
            read_rows(&bytes, &header, 1, 0, &mut buf),
            Err(FitsError::RowRange { .. })
        ));
        let mut wrong = vec![0f32; 3];
        assert!(matches!(
            read_rows(&bytes, &header, 0, 1, &mut wrong),
            Err(FitsError::BufferSize { .. })
        ));
    }

    #[test]
    fn a_truncated_file_is_caught_at_the_first_strip() {
        // The failure a stack has to catch early: a file that was never fully
        // written. Reading only its first row must still refuse.
        let mut bytes = build_header_blocks(&[
            ("SIMPLE", "T"),
            ("BITPIX", "16"),
            ("NAXIS", "2"),
            ("NAXIS1", "100"),
            ("NAXIS2", "100"),
        ]);
        bytes.extend(std::iter::repeat(0u8).take(BLOCK_SIZE));
        let header = parse_header(&bytes).unwrap();
        let mut row = vec![0f32; 100];
        assert!(matches!(
            read_rows(&bytes, &header, 0, 1, &mut row),
            Err(FitsError::TruncatedData { .. })
        ));
    }
}

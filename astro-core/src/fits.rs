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
//! decoded for frames we actually want to measure, via [`read_luminance`].
//!
//! # Read-only
//!
//! Nothing in the library writes FITS any more. The files it stores were
//! calibrated elsewhere and are kept byte-for-byte: their content hash is their
//! identity, and the library path and thumbnail both key on it.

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
    #[error("plane {plane} is outside an image of {planes} plane(s)")]
    PlaneRange { plane: usize, planes: usize },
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
    /// Third axis: 3 for a debayered colour image (what Siril and PixInsight
    /// write when asked to debayer during calibration), 1 for mono or CFA.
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

    /// Size of one plane of pixel data, in bytes.
    pub fn plane_bytes(&self) -> usize {
        self.width * self.height * self.bitpix.bytes()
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
    /// Row-major, `width * height` samples: one plane, or the mean of all of
    /// them when it came from [`read_luminance`].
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

/// Decode the first plane of the primary HDU into physical `f32` values.
pub fn read_image(bytes: &[u8], header: &Header) -> Result<Image, FitsError> {
    read_plane(bytes, header, 0)
}

/// Decode one plane of a (possibly) multi-plane image.
pub fn read_plane(bytes: &[u8], header: &Header, plane: usize) -> Result<Image, FitsError> {
    let spec = image_spec(header)?;
    if plane >= spec.planes {
        return Err(FitsError::PlaneRange {
            plane,
            planes: spec.planes,
        });
    }
    let mut data = vec![0f32; spec.width * spec.height];
    let offset = header.data_offset + plane * spec.plane_bytes();
    read_rows_with_spec(bytes, offset, &spec, 0, spec.height, &mut data)?;
    Ok(Image { spec, data })
}

/// Decode the image as a single luminance channel: the plane itself for mono
/// or CFA data, the mean of the planes for a debayered colour image.
///
/// The thumbnail and the star detector work from one channel. For colour data
/// the first plane is red — the weakest and most gradient-prone channel of a
/// typical sky — so averaging is worth the extra reads. Truncation is checked
/// against the whole data unit up front, so a colour file missing its blue
/// plane is refused rather than half-read.
pub fn read_luminance(bytes: &[u8], header: &Header) -> Result<Image, FitsError> {
    let spec = image_spec(header)?;
    let available = bytes.len().saturating_sub(header.data_offset);
    if available < spec.data_bytes() {
        return Err(FitsError::TruncatedData {
            expected: spec.data_bytes(),
            found: available,
        });
    }
    let mut image = read_plane(bytes, header, 0)?;
    if spec.planes > 1 {
        let mut plane = vec![0f32; spec.width * spec.height];
        for p in 1..spec.planes {
            let offset = header.data_offset + p * spec.plane_bytes();
            read_rows_with_spec(bytes, offset, &spec, 0, spec.height, &mut plane)?;
            for (acc, v) in image.data.iter_mut().zip(&plane) {
                *acc += *v;
            }
        }
        let n = spec.planes as f32;
        for v in &mut image.data {
            *v /= n;
        }
    }
    Ok(image)
}

/// Whether another HDU follows the primary one.
///
/// Siril's "FITS sequence" output packs every sub into one file as a chain of
/// image extensions; reading the primary HDU alone would archive the first sub
/// and silently lose the rest. `bytes` must reach past the primary data unit —
/// a header-only prefix always answers `false`.
pub fn has_trailing_hdu(bytes: &[u8], header: &Header) -> bool {
    let Ok(spec) = image_spec(header) else {
        return false;
    };
    let data_end = header.data_offset + spec.data_bytes();
    let next = data_end.div_ceil(BLOCK_SIZE) * BLOCK_SIZE;
    bytes
        .get(next..next + 8)
        .is_some_and(|k| k == b"XTENSION")
}

/// Decode rows `[y0, y1)` of the primary HDU's first plane into `out`, which
/// must hold exactly `(y1 - y0) * width` samples.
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

/// [`read_rows`] with the geometry already in hand, reading the plane that
/// starts at `data_offset`.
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

    // Truncation is judged against the whole plane, not just the requested
    // strip: a file missing its last row is broken however little of it we read.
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
        // A file that was never fully written. Reading only its first row must
        // still refuse.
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

    // ── Planes and extensions ────────────────────────────────────────────────

    /// A 2x1 float image with `planes` planes, plane `p` filled with `p + 1`.
    fn planar(planes: usize) -> Vec<u8> {
        let naxis = if planes > 1 { "3" } else { "2" };
        let planes_s = planes.to_string();
        let mut cards = vec![
            ("SIMPLE", "T"),
            ("BITPIX", "-32"),
            ("NAXIS", naxis),
            ("NAXIS1", "2"),
            ("NAXIS2", "1"),
        ];
        if planes > 1 {
            cards.push(("NAXIS3", planes_s.as_str()));
        }
        let mut bytes = build_header_blocks(&cards);
        for p in 0..planes {
            for _ in 0..2 {
                bytes.extend_from_slice(&((p + 1) as f32).to_be_bytes());
            }
        }
        while bytes.len() % BLOCK_SIZE != 0 {
            bytes.push(0);
        }
        bytes
    }

    #[test]
    fn luminance_of_a_colour_image_is_the_mean_of_its_planes() {
        let bytes = planar(3);
        let h = parse_header(&bytes).unwrap();
        assert_eq!(read_image(&bytes, &h).unwrap().data, vec![1.0, 1.0]);
        assert_eq!(read_plane(&bytes, &h, 2).unwrap().data, vec![3.0, 3.0]);
        assert_eq!(read_luminance(&bytes, &h).unwrap().data, vec![2.0, 2.0]);
        assert!(matches!(
            read_plane(&bytes, &h, 3),
            Err(FitsError::PlaneRange { .. })
        ));
    }

    #[test]
    fn luminance_of_a_mono_image_is_the_image() {
        let bytes = planar(1);
        let h = parse_header(&bytes).unwrap();
        assert_eq!(read_luminance(&bytes, &h).unwrap().data, vec![1.0, 1.0]);
    }

    #[test]
    fn a_colour_image_missing_a_plane_is_refused() {
        let mut bytes = planar(3);
        let h = parse_header(&bytes).unwrap();
        bytes.truncate(h.data_offset + 2 * 4 * 2);
        assert!(matches!(
            read_luminance(&bytes, &h),
            Err(FitsError::TruncatedData { .. })
        ));
    }

    #[test]
    fn a_trailing_extension_is_detected() {
        let mut bytes = planar(1);
        let h = parse_header(&bytes).unwrap();
        assert!(!has_trailing_hdu(&bytes, &h));
        bytes.extend(build_header_blocks(&[
            ("XTENSION", "'IMAGE   '"),
            ("BITPIX", "-32"),
            ("NAXIS", "2"),
        ]));
        assert!(has_trailing_hdu(&bytes, &h));
    }
}

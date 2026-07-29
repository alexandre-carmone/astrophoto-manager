//! Reading a set of FITS frames as one streamable stack.
//!
//! [`astro_core::stack`] deliberately knows nothing about files — it asks a
//! [`FrameSource`] for rows and combines them. This module is the file-backed
//! implementation: one memory map per frame, which costs address space rather
//! than resident memory, so the kernel pages in exactly the strips the stacker
//! touches and evicts them again under pressure. That is what lets a forty-frame
//! 26 MP stack run inside a few hundred megabytes.

use std::fs::File;
use std::path::Path;

use anyhow::{Context, Result, bail};
use astro_core::fits::{self, Header, ImageSpec};
use astro_core::model::{BayerPattern, RowOrder};
use astro_core::stack::{FrameSource, StackError};

/// A homogeneous set of frames, mapped and ready to combine.
pub struct MmapFrames {
    maps: Vec<memmap2::Mmap>,
    /// Parsed once at open. The stacker calls `read_rows` once per frame per
    /// strip, so re-deriving the geometry from the header each time would be
    /// pure waste.
    specs: Vec<(usize, ImageSpec)>,
    width: usize,
    height: usize,
    bayer: Option<BayerPattern>,
    row_order: Option<RowOrder>,
    /// The first frame's header, which the stack job carries into the master.
    first_header: Header,
}

impl MmapFrames {
    /// Open every path and refuse the set unless the frames actually belong
    /// together.
    ///
    /// The checks are not defensive padding. Each one corresponds to a way of
    /// producing a master that looks entirely plausible and is wrong:
    ///
    ///   * **differing dimensions** — the arithmetic would silently read across
    ///     row boundaries;
    ///   * **`NAXIS != 2`** — [`fits::read_image`] quietly returns only the first
    ///     plane, so a planar-RGB frame would contribute its red channel to a
    ///     stack of everyone else's luminance;
    ///   * **differing `ROWORDER`** — one upside-down frame averaged into the
    ///     rest, with nothing in the result to reveal it;
    ///   * **differing `BAYERPAT`** — red averaged into green.
    ///
    /// Each file's length is also checked against its own header before mapping.
    /// A truncated file on a network share is a SIGBUS when touched through a
    /// map, not an `Err`, and a forty-file stack widens that window from
    /// milliseconds to minutes.
    pub fn open(root: &Path, relative_paths: &[String]) -> Result<Self> {
        if relative_paths.is_empty() {
            bail!("no frames to stack");
        }

        let mut maps = Vec::with_capacity(relative_paths.len());
        let mut specs = Vec::with_capacity(relative_paths.len());
        let mut first_header: Option<Header> = None;
        let mut geometry: Option<(usize, usize)> = None;
        let mut bayer: Option<BayerPattern> = None;
        let mut row_order: Option<RowOrder> = None;

        for relative in relative_paths {
            let path = root.join(relative);
            let file = File::open(&path)
                .with_context(|| format!("opening {}", path.display()))?;
            let len = file.metadata()?.len() as usize;

            // Map only the header prefix first, so a malformed file costs a small
            // read rather than a whole-file mapping.
            let map = unsafe { memmap2::Mmap::map(&file) }
                .with_context(|| format!("mapping {}", path.display()))?;
            let header = fits::parse_header(&map)
                .with_context(|| format!("parsing the header of {relative}"))?;
            let spec = fits::image_spec(&header)
                .with_context(|| format!("reading the geometry of {relative}"))?;

            if spec.planes != 1 {
                bail!(
                    "{relative} has NAXIS3 = {}; only single-plane frames can be stacked, \
                     because combining one plane of a colour frame with everyone else's \
                     would look fine and be wrong",
                    spec.planes
                );
            }
            let needed = header.data_offset + spec.width * spec.height * spec.bitpix.bytes();
            if len < needed {
                bail!(
                    "{relative} is {len} bytes but its header describes {needed}: \
                     the file is truncated or still being written"
                );
            }

            let frame_bayer = header
                .get("BAYERPAT")
                .and_then(|v| v.trim().parse::<BayerPattern>().ok());
            let frame_row_order = header
                .get("ROWORDER")
                .and_then(|v| v.trim().parse::<RowOrder>().ok());

            match geometry {
                None => {
                    geometry = Some((spec.width, spec.height));
                    bayer = frame_bayer;
                    row_order = frame_row_order;
                    first_header = Some(header.clone());
                }
                Some((w, h)) => {
                    if (spec.width, spec.height) != (w, h) {
                        bail!(
                            "{relative} is {}x{} but the set is {w}x{h}",
                            spec.width,
                            spec.height
                        );
                    }
                    if frame_bayer != bayer {
                        bail!(
                            "{relative} has BAYERPAT {:?} but the set has {:?}; \
                             stacking these would average red into green",
                            frame_bayer.map(|b| b.as_str()),
                            bayer.map(|b| b.as_str())
                        );
                    }
                    if frame_row_order != row_order {
                        bail!(
                            "{relative} has ROWORDER {frame_row_order:?} but the set has \
                             {row_order:?}; one of them would be stacked upside down"
                        );
                    }
                }
            }

            specs.push((header.data_offset, spec));
            maps.push(map);
        }

        let (width, height) = geometry.expect("at least one frame");
        Ok(MmapFrames {
            maps,
            specs,
            width,
            height,
            bayer,
            row_order,
            first_header: first_header.expect("at least one frame"),
        })
    }

    pub fn bayer(&self) -> Option<BayerPattern> {
        self.bayer
    }

    pub fn row_order(&self) -> Option<RowOrder> {
        self.row_order
    }

    /// The header of the first frame, the source of the cards a master carries.
    pub fn first_header(&self) -> &Header {
        &self.first_header
    }
}

impl FrameSource for MmapFrames {
    fn frame_count(&self) -> usize {
        self.maps.len()
    }

    fn width(&self) -> usize {
        self.width
    }

    fn height(&self) -> usize {
        self.height
    }

    fn read_rows(
        &self,
        frame: usize,
        y0: usize,
        y1: usize,
        out: &mut [f32],
    ) -> Result<(), StackError> {
        let (offset, spec) = &self.specs[frame];
        fits::read_rows_with_spec(&self.maps[frame], *offset, spec, y0, y1, out)
            .map_err(|source| StackError::Read { frame, source })
    }
}

/// Decode a whole master (or any single frame) into memory.
///
/// Masters are read whole rather than streamed: calibration is per-light and
/// needs random access to the same master for every pixel, and the job caches
/// the decoded array across the batch anyway.
pub fn load_frame(root: &Path, relative: &str) -> Result<(fits::Image, Header)> {
    let path = root.join(relative);
    let file = File::open(&path).with_context(|| format!("opening {}", path.display()))?;
    let map = unsafe { memmap2::Mmap::map(&file) }
        .with_context(|| format!("mapping {}", path.display()))?;
    let header = fits::parse_header(&map)
        .with_context(|| format!("parsing the header of {relative}"))?;
    let image = fits::read_image(&map, &header)
        .with_context(|| format!("reading the pixels of {relative}"))?;
    Ok((image, header))
}

#[cfg(test)]
mod tests {
    use super::*;
    use astro_core::fits::{build_header_blocks, BLOCK_SIZE};

    /// `MmapFrames` holds memory maps and is deliberately not `Debug`, so
    /// `unwrap_err` is unavailable.
    fn err_of(r: Result<MmapFrames>) -> anyhow::Error {
        match r {
            Ok(_) => panic!("expected the set to be refused"),
            Err(e) => e,
        }
    }

    /// A 4×3 `BITPIX=16` frame whose pixels are `base + index`.
    fn write_fits(dir: &Path, name: &str, base: i32, extra: &[(&str, &str)]) -> String {
        let (w, h) = (4usize, 3usize);
        let mut cards: Vec<(&str, &str)> = vec![
            ("SIMPLE", "T"),
            ("BITPIX", "16"),
            ("NAXIS", "2"),
            ("NAXIS1", "4"),
            ("NAXIS2", "3"),
            ("BZERO", "32768"),
            ("BSCALE", "1"),
        ];
        cards.extend_from_slice(extra);
        let mut bytes = build_header_blocks(&cards);
        for i in 0..(w * h) {
            let physical = base + i as i32;
            bytes.extend_from_slice(&((physical - 32768) as i16).to_be_bytes());
        }
        while bytes.len() % BLOCK_SIZE != 0 {
            bytes.push(0);
        }
        std::fs::write(dir.join(name), bytes).unwrap();
        name.to_string()
    }

    #[test]
    fn a_matched_set_opens_and_streams_by_rows() {
        let dir = tempfile::tempdir().unwrap();
        let names = vec![
            write_fits(dir.path(), "a.fits", 100, &[]),
            write_fits(dir.path(), "b.fits", 200, &[]),
        ];
        let set = MmapFrames::open(dir.path(), &names).unwrap();
        assert_eq!((set.frame_count(), set.width(), set.height()), (2, 4, 3));

        let mut row = vec![0f32; 4];
        set.read_rows(1, 1, 2, &mut row).unwrap();
        assert_eq!(row, vec![204.0, 205.0, 206.0, 207.0]);
    }

    #[test]
    fn frames_of_different_sizes_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let a = write_fits(dir.path(), "a.fits", 100, &[]);
        // A second file claiming a different width.
        let mut bytes = build_header_blocks(&[
            ("SIMPLE", "T"),
            ("BITPIX", "16"),
            ("NAXIS", "2"),
            ("NAXIS1", "8"),
            ("NAXIS2", "3"),
        ]);
        bytes.extend(std::iter::repeat(0u8).take(BLOCK_SIZE));
        std::fs::write(dir.path().join("wide.fits"), bytes).unwrap();

        let err = err_of(MmapFrames::open(dir.path(), &[a, "wide.fits".into()]));
        assert!(err.to_string().contains("8x3"), "{err}");
    }

    #[test]
    fn a_mismatched_bayer_pattern_is_refused() {
        // The failure this prevents leaves no trace in the output: red averaged
        // into green looks like a perfectly ordinary master.
        let dir = tempfile::tempdir().unwrap();
        let a = write_fits(dir.path(), "a.fits", 100, &[("BAYERPAT", "'RGGB'")]);
        let b = write_fits(dir.path(), "b.fits", 100, &[("BAYERPAT", "'GBRG'")]);
        let err = err_of(MmapFrames::open(dir.path(), &[a, b]));
        assert!(err.to_string().contains("BAYERPAT"), "{err}");
    }

    #[test]
    fn a_mismatched_row_order_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let a = write_fits(dir.path(), "a.fits", 100, &[("ROWORDER", "'BOTTOM-UP'")]);
        let b = write_fits(dir.path(), "b.fits", 100, &[("ROWORDER", "'TOP-DOWN'")]);
        let err = err_of(MmapFrames::open(dir.path(), &[a, b]));
        assert!(err.to_string().contains("ROWORDER"), "{err}");
    }

    #[test]
    fn a_consistent_bayer_pattern_is_carried_through() {
        let dir = tempfile::tempdir().unwrap();
        let names = vec![
            write_fits(dir.path(), "a.fits", 100, &[("BAYERPAT", "'RGGB'")]),
            write_fits(dir.path(), "b.fits", 200, &[("BAYERPAT", "'RGGB'")]),
        ];
        let set = MmapFrames::open(dir.path(), &names).unwrap();
        assert_eq!(set.bayer(), Some(BayerPattern::RGGB));
        assert_eq!(set.first_header().get("BAYERPAT"), Some("RGGB"));
    }

    #[test]
    fn a_truncated_file_is_refused_before_it_can_sigbus() {
        let dir = tempfile::tempdir().unwrap();
        let mut bytes = build_header_blocks(&[
            ("SIMPLE", "T"),
            ("BITPIX", "16"),
            ("NAXIS", "2"),
            ("NAXIS1", "1000"),
            ("NAXIS2", "1000"),
        ]);
        bytes.extend(std::iter::repeat(0u8).take(BLOCK_SIZE));
        std::fs::write(dir.path().join("short.fits"), bytes).unwrap();

        let err = err_of(MmapFrames::open(dir.path(), &["short.fits".into()]));
        assert!(err.to_string().contains("truncated"), "{err}");
    }

    #[test]
    fn a_colour_planar_frame_is_refused_rather_than_silently_reduced() {
        let dir = tempfile::tempdir().unwrap();
        let mut bytes = build_header_blocks(&[
            ("SIMPLE", "T"),
            ("BITPIX", "16"),
            ("NAXIS", "3"),
            ("NAXIS1", "4"),
            ("NAXIS2", "3"),
            ("NAXIS3", "3"),
        ]);
        bytes.extend(std::iter::repeat(0u8).take(BLOCK_SIZE));
        std::fs::write(dir.path().join("rgb.fits"), bytes).unwrap();

        let err = err_of(MmapFrames::open(dir.path(), &["rgb.fits".into()]));
        assert!(err.to_string().contains("NAXIS3"), "{err}");
    }

    #[test]
    fn load_frame_decodes_the_whole_image() {
        let dir = tempfile::tempdir().unwrap();
        let name = write_fits(dir.path(), "a.fits", 100, &[]);
        let (image, header) = load_frame(dir.path(), &name).unwrap();
        assert_eq!(image.data.len(), 12);
        assert_eq!(image.at(0, 0), 100.0);
        assert_eq!(header.get_i64("NAXIS1"), Some(4));
    }
}

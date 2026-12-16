//! PSF1 → PSF2 font conversion, done at compile time.
//!
//! `spleen-font` 0.2.0 ships its 8×16 face as a PSF1 file but reads the
//! PSF1 header with the mode and charsize bytes swapped. For
//! `spleen-8x16.psfu` (mode `0x03`, charsize `0x10`) it reports 3-row
//! glyphs with a 3-byte stride, so every glyph it returns is three rows of
//! some other glyph. Its PSF2 path is correct (the 16×32 face is PSF2), so
//! the kernel converts the 8×16 face to PSF2 in a `const` and hands the
//! converted bytes to `PSF2Font::new`.
//!
//! PSF1 layout: magic `36 04`, mode (byte 2), charsize (byte 3), then
//! 256 glyphs (512 if mode bit 0 is set) of `charsize` bytes, one byte
//! per row, 8 pixels wide. The optional Unicode table is dropped: the
//! kernel only looks up ASCII, which `spleen-font` maps straight to the
//! glyph index without the table.

/// PSF1 magic bytes.
pub const PSF1_MAGIC: [u8; 2] = [0x36, 0x04];
/// PSF2 magic bytes (little-endian `0x864ab572`).
pub const PSF2_MAGIC: [u8; 4] = [0x72, 0xb5, 0x4a, 0x86];
/// Size of the PSF2 header that `psf1_to_psf2` writes.
pub const PSF2_HEADER_LEN: usize = 32;

const PSF1_HEADER_LEN: usize = 4;
const PSF1_MODE_512: u8 = 0x01;

/// Glyph count and bytes per glyph of a PSF1 font.
///
/// # Panics
///
/// If `psf1` is not a PSF1 font or is shorter than its glyph data. In a
/// `const` context this is a compile error.
pub const fn psf1_geometry(psf1: &[u8]) -> (usize, usize) {
    assert!(
        psf1.len() >= PSF1_HEADER_LEN,
        "PSF1 font shorter than its header"
    );
    assert!(
        psf1[0] == PSF1_MAGIC[0] && psf1[1] == PSF1_MAGIC[1],
        "not a PSF1 font"
    );
    let glyphs = if psf1[2] & PSF1_MODE_512 != 0 {
        512
    } else {
        256
    };
    let charsize = psf1[3] as usize;
    assert!(charsize > 0, "PSF1 charsize is zero");
    assert!(
        psf1.len() >= PSF1_HEADER_LEN + glyphs * charsize,
        "PSF1 font shorter than its glyph data"
    );
    (glyphs, charsize)
}

/// Length of the PSF2 font that `psf1_to_psf2` makes from `psf1`.
pub const fn psf2_len_for_psf1(psf1: &[u8]) -> usize {
    let (glyphs, charsize) = psf1_geometry(psf1);
    PSF2_HEADER_LEN + glyphs * charsize
}

/// Convert a PSF1 font to PSF2 with no Unicode table.
///
/// `N` must equal `psf2_len_for_psf1(psf1)`.
///
/// # Panics
///
/// If `psf1` is not a valid PSF1 font or `N` is the wrong length. In a
/// `const` context this is a compile error.
pub const fn psf1_to_psf2<const N: usize>(psf1: &[u8]) -> [u8; N] {
    let (glyphs, charsize) = psf1_geometry(psf1);
    assert!(
        N == PSF2_HEADER_LEN + glyphs * charsize,
        "wrong PSF2 length"
    );

    let mut out = [0u8; N];
    let fields: [u32; 8] = [
        u32::from_le_bytes(PSF2_MAGIC),
        0,                      // version
        PSF2_HEADER_LEN as u32, // header size
        0,                      // flags: no Unicode table
        glyphs as u32,
        charsize as u32, // bytes per glyph
        charsize as u32, // height
        8,               // width
    ];
    let mut f = 0;
    while f < fields.len() {
        let b = fields[f].to_le_bytes();
        let mut i = 0;
        while i < 4 {
            out[f * 4 + i] = b[i];
            i += 1;
        }
        f += 1;
    }
    let mut i = 0;
    while i < glyphs * charsize {
        out[PSF2_HEADER_LEN + i] = psf1[PSF1_HEADER_LEN + i];
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 256-glyph, 4-row PSF1 font with a Unicode-table flag set and a
    /// trailing table, where glyph `g` row `r` is `g ^ r`.
    fn sample_psf1() -> [u8; 4 + 256 * 4 + 6] {
        let mut f = [0u8; 4 + 256 * 4 + 6];
        f[0] = 0x36;
        f[1] = 0x04;
        f[2] = 0x02; // Unicode table, 256 glyphs
        f[3] = 4;
        for g in 0..256 {
            for r in 0..4 {
                f[4 + g * 4 + r] = (g as u8) ^ (r as u8);
            }
        }
        f[4 + 256 * 4..].copy_from_slice(&[0x41, 0x00, 0xff, 0xff, 0x42, 0x00]);
        f
    }

    fn le(b: &[u8], i: usize) -> u32 {
        u32::from_le_bytes([b[i * 4], b[i * 4 + 1], b[i * 4 + 2], b[i * 4 + 3]])
    }

    #[test]
    fn geometry_reads_mode_then_charsize() {
        // spleen-8x16.psfu's header: mode 0x03 (512 glyphs + table),
        // charsize 0x10. Swapping the two bytes gives 256 glyphs of 3.
        let mut f = [0u8; 4 + 512 * 16];
        f[..4].copy_from_slice(&[0x36, 0x04, 0x03, 0x10]);
        assert_eq!(psf1_geometry(&f), (512, 16));
        assert_eq!(psf2_len_for_psf1(&f), 32 + 512 * 16);
    }

    #[test]
    fn converts_header_and_glyphs() {
        let src = sample_psf1();
        const N: usize = 32 + 256 * 4;
        assert_eq!(psf2_len_for_psf1(&src), N);
        let out: [u8; N] = psf1_to_psf2(&src);
        assert_eq!(out[..4], PSF2_MAGIC);
        assert_eq!(le(&out, 1), 0);
        assert_eq!(le(&out, 2), 32);
        assert_eq!(le(&out, 3), 0, "Unicode table is dropped");
        assert_eq!(le(&out, 4), 256);
        assert_eq!(le(&out, 5), 4);
        assert_eq!(le(&out, 6), 4);
        assert_eq!(le(&out, 7), 8);
        let a = 32 + (b'A' as usize) * 4;
        assert_eq!(out[a..a + 4], [0x41, 0x40, 0x43, 0x42]);
        assert_eq!(out[N - 4..], [0xff, 0xfe, 0xfd, 0xfc]);
    }

    #[test]
    #[should_panic(expected = "not a PSF1 font")]
    fn rejects_psf2_input() {
        let mut f = [0u8; 64];
        f[..4].copy_from_slice(&PSF2_MAGIC);
        let _ = psf1_geometry(&f);
    }

    #[test]
    #[should_panic(expected = "shorter than its glyph data")]
    fn rejects_truncated_font() {
        let f = [0x36, 0x04, 0x00, 0x10, 0, 0];
        let _ = psf1_geometry(&f);
    }

    #[test]
    #[should_panic(expected = "wrong PSF2 length")]
    fn rejects_wrong_output_length() {
        let src = sample_psf1();
        let _: [u8; 10] = psf1_to_psf2(&src);
    }
}

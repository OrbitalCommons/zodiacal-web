//! Decode uploaded image bytes (FITS, JPEG, PNG, TIFF) into an ndarray for plate solving.

use anyhow::{Context, Result};
use fitsio_pure::hdu::parse_fits;
use fitsio_pure::image::{image_dimensions, read_image_physical_f32};
use ndarray::Array2;

/// Decode raw file bytes into a grayscale f32 image array.
///
/// The file format is detected from the leading bytes:
/// - FITS files start with `SIMPLE  =`
/// - Otherwise, the `image` crate handles JPEG, PNG, and TIFF.
pub fn decode_image(bytes: &[u8]) -> Result<Array2<f32>> {
    if is_fits(bytes) {
        decode_fits(bytes)
    } else {
        decode_raster(bytes)
    }
}

/// Check whether bytes look like a FITS file (magic: "SIMPLE  =").
fn is_fits(bytes: &[u8]) -> bool {
    bytes.len() >= 9 && &bytes[..9] == b"SIMPLE  ="
}

/// Decode a FITS file from bytes using fitsio-pure.
///
/// Scans all HDUs for the first one with a 2D+ image (handles files where
/// the primary HDU is empty and the image is in an extension).
fn decode_fits(bytes: &[u8]) -> Result<Array2<f32>> {
    let fits = parse_fits(bytes).context("Failed to parse FITS")?;

    // Find the first HDU with at least 2 dimensions
    let hdu = fits
        .iter()
        .find(|h| image_dimensions(h).is_ok_and(|d| d.len() >= 2))
        .context("No 2D image HDU found in FITS file")?;

    let dims = image_dimensions(hdu).context("Failed to read FITS dimensions")?;

    // fitsio-pure preserves FITS axis order: [NAXIS1, NAXIS2, ...].
    // NAXIS1 (x/width) varies fastest in the pixel stream; ndarray uses (y, x).
    let (width, height) = (dims[0], dims[1]);
    let plane_size = width
        .checked_mul(height)
        .context("FITS plane size overflow")?;
    let mut pixels =
        read_image_physical_f32(bytes, hdu).context("Failed to read FITS physical image data")?;

    // Preserve the first-plane policy for cubes of any dimensionality.
    // The physical reader currently decodes the complete HDU before truncation.
    pixels.truncate(plane_size);

    Array2::from_shape_vec((height, width), pixels)
        .context("FITS pixel count does not match dimensions")
}

/// Decode JPEG, PNG, or TIFF using the `image` crate.
fn decode_raster(bytes: &[u8]) -> Result<Array2<f32>> {
    let img = image::load_from_memory(bytes).context("Failed to decode image")?;
    let gray = img.to_luma32f();
    let (width, height) = (gray.width() as usize, gray.height() as usize);
    let pixels = gray.into_raw();
    Array2::from_shape_vec((height, width), pixels)
        .context("Pixel count does not match image dimensions")
}

#[cfg(test)]
mod tests {
    use super::*;

    // Build FITS independently of the reader, including 2880-byte padding.
    fn fits_image(bitpix: i32, axes: &[usize], extra: &[(&str, &str)], data: &[u8]) -> Vec<u8> {
        let mut cards = vec![
            ("SIMPLE".to_owned(), "T".to_owned()),
            ("BITPIX".to_owned(), bitpix.to_string()),
            ("NAXIS".to_owned(), axes.len().to_string()),
        ];
        cards.extend(
            axes.iter()
                .enumerate()
                .map(|(i, n)| (format!("NAXIS{}", i + 1), n.to_string())),
        );
        cards.extend(
            extra
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned())),
        );
        let mut bytes = Vec::new();
        for (key, value) in cards {
            bytes.extend(format!("{key:<8}= {value:>20}{:50}", "").as_bytes());
        }
        bytes.extend(format!("{:80}", "END").as_bytes());
        bytes.resize(bytes.len().div_ceil(2880) * 2880, b' ');
        bytes.extend(data);
        bytes.resize(bytes.len().div_ceil(2880) * 2880, 0);
        bytes
    }

    #[test]
    fn unsigned_u16_scaling_and_axis_order() {
        let raw = [-32768_i16, -32767, -1, 0, 1, 32767];
        let data: Vec<_> = raw.into_iter().flat_map(i16::to_be_bytes).collect();
        let bytes = fits_image(16, &[3, 2], &[("BZERO", "32768")], &data);
        let image = decode_image(&bytes).unwrap();
        assert_eq!(image.shape(), &[2, 3]);
        assert_eq!(
            image.as_slice().unwrap(),
            &[0., 1., 32767., 32768., 32769., 65535.]
        );
        assert_eq!(image[[1, 0]], 32768.);
    }

    #[test]
    fn scaled_float_and_nan() {
        let data: Vec<_> = [1.5_f32, -2., f32::NAN, 4.]
            .into_iter()
            .flat_map(f32::to_be_bytes)
            .collect();
        let image = decode_fits(&fits_image(
            -32,
            &[2, 2],
            &[("BSCALE", "2.5"), ("BZERO", "10")],
            &data,
        ))
        .unwrap();
        assert_eq!(image[[0, 0]], 13.75);
        assert_eq!(image[[0, 1]], 5.);
        assert!(image[[1, 0]].is_nan());
        assert_eq!(image[[1, 1]], 20.);
    }

    #[test]
    fn blank_is_masked_before_scaling() {
        let data: Vec<_> = [-32768_i16, 0, 1, 2]
            .into_iter()
            .flat_map(i16::to_be_bytes)
            .collect();
        let image = decode_fits(&fits_image(
            16,
            &[2, 2],
            &[("BSCALE", "2"), ("BZERO", "32768"), ("BLANK", "-32768")],
            &data,
        ))
        .unwrap();
        assert!(image[[0, 0]].is_nan());
        assert_eq!(image[[0, 1]], 32768.);
        assert_eq!(image[[1, 1]], 32772.);
    }

    #[test]
    fn first_plane_of_four_dimensional_cube() {
        let data: Vec<_> = (0_i16..24).flat_map(i16::to_be_bytes).collect();
        let image = decode_fits(&fits_image(16, &[3, 2, 2, 2], &[], &data)).unwrap();
        assert_eq!(image.shape(), &[2, 3]);
        assert_eq!(image.as_slice().unwrap(), &[0., 1., 2., 3., 4., 5.]);
    }

    #[test]
    fn finds_image_extension_after_empty_primary() {
        let mut bytes = fits_image(8, &[], &[], &[]);
        let mut extension = fits_image(8, &[3, 2], &[], &[1, 2, 3, 4, 5, 6]);
        extension[..80].copy_from_slice(format!("{:<80}", "XTENSION= 'IMAGE   '").as_bytes());
        bytes.extend(extension);
        let image = decode_fits(&bytes).unwrap();
        assert_eq!(image.shape(), &[2, 3]);
        assert_eq!(image[[1, 2]], 6.);
    }

    #[test]
    fn blank_padding_does_not_poison_source_extraction() {
        use zodiacal::extraction::{extract_sources, ExtractionConfig};
        let mut raw = vec![-32768_i16; 32 * 32];
        for y in 8..24 {
            for x in 8..24 {
                raw[y * 32 + x] = 10;
            }
        }
        for y in 14..17 {
            for x in 14..17 {
                raw[y * 32 + x] = 100;
            }
        }
        let data: Vec<_> = raw.into_iter().flat_map(i16::to_be_bytes).collect();
        let image = decode_fits(&fits_image(16, &[32, 32], &[("BLANK", "-32768")], &data)).unwrap();
        for use_otsu in [false, true] {
            let config = ExtractionConfig {
                use_otsu,
                ..Default::default()
            };
            let sources = extract_sources(&image, &config);
            assert_eq!(sources.len(), 1);
            assert_eq!((sources[0].x(), sources[0].y()), (15., 15.));
            assert!(sources[0].flux().is_finite());
            assert!(extract_sources(&Array2::from_elem((32, 32), f32::NAN), &config).is_empty());
        }
    }

    #[test]
    fn is_fits_detects_magic() {
        let fits_header = b"SIMPLE  = T / Standard FITS";
        assert!(is_fits(fits_header));
    }

    #[test]
    fn is_fits_rejects_jpeg() {
        let jpeg_header = [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49];
        assert!(!is_fits(&jpeg_header));
    }

    #[test]
    fn is_fits_rejects_short() {
        assert!(!is_fits(b"SHORT"));
    }

    #[test]
    fn decode_raster_png() {
        // Create a minimal 2x2 grayscale PNG in memory
        use image::ImageEncoder;
        let mut buf = Vec::new();
        let encoder = image::codecs::png::PngEncoder::new(&mut buf);
        let pixels: Vec<u8> = vec![0, 128, 255, 64];
        encoder
            .write_image(&pixels, 2, 2, image::ExtendedColorType::L8)
            .unwrap();
        let result = decode_image(&buf).unwrap();
        assert_eq!(result.shape(), &[2, 2]);
    }
}

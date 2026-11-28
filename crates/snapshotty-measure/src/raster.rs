//! 8-bit sRGB RGBA pixel raster for fast 1D row and column edge scanning.

use crate::models::MeasurePixel;
use image::{DynamicImage, RgbaImage};
use std::fmt;

/// Errors returned when constructing a [`MeasureRaster`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MeasureRasterError {
    EmptyDimensions { width: i32, height: i32 },
    DimensionsOutOfRange { width: u32, height: u32 },
    InvalidStride { width: i32, bytes_per_row: usize },
    InsufficientBytes { expected: usize, actual: usize },
}

impl fmt::Display for MeasureRasterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyDimensions { width, height } => {
                write!(
                    f,
                    "raster dimensions must be positive, got {width}x{height}"
                )
            }
            Self::DimensionsOutOfRange { width, height } => {
                write!(f, "raster dimensions exceed i32::MAX: {width}x{height}")
            }
            Self::InvalidStride {
                width,
                bytes_per_row,
            } => {
                write!(
                    f,
                    "bytes_per_row ({bytes_per_row}) is smaller than width * 4 ({})",
                    (*width as usize) * 4
                )
            }
            Self::InsufficientBytes { expected, actual } => {
                write!(
                    f,
                    "insufficient RGBA byte buffer: expected at least {expected} bytes, got {actual}"
                )
            }
        }
    }
}

impl std::error::Error for MeasureRasterError {}

/// One snapshot stored as tightly packed (or strided) 8-bit sRGB RGBA bytes so edge scans walk
/// rows and columns with direct byte reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeasureRaster {
    pub width: i32,
    pub height: i32,
    pub bytes_per_row: usize,
    bytes: Vec<u8>,
}

impl MeasureRaster {
    /// Builds a raster from tightly packed 8-bit RGBA bytes (`width * height * 4` bytes).
    pub fn from_raw_rgba(
        width: i32,
        height: i32,
        bytes: Vec<u8>,
    ) -> Result<Self, MeasureRasterError> {
        if width <= 0 || height <= 0 {
            return Err(MeasureRasterError::EmptyDimensions { width, height });
        }
        let bytes_per_row =
            (width as usize)
                .checked_mul(4)
                .ok_or(MeasureRasterError::DimensionsOutOfRange {
                    width: width as u32,
                    height: height as u32,
                })?;
        Self::from_raw_rgba_with_stride(width, height, bytes_per_row, bytes)
    }

    /// Builds a raster from 8-bit RGBA bytes with an explicit row stride in bytes,
    /// premultiplying RGB channels by alpha so transparent pixels agree on edge deltas.
    pub fn from_raw_rgba_with_stride(
        width: i32,
        height: i32,
        bytes_per_row: usize,
        mut bytes: Vec<u8>,
    ) -> Result<Self, MeasureRasterError> {
        if width <= 0 || height <= 0 {
            return Err(MeasureRasterError::EmptyDimensions { width, height });
        }
        let min_row_bytes = (width as usize) * 4;
        if bytes_per_row < min_row_bytes {
            return Err(MeasureRasterError::InvalidStride {
                width,
                bytes_per_row,
            });
        }
        let expected = bytes_per_row.checked_mul(height as usize).ok_or(
            MeasureRasterError::DimensionsOutOfRange {
                width: width as u32,
                height: height as u32,
            },
        )?;
        if bytes.len() < expected {
            return Err(MeasureRasterError::InsufficientBytes {
                expected,
                actual: bytes.len(),
            });
        }
        for row in 0..(height as usize) {
            let row_start = row * bytes_per_row;
            for col in 0..(width as usize) {
                let idx = row_start + col * 4;
                let a = u16::from(bytes[idx + 3]);
                if a == 0 {
                    bytes[idx] = 0;
                    bytes[idx + 1] = 0;
                    bytes[idx + 2] = 0;
                } else if a < 255 {
                    bytes[idx] = ((u16::from(bytes[idx]) * a + 127) / 255) as u8;
                    bytes[idx + 1] = ((u16::from(bytes[idx + 1]) * a + 127) / 255) as u8;
                    bytes[idx + 2] = ((u16::from(bytes[idx + 2]) * a + 127) / 255) as u8;
                }
            }
        }
        Ok(Self {
            width,
            height,
            bytes_per_row,
            bytes,
        })
    }

    /// Builds a raster from an `image::RgbaImage`.
    pub fn from_rgba_image(image: RgbaImage) -> Result<Self, MeasureRasterError> {
        let w = image.width();
        let h = image.height();
        let width = i32::try_from(w).map_err(|_| MeasureRasterError::DimensionsOutOfRange {
            width: w,
            height: h,
        })?;
        let height = i32::try_from(h).map_err(|_| MeasureRasterError::DimensionsOutOfRange {
            width: w,
            height: h,
        })?;
        Self::from_raw_rgba(width, height, image.into_raw())
    }

    /// Builds a raster from any `image::DynamicImage` by converting to 8-bit RGBA.
    pub fn from_dynamic_image(image: &DynamicImage) -> Result<Self, MeasureRasterError> {
        Self::from_rgba_image(image.to_rgba8())
    }

    /// Largest per-channel difference between two pixels (top-left pixel coordinates).
    #[inline(always)]
    pub fn delta(&self, x1: i32, y1: i32, x2: i32, y2: i32) -> i32 {
        let a = (y1 as usize) * self.bytes_per_row + (x1 as usize) * 4;
        let b = (y2 as usize) * self.bytes_per_row + (x2 as usize) * 4;
        let dr = (i32::from(self.bytes[a]) - i32::from(self.bytes[b])).abs();
        let dg = (i32::from(self.bytes[a + 1]) - i32::from(self.bytes[b + 1])).abs();
        let db = (i32::from(self.bytes[a + 2]) - i32::from(self.bytes[b + 2])).abs();
        dr.max(dg).max(db)
    }

    /// One channel (`0` red, `1` green, `2` blue, `3` alpha) of a pixel in top-left coordinates.
    #[inline(always)]
    pub fn channel(&self, x: i32, y: i32, c: usize) -> i32 {
        i32::from(self.bytes[(y as usize) * self.bytes_per_row + (x as usize) * 4 + c])
    }

    /// Returns `true` if `pixel` falls inside the raster bounds.
    #[inline]
    pub fn contains(&self, pixel: MeasurePixel) -> bool {
        pixel.x >= 0 && pixel.y >= 0 && pixel.x < self.width && pixel.y < self.height
    }

    /// Raw RGBA byte slice for hot loops.
    #[inline]
    pub fn pixels(&self) -> &[u8] {
        &self.bytes
    }
}

impl TryFrom<RgbaImage> for MeasureRaster {
    type Error = MeasureRasterError;

    fn try_from(value: RgbaImage) -> Result<Self, Self::Error> {
        Self::from_rgba_image(value)
    }
}

impl TryFrom<DynamicImage> for MeasureRaster {
    type Error = MeasureRasterError;

    fn try_from(value: DynamicImage) -> Result<Self, Self::Error> {
        Self::from_dynamic_image(&value)
    }
}

impl TryFrom<&DynamicImage> for MeasureRaster {
    type Error = MeasureRasterError;

    fn try_from(value: &DynamicImage) -> Result<Self, Self::Error> {
        Self::from_dynamic_image(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{RgbImage, Rgba};

    #[test]
    fn constructs_from_rgba_and_dynamic_images() {
        let mut rgba = RgbaImage::new(4, 3);
        rgba.put_pixel(1, 2, Rgba([10, 20, 30, 255]));
        rgba.put_pixel(2, 2, Rgba([15, 35, 25, 255]));

        let raster = MeasureRaster::from_rgba_image(rgba).unwrap();
        assert_eq!(raster.width, 4);
        assert_eq!(raster.height, 3);
        assert_eq!(raster.bytes_per_row, 16);
        assert_eq!(raster.pixels().len(), 48);
        assert_eq!(raster.channel(1, 2, 0), 10);
        assert_eq!(raster.channel(1, 2, 1), 20);
        assert_eq!(raster.channel(1, 2, 2), 30);
        assert_eq!(raster.delta(1, 2, 2, 2), 15);
        assert!(raster.contains(MeasurePixel::new(0, 0)));
        assert!(raster.contains(MeasurePixel::new(3, 2)));
        assert!(!raster.contains(MeasurePixel::new(4, 2)));
        assert!(!raster.contains(MeasurePixel::new(-1, 0)));

        let rgb = RgbImage::from_pixel(3, 2, image::Rgb([100, 150, 200]));
        let dyn_img = DynamicImage::ImageRgb8(rgb);
        let dyn_raster = MeasureRaster::from_dynamic_image(&dyn_img).unwrap();
        assert_eq!(dyn_raster.channel(2, 1, 0), 100);
        assert_eq!(dyn_raster.channel(2, 1, 1), 150);
        assert_eq!(dyn_raster.channel(2, 1, 2), 200);
        assert_eq!(dyn_raster.channel(2, 1, 3), 255);
    }

    #[test]
    fn rejects_invalid_inputs() {
        assert!(matches!(
            MeasureRaster::from_raw_rgba(0, 4, vec![]),
            Err(MeasureRasterError::EmptyDimensions {
                width: 0,
                height: 4
            })
        ));
        assert!(matches!(
            MeasureRaster::from_raw_rgba(2, 2, vec![0; 12]),
            Err(MeasureRasterError::InsufficientBytes {
                expected: 16,
                actual: 12
            })
        ));
        assert!(matches!(
            MeasureRaster::from_raw_rgba_with_stride(2, 2, 4, vec![0; 16]),
            Err(MeasureRasterError::InvalidStride {
                width: 2,
                bytes_per_row: 4
            })
        ));
    }

    #[test]
    fn premultiplies_transparent_pixels_for_zero_edge_delta() {
        let mut rgba = RgbaImage::new(3, 1);
        rgba.put_pixel(0, 0, Rgba([255, 255, 255, 0]));
        rgba.put_pixel(1, 0, Rgba([0, 0, 0, 0]));
        rgba.put_pixel(2, 0, Rgba([200, 100, 50, 128]));
        let raster = MeasureRaster::from_rgba_image(rgba).unwrap();
        assert_eq!(raster.delta(0, 0, 1, 0), 0);
        assert_eq!(raster.channel(0, 0, 0), 0);
        assert_eq!(raster.channel(2, 0, 0), 100);
        assert_eq!(raster.channel(2, 0, 1), 50);
    }
}

//! Capture attachments while the caller still owns its source. External files
//! need only a bounded copy and a header check here. GTK requests thumbnails
//! from a worker which decodes and scales the captured bytes.
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Cursor, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use image::{
    ColorType, DynamicImage, ImageEncoder, ImageFormat, ImageReader, codecs::png::PngEncoder,
};
use zbus::zvariant::OwnedValue;

use super::{local_path, string_hint};

const MAX_IMAGE_DIMENSION: i32 = 2_048;
const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;

/// Never serialized or cached on disk. Pointer identity also distinguishes
/// successive images sent with the same notification ID and timestamp.
#[derive(Clone)]
pub struct TransientImage(Arc<[u8]>);

impl std::fmt::Debug for TransientImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransientImage")
            .field("bytes", &self.0.len())
            .finish()
    }
}

impl PartialEq for TransientImage {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for TransientImage {}

impl TransientImage {
    pub(crate) fn decode(&self) -> Result<DynamicImage> {
        decode(Cursor::new(&self.0[..]))
    }

    pub(super) fn len(&self) -> usize {
        self.0.len()
    }
}

pub(crate) fn decode_path(path: &Path) -> Result<DynamicImage> {
    decode(BufReader::new(File::open(path)?))
}

fn decode(input: impl std::io::BufRead + std::io::Seek) -> Result<DynamicImage> {
    let mut reader = ImageReader::new(input).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIMENSION as u32);
    limits.max_image_height = Some(MAX_IMAGE_DIMENSION as u32);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    Ok(reader.decode()?)
}

pub(super) struct Attachment {
    bytes: Vec<u8>,
    format: ImageFormat,
}

impl Attachment {
    pub(super) fn capture(hints: &mut HashMap<String, OwnedValue>) -> Result<Option<Self>> {
        for key in ["image-data", "image_data", "icon_data"] {
            if let Some(value) = hints.remove(key) {
                let tuple = value
                    .try_into()
                    .map_err(|_| anyhow!("invalid {key} hint"))?;
                return Self::raw(tuple).map(Some);
            }
        }
        for key in ["image-path", "image_path"] {
            if let Some(path) = string_hint(hints, key).and_then(local_path) {
                return Self::external(&path);
            }
        }
        Ok(None)
    }

    fn external(source: &Path) -> Result<Option<Self>> {
        match fs::metadata(source) {
            Ok(metadata) if !metadata.is_file() => return Ok(None),
            Ok(metadata) if metadata.len() > MAX_IMAGE_BYTES as u64 => {
                bail!("notification image exceeds the supported byte limit");
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).context("failed to inspect notification image"),
        }
        let mut bytes = Vec::new();
        File::open(source)?
            .take(MAX_IMAGE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_IMAGE_BYTES {
            bail!("notification image exceeds the supported byte limit");
        }
        let reader = ImageReader::new(Cursor::new(&bytes)).with_guessed_format()?;
        let format = reader
            .format()
            .context("unknown notification image format")?;
        let (width, height) = reader.into_dimensions()?;
        if width > MAX_IMAGE_DIMENSION as u32 || height > MAX_IMAGE_DIMENSION as u32 {
            bail!("notification image exceeds the supported dimensions");
        }
        Ok(Some(Self { bytes, format }))
    }

    fn raw(
        (width, height, rowstride, has_alpha, bits, channels, bytes): (
            i32,
            i32,
            i32,
            bool,
            i32,
            i32,
            Vec<u8>,
        ),
    ) -> Result<Self> {
        if !(1..=MAX_IMAGE_DIMENSION).contains(&width)
            || !(1..=MAX_IMAGE_DIMENSION).contains(&height)
            || bits != 8
            || !matches!((has_alpha, channels), (false, 3) | (true, 4))
            || bytes.len() > MAX_IMAGE_BYTES
        {
            bail!("raw notification image exceeds supported dimensions or format");
        }
        let packed_stride = width * channels;
        if rowstride < packed_stride {
            bail!("raw notification image rowstride is too small");
        }
        // Padding after the last row is optional.
        let required = rowstride
            .checked_mul(height - 1)
            .and_then(|n| n.checked_add(packed_stride))
            .context("notification image length overflow")?;
        if bytes.len() < required as usize {
            bail!("raw notification image data is truncated");
        }
        let mut packed = Vec::with_capacity((packed_stride * height) as usize);
        for row in bytes.chunks(rowstride as usize).take(height as usize) {
            packed.extend_from_slice(&row[..packed_stride as usize]);
        }
        let mut png = Vec::new();
        let color = if has_alpha {
            ColorType::Rgba8
        } else {
            ColorType::Rgb8
        };
        PngEncoder::new(&mut png).write_image(
            &packed,
            width as u32,
            height as u32,
            color.into(),
        )?;
        Ok(Self {
            bytes: png,
            format: ImageFormat::Png,
        })
    }

    pub(super) fn into_transient(self) -> TransientImage {
        TransientImage(self.bytes.into())
    }

    /// The immutable filename is also the cache key for the thumbnail worker.
    /// No row can mistake an image-only replacement for a timeout refresh.
    pub(super) fn store(self, cache_dir: &Path, id: u32) -> Result<PathBuf> {
        let revision = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let extension = self.format.extensions_str()[0];
        let path = cache_dir.join(format!("notification-{id}-{revision}.{extension}"));
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)?;
        if let Err(error) = file.write_all(&self.bytes) {
            let _ = fs::remove_file(&path);
            return Err(error).context("failed to cache notification image");
        }
        Ok(path)
    }
}

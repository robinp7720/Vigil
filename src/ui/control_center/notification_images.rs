//! One worker for all outputs. GTK only builds textures from finished RGBA
//! buffers. Cancelled rows stop waiting and queued requests become no-ops.
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::thread;

use gtk4::{gdk, glib};
use image::DynamicImage;

use super::{
    NotificationImagePresentation as Kind, NotificationPresentation as Presentation,
    notification_image_presentation,
};
use crate::{
    Notification,
    notifications::{TransientImage, decode_path},
};

const MAX_DECODED_BYTES: usize = 32 * 1024 * 1024;
const MAX_THUMBNAILS: usize = 32;

enum Source {
    File(PathBuf),
    Memory(TransientImage),
}

struct Request {
    source: Source,
    presentation: Presentation,
    reply: async_channel::Sender<Thumbnail>,
}

#[derive(Clone)]
struct Thumbnail {
    kind: Kind,
    width: i32,
    height: i32,
    rgba: glib::Bytes,
}

impl Thumbnail {
    fn picture(&self) -> gtk4::Picture {
        let texture = gdk::MemoryTexture::new(
            self.width,
            self.height,
            gdk::MemoryFormat::R8g8b8a8,
            &self.rgba,
            self.width as usize * 4,
        );
        gtk4::Picture::for_paintable(&texture)
    }
}

pub(super) fn load(
    item: &Notification,
    presentation: Presentation,
    done: impl FnOnce(Kind, gtk4::Picture) + 'static,
) -> Option<glib::JoinHandle<()>> {
    let source = if let Some(image) = item.transient_image.clone() {
        Source::Memory(image)
    } else {
        Source::File(item.image_path.clone()?)
    };
    static WORKER: OnceLock<async_channel::Sender<Request>> = OnceLock::new();
    let worker = WORKER.get_or_init(|| {
        let (sender, receiver) = async_channel::bounded::<Request>(8);
        thread::spawn(move || {
            let mut cache = Cache::default();
            while let Ok(request) = receiver.recv_blocking() {
                if request.reply.is_closed() {
                    continue;
                }
                if let Some(thumbnail) = cache.get(request.source, request.presentation) {
                    let _ = request.reply.try_send(thumbnail);
                }
            }
        });
        sender
    });
    Some(glib::spawn_future_local(async move {
        let (reply, result) = async_channel::bounded(1);
        let request = Request {
            source,
            presentation,
            reply,
        };
        if worker.send(request).await.is_ok()
            && let Ok(image) = result.recv().await
        {
            done(image.kind, image.picture());
        }
    }))
}

// Captured files are immutable and each replacement has a unique path. Keep
// recent originals for an inbox opened after the toast. Never cache transient
// pixels. The worker exclusively owns both queues, including their eviction.
#[derive(Default)]
struct Cache {
    decoded: VecDeque<(PathBuf, DynamicImage)>,
    thumbnails: VecDeque<(PathBuf, Presentation, Option<Thumbnail>)>,
}

impl Cache {
    fn get(&mut self, source: Source, presentation: Presentation) -> Option<Thumbnail> {
        let path = match source {
            Source::Memory(data) => return render(&data.decode().ok()?, presentation),
            Source::File(path) => path,
        };
        if let Some((_, _, image)) = self
            .thumbnails
            .iter()
            .find(|(file, size, _)| file == &path && *size == presentation)
        {
            return image.clone();
        }
        let decoded = if let Some((_, image)) = self.decoded.iter().find(|(file, _)| file == &path)
        {
            image
        } else {
            let image = decode_path(&path).ok()?;
            let mut bytes = self
                .decoded
                .iter()
                .map(|(_, image)| image.as_bytes().len())
                .sum::<usize>();
            while bytes + image.as_bytes().len() > MAX_DECODED_BYTES || self.decoded.len() >= 8 {
                let (_, evicted) = self.decoded.pop_front()?;
                bytes -= evicted.as_bytes().len();
            }
            self.decoded.push_back((path.clone(), image));
            &self.decoded.back()?.1
        };
        let thumbnail = render(decoded, presentation);
        if self.thumbnails.len() == MAX_THUMBNAILS {
            self.thumbnails.pop_front();
        }
        self.thumbnails
            .push_back((path, presentation, thumbnail.clone()));
        thumbnail
    }
}

fn render(image: &DynamicImage, presentation: Presentation) -> Option<Thumbnail> {
    let (w, h) = (image.width(), image.height());
    let kind = notification_image_presentation(w as i32, h as i32);
    let (width, height) = match (presentation, kind) {
        (Presentation::Toast { .. }, Kind::Avatar) => (40, 40),
        (Presentation::Inbox, Kind::Avatar) => (48, 48),
        (Presentation::Toast { stack_width }, Kind::WideMedia) => {
            (stack_width.saturating_sub(28).clamp(1, 1024), 120)
        }
        (Presentation::Inbox, _) => (410, 180),
        (Presentation::Toast { .. }, Kind::PortraitMedia) => return None,
    };
    let scaled = if kind == Kind::PortraitMedia {
        image.thumbnail(width, height)
    } else {
        // Crop first. Resizing a panoramic image to cover a box before
        // cropping can allocate a massive intermediate offscreen image.
        let crop_w = w.min((h * width / height).max(1));
        let crop_h = h.min((w * height / width).max(1));
        image
            .crop_imm((w - crop_w) / 2, (h - crop_h) / 2, crop_w, crop_h)
            .resize_exact(width, height, image::imageops::FilterType::Triangle)
    };
    let rgba = scaled.into_rgba8();
    Some(Thumbnail {
        kind,
        width: rgba.width() as i32,
        height: rgba.height() as i32,
        rgba: glib::Bytes::from_owned(rgba.into_raw()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reuses_capture_across_presentations_and_keys_toast_size_separately() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("revision.png");
        DynamicImage::new_rgba8(160, 90).save(&path).unwrap();
        let mut cache = Cache::default();
        for width in [400, 500, 400] {
            let image = cache
                .get(
                    Source::File(path.clone()),
                    Presentation::Toast { stack_width: width },
                )
                .unwrap();
            assert_eq!(image.width, width as i32 - 28);
            assert_eq!(image.height, 120);
        }
        std::fs::remove_file(&path).unwrap();
        let inbox = cache.get(Source::File(path), Presentation::Inbox).unwrap();
        assert_eq!((inbox.width, inbox.height), (410, 180));
        assert_eq!(cache.decoded.len(), 1);
        assert_eq!(cache.thumbnails.len(), 3);
    }

    #[test]
    fn thumbnails_bound_extreme_aspects_and_skip_portrait_toasts() {
        let toast = Presentation::Toast { stack_width: 400 };
        let portrait = DynamicImage::new_rgba8(1, 2048);
        assert!(render(&portrait, toast).is_none());
        let banner = render(&DynamicImage::new_rgba8(2048, 1), toast).unwrap();
        assert_eq!(banner.rgba.len(), 372 * 120 * 4);
        let avatar = render(&DynamicImage::new_rgba8(64, 64), toast).unwrap();
        assert_eq!((avatar.width, avatar.height), (40, 40));
    }
}

//! Transparent click-away surfaces for Quick Settings.
//!
//! GTK owns its own surfaces and buffers. A short-lived Wayland connection
//! lets us use a single transparent pixel on each output and stretch it to
//! the compositor's logical size, independent of resolution and scale.
use std::collections::BTreeMap;
use std::os::fd::{AsFd, AsRawFd};

use anyhow::{Context, Result, ensure};
use gtk4::glib;
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, WEnum,
    backend::WaylandError,
    delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer, wl_compositor, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool,
        wl_surface, wl_touch,
    },
};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{self as shell, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self as layer, ZwlrLayerSurfaceV1},
};

pub(super) struct DismissTargets(glib::Source);

impl Drop for DismissTargets {
    fn drop(&mut self) {
        // Removing the GLib source drops its queue and private connection,
        // releasing all layer surfaces and their input regions together.
        self.0.destroy();
    }
}

impl DismissTargets {
    pub(super) fn show(dismiss: impl Fn() + 'static) -> Result<Self> {
        let connection = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init::<Targets>(&connection)?;
        let qh = queue.handle();
        let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ())?;
        let pixel = tempfile::tempfile()?;
        pixel.set_len(4)?; // Zero-filled ARGB8888.
        let mut targets = Targets {
            compositor: globals.bind(&qh, 1..=1, ())?,
            shell: globals.bind(&qh, 1..=1, ())?,
            viewporter: globals.bind(&qh, 1..=1, ())?,
            pool: shm.create_pool(pixel.as_fd(), 4, &qh, ()),
            inputs: BTreeMap::new(),
            outputs: 0,
            dismiss: false,
        };
        for global in globals.contents().clone_list() {
            targets.bind(
                globals.registry(),
                &qh,
                global.name,
                &global.interface,
                global.version,
            );
        }
        ensure!(targets.outputs > 0, "no Wayland outputs available");
        // Finish input setup and commit configured targets before GTK maps the
        // panel. No timers, polling thread or separate event loop are needed.
        queue.roundtrip(&mut targets)?;
        ensure!(
            !targets.dismiss && !targets.inputs.is_empty(),
            "no active Wayland input seat"
        );
        queue.flush()?;

        let source = glib::source::unix_fd_add_local(
            queue.as_fd().as_raw_fd(),
            glib::IOCondition::IN | glib::IOCondition::HUP | glib::IOCondition::ERR,
            move |_, condition| {
                if condition.intersects(glib::IOCondition::HUP | glib::IOCondition::ERR)
                    || targets.dispatch(&mut queue).is_err()
                {
                    dismiss();
                    return glib::ControlFlow::Break;
                }
                if std::mem::take(&mut targets.dismiss) {
                    dismiss();
                }
                glib::ControlFlow::Continue
            },
        );
        let source = glib::MainContext::default()
            .find_source_by_id(&source)
            .context("register Quick Settings dismissal listener")?;
        Ok(Self(source))
    }
}

struct Targets {
    compositor: wl_compositor::WlCompositor,
    shell: ZwlrLayerShellV1,
    viewporter: wp_viewporter::WpViewporter,
    pool: wl_shm_pool::WlShmPool,
    inputs: BTreeMap<u32, Input>,
    outputs: usize,
    dismiss: bool,
}

#[derive(Default)]
struct Input {
    pointer: Option<wl_pointer::WlPointer>,
    touch: Option<wl_touch::WlTouch>,
}

struct Target {
    surface: wl_surface::WlSurface,
    viewport: wp_viewport::WpViewport,
    buffer: wl_buffer::WlBuffer,
}

impl Targets {
    fn dispatch(&mut self, queue: &mut EventQueue<Self>) -> Result<()> {
        if let Some(guard) = queue.prepare_read() {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error.into()),
            }
        }
        queue.dispatch_pending(self)?;
        queue.flush()?;
        Ok(())
    }

    fn bind(
        &mut self,
        registry: &wl_registry::WlRegistry,
        qh: &QueueHandle<Self>,
        name: u32,
        interface: &str,
        version: u32,
    ) {
        match interface {
            "wl_seat" if version >= 3 => {
                registry.bind::<wl_seat::WlSeat, _, _>(name, 3, qh, name);
            }
            "wl_output" => {
                let output = registry.bind::<wl_output::WlOutput, _, _>(name, 1, qh, ());
                let surface = self.compositor.create_surface(qh, ());
                let target = Target {
                    viewport: self.viewporter.get_viewport(&surface, qh, ()),
                    buffer: self
                        .pool
                        .create_buffer(0, 1, 1, 4, wl_shm::Format::Argb8888, qh, ()),
                    surface: surface.clone(),
                };
                // Top covers regular windows and the bar. Keeping the panel on
                // Overlay guarantees that even delayed configures stay below it.
                let layer = self.shell.get_layer_surface(
                    &surface,
                    Some(&output),
                    shell::Layer::Top,
                    "vigil-control-center".into(),
                    qh,
                    target,
                );
                layer.set_anchor(
                    layer::Anchor::Top
                        | layer::Anchor::Bottom
                        | layer::Anchor::Left
                        | layer::Anchor::Right,
                );
                layer.set_exclusive_zone(-1);
                layer.set_keyboard_interactivity(layer::KeyboardInteractivity::None);
                surface.commit();
                self.outputs += 1;
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Targets {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => state.bind(registry, qh, name, &interface, version),
            wl_registry::Event::GlobalRemove { name } => {
                state.inputs.remove(&name);
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, Target> for Targets {
    fn event(
        state: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: layer::Event,
        target: &Target,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            layer::Event::Configure {
                serial,
                width,
                height,
            } if width > 0 && height > 0 => {
                layer.ack_configure(serial);
                target.viewport.set_destination(width as i32, height as i32);
                target.surface.attach(Some(&target.buffer), 0, 0);
                target.surface.damage(0, 0, width as i32, height as i32);
                target.surface.commit();
            }
            layer::Event::Closed | layer::Event::Configure { .. } => state.dismiss = true,
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, u32> for Targets {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        name: &u32,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        {
            let input = state.inputs.entry(*name).or_default();
            if capabilities.contains(wl_seat::Capability::Pointer) {
                input
                    .pointer
                    .get_or_insert_with(|| seat.get_pointer(qh, ()));
            } else if let Some(pointer) = input.pointer.take() {
                pointer.release();
            }
            if capabilities.contains(wl_seat::Capability::Touch) {
                input.touch.get_or_insert_with(|| seat.get_touch(qh, ()));
            } else if let Some(touch) = input.touch.take() {
                touch.release();
            }
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for Targets {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(
            event,
            wl_pointer::Event::Button {
                state: WEnum::Value(wl_pointer::ButtonState::Pressed),
                ..
            }
        ) {
            state.dismiss = true;
        }
    }
}

impl Dispatch<wl_touch::WlTouch, ()> for Targets {
    fn event(
        state: &mut Self,
        _: &wl_touch::WlTouch,
        event: wl_touch::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_touch::Event::Down { .. }) {
            state.dismiss = true;
        }
    }
}

delegate_noop!(Targets: ignore wl_compositor::WlCompositor);
delegate_noop!(Targets: ignore wl_shm::WlShm);
delegate_noop!(Targets: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Targets: ignore wl_buffer::WlBuffer);
delegate_noop!(Targets: ignore wl_output::WlOutput);
delegate_noop!(Targets: ignore wl_surface::WlSurface);
delegate_noop!(Targets: ignore wp_viewporter::WpViewporter);
delegate_noop!(Targets: ignore wp_viewport::WpViewport);
delegate_noop!(Targets: ignore ZwlrLayerShellV1);

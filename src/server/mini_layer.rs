use super::*;
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::Layer,
    zwlr_layer_surface_v1::{Anchor, KeyboardInteractivity},
};

pub(super) use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::ZwlrLayerShellV1,
    zwlr_layer_surface_v1::{Event as LayerEvent, ZwlrLayerSurfaceV1},
};

#[derive(Debug)]
pub(super) struct MiniLayer {
    pub surface: ZwlrLayerSurfaceV1,
    pub configured: bool,
    geometry: Option<LayerGeometry>,
}

#[derive(Debug, PartialEq, Eq)]
struct LayerGeometry {
    left: i32,
    top: i32,
    width: u32,
    height: u32,
}

impl LayerGeometry {
    fn from_x11(dims: WindowDims, origin: WindowOutputOffset, scale: f64) -> Self {
        Self {
            left: ((f64::from(dims.x) - f64::from(origin.x)) / scale).round() as i32,
            top: ((f64::from(dims.y) - f64::from(origin.y)) / scale).round() as i32,
            width: (f64::from(dims.width) / scale).ceil().max(1.0) as u32,
            height: (f64::from(dims.height) / scale).ceil().max(1.0) as u32,
        }
    }
}

impl MiniLayer {
    pub fn set_geometry(&mut self, dims: WindowDims, origin: WindowOutputOffset, scale: f64) {
        let geometry = LayerGeometry::from_x11(dims, origin, scale);
        if self.geometry.as_ref() == Some(&geometry) {
            return;
        }
        self.surface.set_size(geometry.width, geometry.height);
        self.surface.set_margin(geometry.top, 0, 0, geometry.left);
        self.geometry = Some(geometry);
    }
}

impl<S: X11Selection + 'static> InnerServerState<S> {
    pub(super) fn create_mini_layer(
        &self,
        entity: Entity,
        parent: Option<x::Window>,
    ) -> Option<MiniLayer> {
        let shell = self.layer_shell.as_ref()?;
        let data = self.world.entity(entity).ok()?;
        let mut window = data.get::<&mut WindowData>()?;
        if !self.is_mini_candidate(&window.attrs) {
            return None;
        }
        let surface = data.get::<&client::wl_surface::WlSurface>()?;
        let mut scale = data.get::<&mut SurfaceScaleFactor>()?;
        let output = parent
            .and_then(|window| self.windows.get(&window))
            .and_then(|entity| self.world.get::<&OnOutput>(*entity).ok())
            .map(|output| output.0)
            .or_else(|| {
                self.world
                    .query::<&OutputDimensions>()
                    .iter()
                    .next()
                    .map(|(entity, _)| entity)
            });
        let output = output.and_then(|entity| self.world.entity(entity).ok());
        let output_surface = output.and_then(|output| output.get::<&client::wl_output::WlOutput>());
        if let Some(output) = output {
            if let Some(factor) = output.get::<&OutputScaleFactor>() {
                scale.0 = factor.get();
            }
            if let Some(dims) = output.get::<&OutputDimensions>() {
                window.output_offset = WindowOutputOffset {
                    x: dims.x - self.global_output_offset.x.value,
                    y: dims.y - self.global_output_offset.y.value,
                };
            }
        }
        let layer_surface = shell.get_layer_surface(
            &surface,
            output_surface.as_deref(),
            Layer::Overlay,
            "chatgpt-mini".into(),
            &self.qh,
            entity,
        );
        layer_surface.set_anchor(Anchor::Top | Anchor::Left);
        // Use the full output geometry, including the area behind desktop panels.
        layer_surface.set_exclusive_zone(-1);
        if layer_surface.version() >= 4 {
            layer_surface.set_keyboard_interactivity(KeyboardInteractivity::OnDemand);
        }

        let mut layer = MiniLayer {
            surface: layer_surface,
            configured: false,
            geometry: None,
        };
        layer.set_geometry(window.attrs.dims, window.output_offset, scale.0);
        if let Some(region) = data.get::<&input_region::SurfaceInputRegion>() {
            region.apply(&surface, &self.compositor, &self.qh, scale.0);
        } else {
            clear_layer_input(&self.compositor, &self.qh, &surface);
        }

        debug!("creating desktop layer for ChatGPT Mini");
        Some(layer)
    }
}

pub(super) fn clear_layer_input(
    compositor: &client::wl_compositor::WlCompositor,
    qh: &QueueHandle<MyWorld>,
    surface: &client::wl_surface::WlSurface,
) {
    let empty = compositor.create_region(qh, ());
    surface.set_input_region(Some(&empty));
    empty.destroy();
}

pub(super) fn handle_event<C: XConnection>(
    event: LayerEvent,
    entity: Entity,
    state: &mut ServerState<C>,
) {
    let Some(mut role) = state.world.get::<&mut SurfaceRole>(entity).ok() else {
        return;
    };
    let SurfaceRole::MiniLayer(layer) = &mut *role else {
        return;
    };

    match event {
        LayerEvent::Configure { serial, .. } => {
            layer.surface.ack_configure(serial);
            layer.configured = true;
            drop(role);
            update_surface_viewport(&state.world, state.world.query_one(entity).unwrap());
            commit_configured_surface(&mut state.inner, entity);
        }
        LayerEvent::Closed => {
            drop(role);
            let window = state
                .inner
                .world
                .get::<&x::Window>(entity)
                .ok()
                .map(|window| *window);
            if let Some(window) = window {
                state.connection.unmap_window(window);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_uses_signed_output_relative_coordinates() {
        let dims = WindowDims {
            x: 3212,
            y: -224,
            width: 2276,
            height: 4099,
        };

        let geometry = LayerGeometry::from_x11(dims, WindowOutputOffset { x: 3120, y: 0 }, 2.0);

        assert_eq!(
            geometry,
            LayerGeometry {
                left: 46,
                top: -112,
                width: 1138,
                height: 2050,
            },
        );
    }
}

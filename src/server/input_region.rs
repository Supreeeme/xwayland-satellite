use std::sync::Mutex;

use wayland_client::{
    QueueHandle,
    protocol::{wl_compositor::WlCompositor, wl_region::WlRegion, wl_surface::WlSurface},
};

use super::clientside::MyWorld;

#[derive(Clone, Copy)]
pub(super) enum RegionOperation {
    Add,
    Subtract,
}

#[derive(Clone, Copy)]
struct Rectangle {
    operation: RegionOperation,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

impl Rectangle {
    fn scaled(self, scale: f64) -> Option<(i32, i32, i32, i32)> {
        let coordinate = |value: f64| (value / scale).round() as i32;
        let x = coordinate(f64::from(self.x));
        let y = coordinate(f64::from(self.y));
        let width = coordinate(f64::from(self.x) + f64::from(self.width)).saturating_sub(x);
        let height = coordinate(f64::from(self.y) + f64::from(self.height)).saturating_sub(y);
        (width > 0 && height > 0).then_some((x, y, width, height))
    }
}

pub(super) struct RegionData {
    pub client: WlRegion,
    rectangles: Mutex<Vec<Rectangle>>,
}

impl RegionData {
    pub fn new(client: WlRegion) -> Self {
        Self {
            client,
            rectangles: Mutex::new(Vec::new()),
        }
    }

    pub fn record(&self, operation: RegionOperation, x: i32, y: i32, width: i32, height: i32) {
        self.rectangles.lock().unwrap().push(Rectangle {
            operation,
            x,
            y,
            width,
            height,
        });
    }
}

/// A wl_surface takes a snapshot. The source region can be destroyed or edited immediately.
pub(super) struct SurfaceInputRegion(Vec<Rectangle>);

impl From<&RegionData> for SurfaceInputRegion {
    fn from(region: &RegionData) -> Self {
        Self(region.rectangles.lock().unwrap().clone())
    }
}

impl SurfaceInputRegion {
    pub fn apply(
        &self,
        surface: &WlSurface,
        compositor: &WlCompositor,
        queue: &QueueHandle<MyWorld>,
        scale: f64,
    ) {
        let region = compositor.create_region(queue, ());
        for rectangle in &self.0 {
            if let Some((x, y, width, height)) = rectangle.scaled(scale) {
                match rectangle.operation {
                    RegionOperation::Add => region.add(x, y, width, height),
                    RegionOperation::Subtract => region.subtract(x, y, width, height),
                }
            }
        }
        surface.set_input_region(Some(&region));
        region.destroy();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_surface_coordinates_for_a_hidpi_input_rectangle() {
        let rectangle = Rectangle {
            operation: RegionOperation::Add,
            x: 1358,
            y: 1738,
            width: 226,
            height: 246,
        };
        assert_eq!(rectangle.scaled(1.0), Some((1358, 1738, 226, 246)));
        assert_eq!(rectangle.scaled(2.0), Some((679, 869, 113, 123)));
    }

    #[test]
    fn rounds_edges_together_at_fractional_scales() {
        let rectangle = Rectangle {
            operation: RegionOperation::Subtract,
            x: -4,
            y: -3,
            width: 9,
            height: 7,
        };
        assert_eq!(rectangle.scaled(1.5), Some((-3, -2, 6, 5)));
    }
}

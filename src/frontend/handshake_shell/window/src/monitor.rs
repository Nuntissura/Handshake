//! Monitors, and where a window goes on them.

use crate::geometry::{PhysicalPosition, PhysicalRect, PhysicalSize, ScaleFactor};

/// One monitor. Valid until the next [`crate::Event::MonitorsChanged`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MonitorKey(pub(crate) u64);

/// What the operating system reports about one monitor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Monitor {
    /// Its key.
    pub key: MonitorKey,
    /// The whole monitor.
    pub bounds: PhysicalRect,
    /// The part not covered by the taskbar and other docked bars.
    pub work_area: PhysicalRect,
    /// Its scale.
    pub scale: ScaleFactor,
    /// The monitor that holds the origin of the virtual desktop.
    pub primary: bool,
}

fn position(x: i64, y: i64) -> PhysicalPosition {
    let whole = |value: i64| value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    PhysicalPosition::new(whole(x), whole(y))
}

/// Where a window of `size` sits in the middle of `area`. One that does not fit starts at the area's origin, so its
/// title bar stays reachable.
pub fn centered(size: PhysicalSize, area: PhysicalRect) -> PhysicalPosition {
    let free = |extent: u32, outer: u32| (i64::from(outer) - i64::from(extent)).max(0) / 2;
    position(
        i64::from(area.origin.x) + free(size.width, area.size.width),
        i64::from(area.origin.y) + free(size.height, area.size.height),
    )
}

/// The nearest position at which a window of `size` is inside `area`, or at the area's origin where it does not fit.
pub fn clamped(
    wanted: PhysicalPosition,
    size: PhysicalSize,
    area: PhysicalRect,
) -> PhysicalPosition {
    let inside = |at: i32, extent: u32, from: i32, to: i64| {
        let last = (to - i64::from(extent)).max(i64::from(from));
        i64::from(at).clamp(i64::from(from), last)
    };
    position(
        inside(wanted.x, size.width, area.origin.x, area.right()),
        inside(wanted.y, size.height, area.origin.y, area.bottom()),
    )
}

/// Where a window at `outer` on monitor `from` goes on monitor `to`: the same share of the free space on both axes,
/// with the size it will have there.
pub fn carried(outer: PhysicalRect, from: &Monitor, to: &Monitor) -> PhysicalPosition {
    let size = size_on(outer.size, from.scale, to.scale);
    let along = |at: i32, extent: u32, from: (i32, u32), to: (i32, u32), there: u32| {
        let free = i64::from(from.1) - i64::from(extent);
        let room = (i64::from(to.1) - i64::from(there)).max(0);
        let offset = (i64::from(at) - i64::from(from.0)).clamp(0, free.max(0));
        let share = if free > 0 { offset * room / free } else { 0 };
        i64::from(to.0) + share
    };
    let (a, b) = (from.work_area, to.work_area);
    position(
        along(
            outer.origin.x,
            outer.size.width,
            (a.origin.x, a.size.width),
            (b.origin.x, b.size.width),
            size.width,
        ),
        along(
            outer.origin.y,
            outer.size.height,
            (a.origin.y, a.size.height),
            (b.origin.y, b.size.height),
            size.height,
        ),
    )
}

/// The physical size that keeps the logical size of `size` when it moves from one scale to another.
pub fn size_on(size: PhysicalSize, from: ScaleFactor, to: ScaleFactor) -> PhysicalSize {
    size.to_logical(from).to_physical(to)
}

/// A position at which a window of `size` touches no monitor.
pub fn outside_all(monitors: &[Monitor], size: PhysicalSize) -> PhysicalPosition {
    const GAP: i64 = 64;
    let left = monitors.iter().map(|m| i64::from(m.bounds.origin.x)).min();
    let top = monitors.iter().map(|m| i64::from(m.bounds.origin.y)).min();
    position(
        left.unwrap_or(0) - i64::from(size.width) - GAP,
        top.unwrap_or(0),
    )
}

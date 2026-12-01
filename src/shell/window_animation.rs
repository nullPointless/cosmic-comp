// SPDX-License-Identifier: GPL-3.0-only
//
//! Premium open/close window animations for COSMIC.
//!
//! Both animations follow the pattern cosmic-comp already uses for workspace
//! transitions and minimize: the state is a single `Instant`, the transform is
//! evaluated from `Instant::now()` at render time, and `Shell::animations_going`
//! keeps the render loop running until the animation settles.
//!
//! * **Open** — a new window springs in: a critically-damped spring (from the
//!   same `Spring` implementation that drives workspace gestures) scales the
//!   window from 94% to 100% around its center while it quickly fades in.
//!   The transform is render-only, so the window is fully interactive the
//!   instant it appears.
//!
//! * **Close** — when a window is destroyed we take a GPU snapshot of its last
//!   frame (contents *and* shadow) while its buffer is still alive, then fade
//!   the snapshot out with a subtle scale-down while the remaining windows
//!   rearrange underneath — like macOS or GNOME.

use std::time::{Duration, Instant};

use keyframe::{
    ease,
    functions::{EaseInQuad, EaseOutCubic},
};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            ContextId, Offscreen, Renderer, Texture,
            damage::OutputDamageTracker,
            element::{
                Kind,
                texture::{TextureRenderBuffer, TextureRenderElement},
            },
            gles::GlesTexture,
        },
    },
    desktop::space::SpaceElement,
    output::Output,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Physical, Point, Rectangle, Scale, Size, Transform},
    wayland::seat::WaylandFocus,
};

use crate::{
    backend::render::{
        RendererRef, animations::spring::{Spring, SpringParams}, element::AsGlowRenderer,
    },
    shell::{CosmicMapped, CosmicSurface},
    state::{State, advertised_node_for_surface},
    utils::geometry::{PointLocalExt, RectGlobalExt},
    wayland::protocols::workspace::WorkspaceHandle,
};

/// Upper bound of the open animation. The spring settles in ~230ms; this is
/// only used for book-keeping (deciding when to stop scheduling redraws).
pub const OPEN_ANIMATION_MAX_DURATION: Duration = Duration::from_millis(300);

/// Scale a window starts at when opening.
const OPEN_FROM_SCALE: f64 = 0.94;

/// Time an opening window takes to reach full opacity. Kept short so a new
/// window never looks ghostly.
const OPEN_FADE_DURATION: Duration = Duration::from_millis(120);

/// Duration of the close animation. Exits should feel quick.
pub const CLOSE_ANIMATION_DURATION: Duration = Duration::from_millis(150);

/// Scale a closing window shrinks to while fading out.
const CLOSE_TO_SCALE: f64 = 0.96;

/// Cap snapshot textures so a single window can never exhaust GPU memory
/// (a 4K fullscreen window on a 2x scaled output would be 7680px wide).
const MAX_SNAPSHOT_SIZE: i32 = 4096;

/// The spring driving the open scale: critically damped (no overshoot, no
/// bounce), tuned to settle in roughly 230ms.
fn open_spring() -> Spring {
    Spring {
        from: OPEN_FROM_SCALE,
        to: 1.0,
        initial_velocity: 0.0,
        params: SpringParams::new(1.0, 1100.0, 0.0005),
    }
}

/// Evaluate the open animation started at `start`.
///
/// Returns `Some((scale_factor, alpha_multiplier))` while the animation is
/// running and `None` once the window has settled.
pub fn open_animation_at(start: Instant, now: Instant) -> Option<(f64, f32)> {
    let elapsed = now.duration_since(start);
    if elapsed >= OPEN_ANIMATION_MAX_DURATION {
        return None;
    }

    let scale = open_spring()
        .value_at(elapsed)
        .clamp(OPEN_FROM_SCALE, 1.0);
    let fade = (elapsed.as_secs_f32() / OPEN_FADE_DURATION.as_secs_f32()).min(1.0);
    let alpha = ease(EaseOutCubic, 0.0, 1.0, fade);

    Some((scale, alpha))
}

/// Evaluate the close animation started at `start`.
///
/// Returns `Some((scale_factor, alpha))` while the ghost is still fading.
pub fn close_animation_at(start: Instant, now: Instant) -> Option<(f64, f32)> {
    let elapsed = now.duration_since(start);
    if elapsed >= CLOSE_ANIMATION_DURATION {
        return None;
    }

    let progress = elapsed.as_secs_f32() / CLOSE_ANIMATION_DURATION.as_secs_f32();
    let alpha = ease(EaseInQuad, 1.0, 0.0, progress);
    let scale = 1.0 + (CLOSE_TO_SCALE - 1.0) * ease(EaseInQuad, 0.0, 1.0, progress);

    Some((scale, alpha))
}

/// A GPU snapshot of a destroyed window, kept alive for the close animation.
#[derive(Debug)]
pub struct ClosingWindow {
    /// Snapshot of the window (contents + shadow), rendered at destroy time.
    buffer: TextureRenderBuffer<GlesTexture>,
    /// Pixel size of the snapshot texture (as logical units at scale 1, i.e.
    /// the full source rectangle for the ghost element).
    texture_size: Size<i32, Logical>,
    /// Context the snapshot texture lives in. The ghost is only drawn when the
    /// frame is rendered with the same context (multi-GPU safety).
    context_id: ContextId<GlesTexture>,
    /// On-screen bounding box of the window in output-local logical
    /// coordinates, exactly as it was on its last frame.
    bbox: Rectangle<i32, Logical>,
    /// Output the window was on.
    output: Output,
    /// Workspace the window was on. `None` for sticky windows.
    workspace: Option<WorkspaceHandle>,
    start: Instant,
}

impl ClosingWindow {
    pub fn finished(&self, now: Instant) -> bool {
        now.duration_since(self.start) >= CLOSE_ANIMATION_DURATION
    }
}

/// Push the fading ghosts of closing windows for `output`.
///
/// Called from the workspace render stage, after the workspace itself has been
/// rendered, so that closing windows fade out above the remaining windows.
pub fn push_closing_window_elements(
    shell: &crate::shell::Shell,
    renderer: &mut impl AsGlowRenderer,
    output: &Output,
    workspace: &WorkspaceHandle,
    output_scale: f64,
    mut push: impl FnMut(TextureRenderElement<GlesTexture>),
) {
    let now = Instant::now();
    let context_id = renderer.glow_renderer().context_id();

    for closing in &shell.closing_windows {
        if closing.output != *output {
            continue;
        }
        if let Some(handle) = closing.workspace.as_ref()
            && handle != workspace
        {
            // Ghosts stay on the workspace they were closed on, so a
            // mid-animation workspace switch doesn't smear windows across
            // workspaces.
            continue;
        }
        if closing.context_id != context_id {
            // The snapshot lives on another GPU context; drawing it here would
            // be undefined behaviour. The window simply closes instantly.
            continue;
        }

        let Some((factor, alpha)) = close_animation_at(closing.start, now) else {
            continue;
        };

        // Bounding box of the window, output-local.
        let bbox = closing.bbox;

        // Drawn size: the original bbox scaled by the animation factor,
        // centered on the original bbox center.
        let drawn_size = (bbox.size.to_f64() * factor).to_i32_round();
        let center = bbox.loc + Point::from((bbox.size.w / 2, bbox.size.h / 2));
        let center: Point<f64, Physical> = center.to_f64().to_physical(output_scale);
        let loc = center - (drawn_size.to_f64() / 2.).to_physical(output_scale);

        // The snapshot texture was rendered at (up to) output scale; `src`
        // selects the full texture and `size` stretches it into the drawn
        // size, scaling the window around its center.
        let texture_logical_size = closing.texture_size.to_f64();

        push(TextureRenderElement::from_texture_render_buffer(
            loc,
            &closing.buffer,
            Some(alpha),
            Some(Rectangle::new(Point::from((0., 0.)), texture_logical_size)),
            Some(drawn_size),
            Kind::Unspecified,
        ));
    }
}

/// Try to start a close animation for `surface`, a toplevel that is about to
/// be unmapped or destroyed.
///
/// Takes a GPU snapshot of the window while its buffer is still alive and
/// registers a [`ClosingWindow`] ghost. Best effort: if anything fails (no
/// renderer, invisible window, empty snapshot, ...) the window simply closes
/// without an animation.
pub fn capture_closing_window(state: &mut State, surface: &CosmicSurface) {
    if let Err(err) = try_capture_closing_window(state, surface) {
        tracing::debug!(?err, "Skipping close animation");
    }
}

fn try_capture_closing_window(state: &mut State, surface: &CosmicSurface) -> anyhow::Result<()> {
    let Some(wl_surface) = surface.wl_surface() else {
        anyhow::bail!("surface has no wl_surface");
    };
    let wl_surface: &WlSurface = wl_surface.as_ref();

    // Collect everything we need from the shell, then drop the lock: taking
    // the snapshot needs `&mut state` (for the renderer).
    let (element, geometry, output, workspace) = {
        let shell = state.common.shell.read();

        let Some(element) = shell.element_for_surface(wl_surface).cloned() else {
            anyhow::bail!("window is not mapped");
        };

        // Fullscreen windows are rendered by their own stage (a ghost would
        // not be visible there); minimized windows are not on screen at all.
        if element.is_fullscreen(true) {
            anyhow::bail!("window is fullscreen");
        }
        if element.is_minimized() {
            anyhow::bail!("window is minimized");
        }

        // Sticky windows live on all workspaces of their output.
        let set = shell
            .workspaces
            .sets
            .values()
            .find(|set| set.sticky_layer.mapped().any(|m| m == &element));

        let (workspace, output) = if let Some(set) = set {
            (None, set.output.clone())
        } else {
            let workspace = shell
                .space_for(&element)
                .filter(|workspace| {
                    // Only animate windows that are currently on screen: the
                    // workspace must be the active one of its output and the
                    // window must not be minimized.
                    let is_active = shell
                        .workspaces
                        .sets
                        .get(workspace.output())
                        .is_some_and(|set| set.workspaces[set.active].handle == workspace.handle);
                    let not_minimized = !workspace
                        .minimized_windows
                        .iter()
                        .any(|m| m.mapped() == Some(&element));
                    is_active && not_minimized
                })
                .ok_or_else(|| anyhow::anyhow!("window is not on the active workspace"))?;
            (Some(workspace.handle), workspace.output().clone())
        };

        let geometry = shell
            .element_geometry(&element)
            .ok_or_else(|| anyhow::anyhow!("window has no geometry"))?;

        (element, geometry, output, workspace)
    };

    // The bbox includes the shadow and is relative to the window geometry.
    let bbox = element.bbox();
    if bbox.size.w <= 0 || bbox.size.h <= 0 {
        anyhow::bail!("window has an empty bounding box");
    }

    // Render at output scale for crispness, but clamp the texture size.
    let output_scale = output.current_scale().fractional_scale();
    let full_size: Size<i32, Physical> =
        bbox.size.to_f64().to_physical_precise_round(output_scale);
    let max_dim = full_size.w.max(full_size.h).max(1);
    let snapshot_scale = output_scale.min(f64::from(MAX_SNAPSHOT_SIZE) / f64::from(max_dim));

    let physical_size: Size<i32, Physical> =
        bbox.size.to_f64().to_physical_precise_round(snapshot_scale);
    let size = Size::from((physical_size.w.max(1), physical_size.h.max(1)));

    let display_handle = state.common.display_handle.clone();
    let renderer = state.backend.offscreen_renderer(|kms| {
        advertised_node_for_surface(wl_surface, &display_handle)
            .or_else(|| kms.target_node_for_output(&output))
            .or(*kms.primary_node.read().unwrap())
    })?;

    let (buffer, texture_size, context_id, rendered) = match renderer {
        RendererRef::Glow(renderer) => {
            snapshot_element(renderer, &element, bbox, size, snapshot_scale)?
        }
        RendererRef::GlMulti(mut renderer) => {
            snapshot_element(&mut renderer, &element, bbox, size, snapshot_scale)?
        }
    };

    if rendered == 0 {
        anyhow::bail!("window rendered no elements (empty snapshot)");
    }

    // Position of the bbox on screen, in output-local logical coordinates.
    let bbox_on_screen = Rectangle::new(
        geometry.to_local(&output).loc.as_logical() + bbox.loc,
        bbox.size,
    );

    state
        .common
        .shell
        .write()
        .closing_windows
        .push(ClosingWindow {
            buffer,
            texture_size,
            context_id,
            bbox: bbox_on_screen,
            output,
            workspace,
            start: Instant::now(),
        });

    Ok(())
}

/// Render `element` (window contents, decorations and shadow) into a fresh
/// GPU texture. Returns the buffer, its size, its context and the number of
/// rendered elements.
fn snapshot_element<R>(
    renderer: &mut R,
    element: &CosmicMapped,
    bbox: Rectangle<i32, Logical>,
    size: Size<i32, Physical>,
    snapshot_scale: f64,
) -> anyhow::Result<(
    TextureRenderBuffer<GlesTexture>,
    Size<i32, Logical>,
    ContextId<GlesTexture>,
    usize,
)>
where
    R: AsGlowRenderer,
    R::TextureId: Send + Clone + 'static,
{
    let buffer_size = size.to_logical(1).to_buffer(1, Transform::Normal);
    let texture =
        Offscreen::<GlesTexture>::create_buffer(renderer, Fourcc::Abgr8888, buffer_size)
            .map_err(|err| anyhow::anyhow!("failed to create snapshot texture: {err:?}"))?;
    let mut buffer = TextureRenderBuffer::from_texture(
        renderer.glow_renderer(),
        texture,
        1,
        Transform::Normal,
        None,
    );

    // Render location so the element's bounding box lands at (0, 0) of the
    // texture.
    let location: Point<i32, Physical> = Point::from((
        (-bbox.loc.x as f64 * snapshot_scale).round() as i32,
        (-bbox.loc.y as f64 * snapshot_scale).round() as i32,
    ));

    let mut rendered = 0usize;
    buffer.render().draw::<_, anyhow::Error>(|texture| {
        // Full-texture damage, computed before `texture` is mutably borrowed
        // by the render target below. This way the ghost element is always
        // considered damaged while it animates.
        let damage = Rectangle::from_size(texture.size());

        let mut target = renderer
            .bind(texture)
            .map_err(|err| anyhow::anyhow!("failed to bind offscreen target: {err:?}"))?;

        let mut elements: Vec<crate::shell::CosmicMappedRenderElement<R>> = Vec::new();
        element.push_render_elements(
            renderer,
            location,
            None,
            Scale::from(snapshot_scale),
            1.0,
            None,
            None,
            &mut |elem| elements.push(elem),
            &mut |_elem| {},
        );
        if let Some(shadow) = element.shadow_render_element(
            renderer,
            location,
            None,
            Scale::from(snapshot_scale),
            1.,
            1.0,
        ) {
            elements.push(shadow);
        }
        rendered = elements.len();

        let mut damage_tracker =
            OutputDamageTracker::new(size, snapshot_scale, Transform::Normal);
        damage_tracker
            .render_output(renderer, &mut target, 0, &elements, [0.0, 0.0, 0.0, 0.0])
            .map_err(|err| anyhow::anyhow!("failed to render snapshot: {err:?}"))?;

        Ok(vec![damage])
    })?;

    // The texture was created with `buffer_size`, so its pixel size (used as
    // logical units at scale 1 for the ghost's source rectangle) is `size`.
    let texture_size = Size::from((size.w, size.h));

    Ok((
        buffer,
        texture_size,
        renderer.glow_renderer().context_id(),
        rendered,
    ))
}
